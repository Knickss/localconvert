use std::fs::{File, OpenOptions};
use std::io::{BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use rusty_mp3::{
    encoder_header, snap_bitrate, Error as Mp3Error, Mp3Decoder as RustyMp3Decoder,
    Mp3Encoder as RustyMp3Encoder, Mp3EncoderConfig,
};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatReader;

use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::AudioFormat;

use super::dsp::sanitize_finite;
use super::symphonia_decoder::{estimate_frames_from_time_base, open_symphonia_stream};
use super::{
    next_audio_stage_seq, stream_copy_with_cancel, AudioBitDepth, AudioChannelMode,
    AudioConversionContext, AudioConversionOptions, AudioDecodeStream, AudioDecoder,
    AudioEncodeSpec, AudioEncodeStream, AudioEncoder, AudioMediaSource, AudioStreamInfo,
    AudioTags, PcmChunk, StagingFileGuard, STREAM_COPY_CHUNK_BYTES,
};

const MAX_ID3_TAGS: usize = 4;
const MAX_ID3_ZERO_PADDING_BYTES: u64 = 64 * 1024;
const MAX_ID3_PARSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ID3_FRAME_BYTES: usize = 64 * 1024;
const ID3V1_TAG_BYTES: u64 = 128;
const APE_FOOTER_BYTES: u64 = 32;
const MAX_CONSECUTIVE_DECODE_ERRORS: usize = 16;

const MPEG1_SAMPLE_RATES: [u32; 3] = [32_000, 44_100, 48_000];
const MPEG2_SAMPLE_RATES: [u32; 3] = [16_000, 22_050, 24_000];
const MPEG25_SAMPLE_RATES: [u32; 3] = [8_000, 11_025, 12_000];

pub struct Mp3Decoder;
pub struct Mp3Encoder;

fn decode_synchsafe_u32(bytes: [u8; 4]) -> Option<u32> {
    if bytes.iter().any(|&b| (b & 0x80) != 0) {
        return None;
    }
    Some(
        ((bytes[0] as u32) << 21)
            | ((bytes[1] as u32) << 14)
            | ((bytes[2] as u32) << 7)
            | (bytes[3] as u32),
    )
}

fn encode_synchsafe_u32(value: u32) -> [u8; 4] {
    [
        ((value >> 21) & 0x7F) as u8,
        ((value >> 14) & 0x7F) as u8,
        ((value >> 7) & 0x7F) as u8,
        (value & 0x7F) as u8,
    ]
}

fn decode_id3_text_payload(data: &[u8]) -> Option<String> {
    let (&encoding, raw) = data.split_first()?;
    let decoded = match encoding {
        0 => raw.iter().map(|&b| b as char).collect::<String>(),
        1 => {
            if raw.len() >= 2 && raw[0] == 0xFF && raw[1] == 0xFE {
                let units: Vec<u16> = raw[2..]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&c| u16::from_le_bytes(c))
                    .collect();
                String::from_utf16_lossy(&units)
            } else if raw.len() >= 2 && raw[0] == 0xFE && raw[1] == 0xFF {
                let units: Vec<u16> = raw[2..]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&c| u16::from_be_bytes(c))
                    .collect();
                String::from_utf16_lossy(&units)
            } else {
                String::from_utf8_lossy(raw).into_owned()
            }
        }
        2 => {
            let units: Vec<u16> = raw
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_be_bytes(c))
                .collect();
            String::from_utf16_lossy(&units)
        }
        3 => String::from_utf8_lossy(raw).into_owned(),
        _ => return None,
    };
    let trimmed = decoded
        .split('\0')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn parse_id3v2_frames(major_ver: u8, flags: u8, body: &[u8], tags: &mut AudioTags) {
    if major_ver < 3 {
        return;
    }
    // Skip unsynchronized tag bodies to avoid misreading 0xFF 0x00 frame headers.
    if (flags & 0x80) != 0 {
        return;
    }

    let mut offset = 0usize;
    if (flags & 0x40) != 0 {
        // Extended header present.
        let Some(ext_bytes) = body.get(0..4) else {
            return;
        };
        let ext_len = if major_ver == 4 {
            match decode_synchsafe_u32([ext_bytes[0], ext_bytes[1], ext_bytes[2], ext_bytes[3]]) {
                Some(v) => v as usize,
                None => return,
            }
        } else {
            match (u32::from_be_bytes([ext_bytes[0], ext_bytes[1], ext_bytes[2], ext_bytes[3]])
                as usize)
                .checked_add(4)
            {
                Some(v) => v,
                None => return,
            }
        };
        if ext_len > body.len() {
            return;
        }
        offset = ext_len;
    }

    let mut album_artist: Option<String> = None;
    for _ in 0..512 {
        let Some(hdr_end) = offset.checked_add(10) else {
            break;
        };
        let Some(frame_hdr) = body.get(offset..hdr_end) else {
            break;
        };
        if frame_hdr[0] == 0 {
            break;
        }
        let id = &frame_hdr[0..4];
        if !id.iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()) {
            break;
        }
        let size_bytes = [frame_hdr[4], frame_hdr[5], frame_hdr[6], frame_hdr[7]];
        let frame_size = if major_ver == 4 {
            match decode_synchsafe_u32(size_bytes) {
                Some(sz) => sz as usize,
                None => break,
            }
        } else {
            u32::from_be_bytes(size_bytes) as usize
        };
        let frame_start = match offset.checked_add(10) {
            Some(v) => v,
            None => break,
        };
        let frame_end = match frame_start.checked_add(frame_size) {
            Some(v) if v <= body.len() => v,
            _ => break,
        };
        let frame_flags = frame_hdr[9];
        // Ignore compressed, encrypted, or unsynchronized frames.
        let skipped = (frame_flags & 0x0E) != 0;
        if !skipped && frame_size > 1 && frame_size <= MAX_ID3_FRAME_BYTES {
            if let Some(payload) = body.get(frame_start..frame_end) {
                if let Some(value) = decode_id3_text_payload(payload) {
                    match id {
                        b"TIT2" if tags.title.is_none() => tags.title = Some(value),
                        b"TPE1" if tags.artist.is_none() => tags.artist = Some(value),
                        b"TPE2" if album_artist.is_none() => album_artist = Some(value),
                        b"TALB" if tags.album.is_none() => tags.album = Some(value),
                        b"TDRC" | b"TYER" if tags.year.is_none() => tags.year = Some(value),
                        b"TRCK" if tags.track_number.is_none() => tags.track_number = Some(value),
                        b"TCON" if tags.genre.is_none() => tags.genre = Some(value),
                        _ => {}
                    }
                }
            }
        }
        offset = frame_end;
    }

    if tags.artist.is_none() {
        tags.artist = album_artist;
    }
}

pub(crate) fn skip_id3v2_and_read_tags(
    input: &mut dyn AudioMediaSource,
    strip_metadata: bool,
) -> (u64, AudioTags) {
    let mut tags = AudioTags::default();
    let Ok(stream_end) = input.seek(SeekFrom::End(0)) else {
        let _ = input.seek(SeekFrom::Start(0));
        return (0, tags);
    };

    let mut pos = 0u64;
    let mut saw_id3 = false;

    for _ in 0..MAX_ID3_TAGS {
        if stream_end.saturating_sub(pos) < 10 || input.seek(SeekFrom::Start(pos)).is_err() {
            break;
        }
        let mut hdr = [0u8; 10];
        if input.read_exact(&mut hdr).is_err() || &hdr[0..3] != b"ID3" {
            break;
        }
        let major_ver = hdr[3];
        let rev_ver = hdr[4];
        let flags = hdr[5];
        if major_ver == 0xFF || rev_ver == 0xFF {
            break;
        }
        let Some(tag_size) = decode_synchsafe_u32([hdr[6], hdr[7], hdr[8], hdr[9]]) else {
            break;
        };
        let footer = if (flags & 0x10) != 0 { 10u64 } else { 0u64 };
        let body_end = match pos.checked_add(10).and_then(|v| v.checked_add(tag_size as u64)) {
            Some(v) if v <= stream_end => v,
            _ => break,
        };
        let next_pos = match body_end.checked_add(footer) {
            Some(v) if v <= stream_end => v,
            _ => break,
        };

        if !strip_metadata && (tag_size as usize) <= MAX_ID3_PARSE_BYTES && tag_size > 0 {
            let mut body = vec![0u8; tag_size as usize];
            if input.read_exact(&mut body).is_ok() {
                parse_id3v2_frames(major_ver, flags, &body, &mut tags);
            }
        }

        pos = next_pos;
        saw_id3 = true;
    }

    if saw_id3 && input.seek(SeekFrom::Start(pos)).is_ok() {
        let mut remaining = stream_end.saturating_sub(pos).min(MAX_ID3_ZERO_PADDING_BYTES);
        let mut chunk = [0u8; 4096];
        while remaining > 0 {
            let to_read = (remaining as usize).min(chunk.len());
            let Ok(read) = input.read(&mut chunk[..to_read]) else {
                break;
            };
            if read == 0 {
                break;
            }
            if let Some(non_zero) = chunk[..read].iter().position(|&b| b != 0) {
                pos = pos.saturating_add(non_zero as u64);
                break;
            }
            pos = pos.saturating_add(read as u64);
            remaining -= read as u64;
        }
    }

    let _ = input.seek(SeekFrom::Start(0));
    (pos, tags)
}

pub(crate) fn build_id3v24_tag(tags: &AudioTags) -> Option<Vec<u8>> {
    let entries: &[(&[u8; 4], &Option<String>)] = &[
        (b"TIT2", &tags.title),
        (b"TPE1", &tags.artist),
        (b"TALB", &tags.album),
        (b"TDRC", &tags.year),
        (b"TRCK", &tags.track_number),
        (b"TCON", &tags.genre),
    ];

    let mut body = Vec::new();
    for &(id, value) in entries {
        let Some(text) = value.as_deref() else {
            continue;
        };
        if text.is_empty() {
            continue;
        }
        let text_bytes = text.as_bytes();
        let clipped_len = text_bytes.len().min(MAX_ID3_FRAME_BYTES.saturating_sub(1));
        let frame_len = 1usize.saturating_add(clipped_len);
        let Ok(frame_len_u32) = u32::try_from(frame_len) else {
            continue;
        };
        body.extend_from_slice(id);
        // ID3v2.4 requires synchsafe 4-byte frame sizes.
        body.extend_from_slice(&encode_synchsafe_u32(frame_len_u32));
        body.extend_from_slice(&[0u8, 0u8]); // frame flags
        body.push(0x03); // UTF-8 encoding
        body.extend_from_slice(&text_bytes[..clipped_len]);
    }

    if body.is_empty() {
        return None;
    }
    let body_len_u32 = u32::try_from(body.len()).ok()?;
    let mut out = Vec::with_capacity(10 + body.len());
    out.extend_from_slice(b"ID3");
    out.extend_from_slice(&[4u8, 0u8, 0u8]); // ID3v2.4.0, no flags
    out.extend_from_slice(&encode_synchsafe_u32(body_len_u32));
    out.extend_from_slice(&body);
    Some(out)
}

fn find_audio_end_stripping_trailers(
    input: &mut dyn AudioMediaSource,
    payload_pos: u64,
    stream_end: u64,
) -> u64 {
    let mut end = stream_end;

    if end.saturating_sub(payload_pos) >= ID3V1_TAG_BYTES
        && input.seek(SeekFrom::Start(end - ID3V1_TAG_BYTES)).is_ok()
    {
        let mut magic = [0u8; 3];
        if input.read_exact(&mut magic).is_ok() && &magic == b"TAG" {
            end -= ID3V1_TAG_BYTES;
        }
    }

    if end.saturating_sub(payload_pos) >= APE_FOOTER_BYTES
        && input.seek(SeekFrom::Start(end - APE_FOOTER_BYTES)).is_ok()
    {
        let mut footer = [0u8; 32];
        if input.read_exact(&mut footer).is_ok() && &footer[0..8] == b"APETAGEX" {
            let version = u32::from_le_bytes([footer[8], footer[9], footer[10], footer[11]]);
            let tag_size = u32::from_le_bytes([footer[12], footer[13], footer[14], footer[15]]) as u64;
            let flags = u32::from_le_bytes([footer[20], footer[21], footer[22], footer[23]]);
            let header_bytes = if (flags & (1 << 31)) != 0 { 32u64 } else { 0u64 };
            let total_ape = tag_size.saturating_add(header_bytes);
            if (version == 1000 || version == 2000) && total_ape <= end.saturating_sub(payload_pos) {
                end -= total_ape;
            }
        }
    }

    end
}

fn is_xing_or_info_frame(frame: &[u8]) -> bool {
    if frame.len() < 40 || frame[0] != 0xFF || (frame[1] & 0xE0) != 0xE0 {
        return false;
    }
    let version = (frame[1] >> 3) & 0x03;
    let crc = (frame[1] & 0x01) == 0;
    let channel_mode = (frame[3] >> 6) & 0x03;
    let channels = if channel_mode == 0b11 { 1 } else { 2 };
    let side_info = match (version, channels) {
        (0b11, 1) => 17,
        (0b11, _) => 32,
        (_, 1) => 9,
        (_, _) => 17,
    };
    let offset = 4 + if crc { 2 } else { 0 } + side_info;
    frame
        .get(offset..offset + 4)
        .is_some_and(|tag| tag == b"Xing" || tag == b"Info")
        || frame.get(36..40).is_some_and(|tag| tag == b"VBRI")
}

struct RustyMp3DecodeStream {
    input: Box<dyn AudioMediaSource>,
    decoder: RustyMp3Decoder,
    bytes_remaining: u64,
    read_buf: Vec<u8>,
    info: AudioStreamInfo,
    tags: AudioTags,
    pending_samples: Vec<f32>,
    pending_offset: usize,
    decoded_any_frame: bool,
    consecutive_errors: usize,
    saw_first_frame: bool,
    input_eof: bool,
    decoder_eof: bool,
}

impl RustyMp3DecodeStream {
    fn open(
        mut input: Box<dyn AudioMediaSource>,
        payload_pos: u64,
        tags: AudioTags,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        let stream_end = input.seek(SeekFrom::End(0))?;
        let audio_end = find_audio_end_stripping_trailers(input.as_mut(), payload_pos, stream_end);
        let bytes_remaining = audio_end.saturating_sub(payload_pos);
        input.seek(SeekFrom::Start(payload_pos))?;

        let mut stream = Self {
            input,
            decoder: RustyMp3Decoder::new(),
            bytes_remaining,
            read_buf: vec![0u8; STREAM_COPY_CHUNK_BYTES],
            info: AudioStreamInfo {
                source_format: AudioFormat::Mp3,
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
            saw_first_frame: false,
            input_eof: bytes_remaining == 0,
            decoder_eof: false,
        };

        if stream.input_eof {
            return Err(ToolkitError::MalformedAudio {
                format: AudioFormat::Mp3,
                reason: "MP3 file contains no audio data.".to_string(),
            });
        }

        // Prime the first real audio frame so stream_info() has accurate rate & channels.
        if !stream.fill_next_frame(ctx)? || stream.info.sample_rate_hz == 0 || stream.info.channels == 0 {
            return Err(ToolkitError::MalformedAudio {
                format: AudioFormat::Mp3,
                reason: "Could not decode any valid MPEG audio frame.".to_string(),
            });
        }

        Ok(Box::new(stream))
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

    fn fill_next_frame(&mut self, ctx: &AudioConversionContext<'_>) -> ToolkitResult<bool> {
        loop {
            ctx.cancel.check()?;
            match self.decoder.next_frame() {
                Ok(frame) => {
                    self.consecutive_errors = 0;
                    if frame.channels == 0 || frame.sample_rate == 0 || frame.samples.is_empty() {
                        continue;
                    }
                    if !self.saw_first_frame {
                        self.saw_first_frame = true;
                        let Ok(ch) = u8::try_from(frame.channels) else {
                            return Err(ToolkitError::MalformedAudio {
                                format: AudioFormat::Mp3,
                                reason: format!("Invalid channel count: {}.", frame.channels),
                            });
                        };
                        self.info.sample_rate_hz = frame.sample_rate;
                        self.info.channels = ch;
                    }
                    self.decoded_any_frame = true;
                    self.pending_samples.clear();
                    self.pending_offset = 0;
                    self.pending_samples
                        .extend(frame.samples.into_iter().map(sanitize_finite));
                    return Ok(true);
                }
                Err(Mp3Error::Again) => {
                    if self.input_eof {
                        self.decoder.flush();
                        continue;
                    }
                    let to_read = self.bytes_remaining.min(self.read_buf.len() as u64) as usize;
                    if to_read == 0 {
                        self.input_eof = true;
                        self.decoder.flush();
                        continue;
                    }
                    let read = self.input.read(&mut self.read_buf[..to_read])?;
                    if read == 0 {
                        self.input_eof = true;
                        self.decoder.flush();
                        continue;
                    }
                    self.bytes_remaining -= read as u64;
                    let slice = &self.read_buf[..read];
                    if !self.saw_first_frame && is_xing_or_info_frame(slice) {
                        // RustyMp3Decoder skips Xing/Info automatically when synced.
                    }
                    self.decoder.push(slice);
                }
                Err(Mp3Error::Eof) => {
                    self.decoder_eof = true;
                    return Ok(false);
                }
                Err(err) => {
                    self.consecutive_errors += 1;
                    if !self.decoded_any_frame
                        || self.consecutive_errors > MAX_CONSECUTIVE_DECODE_ERRORS
                    {
                        return Err(ToolkitError::MalformedAudio {
                            format: AudioFormat::Mp3,
                            reason: err.to_string(),
                        });
                    }
                }
            }
        }
    }
}

impl AudioDecodeStream for RustyMp3DecodeStream {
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
        if self.decoder_eof {
            return Ok(None);
        }
        while self.fill_next_frame(ctx)? {
            if let Some(chunk) = self.drain_pending(ctx.limits.max_chunk_frames) {
                return Ok(Some(chunk));
            }
        }
        Ok(None)
    }
}

impl AudioDecoder for Mp3Decoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Mp3
    }

    fn open(
        &self,
        mut input: Box<dyn AudioMediaSource>,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        ctx.cancel.check()?;
        let (payload_pos, fallback_tags) =
            skip_id3v2_and_read_tags(input.as_mut(), ctx.options.strip_metadata);

        // Peek MPEG layer bits at payload_pos to route Layer I/II to rusty_mp3.
        let mut layer = 0u8;
        if input.seek(SeekFrom::Start(payload_pos)).is_ok() {
            let mut hdr = [0u8; 4];
            if input.read_exact(&mut hdr).is_ok() && hdr[0] == 0xFF && (hdr[1] & 0xE0) == 0xE0 {
                layer = (hdr[1] >> 1) & 0x03;
            }
        }
        let _ = input.seek(SeekFrom::Start(0));

        if layer == 0b11 || layer == 0b10 {
            return RustyMp3DecodeStream::open(input, payload_pos, fallback_tags, ctx);
        }

        open_symphonia_stream(AudioFormat::Mp3, input, fallback_tags, ctx)
    }
}

struct ContainerMpegDecodeStream {
    source_format: AudioFormat,
    format_reader: Box<dyn FormatReader>,
    track_id: u32,
    decoder: RustyMp3Decoder,
    codec_params: CodecParameters,
    info: AudioStreamInfo,
    tags: AudioTags,
    pending_samples: Vec<f32>,
    pending_offset: usize,
    decoded_any_frame: bool,
    consecutive_errors: usize,
    saw_first_frame: bool,
    input_eof: bool,
    decoder_eof: bool,
}

impl ContainerMpegDecodeStream {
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

    fn fill_next_frame(&mut self, ctx: &AudioConversionContext<'_>) -> ToolkitResult<bool> {
        loop {
            ctx.cancel.check()?;
            match self.decoder.next_frame() {
                Ok(frame) => {
                    self.consecutive_errors = 0;
                    if frame.channels == 0 || frame.sample_rate == 0 || frame.samples.is_empty() {
                        continue;
                    }
                    if !self.saw_first_frame {
                        self.saw_first_frame = true;
                        let Ok(ch) = u8::try_from(frame.channels) else {
                            return Err(ToolkitError::MalformedAudio {
                                format: self.source_format,
                                reason: format!("Invalid channel count: {}.", frame.channels),
                            });
                        };
                        self.info.sample_rate_hz = frame.sample_rate;
                        self.info.channels = ch;
                        self.info.total_frames = estimate_frames_from_time_base(
                            self.codec_params.n_frames,
                            self.codec_params.time_base,
                            frame.sample_rate,
                        );
                    }
                    self.decoded_any_frame = true;
                    self.pending_samples.clear();
                    self.pending_offset = 0;
                    self.pending_samples
                        .extend(frame.samples.into_iter().map(sanitize_finite));
                    return Ok(true);
                }
                Err(Mp3Error::Again) => {
                    if self.input_eof {
                        self.decoder.flush();
                        continue;
                    }
                    match self.format_reader.next_packet() {
                        Ok(packet) => {
                            if packet.track_id() == self.track_id && !packet.buf().is_empty() {
                                self.decoder.push(packet.buf());
                            }
                        }
                        Err(SymphoniaError::IoError(err))
                            if err.kind() == ErrorKind::UnexpectedEof =>
                        {
                            self.input_eof = true;
                            self.decoder.flush();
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
                        }
                        Err(err) => {
                            return Err(ToolkitError::MalformedAudio {
                                format: self.source_format,
                                reason: err.to_string(),
                            });
                        }
                    }
                }
                Err(Mp3Error::Eof) => {
                    self.decoder_eof = true;
                    return Ok(false);
                }
                Err(err) => {
                    self.consecutive_errors += 1;
                    if !self.decoded_any_frame
                        || self.consecutive_errors > MAX_CONSECUTIVE_DECODE_ERRORS
                    {
                        return Err(ToolkitError::MalformedAudio {
                            format: self.source_format,
                            reason: format!("MPEG audio decode error: {err}"),
                        });
                    }
                }
            }
        }
    }
}

impl AudioDecodeStream for ContainerMpegDecodeStream {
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
        if self.decoder_eof {
            return Ok(None);
        }
        while self.fill_next_frame(ctx)? {
            if let Some(chunk) = self.drain_pending(ctx.limits.max_chunk_frames) {
                return Ok(Some(chunk));
            }
        }
        Ok(None)
    }
}

pub(crate) fn open_mpeg_packet_stream(
    source_format: AudioFormat,
    format_reader: Box<dyn FormatReader>,
    track_id: u32,
    codec_params: CodecParameters,
    tags: AudioTags,
    ctx: &AudioConversionContext<'_>,
) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
    ctx.cancel.check()?;
    let sample_rate_hz = codec_params.sample_rate.unwrap_or(0);
    let channels = codec_params
        .channels
        .map(|c| c.count())
        .or_else(|| codec_params.channel_layout.map(|l| l.into_channels().count()))
        .and_then(|count| u8::try_from(count).ok())
        .unwrap_or(0);
    let total_frames = estimate_frames_from_time_base(
        codec_params.n_frames,
        codec_params.time_base,
        sample_rate_hz,
    );

    let mut stream = ContainerMpegDecodeStream {
        source_format,
        format_reader,
        track_id,
        decoder: RustyMp3Decoder::new(),
        codec_params,
        info: AudioStreamInfo {
            source_format,
            sample_rate_hz,
            channels,
            total_frames,
            bits_per_sample: None,
        },
        tags,
        pending_samples: Vec::new(),
        pending_offset: 0,
        decoded_any_frame: false,
        consecutive_errors: 0,
        saw_first_frame: false,
        input_eof: false,
        decoder_eof: false,
    };

    if !stream.fill_next_frame(ctx)?
        || stream.info.sample_rate_hz == 0
        || stream.info.channels == 0
    {
        return Err(ToolkitError::MalformedAudio {
            format: source_format,
            reason: "Could not decode any valid MPEG audio frame from container.".to_string(),
        });
    }

    Ok(Box::new(stream))
}

fn nearest_rate(target: u32, candidates: &[u32]) -> u32 {
    candidates
        .iter()
        .copied()
        .min_by_key(|&r| r.abs_diff(target))
        .unwrap_or(44_100)
}

fn negotiate_mp3_rate(rate: u32) -> u32 {
    if rate >= 28_000 {
        nearest_rate(rate, &MPEG1_SAMPLE_RATES)
    } else if rate >= 14_000 {
        nearest_rate(rate, &MPEG2_SAMPLE_RATES)
    } else {
        nearest_rate(rate, &MPEG25_SAMPLE_RATES)
    }
}

struct Mp3EncodeStream<'w> {
    encoder: Option<RustyMp3Encoder>,
    writer: Option<BufWriter<File>>,
    _staged_path: PathBuf,
    _guard: StagingFileGuard,
    output: &'w mut dyn Write,
    spec: AudioEncodeSpec,
    id3_tag: Option<Vec<u8>>,
    frames_written: u64,
    first_packet_len: Option<usize>,
}

impl Mp3EncodeStream<'_> {
    fn drain_ready_packets(&mut self, ctx: &AudioConversionContext<'_>) -> ToolkitResult<()> {
        let Some(encoder) = self.encoder.as_mut() else {
            return Ok(());
        };
        let Some(writer) = self.writer.as_mut() else {
            return Ok(());
        };
        loop {
            ctx.cancel.check()?;
            match encoder.next_packet() {
                Ok(packet) => {
                    if self.first_packet_len.is_none() {
                        self.first_packet_len = Some(packet.len());
                    }
                    writer.write_all(&packet)?;
                }
                Err(Mp3Error::Again) | Err(Mp3Error::Eof) => break,
                Err(err) => {
                    return Err(ToolkitError::MalformedAudio {
                        format: AudioFormat::Mp3,
                        reason: format!("MP3 encode error: {err}"),
                    });
                }
            }
        }
        Ok(())
    }
}

impl AudioEncodeStream for Mp3EncodeStream<'_> {
    fn write_chunk(
        &mut self,
        chunk: &PcmChunk,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if chunk.is_empty() {
            return Ok(());
        }

        let encoder = self.encoder.as_mut().ok_or_else(|| {
            ToolkitError::MalformedAudio {
                format: AudioFormat::Mp3,
                reason: "MP3 encoder stream is already closed.".to_string(),
            }
        })?;
        encoder
            .push_pcm_f32(
                chunk.interleaved(),
                self.spec.channels as u16,
                self.spec.sample_rate_hz,
            )
            .map_err(|err| ToolkitError::MalformedAudio {
                format: AudioFormat::Mp3,
                reason: format!("MP3 encode failed: {err}"),
            })?;
        self.frames_written = self.frames_written.saturating_add(chunk.frames() as u64);
        self.drain_ready_packets(ctx)?;
        Ok(())
    }

    fn finish(mut self: Box<Self>, ctx: &AudioConversionContext<'_>) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        let mut encoder = self.encoder.take().ok_or_else(|| {
            ToolkitError::MalformedAudio {
                format: AudioFormat::Mp3,
                reason: "MP3 encoder stream is already closed.".to_string(),
            }
        })?;
        let mut writer = self.writer.take().ok_or_else(|| {
            ToolkitError::MalformedAudio {
                format: AudioFormat::Mp3,
                reason: "MP3 staging writer is already closed.".to_string(),
            }
        })?;

        if self.frames_written == 0 {
            let spf = if self.spec.sample_rate_hz >= 32_000 {
                1_152usize
            } else {
                576usize
            };
            let silence = vec![0.0f32; spf * (self.spec.channels as usize)];
            encoder
                .push_pcm_f32(
                    &silence,
                    self.spec.channels as u16,
                    self.spec.sample_rate_hz,
                )
                .map_err(|err| ToolkitError::MalformedAudio {
                    format: AudioFormat::Mp3,
                    reason: format!("MP3 silent frame encode failed: {err}"),
                })?;
        }

        encoder.finish();
        loop {
            ctx.cancel.check()?;
            match encoder.next_packet() {
                Ok(packet) => {
                    if self.first_packet_len.is_none() {
                        self.first_packet_len = Some(packet.len());
                    }
                    writer.write_all(&packet)?;
                }
                Err(Mp3Error::Eof) => break,
                Err(Mp3Error::Again) => break,
                Err(err) => {
                    return Err(ToolkitError::MalformedAudio {
                        format: AudioFormat::Mp3,
                        reason: format!("MP3 finalize failed: {err}"),
                    });
                }
            }
        }
        writer.flush()?;

        let mut file = writer
            .into_inner()
            .map_err(|err| ToolkitError::Io(err.into_error()))?;

        // Overwrite placeholder packet 0 with completed gapless Info/Xing LAME tag frame.
        if let Some(tag_frame) = encoder.lame_tag_frame() {
            if self.first_packet_len == Some(tag_frame.len()) {
                file.seek(SeekFrom::Start(0))?;
                file.write_all(tag_frame)?;
                file.flush()?;
            }
        }

        if let Some(id3) = self.id3_tag.take() {
            self.output.write_all(&id3)?;
        }

        file.seek(SeekFrom::Start(0))?;
        stream_copy_with_cancel(&mut file, self.output, ctx.cancel)?;
        self.output.flush()?;
        Ok(())
    }
}

impl AudioEncoder for Mp3Encoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Mp3
    }

    fn negotiate_spec(
        &self,
        source_info: &AudioStreamInfo,
        options: &AudioConversionOptions,
    ) -> AudioEncodeSpec {
        let requested_rate = options.sample_rate_hz.unwrap_or(source_info.sample_rate_hz);
        let sample_rate_hz = negotiate_mp3_rate(requested_rate);
        let channels = match options.channels {
            AudioChannelMode::Mono => 1,
            AudioChannelMode::Stereo => 2,
            AudioChannelMode::Auto => source_info.channels.clamp(1, 2),
        };
        let requested_kbps = options.clamped_bitrate_kbps() as u32;
        let version = encoder_header(sample_rate_hz, channels as u16, requested_kbps)
            .map(|h| h.version)
            .unwrap_or(rusty_mp3::header::MpegVersion::V1);
        let bitrate_kbps = snap_bitrate(version, requested_kbps) as u16;

        AudioEncodeSpec {
            sample_rate_hz,
            source_sample_rate_hz: source_info.sample_rate_hz,
            channels,
            bit_depth: AudioBitDepth::Bit16,
            bitrate_kbps,
            dither: false,
        }
    }

    fn open<'w>(
        &self,
        spec: AudioEncodeSpec,
        tags: &AudioTags,
        output: &'w mut dyn Write,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioEncodeStream + 'w>> {
        let encoder = RustyMp3Encoder::new(Mp3EncoderConfig {
            bitrate_kbps: spec.bitrate_kbps as u32,
            vbr_quality: None,
        });

        let id3_tag = if ctx.options.strip_metadata || tags.is_empty() {
            None
        } else {
            build_id3v24_tag(tags)
        };

        let staged_path = ctx
            .staging_dir
            .file_path(&format!("mp3-stage-{}.mp3", next_audio_stage_seq()));
        let file = OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .open(&staged_path)?;
        let guard = StagingFileGuard {
            path: staged_path.clone(),
        };
        let writer = BufWriter::with_capacity(STREAM_COPY_CHUNK_BYTES, file);

        Ok(Box::new(Mp3EncodeStream {
            encoder: Some(encoder),
            writer: Some(writer),
            _staged_path: staged_path,
            _guard: guard,
            output,
            spec,
            id3_tag,
            frames_written: 0,
            first_packet_len: None,
        }))
    }
}
