use std::fs::{File, OpenOptions};
use std::io::{BufWriter, ErrorKind, Read, SeekFrom, Write};
use std::path::PathBuf;

use rusty_aac::{
    audio_specific_config_bytes, parse_adts, sf_index_for_rate, AacDecoder as RustyAacDecoder,
    AacEncoder as RustyAacEncoder, AacEncoderConfig, Error as AacError,
};
use symphonia::core::codecs::{CodecParameters, CODEC_TYPE_AAC, CODEC_TYPE_NULL, CODEC_TYPE_OPUS};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatReader;

use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::AudioFormat;

use super::dsp::sanitize_finite;
use super::mp3::{build_id3v24_tag, skip_id3v2_and_read_tags};
use super::opus::{OpusHeadInfo, RawOpusPacketDecoder};
use super::symphonia_decoder::{open_symphonia_track_stream, probe_symphonia_format};
use super::{
    next_audio_stage_seq, stream_copy_with_cancel, AudioBitDepth, AudioChannelMode,
    AudioConversionContext, AudioConversionOptions, AudioDecodeStream, AudioDecoder,
    AudioEncodeSpec, AudioEncodeStream, AudioEncoder, AudioMediaSource, AudioStreamInfo,
    AudioTags, PcmChunk, StagingFileGuard, STREAM_COPY_CHUNK_BYTES,
};

const AAC_FRAME_SAMPLES: u32 = 1_024;
const AAC_SAMPLE_RATES: [u32; 12] = [
    8_000, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 64_000, 88_200, 96_000,
];
const M4A_SAMPLES_PER_CHUNK: u32 = 64;
const MAX_CONSECUTIVE_DECODE_ERRORS: usize = 16;
const MAX_ADTS_FRAME_BYTES: usize = 8_191;
const MAX_ADTS_BUFFER_BYTES: usize = 256 * 1024;
const OPUS_MAX_PACKET_FRAMES: usize = 5_760;

pub struct AacDecoder;
pub struct AacEncoder;
pub struct M4aDecoder;
pub struct M4aEncoder;

fn nearest_aac_rate(rate: u32) -> u32 {
    AAC_SAMPLE_RATES
        .iter()
        .copied()
        .min_by_key(|&r| r.abs_diff(rate))
        .unwrap_or(44_100)
}

fn scale_for_sbr(val: u64, num: u128, den: u128) -> u64 {
    if den == 0 || num <= den {
        val
    } else {
        ((val as u128).saturating_mul(num) / den).min(u64::MAX as u128) as u64
    }
}

fn negotiate_aac_spec(
    source_info: &AudioStreamInfo,
    options: &AudioConversionOptions,
) -> AudioEncodeSpec {
    let requested_rate = options.sample_rate_hz.unwrap_or(source_info.sample_rate_hz);
    let sample_rate_hz = nearest_aac_rate(requested_rate);
    let channels = match options.channels {
        AudioChannelMode::Mono => 1,
        AudioChannelMode::Stereo => 2,
        AudioChannelMode::Auto => source_info.channels.clamp(1, 2),
    };
    let max_iso_kbps = ((6u64 * (sample_rate_hz as u64) * (channels as u64)) / 1_000)
        .clamp(32, 320) as u16;
    let bitrate_kbps = options.clamped_bitrate_kbps().clamp(32, max_iso_kbps);

    AudioEncodeSpec {
        sample_rate_hz,
        source_sample_rate_hz: source_info.sample_rate_hz,
        channels,
        bit_depth: AudioBitDepth::Bit16,
        bitrate_kbps,
        dither: false,
    }
}

fn encode_adts_header_7(sample_rate_hz: u32, channels: u8, payload_len: usize) -> ToolkitResult<[u8; 7]> {
    let sf_idx = sf_index_for_rate(sample_rate_hz).ok_or_else(|| ToolkitError::MalformedAudio {
        format: AudioFormat::Aac,
        reason: format!("Unsupported ADTS sample rate: {sample_rate_hz} Hz."),
    })?;
    let frame_length = payload_len.checked_add(7).ok_or_else(|| ToolkitError::MalformedAudio {
        format: AudioFormat::Aac,
        reason: "ADTS frame length overflow.".to_string(),
    })?;
    if frame_length > MAX_ADTS_FRAME_BYTES {
        return Err(ToolkitError::MalformedAudio {
            format: AudioFormat::Aac,
            reason: format!("AAC access unit exceeds ADTS 13-bit frame limit ({frame_length} bytes)."),
        });
    }
    let ch = channels & 0x07;
    let profile: u8 = 1; // AAC-LC (object_type 2 - 1)
    Ok([
        0xFF,
        0xF1, // MPEG-4, layer 0, protection_absent = 1
        ((profile & 0x03) << 6) | ((sf_idx & 0x0F) << 2) | ((ch >> 2) & 0x01),
        ((ch & 0x03) << 6) | (((frame_length >> 11) & 0x03) as u8),
        ((frame_length >> 3) & 0xFF) as u8,
        (((frame_length & 0x07) as u8) << 5) | 0x1F,
        0xFC, // buffer_fullness = 0x7FF, num_raw_data_blocks = 0
    ])
}

struct AdtsDecodeStream {
    input: Box<dyn AudioMediaSource>,
    decoder: RustyAacDecoder,
    buf: Vec<u8>,
    read_chunk: Vec<u8>,
    input_eof: bool,
    info: AudioStreamInfo,
    tags: AudioTags,
    pending_samples: Vec<f32>,
    pending_offset: usize,
    decoded_any_frame: bool,
    consecutive_errors: usize,
    eof: bool,
}

impl AdtsDecodeStream {
    fn refill(&mut self) -> ToolkitResult<usize> {
        if self.input_eof || self.buf.len() >= MAX_ADTS_BUFFER_BYTES {
            return Ok(0);
        }
        let read = self.input.read(&mut self.read_chunk)?;
        if read == 0 {
            self.input_eof = true;
            return Ok(0);
        }
        self.buf.extend_from_slice(&self.read_chunk[..read]);
        Ok(read)
    }

    fn drain_pending(&mut self, max_frames: usize) -> Option<PcmChunk> {
        let channels = self.info.channels as usize;
        if channels == 0 {
            return None;
        }
        let avail_samples = self.pending_samples.len().saturating_sub(self.pending_offset);
        let avail_frames = avail_samples / channels;
        if avail_frames == 0 {
            return None;
        }
        let take_frames = avail_frames.min(max_frames.max(1));
        let start = self.pending_offset;
        let end = start + take_frames * channels;
        let slice = self.pending_samples[start..end].to_vec();
        self.pending_offset = end;
        if self.pending_offset >= self.pending_samples.len() {
            self.pending_samples.clear();
            self.pending_offset = 0;
        }
        PcmChunk::new_interleaved(slice, channels)
    }

    fn decode_next_frame(&mut self, ctx: &AudioConversionContext<'_>) -> ToolkitResult<bool> {
        loop {
            ctx.cancel.check()?;
            if self.buf.len() < 7 {
                if self.refill()? == 0 {
                    self.eof = true;
                    return Ok(false);
                }
                continue;
            }

            // Locate ADTS 0xFFF sync word (layer == 00).
            if self.buf[0] != 0xFF || (self.buf[1] & 0xF6) != 0xF0 {
                if let Some(pos) = self
                    .buf
                    .windows(2)
                    .position(|w| w[0] == 0xFF && (w[1] & 0xF6) == 0xF0)
                {
                    self.buf.drain(..pos);
                } else {
                    let keep_last = self.buf.last() == Some(&0xFF);
                    self.buf.clear();
                    if keep_last {
                        self.buf.push(0xFF);
                    }
                    if self.refill()? == 0 {
                        self.eof = true;
                        return Ok(false);
                    }
                }
                continue;
            }

            let Ok(hdr) = parse_adts(&self.buf) else {
                self.buf.drain(..1);
                continue;
            };

            if hdr.frame_length < hdr.header_len || hdr.frame_length > MAX_ADTS_FRAME_BYTES {
                self.buf.drain(..1);
                continue;
            }

            while self.buf.len() < hdr.frame_length {
                if self.refill()? == 0 {
                    self.eof = true;
                    return Ok(false);
                }
            }

            let frame_bytes: Vec<u8> = self.buf.drain(..hdr.frame_length).collect();
            match self.decoder.decode(&frame_bytes, None) {
                Ok(decoded) => {
                    if decoded.channels == 0 || decoded.sample_rate == 0 || decoded.samples.is_empty() {
                        continue;
                    }
                    if !self.decoded_any_frame {
                        let Ok(ch) = u8::try_from(decoded.channels) else {
                            return Err(ToolkitError::MalformedAudio {
                                format: AudioFormat::Aac,
                                reason: format!("Invalid AAC channel count: {}.", decoded.channels),
                            });
                        };
                        self.info.sample_rate_hz = decoded.sample_rate;
                        self.info.channels = ch;
                    }
                    self.decoded_any_frame = true;
                    self.consecutive_errors = 0;
                    self.pending_samples = decoded.samples.into_iter().map(sanitize_finite).collect();
                    self.pending_offset = 0;
                    return Ok(true);
                }
                Err(AacError::Again) => continue,
                Err(err) => {
                    self.consecutive_errors += 1;
                    if !self.decoded_any_frame
                        || self.consecutive_errors > MAX_CONSECUTIVE_DECODE_ERRORS
                    {
                        return Err(ToolkitError::MalformedAudio {
                            format: AudioFormat::Aac,
                            reason: format!("AAC ADTS decode error: {err}"),
                        });
                    }
                }
            }
        }
    }
}

impl AudioDecodeStream for AdtsDecodeStream {
    fn stream_info(&self) -> &AudioStreamInfo {
        &self.info
    }

    fn tags(&self) -> &AudioTags {
        &self.tags
    }

    fn next_chunk(&mut self, ctx: &AudioConversionContext<'_>) -> ToolkitResult<Option<PcmChunk>> {
        if let Some(chunk) = self.drain_pending(ctx.limits.max_chunk_frames) {
            return Ok(Some(chunk));
        }
        if self.eof {
            return Ok(None);
        }
        while self.decode_next_frame(ctx)? {
            if let Some(chunk) = self.drain_pending(ctx.limits.max_chunk_frames) {
                return Ok(Some(chunk));
            }
        }
        Ok(None)
    }
}

impl AudioDecoder for AacDecoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Aac
    }

    fn open(
        &self,
        mut input: Box<dyn AudioMediaSource>,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        ctx.cancel.check()?;
        let (payload_pos, tags) =
            skip_id3v2_and_read_tags(input.as_mut(), ctx.options.strip_metadata);
        input.seek(SeekFrom::Start(payload_pos))?;

        let mut stream = AdtsDecodeStream {
            input,
            decoder: RustyAacDecoder::new(),
            buf: Vec::with_capacity(STREAM_COPY_CHUNK_BYTES),
            read_chunk: vec![0u8; STREAM_COPY_CHUNK_BYTES],
            input_eof: false,
            info: AudioStreamInfo {
                source_format: AudioFormat::Aac,
                sample_rate_hz: 0,
                channels: 0,
                total_frames: None,
                bits_per_sample: None,
            },
            tags,
            pending_samples: Vec::new(),
            pending_offset: 0,
            decoded_any_frame: false,
            consecutive_errors: 0,
            eof: false,
        };

        // Decode first ADTS frame immediately so SBR/PS rate & channel count are accurate.
        if !stream.decode_next_frame(ctx)?
            || stream.info.sample_rate_hz == 0
            || stream.info.channels == 0
        {
            return Err(ToolkitError::MalformedAudio {
                format: AudioFormat::Aac,
                reason: "Could not decode any valid AAC ADTS frame.".to_string(),
            });
        }

        Ok(Box::new(stream))
    }
}

struct AacPacketDecodeStream {
    source_format: AudioFormat,
    format_reader: Box<dyn FormatReader>,
    track_id: u32,
    decoder: RustyAacDecoder,
    container_sample_rate: u32,
    raw_delay: u64,
    raw_n_frames: Option<u64>,
    remaining_delay: u64,
    emitted_frames: u64,
    target_total_frames: Option<u64>,
    info: AudioStreamInfo,
    tags: AudioTags,
    pending_samples: Vec<f32>,
    pending_offset: usize,
    decoded_any_frame: bool,
    consecutive_errors: usize,
    eof: bool,
}

impl AacPacketDecodeStream {
    fn drain_pending(&mut self, max_frames: usize) -> Option<PcmChunk> {
        let channels = self.info.channels as usize;
        if channels == 0 {
            return None;
        }
        let avail_samples = self.pending_samples.len().saturating_sub(self.pending_offset);
        let avail_frames = avail_samples / channels;
        if avail_frames == 0 {
            return None;
        }
        let take_frames = avail_frames.min(max_frames.max(1));
        let start = self.pending_offset;
        let end = start + take_frames * channels;
        let slice = self.pending_samples[start..end].to_vec();
        self.pending_offset = end;
        if self.pending_offset >= self.pending_samples.len() {
            self.pending_samples.clear();
            self.pending_offset = 0;
        }
        PcmChunk::new_interleaved(slice, channels)
    }

    fn apply_trim_and_queue(&mut self, samples: Vec<f32>) -> bool {
        let channels = self.info.channels as usize;
        if channels == 0 {
            return false;
        }
        let frames = samples.len() / channels;
        let mut start_frame = 0usize;
        let mut end_frame = frames;

        if self.remaining_delay > 0 {
            let skip = (self.remaining_delay as usize).min(end_frame);
            start_frame += skip;
            self.remaining_delay -= skip as u64;
        }

        let after_skip = end_frame.saturating_sub(start_frame);
        if let Some(limit) = self.target_total_frames {
            let remaining_allowed = limit.saturating_sub(self.emitted_frames);
            if remaining_allowed == 0 {
                self.eof = true;
                return false;
            }
            if (after_skip as u64) > remaining_allowed {
                end_frame = start_frame + (remaining_allowed as usize);
                self.eof = true;
            }
        }

        if end_frame <= start_frame {
            return false;
        }

        let keep_frames = end_frame - start_frame;
        self.emitted_frames = self.emitted_frames.saturating_add(keep_frames as u64);
        let start_idx = start_frame * channels;
        let end_idx = end_frame * channels;
        self.pending_samples = samples[start_idx..end_idx]
            .iter()
            .copied()
            .map(sanitize_finite)
            .collect();
        self.pending_offset = 0;
        true
    }

    fn decode_next_packet(&mut self, ctx: &AudioConversionContext<'_>) -> ToolkitResult<bool> {
        loop {
            ctx.cancel.check()?;
            let packet = match self.format_reader.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                    self.eof = true;
                    return Ok(false);
                }
                Err(SymphoniaError::ResetRequired) => continue,
                Err(SymphoniaError::DecodeError(msg)) => {
                    self.consecutive_errors += 1;
                    if !self.decoded_any_frame
                        || self.consecutive_errors > MAX_CONSECUTIVE_DECODE_ERRORS
                    {
                        return Err(ToolkitError::MalformedAudio {
                            format: self.source_format,
                            reason: msg.to_string(),
                        });
                    }
                    continue;
                }
                Err(err) => {
                    return Err(ToolkitError::MalformedAudio {
                        format: self.source_format,
                        reason: err.to_string(),
                    });
                }
            };

            if packet.track_id() != self.track_id {
                continue;
            }

            match self.decoder.decode(packet.buf(), None) {
                Ok(decoded) => {
                    if decoded.channels == 0 || decoded.sample_rate == 0 || decoded.samples.is_empty() {
                        continue;
                    }
                    let first = !self.decoded_any_frame;
                    if first {
                        let Ok(ch) = u8::try_from(decoded.channels) else {
                            return Err(ToolkitError::MalformedAudio {
                                format: self.source_format,
                                reason: format!("Invalid AAC channel count: {}.", decoded.channels),
                            });
                        };
                        self.info.sample_rate_hz = decoded.sample_rate;
                        self.info.channels = ch;
                        // Scale container priming/length when HE-AAC SBR doubles output rate.
                        let scale_num = decoded.sample_rate as u128;
                        let scale_den = self.container_sample_rate.max(decoded.sample_rate) as u128;
                        self.remaining_delay = scale_for_sbr(self.raw_delay, scale_num, scale_den);
                        self.target_total_frames = self
                            .raw_n_frames
                            .map(|v| scale_for_sbr(v, scale_num, scale_den));
                        self.info.total_frames = self.target_total_frames;
                    }
                    self.decoded_any_frame = true;
                    self.consecutive_errors = 0;

                    if self.apply_trim_and_queue(decoded.samples) {
                        return Ok(true);
                    }
                    if self.eof {
                        return Ok(false);
                    }
                }
                Err(AacError::Again) => continue,
                Err(err) => {
                    self.consecutive_errors += 1;
                    if !self.decoded_any_frame
                        || self.consecutive_errors > MAX_CONSECUTIVE_DECODE_ERRORS
                    {
                        return Err(ToolkitError::MalformedAudio {
                            format: self.source_format,
                            reason: format!("AAC packet decode error: {err}"),
                        });
                    }
                }
            }
        }
    }
}

impl AudioDecodeStream for AacPacketDecodeStream {
    fn stream_info(&self) -> &AudioStreamInfo {
        &self.info
    }

    fn tags(&self) -> &AudioTags {
        &self.tags
    }

    fn next_chunk(&mut self, ctx: &AudioConversionContext<'_>) -> ToolkitResult<Option<PcmChunk>> {
        if let Some(chunk) = self.drain_pending(ctx.limits.max_chunk_frames) {
            return Ok(Some(chunk));
        }
        if self.eof {
            return Ok(None);
        }
        while self.decode_next_packet(ctx)? {
            if let Some(chunk) = self.drain_pending(ctx.limits.max_chunk_frames) {
                return Ok(Some(chunk));
            }
        }
        Ok(None)
    }
}

pub(crate) fn open_aac_packet_stream(
    source_format: AudioFormat,
    format_reader: Box<dyn FormatReader>,
    track_id: u32,
    codec_params: CodecParameters,
    tags: AudioTags,
    ctx: &AudioConversionContext<'_>,
) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
    ctx.cancel.check()?;
    let container_sample_rate = codec_params.sample_rate.unwrap_or(0);
    let container_channels = codec_params
        .channels
        .and_then(|c| u16::try_from(c.count()).ok())
        .unwrap_or(2);

    let decoder = if let Some(extra) = codec_params.extra_data.as_deref().filter(|b| !b.is_empty()) {
        RustyAacDecoder::with_config_bytes(extra).map_err(|err| match err {
            AacError::Unsupported(msg) => ToolkitError::UnsupportedAudioCodec {
                format: source_format,
                codec: msg,
            },
            other => ToolkitError::MalformedAudio {
                format: source_format,
                reason: format!("Invalid AAC AudioSpecificConfig: {other}"),
            },
        })?
    } else if container_sample_rate > 0 {
        let asc = audio_specific_config_bytes(container_sample_rate, container_channels);
        RustyAacDecoder::with_config_bytes(&asc).map_err(|err| ToolkitError::MalformedAudio {
            format: source_format,
            reason: format!("Failed to build fallback AAC config: {err}"),
        })?
    } else {
        return Err(ToolkitError::MalformedAudio {
            format: source_format,
            reason: "AAC track is missing AudioSpecificConfig and sample rate.".to_string(),
        });
    };

    let mut stream = AacPacketDecodeStream {
        source_format,
        format_reader,
        track_id,
        decoder,
        container_sample_rate,
        raw_delay: codec_params.delay.unwrap_or(0) as u64,
        raw_n_frames: codec_params.n_frames,
        remaining_delay: 0,
        emitted_frames: 0,
        target_total_frames: None,
        info: AudioStreamInfo {
            source_format,
            sample_rate_hz: container_sample_rate,
            channels: u8::try_from(container_channels).unwrap_or(2),
            total_frames: codec_params.n_frames,
            bits_per_sample: None,
        },
        tags,
        pending_samples: Vec::new(),
        pending_offset: 0,
        decoded_any_frame: false,
        consecutive_errors: 0,
        eof: false,
    };

    if !stream.decode_next_packet(ctx)?
        || stream.info.sample_rate_hz == 0
        || stream.info.channels == 0
    {
        return Err(ToolkitError::MalformedAudio {
            format: source_format,
            reason: "Could not decode any valid AAC packet from container.".to_string(),
        });
    }

    Ok(Box::new(stream))
}

struct ContainerOpusDecodeStream {
    source_format: AudioFormat,
    format_reader: Box<dyn FormatReader>,
    track_id: u32,
    decoder: RawOpusPacketDecoder,
    remaining_pre_skip: u64,
    emitted_frames: u64,
    target_total_frames: Option<u64>,
    info: AudioStreamInfo,
    tags: AudioTags,
    decode_scratch: Vec<f32>,
    pending_samples: Vec<f32>,
    pending_offset: usize,
    decoded_any_frame: bool,
    consecutive_errors: usize,
    eof: bool,
}

impl ContainerOpusDecodeStream {
    fn open(
        source_format: AudioFormat,
        format_reader: Box<dyn FormatReader>,
        track_id: u32,
        codec_params: CodecParameters,
        tags: AudioTags,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        let channels = codec_params
            .channels
            .and_then(|c| u8::try_from(c.count()).ok())
            .unwrap_or(2)
            .max(1);
        let head = if let Some(extra) = codec_params
            .extra_data
            .as_deref()
            .filter(|b| b.starts_with(b"OpusHead"))
        {
            super::opus::parse_opus_head(extra, source_format)?
        } else {
            OpusHeadInfo {
                channels,
                pre_skip: codec_params.delay.unwrap_or(0).min(u16::MAX as u32) as u16,
                input_sample_rate: codec_params.sample_rate.unwrap_or(48_000),
                output_gain_q78: 0,
                mapping_family: 0,
                raw_head: Vec::new(),
            }
        };
        let decoder = RawOpusPacketDecoder::from_head(&head, source_format)?;
        Ok(Box::new(Self {
            source_format,
            format_reader,
            track_id,
            decoder,
            remaining_pre_skip: head.pre_skip as u64,
            emitted_frames: 0,
            target_total_frames: codec_params.n_frames,
            info: AudioStreamInfo {
                source_format,
                sample_rate_hz: 48_000,
                channels: head.channels,
                total_frames: codec_params.n_frames,
                bits_per_sample: None,
            },
            tags,
            decode_scratch: vec![0.0f32; OPUS_MAX_PACKET_FRAMES * (head.channels as usize)],
            pending_samples: Vec::new(),
            pending_offset: 0,
            decoded_any_frame: false,
            consecutive_errors: 0,
            eof: false,
        }))
    }

    fn drain_pending(&mut self, max_frames: usize) -> Option<PcmChunk> {
        let channels = self.info.channels as usize;
        if channels == 0 {
            return None;
        }
        let avail_samples = self.pending_samples.len().saturating_sub(self.pending_offset);
        let avail_frames = avail_samples / channels;
        if avail_frames == 0 {
            return None;
        }
        let take_frames = avail_frames.min(max_frames.max(1));
        let start = self.pending_offset;
        let end = start + take_frames * channels;
        let slice = self.pending_samples[start..end].to_vec();
        self.pending_offset = end;
        if self.pending_offset >= self.pending_samples.len() {
            self.pending_samples.clear();
            self.pending_offset = 0;
        }
        PcmChunk::new_interleaved(slice, channels)
    }
}

impl AudioDecodeStream for ContainerOpusDecodeStream {
    fn stream_info(&self) -> &AudioStreamInfo {
        &self.info
    }

    fn tags(&self) -> &AudioTags {
        &self.tags
    }

    fn next_chunk(&mut self, ctx: &AudioConversionContext<'_>) -> ToolkitResult<Option<PcmChunk>> {
        if let Some(chunk) = self.drain_pending(ctx.limits.max_chunk_frames) {
            return Ok(Some(chunk));
        }
        while !self.eof {
            ctx.cancel.check()?;
            let packet = match self.format_reader.next_packet() {
                Ok(pkt) => pkt,
                Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                    self.eof = true;
                    break;
                }
                Err(SymphoniaError::ResetRequired) => continue,
                Err(err) => {
                    return Err(ToolkitError::MalformedAudio {
                        format: self.source_format,
                        reason: err.to_string(),
                    });
                }
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            let frames = match self
                .decoder
                .decode_into(packet.buf(), &mut self.decode_scratch)
            {
                Ok(n) => n,
                Err(err) => {
                    self.consecutive_errors += 1;
                    if !self.decoded_any_frame
                        || self.consecutive_errors > MAX_CONSECUTIVE_DECODE_ERRORS
                    {
                        return Err(ToolkitError::MalformedAudio {
                            format: self.source_format,
                            reason: format!("Opus decode error: {err}"),
                        });
                    }
                    continue;
                }
            };
            self.decoded_any_frame = true;
            self.consecutive_errors = 0;
            let mut start_frame = 0usize;
            let mut end_frame = frames;
            if self.remaining_pre_skip > 0 {
                let skip = (self.remaining_pre_skip as usize).min(end_frame);
                start_frame += skip;
                self.remaining_pre_skip -= skip as u64;
            }
            if let Some(limit) = self.target_total_frames {
                let remaining = limit.saturating_sub(self.emitted_frames);
                let avail = end_frame.saturating_sub(start_frame) as u64;
                if avail > remaining {
                    end_frame = start_frame + remaining as usize;
                    self.eof = true;
                }
            }
            if end_frame > start_frame {
                let ch = self.info.channels as usize;
                self.emitted_frames += (end_frame - start_frame) as u64;
                self.pending_samples = self.decode_scratch[start_frame * ch..end_frame * ch]
                    .iter()
                    .copied()
                    .map(sanitize_finite)
                    .collect();
                self.pending_offset = 0;
                if let Some(chunk) = self.drain_pending(ctx.limits.max_chunk_frames) {
                    return Ok(Some(chunk));
                }
            }
        }
        Ok(None)
    }
}

impl AudioDecoder for M4aDecoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::M4a
    }

    fn open(
        &self,
        input: Box<dyn AudioMediaSource>,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        let (format_reader, tags) =
            probe_symphonia_format(AudioFormat::M4a, input, AudioTags::default(), ctx)?;
        let (track_id, codec_params) = format_reader
            .tracks()
            .iter()
            .find(|track| track.codec_params.codec != CODEC_TYPE_NULL)
            .map(|track| (track.id, track.codec_params.clone()))
            .ok_or(ToolkitError::NoAudioTrack {
                format: AudioFormat::M4a,
            })?;

        if codec_params.codec == CODEC_TYPE_AAC {
            open_aac_packet_stream(AudioFormat::M4a, format_reader, track_id, codec_params, tags, ctx)
        } else if codec_params.codec == CODEC_TYPE_OPUS {
            ContainerOpusDecodeStream::open(AudioFormat::M4a, format_reader, track_id, codec_params, tags)
        } else {
            open_symphonia_track_stream(
                AudioFormat::M4a,
                format_reader,
                track_id,
                codec_params,
                tags,
                ctx,
            )
        }
    }
}

// ---------------------------------------------------------------------------
// ADTS AAC Encoder
// ---------------------------------------------------------------------------

struct AacAdtsEncodeStream<'w> {
    encoder: RustyAacEncoder,
    writer: BufWriter<&'w mut dyn Write>,
    spec: AudioEncodeSpec,
    id3_tag: Option<Vec<u8>>,
    wrote_id3: bool,
    frames_written: u64,
}

impl AacAdtsEncodeStream<'_> {
    fn write_access_unit(&mut self, au: &[u8]) -> ToolkitResult<()> {
        if !self.wrote_id3 {
            if let Some(id3) = self.id3_tag.take() {
                self.writer.write_all(&id3)?;
            }
            self.wrote_id3 = true;
        }
        let adts = encode_adts_header_7(self.spec.sample_rate_hz, self.spec.channels, au.len())?;
        self.writer.write_all(&adts)?;
        self.writer.write_all(au)?;
        Ok(())
    }

    fn drain_ready(&mut self, ctx: &AudioConversionContext<'_>) -> ToolkitResult<()> {
        loop {
            ctx.cancel.check()?;
            match self.encoder.next_packet() {
                Ok(packet) => self.write_access_unit(&packet.data)?,
                Err(AacError::Again) | Err(AacError::Eof) => break,
                Err(err) => {
                    return Err(ToolkitError::MalformedAudio {
                        format: AudioFormat::Aac,
                        reason: format!("AAC encode error: {err}"),
                    });
                }
            }
        }
        Ok(())
    }
}

impl AudioEncodeStream for AacAdtsEncodeStream<'_> {
    fn write_chunk(
        &mut self,
        chunk: &PcmChunk,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if chunk.is_empty() {
            return Ok(());
        }
        self.encoder
            .push_pcm(
                chunk.interleaved(),
                self.spec.channels as u16,
                self.spec.sample_rate_hz,
            )
            .map_err(|err| ToolkitError::MalformedAudio {
                format: AudioFormat::Aac,
                reason: format!("AAC encode failed: {err}"),
            })?;
        self.frames_written = self.frames_written.saturating_add(chunk.frames() as u64);
        self.drain_ready(ctx)
    }

    fn finish(mut self: Box<Self>, ctx: &AudioConversionContext<'_>) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if self.frames_written == 0 {
            let silence = vec![0.0f32; (AAC_FRAME_SAMPLES as usize) * (self.spec.channels as usize)];
            self.encoder
                .push_pcm(&silence, self.spec.channels as u16, self.spec.sample_rate_hz)
                .map_err(|err| ToolkitError::MalformedAudio {
                    format: AudioFormat::Aac,
                    reason: format!("AAC silent frame encode failed: {err}"),
                })?;
        }
        self.encoder.finish();
        loop {
            ctx.cancel.check()?;
            match self.encoder.next_packet() {
                Ok(packet) => self.write_access_unit(&packet.data)?,
                Err(AacError::Eof) | Err(AacError::Again) => break,
                Err(err) => {
                    return Err(ToolkitError::MalformedAudio {
                        format: AudioFormat::Aac,
                        reason: format!("AAC finalize failed: {err}"),
                    });
                }
            }
        }
        self.writer.flush()?;
        Ok(())
    }
}

impl AudioEncoder for AacEncoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Aac
    }

    fn negotiate_spec(
        &self,
        source_info: &AudioStreamInfo,
        options: &AudioConversionOptions,
    ) -> AudioEncodeSpec {
        negotiate_aac_spec(source_info, options)
    }

    fn open<'w>(
        &self,
        spec: AudioEncodeSpec,
        tags: &AudioTags,
        output: &'w mut dyn Write,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioEncodeStream + 'w>> {
        let mut encoder = RustyAacEncoder::new(AacEncoderConfig {
            bitrate_bps: (spec.bitrate_kbps as u32) * 1_000,
            ..Default::default()
        });
        encoder.set_streaming(true);

        let id3_tag = if ctx.options.strip_metadata || tags.is_empty() {
            None
        } else {
            build_id3v24_tag(tags)
        };

        Ok(Box::new(AacAdtsEncodeStream {
            encoder,
            writer: BufWriter::with_capacity(STREAM_COPY_CHUNK_BYTES, output),
            spec,
            id3_tag,
            wrote_id3: false,
            frames_written: 0,
        }))
    }
}

// ---------------------------------------------------------------------------
// Fast-Start ISOBMFF M4A Encoder (moov before mdat)
// ---------------------------------------------------------------------------

fn wrap_box(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = 8usize.saturating_add(payload.len());
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(total as u32).to_be_bytes());
    out.extend_from_slice(box_type);
    out.extend_from_slice(payload);
    out
}

fn build_esds_box(asc: &[u8], avg_bitrate_bps: u32) -> Vec<u8> {
    let dsi_len = asc.len() as u8;
    let dcd_len = 13 + 2 + asc.len();
    let esd_len = 3 + 2 + dcd_len + 3;

    let mut payload = Vec::with_capacity(4 + 2 + esd_len);
    payload.extend_from_slice(&0u32.to_be_bytes()); // FullBox version + flags

    // ES_Descriptor (tag 0x03)
    payload.push(0x03);
    payload.push(esd_len as u8);
    payload.extend_from_slice(&1u16.to_be_bytes()); // ES_ID
    payload.push(0x00); // streamDependence/URL/OCR flags

    // DecoderConfigDescriptor (tag 0x04)
    payload.push(0x04);
    payload.push(dcd_len as u8);
    payload.push(0x40); // objectTypeIndication = Audio ISO/IEC 14496-3
    payload.push(0x15); // streamType = audio (0x05 << 2) | 1
    payload.extend_from_slice(&[0x00, 0x18, 0x00]); // bufferSizeDB (6144)
    payload.extend_from_slice(&avg_bitrate_bps.to_be_bytes()); // maxBitrate
    payload.extend_from_slice(&avg_bitrate_bps.to_be_bytes()); // avgBitrate

    // DecoderSpecificInfo (tag 0x05)
    payload.push(0x05);
    payload.push(dsi_len);
    payload.extend_from_slice(asc);

    // SLConfigDescriptor (tag 0x06)
    payload.extend_from_slice(&[0x06, 0x01, 0x02]);

    wrap_box(b"esds", &payload)
}

fn build_ilst_text_atom(atom_type: &[u8; 4], value: &str) -> Vec<u8> {
    let bytes = value.as_bytes();
    let mut data_payload = Vec::with_capacity(8 + bytes.len());
    data_payload.extend_from_slice(&1u32.to_be_bytes()); // type = UTF-8 text
    data_payload.extend_from_slice(&0u32.to_be_bytes()); // locale
    data_payload.extend_from_slice(bytes);
    let data_box = wrap_box(b"data", &data_payload);
    wrap_box(atom_type, &data_box)
}

fn build_udta_metadata_box(tags: &AudioTags) -> Option<Vec<u8>> {
    let mut ilst_payload = Vec::new();
    if let Some(title) = tags.title.as_deref().filter(|s| !s.is_empty()) {
        ilst_payload.extend_from_slice(&build_ilst_text_atom(b"\xA9nam", title));
    }
    if let Some(artist) = tags.artist.as_deref().filter(|s| !s.is_empty()) {
        ilst_payload.extend_from_slice(&build_ilst_text_atom(b"\xA9ART", artist));
    }
    if let Some(album) = tags.album.as_deref().filter(|s| !s.is_empty()) {
        ilst_payload.extend_from_slice(&build_ilst_text_atom(b"\xA9alb", album));
    }
    if let Some(year) = tags.year.as_deref().filter(|s| !s.is_empty()) {
        ilst_payload.extend_from_slice(&build_ilst_text_atom(b"\xA9day", year));
    }
    if let Some(genre) = tags.genre.as_deref().filter(|s| !s.is_empty()) {
        ilst_payload.extend_from_slice(&build_ilst_text_atom(b"\xA9gen", genre));
    }
    if let Some(track_raw) = tags.track_number.as_deref().filter(|s| !s.is_empty()) {
        let mut parts = track_raw.split('/');
        if let Some(num) = parts.next().and_then(|s| s.trim().parse::<u16>().ok()) {
            let total = parts
                .next()
                .and_then(|s| s.trim().parse::<u16>().ok())
                .unwrap_or(0);
            let mut trkn_data = Vec::with_capacity(16);
            trkn_data.extend_from_slice(&0u32.to_be_bytes()); // implicit binary
            trkn_data.extend_from_slice(&0u32.to_be_bytes()); // locale
            trkn_data.extend_from_slice(&0u16.to_be_bytes());
            trkn_data.extend_from_slice(&num.to_be_bytes());
            trkn_data.extend_from_slice(&total.to_be_bytes());
            trkn_data.extend_from_slice(&0u16.to_be_bytes());
            let data_box = wrap_box(b"data", &trkn_data);
            ilst_payload.extend_from_slice(&wrap_box(b"trkn", &data_box));
        }
    }

    if ilst_payload.is_empty() {
        return None;
    }

    let ilst = wrap_box(b"ilst", &ilst_payload);
    let mut hdlr_payload = Vec::with_capacity(25);
    hdlr_payload.extend_from_slice(&0u32.to_be_bytes()); // version + flags
    hdlr_payload.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
    hdlr_payload.extend_from_slice(b"mdir");
    hdlr_payload.extend_from_slice(b"appl");
    hdlr_payload.extend_from_slice(&[0u8; 8]); // reserved
    hdlr_payload.push(0); // empty name
    let hdlr = wrap_box(b"hdlr", &hdlr_payload);

    let mut meta_payload = Vec::with_capacity(4 + hdlr.len() + ilst.len());
    meta_payload.extend_from_slice(&0u32.to_be_bytes()); // FullBox version + flags
    meta_payload.extend_from_slice(&hdlr);
    meta_payload.extend_from_slice(&ilst);
    let meta = wrap_box(b"meta", &meta_payload);
    Some(wrap_box(b"udta", &meta))
}

fn build_ftyp_m4a() -> Vec<u8> {
    let mut payload = Vec::with_capacity(20);
    payload.extend_from_slice(b"M4A "); // major brand
    payload.extend_from_slice(&0u32.to_be_bytes()); // minor version
    payload.extend_from_slice(b"M4A ");
    payload.extend_from_slice(b"mp42");
    payload.extend_from_slice(b"isom");
    wrap_box(b"ftyp", &payload)
}

fn compute_chunk_offsets(sample_sizes: &[u32], samples_per_chunk: u32) -> (Vec<u64>, Vec<(u32, u32)>) {
    let mut rel_offsets = Vec::new();
    let mut stsc_entries: Vec<(u32, u32)> = Vec::new(); // (first_chunk_1based, samples_per_chunk)
    let per_chunk = samples_per_chunk.max(1) as usize;

    let mut byte_cursor = 0u64;
    for (chunk_idx, group) in sample_sizes.chunks(per_chunk).enumerate() {
        rel_offsets.push(byte_cursor);
        let spc = group.len() as u32;
        if stsc_entries.last().map(|e| e.1) != Some(spc) {
            stsc_entries.push(((chunk_idx as u32) + 1, spc));
        }
        for &sz in group {
            byte_cursor = byte_cursor.saturating_add(sz as u64);
        }
    }

    (rel_offsets, stsc_entries)
}

struct MoovParams<'a> {
    spec: AudioEncodeSpec,
    total_input_frames: u64,
    priming_samples: u32,
    sample_sizes: &'a [u32],
    rel_chunk_offsets: &'a [u64],
    stsc_entries: &'a [(u32, u32)],
    mdat_data_offset: u64,
    use_co64: bool,
    udta: Option<&'a [u8]>,
}

fn build_moov_box(params: &MoovParams<'_>) -> Vec<u8> {
    let MoovParams {
        spec,
        total_input_frames,
        priming_samples,
        sample_sizes,
        rel_chunk_offsets,
        stsc_entries,
        mdat_data_offset,
        use_co64,
        udta,
    } = *params;
    let timescale = spec.sample_rate_hz;
    let total_coded_samples = (sample_sizes.len() as u64).saturating_mul(AAC_FRAME_SAMPLES as u64);
    let presentation_duration = if total_input_frames > 0 {
        total_input_frames
    } else {
        total_coded_samples
    };
    let use_v1 = presentation_duration > u32::MAX as u64 || total_coded_samples > u32::MAX as u64;

    // mvhd
    let mut mvhd_p = Vec::with_capacity(112);
    if use_v1 {
        mvhd_p.push(1);
        mvhd_p.extend_from_slice(&[0u8; 3]);
        mvhd_p.extend_from_slice(&0u64.to_be_bytes()); // creation_time
        mvhd_p.extend_from_slice(&0u64.to_be_bytes()); // modification_time
        mvhd_p.extend_from_slice(&timescale.to_be_bytes());
        mvhd_p.extend_from_slice(&presentation_duration.to_be_bytes());
    } else {
        mvhd_p.push(0);
        mvhd_p.extend_from_slice(&[0u8; 3]);
        mvhd_p.extend_from_slice(&0u32.to_be_bytes()); // creation_time
        mvhd_p.extend_from_slice(&0u32.to_be_bytes()); // modification_time
        mvhd_p.extend_from_slice(&timescale.to_be_bytes());
        mvhd_p.extend_from_slice(&(presentation_duration as u32).to_be_bytes());
    }
    mvhd_p.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    mvhd_p.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    mvhd_p.extend_from_slice(&[0u8; 10]); // reserved
    // Unity matrix
    mvhd_p.extend_from_slice(&[
        0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00, 0x00,
    ]);
    mvhd_p.extend_from_slice(&[0u8; 24]); // pre_defined
    mvhd_p.extend_from_slice(&2u32.to_be_bytes()); // next_track_ID
    let mvhd = wrap_box(b"mvhd", &mvhd_p);

    // tkhd
    let mut tkhd_p = Vec::with_capacity(96);
    if use_v1 {
        tkhd_p.push(1);
        tkhd_p.extend_from_slice(&[0x00, 0x00, 0x03]); // track enabled | in movie
        tkhd_p.extend_from_slice(&0u64.to_be_bytes());
        tkhd_p.extend_from_slice(&0u64.to_be_bytes());
        tkhd_p.extend_from_slice(&1u32.to_be_bytes()); // track_ID
        tkhd_p.extend_from_slice(&0u32.to_be_bytes()); // reserved
        tkhd_p.extend_from_slice(&presentation_duration.to_be_bytes());
    } else {
        tkhd_p.push(0);
        tkhd_p.extend_from_slice(&[0x00, 0x00, 0x03]);
        tkhd_p.extend_from_slice(&0u32.to_be_bytes());
        tkhd_p.extend_from_slice(&0u32.to_be_bytes());
        tkhd_p.extend_from_slice(&1u32.to_be_bytes()); // track_ID
        tkhd_p.extend_from_slice(&0u32.to_be_bytes()); // reserved
        tkhd_p.extend_from_slice(&(presentation_duration as u32).to_be_bytes());
    }
    tkhd_p.extend_from_slice(&[0u8; 8]); // reserved
    tkhd_p.extend_from_slice(&0i16.to_be_bytes()); // layer
    tkhd_p.extend_from_slice(&0i16.to_be_bytes()); // alternate_group
    tkhd_p.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    tkhd_p.extend_from_slice(&0u16.to_be_bytes()); // reserved
    tkhd_p.extend_from_slice(&[
        0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00, 0x00,
    ]);
    tkhd_p.extend_from_slice(&0u32.to_be_bytes()); // width
    tkhd_p.extend_from_slice(&0u32.to_be_bytes()); // height
    let tkhd = wrap_box(b"tkhd", &tkhd_p);

    // Optional edts / elst to convey encoder priming & exact presentation length.
    let edts = if total_input_frames > 0 && total_input_frames.saturating_add(priming_samples as u64) <= total_coded_samples {
        let mut elst_p = Vec::with_capacity(28);
        if use_v1 {
            elst_p.push(1);
            elst_p.extend_from_slice(&[0u8; 3]);
            elst_p.extend_from_slice(&1u32.to_be_bytes());
            elst_p.extend_from_slice(&total_input_frames.to_be_bytes());
            elst_p.extend_from_slice(&(priming_samples as i64).to_be_bytes());
        } else {
            elst_p.push(0);
            elst_p.extend_from_slice(&[0u8; 3]);
            elst_p.extend_from_slice(&1u32.to_be_bytes());
            elst_p.extend_from_slice(&(total_input_frames as u32).to_be_bytes());
            elst_p.extend_from_slice(&(priming_samples as i32).to_be_bytes());
        }
        elst_p.extend_from_slice(&1i16.to_be_bytes()); // media_rate_integer
        elst_p.extend_from_slice(&0i16.to_be_bytes()); // media_rate_fraction
        Some(wrap_box(b"edts", &wrap_box(b"elst", &elst_p)))
    } else {
        None
    };

    // mdhd
    let mut mdhd_p = Vec::with_capacity(32);
    if use_v1 {
        mdhd_p.push(1);
        mdhd_p.extend_from_slice(&[0u8; 3]);
        mdhd_p.extend_from_slice(&0u64.to_be_bytes());
        mdhd_p.extend_from_slice(&0u64.to_be_bytes());
        mdhd_p.extend_from_slice(&timescale.to_be_bytes());
        mdhd_p.extend_from_slice(&total_coded_samples.to_be_bytes());
    } else {
        mdhd_p.push(0);
        mdhd_p.extend_from_slice(&[0u8; 3]);
        mdhd_p.extend_from_slice(&0u32.to_be_bytes());
        mdhd_p.extend_from_slice(&0u32.to_be_bytes());
        mdhd_p.extend_from_slice(&timescale.to_be_bytes());
        mdhd_p.extend_from_slice(&(total_coded_samples as u32).to_be_bytes());
    }
    mdhd_p.extend_from_slice(&0x55C4u16.to_be_bytes()); // language "und"
    mdhd_p.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    let mdhd = wrap_box(b"mdhd", &mdhd_p);

    // hdlr
    let mut hdlr_p = Vec::with_capacity(37);
    hdlr_p.extend_from_slice(&0u32.to_be_bytes());
    hdlr_p.extend_from_slice(&0u32.to_be_bytes());
    hdlr_p.extend_from_slice(b"soun");
    hdlr_p.extend_from_slice(&[0u8; 12]);
    hdlr_p.extend_from_slice(b"SoundHandler\0");
    let hdlr = wrap_box(b"hdlr", &hdlr_p);

    // smhd
    let smhd = wrap_box(b"smhd", &[0u8; 8]);

    // dinf -> dref -> url
    let url_box = wrap_box(b"url ", &[0, 0, 0, 1]);
    let mut dref_p = Vec::with_capacity(8 + url_box.len());
    dref_p.extend_from_slice(&0u32.to_be_bytes());
    dref_p.extend_from_slice(&1u32.to_be_bytes());
    dref_p.extend_from_slice(&url_box);
    let dinf = wrap_box(b"dinf", &wrap_box(b"dref", &dref_p));

    // stsd -> mp4a -> esds
    let asc = audio_specific_config_bytes(spec.sample_rate_hz, spec.channels as u16);
    let esds = build_esds_box(&asc, (spec.bitrate_kbps as u32) * 1_000);
    let mut mp4a_p = Vec::with_capacity(28 + esds.len());
    mp4a_p.extend_from_slice(&[0u8; 6]); // reserved
    mp4a_p.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    mp4a_p.extend_from_slice(&[0u8; 8]); // reserved
    mp4a_p.extend_from_slice(&(spec.channels as u16).to_be_bytes());
    mp4a_p.extend_from_slice(&16u16.to_be_bytes()); // sample_size
    mp4a_p.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    mp4a_p.extend_from_slice(&0u16.to_be_bytes()); // reserved
    let sr_fixed = spec.sample_rate_hz.min(65_535) << 16;
    mp4a_p.extend_from_slice(&sr_fixed.to_be_bytes());
    mp4a_p.extend_from_slice(&esds);
    let mp4a = wrap_box(b"mp4a", &mp4a_p);

    let mut stsd_p = Vec::with_capacity(8 + mp4a.len());
    stsd_p.extend_from_slice(&0u32.to_be_bytes());
    stsd_p.extend_from_slice(&1u32.to_be_bytes());
    stsd_p.extend_from_slice(&mp4a);
    let stsd = wrap_box(b"stsd", &stsd_p);

    // stts
    let mut stts_p = Vec::with_capacity(16);
    stts_p.extend_from_slice(&0u32.to_be_bytes());
    stts_p.extend_from_slice(&1u32.to_be_bytes());
    stts_p.extend_from_slice(&(sample_sizes.len() as u32).to_be_bytes());
    stts_p.extend_from_slice(&AAC_FRAME_SAMPLES.to_be_bytes());
    let stts = wrap_box(b"stts", &stts_p);

    // stsc
    let mut stsc_p = Vec::with_capacity(8 + stsc_entries.len() * 12);
    stsc_p.extend_from_slice(&0u32.to_be_bytes());
    stsc_p.extend_from_slice(&(stsc_entries.len() as u32).to_be_bytes());
    for &(first_chunk, spc) in stsc_entries {
        stsc_p.extend_from_slice(&first_chunk.to_be_bytes());
        stsc_p.extend_from_slice(&spc.to_be_bytes());
        stsc_p.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index
    }
    let stsc = wrap_box(b"stsc", &stsc_p);

    // stsz
    let mut stsz_p = Vec::with_capacity(12 + sample_sizes.len() * 4);
    stsz_p.extend_from_slice(&0u32.to_be_bytes());
    stsz_p.extend_from_slice(&0u32.to_be_bytes()); // variable sample size
    stsz_p.extend_from_slice(&(sample_sizes.len() as u32).to_be_bytes());
    for &sz in sample_sizes {
        stsz_p.extend_from_slice(&sz.to_be_bytes());
    }
    let stsz = wrap_box(b"stsz", &stsz_p);

    // stco or co64
    let chunk_offsets_box = if use_co64 {
        let mut co64_p = Vec::with_capacity(8 + rel_chunk_offsets.len() * 8);
        co64_p.extend_from_slice(&0u32.to_be_bytes());
        co64_p.extend_from_slice(&(rel_chunk_offsets.len() as u32).to_be_bytes());
        for &rel in rel_chunk_offsets {
            co64_p.extend_from_slice(&mdat_data_offset.saturating_add(rel).to_be_bytes());
        }
        wrap_box(b"co64", &co64_p)
    } else {
        let mut stco_p = Vec::with_capacity(8 + rel_chunk_offsets.len() * 4);
        stco_p.extend_from_slice(&0u32.to_be_bytes());
        stco_p.extend_from_slice(&(rel_chunk_offsets.len() as u32).to_be_bytes());
        for &rel in rel_chunk_offsets {
            stco_p.extend_from_slice(&(mdat_data_offset.saturating_add(rel) as u32).to_be_bytes());
        }
        wrap_box(b"stco", &stco_p)
    };

    let mut stbl_p = Vec::with_capacity(
        stsd.len() + stts.len() + stsc.len() + stsz.len() + chunk_offsets_box.len(),
    );
    stbl_p.extend_from_slice(&stsd);
    stbl_p.extend_from_slice(&stts);
    stbl_p.extend_from_slice(&stsc);
    stbl_p.extend_from_slice(&stsz);
    stbl_p.extend_from_slice(&chunk_offsets_box);
    let stbl = wrap_box(b"stbl", &stbl_p);

    let mut minf_p = Vec::with_capacity(smhd.len() + dinf.len() + stbl.len());
    minf_p.extend_from_slice(&smhd);
    minf_p.extend_from_slice(&dinf);
    minf_p.extend_from_slice(&stbl);
    let minf = wrap_box(b"minf", &minf_p);

    let mut mdia_p = Vec::with_capacity(mdhd.len() + hdlr.len() + minf.len());
    mdia_p.extend_from_slice(&mdhd);
    mdia_p.extend_from_slice(&hdlr);
    mdia_p.extend_from_slice(&minf);
    let mdia = wrap_box(b"mdia", &mdia_p);

    let mut trak_p = Vec::with_capacity(tkhd.len() + edts.as_ref().map_or(0, Vec::len) + mdia.len());
    trak_p.extend_from_slice(&tkhd);
    if let Some(edts_box) = edts {
        trak_p.extend_from_slice(&edts_box);
    }
    trak_p.extend_from_slice(&mdia);
    let trak = wrap_box(b"trak", &trak_p);

    let mut moov_p = Vec::with_capacity(mvhd.len() + trak.len() + udta.map_or(0, <[u8]>::len));
    moov_p.extend_from_slice(&mvhd);
    moov_p.extend_from_slice(&trak);
    if let Some(udta_box) = udta {
        moov_p.extend_from_slice(udta_box);
    }
    wrap_box(b"moov", &moov_p)
}

struct M4aEncodeStream<'w> {
    encoder: RustyAacEncoder,
    mdat_writer: Option<BufWriter<File>>,
    staged_path: PathBuf,
    _guard: StagingFileGuard,
    output: &'w mut dyn Write,
    spec: AudioEncodeSpec,
    udta_box: Option<Vec<u8>>,
    sample_sizes: Vec<u32>,
    mdat_payload_bytes: u64,
    frames_written: u64,
}

impl M4aEncodeStream<'_> {
    fn drain_ready(&mut self, ctx: &AudioConversionContext<'_>) -> ToolkitResult<()> {
        let Some(writer) = self.mdat_writer.as_mut() else {
            return Ok(());
        };
        loop {
            ctx.cancel.check()?;
            match self.encoder.next_packet() {
                Ok(packet) => {
                    let len_u32 = u32::try_from(packet.data.len()).map_err(|_| {
                        ToolkitError::AudioOutputTooLarge {
                            format: AudioFormat::M4a,
                            max_bytes: u32::MAX as u64,
                        }
                    })?;
                    writer.write_all(&packet.data)?;
                    self.sample_sizes.push(len_u32);
                    self.mdat_payload_bytes =
                        self.mdat_payload_bytes.saturating_add(len_u32 as u64);
                }
                Err(AacError::Again) | Err(AacError::Eof) => break,
                Err(err) => {
                    return Err(ToolkitError::MalformedAudio {
                        format: AudioFormat::M4a,
                        reason: format!("M4A AAC encode error: {err}"),
                    });
                }
            }
        }
        Ok(())
    }
}

impl AudioEncodeStream for M4aEncodeStream<'_> {
    fn write_chunk(
        &mut self,
        chunk: &PcmChunk,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if chunk.is_empty() {
            return Ok(());
        }
        self.encoder
            .push_pcm(
                chunk.interleaved(),
                self.spec.channels as u16,
                self.spec.sample_rate_hz,
            )
            .map_err(|err| ToolkitError::MalformedAudio {
                format: AudioFormat::M4a,
                reason: format!("M4A AAC encode failed: {err}"),
            })?;
        self.frames_written = self.frames_written.saturating_add(chunk.frames() as u64);
        self.drain_ready(ctx)
    }

    fn finish(mut self: Box<Self>, ctx: &AudioConversionContext<'_>) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if self.frames_written == 0 {
            let silence = vec![0.0f32; (AAC_FRAME_SAMPLES as usize) * (self.spec.channels as usize)];
            self.encoder
                .push_pcm(&silence, self.spec.channels as u16, self.spec.sample_rate_hz)
                .map_err(|err| ToolkitError::MalformedAudio {
                    format: AudioFormat::M4a,
                    reason: format!("M4A silent frame encode failed: {err}"),
                })?;
        }

        self.encoder.finish();
        if let Some(writer) = self.mdat_writer.as_mut() {
            loop {
                ctx.cancel.check()?;
                match self.encoder.next_packet() {
                    Ok(packet) => {
                        let len_u32 = u32::try_from(packet.data.len()).map_err(|_| {
                            ToolkitError::AudioOutputTooLarge {
                                format: AudioFormat::M4a,
                                max_bytes: u32::MAX as u64,
                            }
                        })?;
                        writer.write_all(&packet.data)?;
                        self.sample_sizes.push(len_u32);
                        self.mdat_payload_bytes =
                            self.mdat_payload_bytes.saturating_add(len_u32 as u64);
                    }
                    Err(AacError::Eof) | Err(AacError::Again) => break,
                    Err(err) => {
                        return Err(ToolkitError::MalformedAudio {
                            format: AudioFormat::M4a,
                            reason: format!("M4A AAC finalize failed: {err}"),
                        });
                    }
                }
            }
        }

        if let Some(mut writer) = self.mdat_writer.take() {
            writer.flush()?;
        }

        let ftyp = build_ftyp_m4a();
        let (rel_chunk_offsets, stsc_entries) =
            compute_chunk_offsets(&self.sample_sizes, M4A_SAMPLES_PER_CHUNK);
        let priming_samples = self.encoder.priming_samples();
        let udta = self.udta_box.as_deref();

        let mdat_ext = self.mdat_payload_bytes.saturating_add(8) > u32::MAX as u64;
        let mdat_hdr_len = if mdat_ext { 16u64 } else { 8u64 };

        // Two-pass moov sizing: start with 32-bit stco, upgrade to 64-bit co64 if needed.
        let moov_stco_len = build_moov_box(&MoovParams {
            spec: self.spec,
            total_input_frames: self.frames_written,
            priming_samples,
            sample_sizes: &self.sample_sizes,
            rel_chunk_offsets: &rel_chunk_offsets,
            stsc_entries: &stsc_entries,
            mdat_data_offset: 0,
            use_co64: false,
            udta,
        })
        .len() as u64;
        let tentative_mdat_offset = (ftyp.len() as u64)
            .saturating_add(moov_stco_len)
            .saturating_add(mdat_hdr_len);
        let last_rel = rel_chunk_offsets.last().copied().unwrap_or(0);
        let use_co64 = tentative_mdat_offset.saturating_add(last_rel) > u32::MAX as u64;

        let moov = if use_co64 {
            let moov_co64_len = build_moov_box(&MoovParams {
                spec: self.spec,
                total_input_frames: self.frames_written,
                priming_samples,
                sample_sizes: &self.sample_sizes,
                rel_chunk_offsets: &rel_chunk_offsets,
                stsc_entries: &stsc_entries,
                mdat_data_offset: 0,
                use_co64: true,
                udta,
            })
            .len() as u64;
            let mdat_data_offset = (ftyp.len() as u64)
                .saturating_add(moov_co64_len)
                .saturating_add(mdat_hdr_len);
            build_moov_box(&MoovParams {
                spec: self.spec,
                total_input_frames: self.frames_written,
                priming_samples,
                sample_sizes: &self.sample_sizes,
                rel_chunk_offsets: &rel_chunk_offsets,
                stsc_entries: &stsc_entries,
                mdat_data_offset,
                use_co64: true,
                udta,
            })
        } else {
            build_moov_box(&MoovParams {
                spec: self.spec,
                total_input_frames: self.frames_written,
                priming_samples,
                sample_sizes: &self.sample_sizes,
                rel_chunk_offsets: &rel_chunk_offsets,
                stsc_entries: &stsc_entries,
                mdat_data_offset: tentative_mdat_offset,
                use_co64: false,
                udta,
            })
        };

        // Emit fast-start layout: ftyp -> moov -> mdat.
        self.output.write_all(&ftyp)?;
        self.output.write_all(&moov)?;
        if mdat_ext {
            self.output.write_all(&1u32.to_be_bytes())?;
            self.output.write_all(b"mdat")?;
            let total_mdat = self.mdat_payload_bytes.saturating_add(16);
            self.output.write_all(&total_mdat.to_be_bytes())?;
        } else {
            let total_mdat = (self.mdat_payload_bytes.saturating_add(8)) as u32;
            self.output.write_all(&total_mdat.to_be_bytes())?;
            self.output.write_all(b"mdat")?;
        }

        let mut staged_file = File::open(&self.staged_path)?;
        stream_copy_with_cancel(&mut staged_file, self.output, ctx.cancel)?;
        self.output.flush()?;
        Ok(())
    }
}

impl AudioEncoder for M4aEncoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::M4a
    }

    fn negotiate_spec(
        &self,
        source_info: &AudioStreamInfo,
        options: &AudioConversionOptions,
    ) -> AudioEncodeSpec {
        negotiate_aac_spec(source_info, options)
    }

    fn open<'w>(
        &self,
        spec: AudioEncodeSpec,
        tags: &AudioTags,
        output: &'w mut dyn Write,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioEncodeStream + 'w>> {
        let mut encoder = RustyAacEncoder::new(AacEncoderConfig {
            bitrate_bps: (spec.bitrate_kbps as u32) * 1_000,
            ..Default::default()
        });
        encoder.set_streaming(true);

        let udta_box = if ctx.options.strip_metadata || tags.is_empty() {
            None
        } else {
            build_udta_metadata_box(tags)
        };

        let staged_path = ctx
            .staging_dir
            .file_path(&format!("m4a-mdat-{}.bin", next_audio_stage_seq()));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged_path)?;
        let guard = StagingFileGuard {
            path: staged_path.clone(),
        };

        Ok(Box::new(M4aEncodeStream {
            encoder,
            mdat_writer: Some(BufWriter::with_capacity(STREAM_COPY_CHUNK_BYTES, file)),
            staged_path,
            _guard: guard,
            output,
            spec,
            udta_box,
            sample_sizes: Vec::new(),
            mdat_payload_bytes: 0,
            frames_written: 0,
        }))
    }
}
