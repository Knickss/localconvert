//! Constant-memory synchronized A/V transcode loop bridging demuxers, frame codecs,
//! rotation/downscale/trim transforms, streaming audio transcoding, and muxers.

use std::io::Write;

use crate::engines::video::remux::{
    is_audio_codec_compatible_with_target, StreamingPacketAudioTranscoder,
};
use crate::engines::video::transform::{
    compute_gif_target_dimensions, compute_target_dimensions, normalize_rotation, resize_yuv420,
    rotate_yuv420, validate_trim_against_duration, validate_video_input, FramePacer,
};
use crate::engines::video::{
    DemuxedPacket, TrackKind, VideoConversionContext, VideoConverterRegistry, VideoDemuxStream,
    VideoFrameEncodeSession, VideoMuxStream, VideoMuxer, Yuv420Frame, DEFAULT_GIF_FPS,
};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{VideoCodecId, VideoFormat};

const MAX_PRE_MUX_AUDIO_PACKETS: usize = 4_096;

/// Returns the canonical target video codec for each container output format.
pub fn target_video_codec_for_format(target: VideoFormat) -> Option<VideoCodecId> {
    match target {
        VideoFormat::Mp4 | VideoFormat::Mov | VideoFormat::Mkv => Some(VideoCodecId::H264),
        VideoFormat::Avi => Some(VideoCodecId::Mjpeg),
        VideoFormat::Webm => Some(VideoCodecId::Vp9),
        VideoFormat::Gif => Some(VideoCodecId::Gif),
        _ => None,
    }
}

fn normalize_video_err(err: ToolkitError, source: VideoFormat) -> ToolkitError {
    match err {
        ToolkitError::MalformedVideo { reason, .. } => ToolkitError::MalformedVideo {
            format: source,
            reason,
        },
        other => other,
    }
}

enum AudioTranscodeMode {
    Disabled,
    Copy,
    Transcode(Box<StreamingPacketAudioTranscoder>),
}

enum MuxOutputState<'w> {
    Pending(&'w mut dyn Write),
    Open(Box<dyn VideoMuxStream + 'w>),
    Closed,
}

struct VideoTranscodePipeline<'a, 'w> {
    source: VideoFormat,
    target: VideoFormat,
    rotation: u16,
    require_even: bool,
    target_fps: f64,
    frame_encoder: &'a dyn crate::engines::video::VideoFrameEncoder,
    muxer: &'a dyn VideoMuxer,
    out_audio_cfg: Option<crate::engines::video::AudioTrackConfig>,
    mux_state: MuxOutputState<'w>,
    target_dims: Option<(u32, u32)>,
    encode_session: Option<Box<dyn VideoFrameEncodeSession>>,
    pending_audio: Vec<DemuxedPacket>,
    encoded_any_video: bool,
}

impl<'a, 'w> VideoTranscodePipeline<'a, 'w> {
    fn open_mux_with_config(
        &mut self,
        track_cfg: &crate::engines::video::VideoTrackConfig,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<()> {
        if matches!(self.mux_state, MuxOutputState::Open(_)) {
            return Ok(());
        }
        let prev = core::mem::replace(&mut self.mux_state, MuxOutputState::Closed);
        let MuxOutputState::Pending(output) = prev else {
            self.mux_state = prev;
            return Ok(());
        };
        let mut mux = self
            .muxer
            .open(track_cfg, self.out_audio_cfg.as_ref(), output, ctx)
            .map_err(|e| normalize_video_err(e, self.source))?;
        for audio_pkt in self.pending_audio.drain(..) {
            mux.write_packet(&audio_pkt, ctx)?;
        }
        self.mux_state = MuxOutputState::Open(mux);
        Ok(())
    }

    fn open_mux_if_ready(&mut self, ctx: &VideoConversionContext<'_>) -> ToolkitResult<()> {
        if matches!(self.mux_state, MuxOutputState::Open(_)) {
            return Ok(());
        }
        let Some(track_cfg) = self.encode_session.as_ref().map(|e| e.track_config().clone()) else {
            return Ok(());
        };
        self.open_mux_with_config(&track_cfg, ctx)
    }

    fn write_encoded_video_packets(
        &mut self,
        packets: Vec<DemuxedPacket>,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<()> {
        if packets.is_empty() {
            return Ok(());
        }
        self.open_mux_if_ready(ctx)?;
        if let MuxOutputState::Open(ref mut mux) = self.mux_state {
            for pkt in packets {
                self.encoded_any_video = true;
                mux.write_packet(&pkt, ctx)?;
            }
        }
        Ok(())
    }

    fn push_paced_frame(
        &mut self,
        paced: &Yuv420Frame,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.limits.validate_dimensions(paced.width, paced.height)?;
        let rotated = rotate_yuv420(paced, self.rotation)
            .map_err(|e| normalize_video_err(e, self.source))?;

        let (dst_w, dst_h) = match self.target_dims {
            Some(dims) => dims,
            None => {
                let dims = if self.target == VideoFormat::Gif {
                    compute_gif_target_dimensions(
                        rotated.width,
                        rotated.height,
                        ctx.options.resolution,
                        ctx.limits,
                    )
                } else {
                    compute_target_dimensions(
                        rotated.width,
                        rotated.height,
                        ctx.options.resolution,
                        self.require_even,
                        ctx.limits,
                    )
                }
                .map_err(|e| normalize_video_err(e, self.source))?;
                self.target_dims = Some(dims);
                dims
            }
        };

        let ready = resize_yuv420(&rotated, dst_w, dst_h)
            .map_err(|e| normalize_video_err(e, self.source))?;

        if self.encode_session.is_none() {
            let enc = self
                .frame_encoder
                .open(dst_w, dst_h, self.target_fps, ctx)
                .map_err(|e| normalize_video_err(e, self.source))?;
            self.encode_session = Some(enc);
        }

        let packets = match self.encode_session.as_mut() {
            Some(enc) => enc
                .push_frame(&ready, ctx)
                .map_err(|e| normalize_video_err(e, self.source))?,
            None => Vec::new(),
        };
        self.write_encoded_video_packets(packets, ctx)
    }

    fn push_audio_packet(
        &mut self,
        packet: DemuxedPacket,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<()> {
        if let MuxOutputState::Open(ref mut mux) = self.mux_state {
            mux.write_packet(&packet, ctx)?;
        } else if self.pending_audio.len() < MAX_PRE_MUX_AUDIO_PACKETS {
            self.pending_audio.push(packet);
        }
        Ok(())
    }

    fn finish_video_encoder(&mut self, ctx: &VideoConversionContext<'_>) -> ToolkitResult<()> {
        if let Some(enc) = self.encode_session.take() {
            let track_cfg = enc.track_config().clone();
            let remaining = enc
                .finish(ctx)
                .map_err(|e| normalize_video_err(e, self.source))?;
            if !remaining.is_empty() {
                self.open_mux_with_config(&track_cfg, ctx)?;
            }
            if let MuxOutputState::Open(ref mut mux) = self.mux_state {
                for pkt in remaining {
                    self.encoded_any_video = true;
                    mux.write_packet(&pkt, ctx)?;
                }
            }
        }
        Ok(())
    }

    fn take_open_mux(&mut self) -> Option<Box<dyn VideoMuxStream + 'w>> {
        match core::mem::replace(&mut self.mux_state, MuxOutputState::Closed) {
            MuxOutputState::Open(mux) => Some(mux),
            _ => None,
        }
    }
}

/// Runs a full constant-memory frame-accurate transcode from `demux_stream` into `muxer`.
#[allow(clippy::too_many_arguments)]
pub fn transcode_stream(
    registry: &VideoConverterRegistry,
    source: VideoFormat,
    target: VideoFormat,
    demux_stream: &mut dyn VideoDemuxStream,
    muxer: &dyn VideoMuxer,
    output: &mut dyn Write,
    ctx: &VideoConversionContext<'_>,
    on_progress: &mut dyn FnMut(u8, &str),
) -> ToolkitResult<()> {
    let norm_options = ctx.options.normalized();
    let norm_ctx = VideoConversionContext {
        options: &norm_options,
        limits: ctx.limits,
        cancel: ctx.cancel,
        staging_dir: ctx.staging_dir,
    };

    let container_info = demux_stream.info().clone();
    let video_track = container_info
        .video_track
        .ok_or(ToolkitError::NoVideoTrack { format: source })?;

    validate_video_input(
        video_track.coded_width,
        video_track.coded_height,
        container_info.duration_ms,
        norm_ctx.limits,
    )?;
    let resolved_trim =
        validate_trim_against_duration(norm_options.trim, container_info.duration_ms)?;

    let target_codec =
        target_video_codec_for_format(target).ok_or(ToolkitError::UnsupportedVideoConversion {
            source_format: source,
            target_format: target,
        })?;

    if let VideoCodecId::Other(ref name) = video_track.codec {
        return Err(ToolkitError::UnsupportedVideoCodec {
            format: source,
            codec: name.clone(),
        });
    }

    let frame_decoder = registry
        .frame_decoder(&video_track.codec)
        .ok_or(ToolkitError::MissingVideoEngine {
            source_format: source,
            target_format: target,
        })?
        .as_ref();
    let frame_encoder = registry
        .frame_encoder(&target_codec)
        .ok_or(ToolkitError::MissingVideoEngine {
            source_format: source,
            target_format: target,
        })?
        .as_ref();

    let source_fps = video_track
        .fps
        .filter(|f| f.is_finite() && *f > 0.0)
        .unwrap_or(30.0)
        .clamp(1.0, 240.0);
    let is_gif_target = target == VideoFormat::Gif;
    let target_fps = if is_gif_target {
        norm_options
            .fps
            .map(|f| f as f64)
            .unwrap_or(DEFAULT_GIF_FPS as f64)
            .clamp(1.0, 50.0)
    } else {
        norm_options
            .fps
            .map(|f| f as f64)
            .unwrap_or(source_fps)
            .clamp(1.0, 120.0)
    };
    let cfr = norm_options.fps.is_some() || target == VideoFormat::Avi || is_gif_target;
    let require_even = matches!(
        target_codec,
        VideoCodecId::H264 | VideoCodecId::Vp9 | VideoCodecId::Av1
    ) || (source == VideoFormat::Gif && !is_gif_target);
    let rotation = normalize_rotation(video_track.rotation_degrees);

    // Seek to nearest preceding keyframe when trimming starts after t = 0.
    if let Some(trim) = resolved_trim {
        if trim.start_us > 0 {
            let _ = demux_stream.seek_to_keyframe(trim.start_us, &norm_ctx)?;
        }
    }

    on_progress(10, "Initializing video codecs…");
    let mut decode_session = frame_decoder
        .open(&video_track, &norm_ctx)
        .map_err(|e| normalize_video_err(e, source))?;

    let (mut audio_mode, out_audio_cfg) =
        if norm_options.mute_audio || !target.supports_audio() || container_info.audio_track.is_none()
        {
            (AudioTranscodeMode::Disabled, None)
        } else if let Some(ref src_audio) = container_info.audio_track {
            if resolved_trim.is_none() && is_audio_codec_compatible_with_target(src_audio, target) {
                (AudioTranscodeMode::Copy, Some(src_audio.clone()))
            } else {
                let transcoder = StreamingPacketAudioTranscoder::open_with_trim(
                    source,
                    target,
                    src_audio,
                    norm_options.strip_metadata,
                    resolved_trim.map(|t| (t.start_us, t.end_us)),
                )?;
                let cfg = transcoder.target_config().clone();
                (AudioTranscodeMode::Transcode(Box::new(transcoder)), Some(cfg))
            }
        } else {
            (AudioTranscodeMode::Disabled, None)
        };

    let mut pacer = FramePacer::new(resolved_trim, target_fps, cfr);
    let is_intra_only = matches!(
        video_track.codec,
        VideoCodecId::Mjpeg | VideoCodecId::RawVideo
    );
    let trim_start_us = resolved_trim.map_or(0, |t| t.start_us);
    let est_src_frame_us = (1_000_000.0 / source_fps).round().max(1.0) as i64;
    let expected_dur_us: Option<u64> = match (resolved_trim, container_info.duration_ms) {
        (Some(trim), Some(dur_ms)) => {
            let end_us = trim
                .end_us
                .unwrap_or_else(|| dur_ms.saturating_mul(1_000).min(i64::MAX as u64) as i64);
            let span = end_us.saturating_sub(trim.start_us);
            (span > 0).then_some(span as u64)
        }
        (Some(trim), None) => trim
            .end_us
            .map(|e| e.saturating_sub(trim.start_us))
            .filter(|&s| s > 0)
            .map(|s| s as u64),
        (None, Some(dur_ms)) if dur_ms > 0 => Some(dur_ms.saturating_mul(1_000)),
        _ => None,
    };

    if is_gif_target {
        if let Some(total_us) = expected_dur_us {
            let est_frames = ((total_us as f64 / 1_000_000.0) * target_fps).ceil() as usize;
            if est_frames > norm_ctx.limits.max_gif_frames.saturating_add(1) {
                let max_secs = ((norm_ctx.limits.max_gif_frames as f64) / target_fps)
                    .floor()
                    .max(1.0) as u64;
                return Err(ToolkitError::VideoDurationTooLong {
                    duration_secs: total_us.div_ceil(1_000_000),
                    max_duration_secs: max_secs,
                });
            }
        }
    }

    let mut pipeline = VideoTranscodePipeline {
        source,
        target,
        rotation,
        require_even,
        target_fps,
        frame_encoder,
        muxer,
        out_audio_cfg,
        mux_state: MuxOutputState::Pending(output),
        target_dims: None,
        encode_session: None,
        pending_audio: Vec::new(),
        encoded_any_video: false,
    };

    let mut video_done = false;
    let mut audio_done = matches!(audio_mode, AudioTranscodeMode::Disabled);
    let mut last_percent = 10u8;
    let mut frames_encoded = 0u64;
    let max_encoded_frames = (norm_ctx.limits.max_duration_secs as f64 * target_fps)
        .ceil()
        .max(1.0) as u64
        + 2;

    while let Some(pkt) = demux_stream.next_packet(&norm_ctx)? {
        norm_ctx.cancel.check()?;
        match pkt.track {
            TrackKind::Video if !video_done => {
                if is_intra_only
                    && trim_start_us > 0
                    && pkt.pts_us.saturating_add(est_src_frame_us) < trim_start_us
                {
                    continue;
                }
                let decoded_frames = decode_session
                    .push_packet(&pkt, &norm_ctx)
                    .map_err(|e| normalize_video_err(e, source))?;
                for decoded in decoded_frames {
                    pacer.push_frame_with(decoded, |paced| {
                        norm_ctx.cancel.check()?;
                        let rel_pts_us = paced.pts_us.max(0) as u64;
                        norm_ctx.limits.validate_duration_ms(rel_pts_us / 1_000)?;
                        if is_gif_target && frames_encoded >= norm_ctx.limits.max_gif_frames as u64 {
                            let max_secs = ((norm_ctx.limits.max_gif_frames as f64) / target_fps)
                                .floor()
                                .max(1.0) as u64;
                            return Err(ToolkitError::VideoDurationTooLong {
                                duration_secs: rel_pts_us.div_ceil(1_000_000).max(max_secs + 1),
                                max_duration_secs: max_secs,
                            });
                        }
                        if frames_encoded >= max_encoded_frames {
                            return Err(ToolkitError::VideoDurationTooLong {
                                duration_secs: rel_pts_us
                                    .div_ceil(1_000_000)
                                    .max(norm_ctx.limits.max_duration_secs + 1),
                                max_duration_secs: norm_ctx.limits.max_duration_secs,
                            });
                        }
                        pipeline.push_paced_frame(paced, &norm_ctx)?;
                        frames_encoded = frames_encoded.saturating_add(1);
                        if let Some(total_us) = expected_dur_us {
                            let ratio = (rel_pts_us as f64 / total_us as f64).clamp(0.0, 1.0);
                            let pct = (10.0 + ratio * 80.0).round() as u8;
                            if pct > last_percent {
                                last_percent = pct.min(90);
                                on_progress(
                                    last_percent,
                                    &if is_gif_target {
                                        format!("Quantizing GIF frames ({frames_encoded})…")
                                    } else {
                                        format!("Transcoding frame {frames_encoded}…")
                                    },
                                );
                            }
                        }
                        Ok(())
                    })?;
                    if pacer.reached_end() {
                        video_done = true;
                        break;
                    }
                }
            }
            TrackKind::Audio if !audio_done => match &mut audio_mode {
                AudioTranscodeMode::Disabled => audio_done = true,
                AudioTranscodeMode::Copy => {
                    pipeline.push_audio_packet(pkt, &norm_ctx)?;
                }
                AudioTranscodeMode::Transcode(transcoder) => {
                    let encoded = transcoder.push_packet(&pkt, &norm_ctx)?;
                    for apkt in encoded {
                        pipeline.push_audio_packet(apkt, &norm_ctx)?;
                    }
                    if transcoder.is_finished() {
                        audio_done = true;
                    }
                }
            },
            _ => {}
        }

        if video_done && audio_done {
            break;
        }
    }

    if !video_done {
        let flushed_decoded = decode_session
            .flush(&norm_ctx)
            .map_err(|e| normalize_video_err(e, source))?;
        for decoded in flushed_decoded {
            pacer.push_frame_with(decoded, |paced| {
                norm_ctx.cancel.check()?;
                let rel_pts_us = paced.pts_us.max(0) as u64;
                norm_ctx.limits.validate_duration_ms(rel_pts_us / 1_000)?;
                if is_gif_target && frames_encoded >= norm_ctx.limits.max_gif_frames as u64 {
                    let max_secs = ((norm_ctx.limits.max_gif_frames as f64) / target_fps)
                        .floor()
                        .max(1.0) as u64;
                    return Err(ToolkitError::VideoDurationTooLong {
                        duration_secs: rel_pts_us.div_ceil(1_000_000).max(max_secs + 1),
                        max_duration_secs: max_secs,
                    });
                }
                if frames_encoded >= max_encoded_frames {
                    return Err(ToolkitError::VideoDurationTooLong {
                        duration_secs: rel_pts_us
                            .div_ceil(1_000_000)
                            .max(norm_ctx.limits.max_duration_secs + 1),
                        max_duration_secs: norm_ctx.limits.max_duration_secs,
                    });
                }
                pipeline.push_paced_frame(paced, &norm_ctx)?;
                frames_encoded = frames_encoded.saturating_add(1);
                Ok(())
            })?;
            if pacer.reached_end() {
                break;
            }
        }
    }

    pacer.flush_with(|paced| {
        norm_ctx.cancel.check()?;
        pipeline.push_paced_frame(paced, &norm_ctx)
    })?;

    on_progress(92, "Flushing video encoder…");
    pipeline.finish_video_encoder(&norm_ctx)?;

    if let AudioTranscodeMode::Transcode(transcoder) = audio_mode {
        let flushed_audio = transcoder.finish(&norm_ctx)?;
        for apkt in flushed_audio {
            pipeline.push_audio_packet(apkt, &norm_ctx)?;
        }
    }

    norm_ctx.cancel.check()?;
    let Some(mux_stream) = pipeline.take_open_mux() else {
        return Err(ToolkitError::MalformedVideo {
            format: source,
            reason: "No decodable video frames found in the requested range.".to_string(),
        });
    };
    if !pipeline.encoded_any_video {
        return Err(ToolkitError::MalformedVideo {
            format: source,
            reason: "No video frames were produced by the encoder.".to_string(),
        });
    }

    on_progress(95, "Finalizing output…");
    mux_stream
        .finish(&norm_ctx)
        .map_err(|e| normalize_video_err(e, source))?;
    norm_ctx.cancel.check()?;
    Ok(())
}
