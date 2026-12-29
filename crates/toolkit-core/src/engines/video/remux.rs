//! Smart zero-loss packet remuxer and streaming hybrid audio-transcode engine.

use std::collections::VecDeque;
use std::io::Write;

use rusty_aac::{
    audio_specific_config_bytes, AacDecoder as RustyAacDecoder, AacEncoder as RustyAacEncoder,
    AacEncoderConfig, Error as AacError,
};
use rusty_mp3::{Error as Mp3Error, Mp3Decoder as RustyMp3Decoder};
use rusty_opus::{Application, OpusEncoder as RustyOpusEncoder};
use symphonia::core::codecs::{
    CodecParameters, Decoder as SymphoniaDecoder, DecoderOptions, CODEC_TYPE_ALAC,
    CODEC_TYPE_FLAC, CODEC_TYPE_VORBIS,
};
use symphonia::core::formats::Packet as SymphoniaPacket;

use crate::engines::audio::dsp::{
    audio_buffer_ref_to_interleaved_f32, quantize_i16, sanitize_finite, AudioDspPipeline,
    TpdfDither,
};
use crate::engines::audio::opus::{
    parse_opus_head, remap_vorbis_surround_to_itu, RawOpusPacketDecoder,
};
use crate::engines::audio::{
    AudioBitDepth, AudioConversionContext, AudioConversionOptions, AudioEncodeSpec,
    AudioEncodeStream, AudioSafetyLimits, AudioStreamInfo, AudioTrimRange, PcmChunk,
};
use crate::engines::video::nal_bitstream::{
    annexb_sample_to_avcc, is_annexb_stream, AvccConfig, H264_NAL_PPS, H264_NAL_SPS,
};
use crate::engines::video::{
    AudioTrackConfig, DemuxedPacket, TrackKind, VideoConversionContext, VideoConversionOptions,
    VideoDemuxStream, VideoMuxer, VideoQualityPreset, VideoResolutionPreset,
    VideoTrackConfig,
};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{AudioCodecSummary, AudioFormat, VideoCodecId, VideoFormat};

const AAC_FRAME_SAMPLES: u64 = 1_024;
const AAC_SAMPLE_RATES: [u32; 12] = [
    8_000, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 64_000, 88_200, 96_000,
];
const OPUS_SAMPLE_RATE_HZ: u32 = 48_000;
const OPUS_FRAME_FRAMES: usize = 960;
const OPUS_MAX_PACKET_FRAMES: usize = 5_760;
const OPUS_MAX_PACKET_BYTES: usize = 4_000;
const OPUS_PRE_SKIP: u16 = 312;
const PCM_AVI_CHUNK_FRAMES: usize = 1_024;
const DEFAULT_REMUX_AUDIO_BITRATE_KBPS: u16 = 192;
const MAX_ANNEXB_PROBE_PACKETS: usize = 512;
const MAX_ANNEXB_PROBE_VIDEO_PACKETS: usize = 64;
const MAX_CONSECUTIVE_AUDIO_ERRORS: usize = 16;

pub fn is_video_codec_compatible_with_target(codec: &VideoCodecId, target: VideoFormat) -> bool {
    match target {
        VideoFormat::Mp4 | VideoFormat::Mov => *codec == VideoCodecId::H264,
        VideoFormat::Webm => matches!(codec, VideoCodecId::Vp9 | VideoCodecId::Vp8),
        VideoFormat::Mkv => matches!(
            codec,
            VideoCodecId::H264 | VideoCodecId::Vp9 | VideoCodecId::Vp8
        ),
        _ => false,
    }
}

fn validate_audio_params(
    sample_rate_hz: u32,
    channels: u8,
    source_format: AudioFormat,
) -> ToolkitResult<()> {
    if !(4_000..=384_000).contains(&sample_rate_hz) || !(1..=8).contains(&channels) {
        return Err(ToolkitError::MalformedAudio {
            format: source_format,
            reason: format!(
                "Unsupported audio stream parameters ({sample_rate_hz} Hz, {channels} ch)."
            ),
        });
    }
    Ok(())
}

pub fn is_audio_codec_compatible_with_target(audio: &AudioTrackConfig, target: VideoFormat) -> bool {
    if !(4_000..=384_000).contains(&audio.sample_rate_hz) || !(1..=8).contains(&audio.channels) {
        return false;
    }
    match target {
        VideoFormat::Mp4 => audio.codec == AudioCodecSummary::Aac,
        VideoFormat::Mov => {
            audio.codec == AudioCodecSummary::Aac
                || (audio.codec == AudioCodecSummary::Pcm
                    && audio.bits_per_sample == Some(16)
                    && audio.codec_config.as_slice() == b"sowt")
        }
        VideoFormat::Webm => {
            matches!(audio.codec, AudioCodecSummary::Opus | AudioCodecSummary::Vorbis)
        }
        VideoFormat::Mkv => matches!(
            audio.codec,
            AudioCodecSummary::Opus | AudioCodecSummary::Aac | AudioCodecSummary::Vorbis
        ),
        _ => false,
    }
}

pub fn can_stream_copy_video(
    source: VideoFormat,
    target: VideoFormat,
    video_track: &VideoTrackConfig,
    options: &VideoConversionOptions,
) -> bool {
    let norm = options.normalized();
    if norm.quality != VideoQualityPreset::Auto
        || norm.resolution != VideoResolutionPreset::Original
        || norm.fps.is_some()
        || norm.trim.is_some()
    {
        return false;
    }
    if !is_video_codec_compatible_with_target(&video_track.codec, target) {
        return false;
    }
    let rotation = video_track.rotation_degrees % 360;
    if rotation == 0 {
        return true;
    }
    let is_isobmff_source = matches!(
        source,
        VideoFormat::Mp4 | VideoFormat::Mov | VideoFormat::ThreeGp
    );
    let is_isobmff_target = matches!(target, VideoFormat::Mp4 | VideoFormat::Mov);
    is_isobmff_source && is_isobmff_target
}

fn nearest_aac_rate(rate: u32) -> u32 {
    AAC_SAMPLE_RATES
        .iter()
        .copied()
        .min_by_key(|&r| r.abs_diff(rate))
        .unwrap_or(48_000)
}

fn build_opus_head_v1(channels: u8, pre_skip: u16, input_sample_rate: u32) -> Vec<u8> {
    let mut head = Vec::with_capacity(19);
    head.extend_from_slice(b"OpusHead");
    head.push(1);
    head.push(channels);
    head.extend_from_slice(&pre_skip.to_le_bytes());
    head.extend_from_slice(&input_sample_rate.to_le_bytes());
    head.extend_from_slice(&0i16.to_le_bytes());
    head.push(0);
    head
}

fn source_to_audio_format(format: VideoFormat) -> AudioFormat {
    match format {
        VideoFormat::Mp4 | VideoFormat::ThreeGp => AudioFormat::Mp4,
        VideoFormat::Mov => AudioFormat::Mov,
        VideoFormat::Mkv => AudioFormat::Mkv,
        VideoFormat::Webm => AudioFormat::Webm,
        _ => AudioFormat::Mp4,
    }
}

// ---------------------------------------------------------------------------
// Packet-level Audio Decoder (for hybrid remuxing)
// ---------------------------------------------------------------------------

enum PacketAudioDecoder {
    Opus {
        decoder: RawOpusPacketDecoder,
        channels: u8,
        mapping_family: u8,
        output_gain: f32,
        remaining_pre_skip: u64,
        scratch: Vec<f32>,
    },
    Aac {
        decoder: Box<RustyAacDecoder>,
    },
    Mp3 {
        decoder: Box<RustyMp3Decoder>,
    },
    Pcm {
        tag: [u8; 4],
        sample_rate_hz: u32,
        channels: u8,
    },
    Symphonia {
        decoder: Box<dyn SymphoniaDecoder>,
        sample_rate_hz: u32,
        channels: u8,
        source_format: AudioFormat,
        pcm_scratch: Vec<f32>,
    },
}

impl PacketAudioDecoder {
    fn open(source_format: AudioFormat, cfg: &AudioTrackConfig) -> ToolkitResult<Self> {
        match cfg.codec {
            AudioCodecSummary::Opus => {
                let head = if !cfg.codec_config.is_empty() {
                    parse_opus_head(&cfg.codec_config, source_format)?
                } else {
                    let ch = cfg.channels.clamp(1, 2);
                    let raw = build_opus_head_v1(ch, 0, cfg.sample_rate_hz);
                    parse_opus_head(&raw, source_format)?
                };
                let decoder = RawOpusPacketDecoder::from_head(&head, source_format)?;
                let output_gain = if head.output_gain_q78 == 0 {
                    1.0
                } else {
                    10.0_f32.powf((head.output_gain_q78 as f32) / (256.0 * 20.0))
                };
                Ok(Self::Opus {
                    decoder,
                    channels: head.channels,
                    mapping_family: head.mapping_family,
                    output_gain,
                    remaining_pre_skip: head.pre_skip as u64,
                    scratch: vec![0.0f32; OPUS_MAX_PACKET_FRAMES * (head.channels as usize)],
                })
            }
            AudioCodecSummary::Aac => {
                let decoder = if !cfg.codec_config.is_empty() {
                    RustyAacDecoder::with_config_bytes(&cfg.codec_config).map_err(|err| {
                        ToolkitError::MalformedAudio {
                            format: source_format,
                            reason: format!("Invalid AAC AudioSpecificConfig: {err}"),
                        }
                    })?
                } else {
                    let sr = nearest_aac_rate(cfg.sample_rate_hz);
                    let asc = audio_specific_config_bytes(sr, cfg.channels.clamp(1, 2) as u16);
                    RustyAacDecoder::with_config_bytes(&asc).map_err(|err| {
                        ToolkitError::MalformedAudio {
                            format: source_format,
                            reason: format!("Failed to initialize AAC decoder: {err}"),
                        }
                    })?
                };
                Ok(Self::Aac {
                    decoder: Box::new(decoder),
                })
            }
            AudioCodecSummary::Mp3 => Ok(Self::Mp3 {
                decoder: Box::new(RustyMp3Decoder::new()),
            }),
            AudioCodecSummary::Pcm => {
                validate_audio_params(cfg.sample_rate_hz, cfg.channels, source_format)?;
                let tag = if cfg.codec_config.len() == 4 {
                    [
                        cfg.codec_config[0],
                        cfg.codec_config[1],
                        cfg.codec_config[2],
                        cfg.codec_config[3],
                    ]
                } else {
                    *b"sowt"
                };
                Ok(Self::Pcm {
                    tag,
                    sample_rate_hz: cfg.sample_rate_hz,
                    channels: cfg.channels,
                })
            }
            AudioCodecSummary::Vorbis | AudioCodecSummary::Flac | AudioCodecSummary::Alac => {
                validate_audio_params(cfg.sample_rate_hz, cfg.channels, source_format)?;
                let codec_type = match cfg.codec {
                    AudioCodecSummary::Vorbis => CODEC_TYPE_VORBIS,
                    AudioCodecSummary::Flac => CODEC_TYPE_FLAC,
                    AudioCodecSummary::Alac => CODEC_TYPE_ALAC,
                    ref other => {
                        return Err(ToolkitError::UnsupportedAudioCodec {
                            format: source_format,
                            codec: other.label().to_string(),
                        });
                    }
                };
                let mut params = CodecParameters::new();
                params
                    .for_codec(codec_type)
                    .with_sample_rate(cfg.sample_rate_hz);
                if !cfg.codec_config.is_empty() {
                    params.with_extra_data(cfg.codec_config.clone().into_boxed_slice());
                }
                if let Some(ch) = symphonia_channels_for_count(cfg.channels) {
                    params.with_channels(ch);
                }
                let decoder = symphonia::default::get_codecs()
                    .make(&params, &DecoderOptions::default())
                    .map_err(|err| ToolkitError::UnsupportedAudioCodec {
                        format: source_format,
                        codec: format!("{} ({err})", cfg.codec.label()),
                    })?;
                Ok(Self::Symphonia {
                    decoder,
                    sample_rate_hz: cfg.sample_rate_hz,
                    channels: cfg.channels,
                    source_format,
                    pcm_scratch: Vec::new(),
                })
            }
            ref other => Err(ToolkitError::UnsupportedAudioCodec {
                format: source_format,
                codec: other.label().to_string(),
            }),
        }
    }

    fn decode_packet(
        &mut self,
        data: &[u8],
        source_format: AudioFormat,
    ) -> ToolkitResult<Option<(u32, u8, PcmChunk)>> {
        if data.is_empty() {
            return Ok(None);
        }
        match self {
            Self::Opus {
                decoder,
                channels,
                mapping_family,
                output_gain,
                remaining_pre_skip,
                scratch,
            } => {
                let frames = decoder.decode_into(data, scratch).map_err(|err| {
                    ToolkitError::MalformedAudio {
                        format: source_format,
                        reason: format!("Opus packet decode error: {err}"),
                    }
                })?;
                let mut start_frame = 0usize;
                if *remaining_pre_skip > 0 {
                    let skip = (*remaining_pre_skip).min(frames as u64) as usize;
                    start_frame += skip;
                    *remaining_pre_skip -= skip as u64;
                }
                if start_frame >= frames {
                    return Ok(None);
                }
                let ch = *channels as usize;
                let (Some(start_idx), Some(end_idx)) =
                    (start_frame.checked_mul(ch), frames.checked_mul(ch))
                else {
                    return Err(ToolkitError::MalformedAudio {
                        format: source_format,
                        reason: "Opus frame index overflow.".to_string(),
                    });
                };
                let Some(raw_slice) = scratch.get(start_idx..end_idx) else {
                    return Err(ToolkitError::MalformedAudio {
                        format: source_format,
                        reason: "Opus decoded frame exceeds scratch buffer bounds.".to_string(),
                    });
                };
                let mut slice = raw_slice.to_vec();
                if *mapping_family == 1 && ch >= 3 {
                    remap_vorbis_surround_to_itu(&mut slice, ch);
                }
                if (*output_gain - 1.0).abs() > f32::EPSILON {
                    for s in &mut slice {
                        *s = sanitize_finite(*s * *output_gain);
                    }
                } else {
                    for s in &mut slice {
                        *s = sanitize_finite(*s);
                    }
                }
                Ok(PcmChunk::new_interleaved(slice, ch)
                    .map(|chunk| (OPUS_SAMPLE_RATE_HZ, *channels, chunk)))
            }
            Self::Aac { decoder } => match decoder.decode(data, None) {
                Ok(decoded) => {
                    if decoded.channels == 0 || decoded.sample_rate == 0 || decoded.samples.is_empty() {
                        return Ok(None);
                    }
                    if decoded.channels > 8 {
                        return Err(ToolkitError::MalformedAudio {
                            format: source_format,
                            reason: format!(
                                "Unsupported AAC channel count ({}).",
                                decoded.channels
                            ),
                        });
                    }
                    let ch = decoded.channels as u8;
                    validate_audio_params(decoded.sample_rate, ch, source_format)?;
                    let samples: Vec<f32> = decoded.samples.into_iter().map(sanitize_finite).collect();
                    Ok(PcmChunk::new_interleaved(samples, decoded.channels as usize)
                        .map(|chunk| (decoded.sample_rate, ch, chunk)))
                }
                Err(AacError::Again) => Ok(None),
                Err(err) => Err(ToolkitError::MalformedAudio {
                    format: source_format,
                    reason: format!("AAC packet decode error: {err}"),
                }),
            },
            Self::Mp3 { decoder } => {
                decoder.push(data);
                let mut out_samples = Vec::new();
                let mut out_sr = 0u32;
                let mut out_ch = 0u8;
                loop {
                    match decoder.next_frame() {
                        Ok(frame) => {
                            if frame.channels > 0 && frame.sample_rate > 0 && !frame.samples.is_empty() {
                                out_sr = frame.sample_rate;
                                out_ch = u8::try_from(frame.channels).unwrap_or(2);
                                out_samples.extend(frame.samples.into_iter().map(sanitize_finite));
                            }
                        }
                        Err(Mp3Error::Again) | Err(Mp3Error::Eof) => break,
                        Err(err) => {
                            return Err(ToolkitError::MalformedAudio {
                                format: source_format,
                                reason: format!("MPEG audio packet decode error: {err}"),
                            });
                        }
                    }
                }
                if out_samples.is_empty() || out_ch == 0 {
                    Ok(None)
                } else {
                    Ok(PcmChunk::new_interleaved(out_samples, out_ch as usize)
                        .map(|chunk| (out_sr, out_ch, chunk)))
                }
            }
            Self::Pcm {
                tag,
                sample_rate_hz,
                channels,
            } => {
                let samples = decode_pcm_bytes(tag, data);
                let ch = *channels as usize;
                let aligned = (samples.len() / ch) * ch;
                if aligned == 0 {
                    Ok(None)
                } else {
                    Ok(PcmChunk::new_interleaved(samples[..aligned].to_vec(), ch)
                        .map(|chunk| (*sample_rate_hz, *channels, chunk)))
                }
            }
            Self::Symphonia {
                decoder,
                sample_rate_hz,
                channels,
                source_format: src_fmt,
                pcm_scratch,
            } => {
                let pkt = SymphoniaPacket::new_from_slice(0, 0, 0, data);
                let buf = decoder.decode(&pkt).map_err(|err| ToolkitError::MalformedAudio {
                    format: *src_fmt,
                    reason: format!("Container audio decode error: {err}"),
                })?;
                let sr = buf.spec().rate;
                let ch = buf.spec().channels.count();
                if sr > 0 {
                    *sample_rate_hz = sr;
                }
                if ch > 0 {
                    *channels = u8::try_from(ch).unwrap_or(*channels);
                }
                pcm_scratch.clear();
                let frames = audio_buffer_ref_to_interleaved_f32(
                    buf,
                    (*channels).max(1) as usize,
                    *src_fmt,
                    pcm_scratch,
                )?;
                if frames == 0 {
                    Ok(None)
                } else {
                    let taken = core::mem::take(pcm_scratch);
                    Ok(PcmChunk::new_interleaved(taken, (*channels).max(1) as usize)
                        .map(|chunk| (*sample_rate_hz, *channels, chunk)))
                }
            }
        }
    }
}

fn symphonia_channels_for_count(count: u8) -> Option<symphonia::core::audio::Channels> {
    use symphonia::core::audio::Channels;
    match count {
        1 => Some(Channels::FRONT_CENTRE),
        2 => Some(Channels::FRONT_LEFT | Channels::FRONT_RIGHT),
        6 => Some(
            Channels::FRONT_LEFT
                | Channels::FRONT_RIGHT
                | Channels::FRONT_CENTRE
                | Channels::LFE1
                | Channels::REAR_LEFT
                | Channels::REAR_RIGHT,
        ),
        _ => None,
    }
}

fn decode_pcm_bytes(tag: &[u8; 4], bytes: &[u8]) -> Vec<f32> {
    match tag {
        b"u8  " => bytes.iter().map(|&b| (b as f32 - 128.0) / 128.0).collect(),
        b"sowt" => bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| (i16::from_le_bytes(b) as f32) / 32_768.0)
            .collect(),
        b"twos" => bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| (i16::from_be_bytes(b) as f32) / 32_768.0)
            .collect(),
        b"s24l" => bytes
            .as_chunks::<3>()
            .0
            .iter()
            .map(|&b| {
                let raw = (b[0] as i32) | ((b[1] as i32) << 8) | ((b[2] as i32) << 16);
                (((raw << 8) >> 8) as f32) / 8_388_608.0
            })
            .collect(),
        b"s24b" => bytes
            .as_chunks::<3>()
            .0
            .iter()
            .map(|&b| {
                let raw = ((b[0] as i32) << 16) | ((b[1] as i32) << 8) | (b[2] as i32);
                (((raw << 8) >> 8) as f32) / 8_388_608.0
            })
            .collect(),
        b"s32l" => bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| ((i32::from_le_bytes(b) as f64) / 2_147_483_648.0) as f32)
            .collect(),
        b"s32b" => bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| ((i32::from_be_bytes(b) as f64) / 2_147_483_648.0) as f32)
            .collect(),
        b"fl32" => bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| sanitize_finite(f32::from_le_bytes(b)))
            .collect(),
        b"fl3b" => bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| sanitize_finite(f32::from_be_bytes(b)))
            .collect(),
        b"fl64" => bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|&b| sanitize_finite(f64::from_le_bytes(b) as f32))
            .collect(),
        b"fl6b" => bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|&b| sanitize_finite(f64::from_be_bytes(b) as f32))
            .collect(),
        _ => bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| (i16::from_le_bytes(b) as f32) / 32_768.0)
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// Packet-level Audio Encoder Sink (feeds AudioDspPipeline -> DemuxedPacket queue)
// ---------------------------------------------------------------------------

enum PacketAudioEncoderInner {
    Aac {
        encoder: RustyAacEncoder,
        sample_rate_hz: u32,
        channels: u8,
        emitted_samples: u64,
    },
    Opus {
        encoder: Box<RustyOpusEncoder>,
        channels: usize,
        pending_pcm: Vec<f32>,
        packet_buf: Box<[u8; OPUS_MAX_PACKET_BYTES]>,
        emitted_samples: u64,
    },
    Pcm16Le {
        sample_rate_hz: u32,
        channels: usize,
        dither: Option<TpdfDither>,
        pending_bytes: Vec<u8>,
        chunk_bytes: usize,
        emitted_frames: u64,
    },
}

struct PacketAudioSink {
    inner: PacketAudioEncoderInner,
    target_format: AudioFormat,
    out_queue: VecDeque<DemuxedPacket>,
}

impl PacketAudioSink {
    fn new_aac(sample_rate_hz: u32, channels: u8, bitrate_kbps: u16) -> Self {
        let mut encoder = RustyAacEncoder::new(AacEncoderConfig {
            bitrate_bps: (bitrate_kbps as u32) * 1_000,
            ..Default::default()
        });
        encoder.set_streaming(true);
        Self {
            inner: PacketAudioEncoderInner::Aac {
                encoder,
                sample_rate_hz,
                channels,
                emitted_samples: 0,
            },
            target_format: AudioFormat::Mp4,
            out_queue: VecDeque::new(),
        }
    }

    fn new_opus(channels: u8, bitrate_kbps: u16) -> ToolkitResult<Self> {
        let ch = channels.clamp(1, 2) as usize;
        let mut encoder = RustyOpusEncoder::new(OPUS_SAMPLE_RATE_HZ as i32, ch, Application::Audio)
            .map_err(|err| ToolkitError::MalformedAudio {
                format: AudioFormat::Webm,
                reason: format!("Failed to initialize Opus encoder: {err}"),
            })?;
        encoder.bitrate_bps = (bitrate_kbps as i32) * 1_000;
        Ok(Self {
            inner: PacketAudioEncoderInner::Opus {
                encoder: Box::new(encoder),
                channels: ch,
                pending_pcm: Vec::with_capacity(OPUS_FRAME_FRAMES * ch * 2),
                packet_buf: Box::new([0u8; OPUS_MAX_PACKET_BYTES]),
                emitted_samples: 0,
            },
            target_format: AudioFormat::Webm,
            out_queue: VecDeque::new(),
        })
    }

    fn new_pcm16_le(sample_rate_hz: u32, channels: u8, enable_dither: bool) -> Self {
        let ch = channels.clamp(1, 2) as usize;
        let chunk_bytes = PCM_AVI_CHUNK_FRAMES.saturating_mul(ch).saturating_mul(2);
        Self {
            inner: PacketAudioEncoderInner::Pcm16Le {
                sample_rate_hz: sample_rate_hz.max(1),
                channels: ch,
                dither: enable_dither.then(TpdfDither::new),
                pending_bytes: Vec::with_capacity(chunk_bytes * 2),
                chunk_bytes,
                emitted_frames: 0,
            },
            target_format: AudioFormat::Wav,
            out_queue: VecDeque::new(),
        }
    }

    fn flush_encoder(&mut self) -> ToolkitResult<()> {
        match &mut self.inner {
            PacketAudioEncoderInner::Aac {
                encoder,
                sample_rate_hz,
                emitted_samples,
                ..
            } => {
                encoder.finish();
                let dur_us = ((AAC_FRAME_SAMPLES as u128).saturating_mul(1_000_000)
                    / ((*sample_rate_hz).max(1) as u128)) as u64;
                loop {
                    match encoder.next_packet() {
                        Ok(pkt) => {
                            let pts_us = (((*emitted_samples) as i128).saturating_mul(1_000_000)
                                / ((*sample_rate_hz).max(1) as i128))
                                as i64;
                            *emitted_samples = emitted_samples.saturating_add(AAC_FRAME_SAMPLES);
                            self.out_queue.push_back(DemuxedPacket {
                                track: TrackKind::Audio,
                                pts_us,
                                dts_us: pts_us,
                                duration_us: Some(dur_us),
                                is_keyframe: true,
                                data: pkt.data,
                            });
                        }
                        Err(AacError::Again) | Err(AacError::Eof) => break,
                        Err(err) => {
                            return Err(ToolkitError::MalformedAudio {
                                format: self.target_format,
                                reason: format!("AAC finalize failed: {err}"),
                            });
                        }
                    }
                }
            }
            PacketAudioEncoderInner::Opus {
                encoder,
                channels,
                pending_pcm,
                packet_buf,
                emitted_samples,
            } => {
                let block_samples = OPUS_FRAME_FRAMES * *channels;
                pending_pcm.resize(pending_pcm.len() + (OPUS_PRE_SKIP as usize) * *channels, 0.0);
                let rem = pending_pcm.len() % block_samples;
                if rem != 0 {
                    pending_pcm.resize(pending_pcm.len() + (block_samples - rem), 0.0);
                }
                while pending_pcm.len() >= block_samples {
                    let block: Vec<f32> = pending_pcm.drain(..block_samples).collect();
                    let len = encoder
                        .encode(&block, OPUS_FRAME_FRAMES, packet_buf.as_mut_slice())
                        .map_err(|err| ToolkitError::MalformedAudio {
                            format: self.target_format,
                            reason: format!("Opus finalize failed: {err}"),
                        })?;
                    let pts_us = (((*emitted_samples) as i128).saturating_mul(1_000_000)
                        / (OPUS_SAMPLE_RATE_HZ as i128)) as i64;
                    *emitted_samples = emitted_samples.saturating_add(OPUS_FRAME_FRAMES as u64);
                    self.out_queue.push_back(DemuxedPacket {
                        track: TrackKind::Audio,
                        pts_us,
                        dts_us: pts_us,
                        duration_us: Some(20_000),
                        is_keyframe: true,
                        data: packet_buf[..len].to_vec(),
                    });
                }
            }
            PacketAudioEncoderInner::Pcm16Le {
                sample_rate_hz,
                channels,
                pending_bytes,
                emitted_frames,
                ..
            } => {
                if !pending_bytes.is_empty() {
                    let bytes = core::mem::take(pending_bytes);
                    let frames = (bytes.len() / ((*channels).saturating_mul(2)).max(1)) as u64;
                    let pts_us = (((*emitted_frames) as i128).saturating_mul(1_000_000)
                        / ((*sample_rate_hz).max(1) as i128))
                        as i64;
                    let dur_us = (frames > 0).then(|| {
                        ((frames as u128).saturating_mul(1_000_000)
                            / ((*sample_rate_hz).max(1) as u128))
                            as u64
                    });
                    *emitted_frames = emitted_frames.saturating_add(frames);
                    self.out_queue.push_back(DemuxedPacket {
                        track: TrackKind::Audio,
                        pts_us,
                        dts_us: pts_us,
                        duration_us: dur_us,
                        is_keyframe: true,
                        data: bytes,
                    });
                }
            }
        }
        Ok(())
    }
}

impl AudioEncodeStream for PacketAudioSink {
    fn write_chunk(
        &mut self,
        chunk: &PcmChunk,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if chunk.is_empty() {
            return Ok(());
        }
        match &mut self.inner {
            PacketAudioEncoderInner::Aac {
                encoder,
                sample_rate_hz,
                channels,
                emitted_samples,
            } => {
                encoder
                    .push_pcm(chunk.interleaved(), *channels as u16, *sample_rate_hz)
                    .map_err(|err| ToolkitError::MalformedAudio {
                        format: self.target_format,
                        reason: format!("AAC encode failed: {err}"),
                    })?;
                let dur_us = ((AAC_FRAME_SAMPLES as u128).saturating_mul(1_000_000)
                    / ((*sample_rate_hz).max(1) as u128)) as u64;
                loop {
                    ctx.cancel.check()?;
                    match encoder.next_packet() {
                        Ok(pkt) => {
                            let pts_us = (((*emitted_samples) as i128).saturating_mul(1_000_000)
                                / ((*sample_rate_hz).max(1) as i128))
                                as i64;
                            *emitted_samples = emitted_samples.saturating_add(AAC_FRAME_SAMPLES);
                            self.out_queue.push_back(DemuxedPacket {
                                track: TrackKind::Audio,
                                pts_us,
                                dts_us: pts_us,
                                duration_us: Some(dur_us),
                                is_keyframe: true,
                                data: pkt.data,
                            });
                        }
                        Err(AacError::Again) | Err(AacError::Eof) => break,
                        Err(err) => {
                            return Err(ToolkitError::MalformedAudio {
                                format: self.target_format,
                                reason: format!("AAC encode error: {err}"),
                            });
                        }
                    }
                }
            }
            PacketAudioEncoderInner::Opus {
                encoder,
                channels,
                pending_pcm,
                packet_buf,
                emitted_samples,
            } => {
                pending_pcm.extend_from_slice(chunk.interleaved());
                let block_samples = OPUS_FRAME_FRAMES * *channels;
                while pending_pcm.len() >= block_samples {
                    ctx.cancel.check()?;
                    let block: Vec<f32> = pending_pcm.drain(..block_samples).collect();
                    let len = encoder
                        .encode(&block, OPUS_FRAME_FRAMES, packet_buf.as_mut_slice())
                        .map_err(|err| ToolkitError::MalformedAudio {
                            format: self.target_format,
                            reason: format!("Opus encode failed: {err}"),
                        })?;
                    let pts_us = (((*emitted_samples) as i128).saturating_mul(1_000_000)
                        / (OPUS_SAMPLE_RATE_HZ as i128)) as i64;
                    *emitted_samples = emitted_samples.saturating_add(OPUS_FRAME_FRAMES as u64);
                    self.out_queue.push_back(DemuxedPacket {
                        track: TrackKind::Audio,
                        pts_us,
                        dts_us: pts_us,
                        duration_us: Some(20_000),
                        is_keyframe: true,
                        data: packet_buf[..len].to_vec(),
                    });
                }
            }
            PacketAudioEncoderInner::Pcm16Le {
                sample_rate_hz,
                channels,
                dither,
                pending_bytes,
                chunk_bytes,
                emitted_frames,
            } => {
                for &sample in chunk.interleaved() {
                    let q = quantize_i16(sample, dither.as_mut());
                    pending_bytes.extend_from_slice(&q.to_le_bytes());
                }
                let frame_bytes = (*channels).saturating_mul(2).max(1);
                while pending_bytes.len() >= *chunk_bytes {
                    ctx.cancel.check()?;
                    let data: Vec<u8> = pending_bytes.drain(..*chunk_bytes).collect();
                    let frames = (data.len() / frame_bytes) as u64;
                    let pts_us = (((*emitted_frames) as i128).saturating_mul(1_000_000)
                        / ((*sample_rate_hz).max(1) as i128))
                        as i64;
                    let dur_us = ((frames as u128).saturating_mul(1_000_000)
                        / ((*sample_rate_hz).max(1) as u128))
                        as u64;
                    *emitted_frames = emitted_frames.saturating_add(frames);
                    self.out_queue.push_back(DemuxedPacket {
                        track: TrackKind::Audio,
                        pts_us,
                        dts_us: pts_us,
                        duration_us: Some(dur_us),
                        is_keyframe: true,
                        data,
                    });
                }
            }
        }
        Ok(())
    }

    fn finish(self: Box<Self>, _ctx: &AudioConversionContext<'_>) -> ToolkitResult<()> {
        Ok(())
    }
}

pub struct StreamingPacketAudioTranscoder {
    source_format: AudioFormat,
    decoder: PacketAudioDecoder,
    dsp: Option<AudioDspPipeline>,
    initialized_sr_ch: Option<(u32, u8)>,
    sink: PacketAudioSink,
    target_spec: AudioEncodeSpec,
    target_config: AudioTrackConfig,
    audio_options: AudioConversionOptions,
    audio_limits: AudioSafetyLimits,
    trim_us: Option<(i64, Option<i64>)>,
    first_audio_pts_us: Option<i64>,
    ended_early: bool,
    consecutive_errors: usize,
    decoded_any: bool,
}

impl StreamingPacketAudioTranscoder {
    pub fn open(
        source: VideoFormat,
        target: VideoFormat,
        src_cfg: &AudioTrackConfig,
        strip_metadata: bool,
    ) -> ToolkitResult<Self> {
        Self::open_with_trim(source, target, src_cfg, strip_metadata, None)
    }

    pub fn open_with_trim(
        source: VideoFormat,
        target: VideoFormat,
        src_cfg: &AudioTrackConfig,
        strip_metadata: bool,
        trim_us: Option<(i64, Option<i64>)>,
    ) -> ToolkitResult<Self> {
        let source_format = source_to_audio_format(source);
        validate_audio_params(src_cfg.sample_rate_hz, src_cfg.channels, source_format)?;
        let decoder = PacketAudioDecoder::open(source_format, src_cfg)?;
        let channels = src_cfg.channels.clamp(1, 2);

        let (target_config, target_spec, sink) = match target {
            VideoFormat::Mp4 | VideoFormat::Mov => {
                let sr = nearest_aac_rate(src_cfg.sample_rate_hz);
                let max_iso_kbps =
                    ((6u64 * (sr as u64) * (channels as u64)) / 1_000).clamp(32, 320) as u16;
                let bitrate_kbps = DEFAULT_REMUX_AUDIO_BITRATE_KBPS.clamp(32, max_iso_kbps);
                let asc = audio_specific_config_bytes(sr, channels as u16);
                let cfg = AudioTrackConfig {
                    codec: AudioCodecSummary::Aac,
                    sample_rate_hz: sr,
                    channels,
                    bits_per_sample: None,
                    codec_config: asc,
                };
                let spec = AudioEncodeSpec {
                    sample_rate_hz: sr,
                    source_sample_rate_hz: src_cfg.sample_rate_hz.max(1),
                    channels,
                    bit_depth: AudioBitDepth::Bit16,
                    bitrate_kbps,
                    dither: false,
                };
                let sink = PacketAudioSink::new_aac(sr, channels, bitrate_kbps);
                (cfg, spec, sink)
            }
            VideoFormat::Webm | VideoFormat::Mkv => {
                let bitrate_kbps = DEFAULT_REMUX_AUDIO_BITRATE_KBPS;
                let opus_head =
                    build_opus_head_v1(channels, OPUS_PRE_SKIP, src_cfg.sample_rate_hz.max(1));
                let cfg = AudioTrackConfig {
                    codec: AudioCodecSummary::Opus,
                    sample_rate_hz: OPUS_SAMPLE_RATE_HZ,
                    channels,
                    bits_per_sample: None,
                    codec_config: opus_head,
                };
                let spec = AudioEncodeSpec {
                    sample_rate_hz: OPUS_SAMPLE_RATE_HZ,
                    source_sample_rate_hz: src_cfg.sample_rate_hz.max(1),
                    channels,
                    bit_depth: AudioBitDepth::Bit16,
                    bitrate_kbps,
                    dither: false,
                };
                let sink = PacketAudioSink::new_opus(channels, bitrate_kbps)?;
                (cfg, spec, sink)
            }
            VideoFormat::Avi => {
                let sr = src_cfg.sample_rate_hz.clamp(8_000, 192_000);
                let enable_dither = src_cfg.codec != AudioCodecSummary::Pcm
                    || src_cfg.bits_per_sample.is_none_or(|b| b > 16)
                    || src_cfg.sample_rate_hz != sr
                    || src_cfg.channels != channels;
                let cfg = AudioTrackConfig {
                    codec: AudioCodecSummary::Pcm,
                    sample_rate_hz: sr,
                    channels,
                    bits_per_sample: Some(16),
                    codec_config: b"sowt".to_vec(),
                };
                let spec = AudioEncodeSpec {
                    sample_rate_hz: sr,
                    source_sample_rate_hz: src_cfg.sample_rate_hz.max(1),
                    channels,
                    bit_depth: AudioBitDepth::Bit16,
                    bitrate_kbps: 0,
                    dither: enable_dither,
                };
                let sink = PacketAudioSink::new_pcm16_le(sr, channels, enable_dither);
                (cfg, spec, sink)
            }
            _ => {
                return Err(ToolkitError::UnsupportedAudioCodec {
                    format: source_format,
                    codec: src_cfg.codec.label().to_string(),
                });
            }
        };

        let audio_options = AudioConversionOptions {
            bitrate_kbps: target_spec.bitrate_kbps,
            strip_metadata,
            ..AudioConversionOptions::default()
        };

        Ok(Self {
            source_format,
            decoder,
            dsp: None,
            initialized_sr_ch: None,
            sink,
            target_spec,
            target_config,
            audio_options,
            audio_limits: AudioSafetyLimits::for_current_platform(),
            trim_us,
            first_audio_pts_us: None,
            ended_early: false,
            consecutive_errors: 0,
            decoded_any: false,
        })
    }

    pub fn is_finished(&self) -> bool {
        self.ended_early || self.dsp.as_ref().is_some_and(AudioDspPipeline::is_finished)
    }

    pub fn target_config(&self) -> &AudioTrackConfig {
        &self.target_config
    }

    pub fn push_packet(
        &mut self,
        packet: &DemuxedPacket,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<DemuxedPacket>> {
        if self.ended_early {
            return Ok(Vec::new());
        }
        let anchor_pts = *self.first_audio_pts_us.get_or_insert(packet.pts_us);

        let audio_ctx = AudioConversionContext {
            options: &self.audio_options,
            limits: &self.audio_limits,
            cancel: ctx.cancel,
            staging_dir: ctx.staging_dir,
        };

        let decoded = match self.decoder.decode_packet(&packet.data, self.source_format) {
            Ok(d) => {
                self.consecutive_errors = 0;
                d
            }
            Err(err) => {
                self.consecutive_errors += 1;
                if !self.decoded_any || self.consecutive_errors > MAX_CONSECUTIVE_AUDIO_ERRORS {
                    return Err(err);
                }
                return Ok(Vec::new());
            }
        };

        if let Some((sr, ch, chunk)) = decoded {
            validate_audio_params(sr, ch, self.source_format)?;
            self.decoded_any = true;
            if let Some((init_sr, init_ch)) = self.initialized_sr_ch {
                if sr != init_sr || ch != init_ch {
                    return Err(ToolkitError::MalformedAudio {
                        format: self.source_format,
                        reason: format!(
                            "Audio stream format changed mid-stream ({init_sr} Hz/{init_ch} ch -> {sr} Hz/{ch} ch)."
                        ),
                    });
                }
            }
            if self.dsp.is_none() {
                let rel_trim = match self.trim_us {
                    Some((start_us, end_us)) => {
                        let rel_start_ms = if start_us > anchor_pts {
                            Some(((start_us.saturating_sub(anchor_pts)) / 1_000) as u64)
                        } else {
                            None
                        };
                        let rel_end_ms = end_us
                            .map(|e| (e.saturating_sub(anchor_pts).max(0) / 1_000) as u64);
                        if rel_end_ms == Some(0)
                            || matches!((rel_start_ms, rel_end_ms), (Some(s), Some(e)) if e <= s)
                        {
                            self.ended_early = true;
                            return Ok(Vec::new());
                        }
                        if rel_start_ms.is_none() && rel_end_ms.is_none() {
                            None
                        } else {
                            Some(AudioTrimRange {
                                start_ms: rel_start_ms,
                                end_ms: rel_end_ms,
                            })
                        }
                    }
                    None => None,
                };
                let source_info = AudioStreamInfo {
                    source_format: self.source_format,
                    sample_rate_hz: sr,
                    channels: ch,
                    total_frames: None,
                    bits_per_sample: None,
                };
                self.dsp = Some(AudioDspPipeline::new(
                    &source_info,
                    &self.target_spec,
                    rel_trim,
                    self.audio_limits.max_chunk_frames,
                )?);
                self.initialized_sr_ch = Some((sr, ch));
            }
            if let Some(dsp) = self.dsp.as_mut() {
                dsp.push_chunk(&chunk, &mut self.sink, &audio_ctx)?;
            }
        }

        Ok(self.sink.out_queue.drain(..).collect())
    }

    pub fn finish(
        mut self,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<DemuxedPacket>> {
        let audio_ctx = AudioConversionContext {
            options: &self.audio_options,
            limits: &self.audio_limits,
            cancel: ctx.cancel,
            staging_dir: ctx.staging_dir,
        };
        if let Some(dsp) = self.dsp.as_mut() {
            dsp.finish(&mut self.sink, &audio_ctx)?;
        }
        self.sink.flush_encoder()?;
        Ok(self.sink.out_queue.drain(..).collect())
    }
}

// ---------------------------------------------------------------------------
// Smart Remux Loop
// ---------------------------------------------------------------------------

enum AudioRemuxMode {
    Disabled,
    Copy,
    Transcode(Box<StreamingPacketAudioTranscoder>),
}

fn prepare_video_packet_for_mux(
    packet: &DemuxedPacket,
    target_codec: &VideoCodecId,
    is_annexb_input: bool,
    nal_length_size: u8,
) -> DemuxedPacket {
    if *target_codec != VideoCodecId::H264 || !is_annexb_input {
        return packet.clone();
    }
    match annexb_sample_to_avcc(&packet.data, nal_length_size, true) {
        Some(res) => DemuxedPacket {
            track: TrackKind::Video,
            pts_us: packet.pts_us,
            dts_us: packet.dts_us,
            duration_us: packet.duration_us,
            is_keyframe: packet.is_keyframe || res.is_keyframe,
            data: res.data,
        },
        None => packet.clone(),
    }
}

pub fn remux_stream(
    source: VideoFormat,
    target: VideoFormat,
    demux_stream: &mut dyn VideoDemuxStream,
    muxer: &dyn VideoMuxer,
    output: &mut dyn Write,
    ctx: &VideoConversionContext<'_>,
    on_progress: &mut dyn FnMut(u8, &str),
) -> ToolkitResult<()> {
    let info = demux_stream.info().clone();
    let mut video_cfg = info
        .video_track
        .ok_or(ToolkitError::NoVideoTrack { format: source })?;
    let duration_ms = info.duration_ms;

    // Detect H.264 Annex-B input needing SPS/PPS -> avcC extraction before opening muxer.
    let mut buffered_packets: Vec<DemuxedPacket> = Vec::new();
    let mut is_annexb_h264 = false;
    let nal_length_size = 4u8;

    if video_cfg.codec == VideoCodecId::H264 && AvccConfig::parse(&video_cfg.codec_config).is_none()
    {
        let mut sps_list: Vec<Vec<u8>> = Vec::new();
        let mut pps_list: Vec<Vec<u8>> = Vec::new();
        let mut video_packets_probed = 0usize;
        for _ in 0..MAX_ANNEXB_PROBE_PACKETS {
            ctx.cancel.check()?;
            let Some(pkt) = demux_stream.next_packet(ctx)? else {
                break;
            };
            if pkt.track == TrackKind::Video {
                video_packets_probed += 1;
                if is_annexb_stream(&pkt.data) {
                    is_annexb_h264 = true;
                    if let Some(res) = annexb_sample_to_avcc(&pkt.data, nal_length_size, false) {
                        for s in res.sps_list {
                            if (s[0] & 0x1F) == H264_NAL_SPS && !sps_list.contains(&s) {
                                sps_list.push(s);
                            }
                        }
                        for p in res.pps_list {
                            if (p[0] & 0x1F) == H264_NAL_PPS && !pps_list.contains(&p) {
                                pps_list.push(p);
                            }
                        }
                    }
                }
            }
            buffered_packets.push(pkt);
            if (!sps_list.is_empty() && !pps_list.is_empty())
                || video_packets_probed >= MAX_ANNEXB_PROBE_VIDEO_PACKETS
            {
                break;
            }
        }
        if !sps_list.is_empty() {
            let sps_refs: Vec<&[u8]> = sps_list.iter().map(Vec::as_slice).collect();
            let pps_refs: Vec<&[u8]> = pps_list.iter().map(Vec::as_slice).collect();
            if let Some(avcc) = AvccConfig::from_sps_pps(&sps_refs, &pps_refs, nal_length_size) {
                if let Some(bytes) = avcc.to_bytes() {
                    video_cfg.codec_config = bytes;
                }
                if video_cfg.coded_width == 0 || video_cfg.coded_height == 0 {
                    if let Some(sps_info) = avcc.first_sps_info() {
                        video_cfg.coded_width = sps_info.width;
                        video_cfg.coded_height = sps_info.height;
                    }
                }
                if video_cfg.coded_width > 0 && video_cfg.coded_height > 0 {
                    ctx.limits
                        .validate_dimensions(video_cfg.coded_width, video_cfg.coded_height)?;
                }
            }
        }
    }

    let (audio_mode, out_audio_cfg) = if ctx.options.mute_audio || !target.supports_audio() {
        (AudioRemuxMode::Disabled, None)
    } else if let Some(ref src_audio) = info.audio_track {
        if is_audio_codec_compatible_with_target(src_audio, target) {
            (AudioRemuxMode::Copy, Some(src_audio.clone()))
        } else {
            on_progress(12, "Preparing audio transcoder…");
            let transcoder = StreamingPacketAudioTranscoder::open(
                source,
                target,
                src_audio,
                ctx.options.strip_metadata,
            )?;
            let cfg = transcoder.target_config().clone();
            (AudioRemuxMode::Transcode(Box::new(transcoder)), Some(cfg))
        }
    } else {
        (AudioRemuxMode::Disabled, None)
    };

    let mut mux_stream = muxer.open(&video_cfg, out_audio_cfg.as_ref(), output, ctx)?;
    let mut audio_mode = audio_mode;
    let mut last_percent = 15u8;
    let stage_label = match audio_mode {
        AudioRemuxMode::Transcode(_) => "Remuxing video & transcoding audio…",
        _ => "Remuxing packets…",
    };
    on_progress(last_percent, stage_label);

    let mut process_packet = |packet: DemuxedPacket| -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if let Some(dur_ms) = duration_ms.filter(|&d| d > 0) {
            let pts_ms = (packet.pts_us.max(0) as u64) / 1_000;
            let ratio = (pts_ms as f64 / dur_ms as f64).clamp(0.0, 1.0);
            let pct = (15.0 + ratio * 70.0).round() as u8;
            if pct > last_percent {
                last_percent = pct.min(85);
                on_progress(last_percent, stage_label);
            }
        }
        match packet.track {
            TrackKind::Video => {
                let prepared = prepare_video_packet_for_mux(
                    &packet,
                    &video_cfg.codec,
                    is_annexb_h264,
                    nal_length_size,
                );
                if !prepared.data.is_empty() {
                    mux_stream.write_packet(&prepared, ctx)?;
                }
            }
            TrackKind::Audio => match &mut audio_mode {
                AudioRemuxMode::Disabled => {}
                AudioRemuxMode::Copy => {
                    mux_stream.write_packet(&packet, ctx)?;
                }
                AudioRemuxMode::Transcode(transcoder) => {
                    let encoded = transcoder.push_packet(&packet, ctx)?;
                    for pkt in encoded {
                        mux_stream.write_packet(&pkt, ctx)?;
                    }
                }
            },
        }
        Ok(())
    };

    for pkt in buffered_packets {
        process_packet(pkt)?;
    }

    while let Some(pkt) = demux_stream.next_packet(ctx)? {
        process_packet(pkt)?;
    }

    if let AudioRemuxMode::Transcode(transcoder) = audio_mode {
        on_progress(90, "Flushing audio encoder…");
        let flushed = transcoder.finish(ctx)?;
        for pkt in flushed {
            mux_stream.write_packet(&pkt, ctx)?;
        }
    }

    ctx.cancel.check()?;
    on_progress(95, "Finalizing output…");
    mux_stream.finish(ctx)?;
    ctx.cancel.check()?;
    Ok(())
}
