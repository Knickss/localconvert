use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::PathBuf;

use ogg::reading::PacketReader;
use ogg::writing::{PacketWriteEndInfo, PacketWriter};
use rusty_opus::multistream::{ChannelLayout, OpusMSDecoder};
use rusty_opus::{Application, OpusDecoder as RustyOpusDecoder, OpusEncoder as RustyOpusEncoder};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatReader;

use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::AudioFormat;

use super::dsp::sanitize_finite;
use super::mp3::skip_id3v2_and_read_tags;
use super::{
    next_audio_stage_seq, stream_copy_with_cancel, AudioBitDepth, AudioChannelMode,
    AudioConversionContext, AudioConversionOptions, AudioDecodeStream, AudioDecoder,
    AudioEncodeSpec, AudioEncodeStream, AudioEncoder, AudioMediaSource, AudioStreamInfo,
    AudioTags, PcmChunk, StagingFileGuard, STREAM_COPY_CHUNK_BYTES,
};

const OPUS_SAMPLE_RATE_HZ: u32 = 48_000;
const OPUS_FRAME_FRAMES: usize = 960; // 20 ms at 48 kHz
const OPUS_MAX_PACKET_FRAMES: usize = 5_760; // 120 ms at 48 kHz
const OPUS_MAX_PACKET_BYTES: usize = 4_000;
const OPUS_PRE_SKIP: u16 = 312;
const OPUS_STREAM_SERIAL: u32 = 0x4C43_4F50; // "LCOP"
const MAX_OGG_TAIL_PROBE_BYTES: u64 = 64 * 1024;
const MAX_VORBIS_COMMENTS: usize = 1_024;
const MAX_VORBIS_COMMENT_LEN: usize = 64 * 1024;
const MAX_CONSECUTIVE_DECODE_ERRORS: usize = 16;

pub struct OpusDecoder;
pub struct OpusEncoder;

#[derive(Debug, Clone)]
pub(crate) struct OpusHeadInfo {
    pub(crate) channels: u8,
    pub(crate) pre_skip: u16,
    #[allow(dead_code)]
    pub(crate) input_sample_rate: u32,
    pub(crate) output_gain_q78: i16,
    pub(crate) mapping_family: u8,
    pub(crate) raw_head: Vec<u8>,
}

pub(crate) fn parse_opus_head(packet: &[u8], format: AudioFormat) -> ToolkitResult<OpusHeadInfo> {
    if packet.len() < 19 || &packet[0..8] != b"OpusHead" {
        return Err(ToolkitError::MalformedAudio {
            format,
            reason: "Missing or truncated OpusHead header packet.".to_string(),
        });
    }
    if (packet[8] & 0xF0) != 0 {
        return Err(ToolkitError::UnsupportedAudioCodec {
            format,
            codec: format!("OpusHead version {}", packet[8]),
        });
    }
    let channels = packet[9];
    if channels == 0 {
        return Err(ToolkitError::MalformedAudio {
            format,
            reason: "OpusHead declares zero channels.".to_string(),
        });
    }
    let pre_skip = u16::from_le_bytes([packet[10], packet[11]]);
    let input_sample_rate = u32::from_le_bytes([packet[12], packet[13], packet[14], packet[15]]);
    let output_gain_q78 = i16::from_le_bytes([packet[16], packet[17]]);
    let mapping_family = packet[18];

    match mapping_family {
        0 => {
            if channels > 2 {
                return Err(ToolkitError::MalformedAudio {
                    format,
                    reason: format!("Opus mapping family 0 only supports 1-2 channels (got {channels})."),
                });
            }
        }
        1 | 255 => {
            if mapping_family == 1 && channels > 8 {
                return Err(ToolkitError::MalformedAudio {
                    format,
                    reason: format!("Opus mapping family 1 only supports 1-8 channels (got {channels})."),
                });
            }
            let min_len = 21usize.saturating_add(channels as usize);
            if packet.len() < min_len {
                return Err(ToolkitError::MalformedAudio {
                    format,
                    reason: "OpusHead channel mapping table is truncated.".to_string(),
                });
            }
            let stream_count = packet[19] as usize;
            let coupled_count = packet[20] as usize;
            if stream_count == 0 || coupled_count > stream_count {
                return Err(ToolkitError::MalformedAudio {
                    format,
                    reason: "OpusHead stream/coupled counts are invalid.".to_string(),
                });
            }
            let decoded = stream_count.saturating_add(coupled_count);
            if packet[21..min_len]
                .iter()
                .any(|&m| m != 255 && (m as usize) >= decoded)
            {
                return Err(ToolkitError::MalformedAudio {
                    format,
                    reason: "OpusHead channel mapping entry out of range.".to_string(),
                });
            }
        }
        other => {
            return Err(ToolkitError::UnsupportedAudioCodec {
                format,
                codec: format!("Opus mapping family {other}"),
            });
        }
    }

    Ok(OpusHeadInfo {
        channels,
        pre_skip,
        input_sample_rate,
        output_gain_q78,
        mapping_family,
        raw_head: packet.to_vec(),
    })
}

pub(crate) fn parse_isobmff_opus_head(
    packet: &[u8],
    format: AudioFormat,
) -> ToolkitResult<OpusHeadInfo> {
    if packet.len() < 19 || &packet[0..8] != b"OpusHead" {
        return Err(ToolkitError::MalformedAudio {
            format,
            reason: "Missing or truncated ISOBMFF Opus dOps configuration.".to_string(),
        });
    }
    if packet[8] != 0 {
        return parse_opus_head(packet, format);
    }

    let channels = packet[9];
    if channels == 0 {
        return Err(ToolkitError::MalformedAudio {
            format,
            reason: "Opus dOps declares zero channels.".to_string(),
        });
    }
    let pre_skip = u16::from_be_bytes([packet[10], packet[11]]);
    let input_sample_rate = u32::from_be_bytes([packet[12], packet[13], packet[14], packet[15]]);
    let output_gain_q78 = i16::from_be_bytes([packet[16], packet[17]]);
    let mapping_family = packet[18];

    match mapping_family {
        0 => {
            if channels > 2 {
                return Err(ToolkitError::MalformedAudio {
                    format,
                    reason: format!(
                        "Opus mapping family 0 only supports 1-2 channels (got {channels})."
                    ),
                });
            }
        }
        1 | 255 => {
            if mapping_family == 1 && channels > 8 {
                return Err(ToolkitError::MalformedAudio {
                    format,
                    reason: format!(
                        "Opus mapping family 1 only supports 1-8 channels (got {channels})."
                    ),
                });
            }
            let min_len = 21usize.saturating_add(channels as usize);
            if packet.len() < min_len {
                return Err(ToolkitError::MalformedAudio {
                    format,
                    reason: "Opus dOps channel mapping table is truncated.".to_string(),
                });
            }
            let stream_count = packet[19] as usize;
            let coupled_count = packet[20] as usize;
            if stream_count == 0 || coupled_count > stream_count {
                return Err(ToolkitError::MalformedAudio {
                    format,
                    reason: "Opus dOps stream/coupled counts are invalid.".to_string(),
                });
            }
            let decoded = stream_count.saturating_add(coupled_count);
            if packet[21..min_len]
                .iter()
                .any(|&m| m != 255 && (m as usize) >= decoded)
            {
                return Err(ToolkitError::MalformedAudio {
                    format,
                    reason: "Opus dOps channel mapping entry out of range.".to_string(),
                });
            }
        }
        other => {
            return Err(ToolkitError::UnsupportedAudioCodec {
                format,
                codec: format!("Opus mapping family {other}"),
            });
        }
    }

    // Normalize big-endian ISO BMFF dOps into RFC 7845 little-endian OpusHead v1.
    let mut raw_head = Vec::with_capacity(packet.len());
    raw_head.extend_from_slice(b"OpusHead");
    raw_head.push(1);
    raw_head.push(channels);
    raw_head.extend_from_slice(&pre_skip.to_le_bytes());
    raw_head.extend_from_slice(&input_sample_rate.to_le_bytes());
    raw_head.extend_from_slice(&output_gain_q78.to_le_bytes());
    raw_head.push(mapping_family);
    raw_head.extend_from_slice(&packet[19..]);

    Ok(OpusHeadInfo {
        channels,
        pre_skip,
        input_sample_rate,
        output_gain_q78,
        mapping_family,
        raw_head,
    })
}

pub(crate) fn parse_vorbis_comment_payload(payload: &[u8], strip_metadata: bool) -> AudioTags {
    let mut tags = AudioTags::default();
    if strip_metadata || payload.len() < 8 {
        return tags;
    }

    let vendor_len =
        u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
    let Some(count_off) = 4usize.checked_add(vendor_len) else {
        return tags;
    };
    let Some(count_end) = count_off.checked_add(4) else {
        return tags;
    };
    let Some(count_bytes) = payload.get(count_off..count_end) else {
        return tags;
    };
    let comment_count =
        (u32::from_le_bytes([count_bytes[0], count_bytes[1], count_bytes[2], count_bytes[3]])
            as usize)
            .min(MAX_VORBIS_COMMENTS);

    let mut pos = count_off.saturating_add(4);
    let mut album_artist: Option<String> = None;
    let mut performer: Option<String> = None;
    let mut year_fallback: Option<String> = None;

    for _ in 0..comment_count {
        let Some(len_end) = pos.checked_add(4) else {
            break;
        };
        let Some(len_bytes) = payload.get(pos..len_end) else {
            break;
        };
        let entry_len =
            u32::from_le_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]) as usize;
        pos = match pos.checked_add(4) {
            Some(v) => v,
            None => break,
        };
        let entry_end = match pos.checked_add(entry_len) {
            Some(v) if v <= payload.len() => v,
            _ => break,
        };
        if entry_len <= MAX_VORBIS_COMMENT_LEN {
            if let Ok(entry) = std::str::from_utf8(&payload[pos..entry_end]) {
                if let Some((key, val)) = entry.split_once('=') {
                    let trimmed = val.trim_matches(|ch: char| ch == '\0' || ch.is_whitespace());
                    if !trimmed.is_empty() {
                        match key.to_ascii_uppercase().as_str() {
                            "TITLE" if tags.title.is_none() => tags.title = Some(trimmed.to_string()),
                            "ARTIST" if tags.artist.is_none() => tags.artist = Some(trimmed.to_string()),
                            "ALBUMARTIST" if album_artist.is_none() => {
                                album_artist = Some(trimmed.to_string())
                            }
                            "PERFORMER" if performer.is_none() => {
                                performer = Some(trimmed.to_string())
                            }
                            "ALBUM" if tags.album.is_none() => tags.album = Some(trimmed.to_string()),
                            "DATE" if tags.year.is_none() => tags.year = Some(trimmed.to_string()),
                            "YEAR" if year_fallback.is_none() => {
                                year_fallback = Some(trimmed.to_string())
                            }
                            "TRACKNUMBER" if tags.track_number.is_none() => {
                                tags.track_number = Some(trimmed.to_string())
                            }
                            "GENRE" if tags.genre.is_none() => tags.genre = Some(trimmed.to_string()),
                            _ => {}
                        }
                    }
                }
            }
        }
        pos = entry_end;
    }

    if tags.artist.is_none() {
        tags.artist = album_artist.or(performer);
    }
    if tags.year.is_none() {
        tags.year = year_fallback;
    }
    tags
}

pub(crate) fn build_vorbis_comment_payload(tags: &AudioTags, strip_metadata: bool) -> Vec<u8> {
    let mut payload = Vec::new();
    // Empty vendor string (little-endian length 0).
    payload.extend_from_slice(&0u32.to_le_bytes());

    if strip_metadata || tags.is_empty() {
        payload.extend_from_slice(&0u32.to_le_bytes());
        return payload;
    }

    let entries: &[(&str, &Option<String>)] = &[
        ("TITLE", &tags.title),
        ("ARTIST", &tags.artist),
        ("ALBUM", &tags.album),
        ("DATE", &tags.year),
        ("TRACKNUMBER", &tags.track_number),
        ("GENRE", &tags.genre),
    ];

    let comments: Vec<String> = entries
        .iter()
        .filter_map(|&(key, value)| {
            value
                .as_deref()
                .filter(|v| !v.is_empty())
                .map(|v| format!("{key}={v}"))
        })
        .collect();

    payload.extend_from_slice(&(comments.len() as u32).to_le_bytes());
    for comment in comments {
        let bytes = comment.as_bytes();
        let clipped_len = bytes.len().min(MAX_VORBIS_COMMENT_LEN);
        payload.extend_from_slice(&(clipped_len as u32).to_le_bytes());
        payload.extend_from_slice(&bytes[..clipped_len]);
    }

    payload
}

pub(crate) enum RawOpusPacketDecoder {
    Single(Box<RustyOpusDecoder>),
    Multi(OpusMSDecoder),
}

impl RawOpusPacketDecoder {
    pub(crate) fn from_head(head: &OpusHeadInfo, format: AudioFormat) -> ToolkitResult<Self> {
        if head.mapping_family == 0 {
            let dec = RustyOpusDecoder::new(OPUS_SAMPLE_RATE_HZ as i32, head.channels as usize)
                .map_err(|err| ToolkitError::MalformedAudio {
                    format,
                    reason: format!("Failed to initialize Opus decoder: {err}"),
                })?;
            Ok(Self::Single(Box::new(dec)))
        } else {
            let layout = ChannelLayout::from_opus_head(&head.raw_head).map_err(|err| {
                ToolkitError::MalformedAudio {
                    format,
                    reason: format!("Invalid Opus channel layout: {err}"),
                }
            })?;
            let dec = OpusMSDecoder::with_layout(OPUS_SAMPLE_RATE_HZ as i32, layout).map_err(
                |err| ToolkitError::MalformedAudio {
                    format,
                    reason: format!("Failed to initialize Opus multistream decoder: {err}"),
                },
            )?;
            Ok(Self::Multi(dec))
        }
    }

    pub(crate) fn decode_into(
        &mut self,
        packet: &[u8],
        out: &mut [f32],
    ) -> Result<usize, rusty_opus::Error> {
        match self {
            Self::Single(dec) => dec.decode(packet, OPUS_MAX_PACKET_FRAMES, out),
            Self::Multi(dec) => dec.decode(packet, OPUS_MAX_PACKET_FRAMES, out),
        }
    }
}

pub(crate) fn remap_vorbis_surround_to_itu(samples: &mut [f32], channels: usize) {
    // Remap RFC 7845 mapping family 1 Vorbis order to ITU/WAVE order in place.
    match channels {
        3 => {
            // [FL, C, FR] -> [FL, FR, C]
            for frame in samples.as_chunks_mut::<3>().0 {
                frame.swap(1, 2);
            }
        }
        5 => {
            // [FL, C, FR, RL, RR] -> [FL, FR, C, RL, RR]
            for frame in samples.as_chunks_mut::<5>().0 {
                frame.swap(1, 2);
            }
        }
        6 => {
            // [FL, C, FR, RL, RR, LFE] -> [FL, FR, C, LFE, RL, RR]
            for frame in samples.as_chunks_mut::<6>().0 {
                let (fl, c, fr, rl, rr, lfe) = (
                    frame[0], frame[1], frame[2], frame[3], frame[4], frame[5],
                );
                frame[0] = fl;
                frame[1] = fr;
                frame[2] = c;
                frame[3] = lfe;
                frame[4] = rl;
                frame[5] = rr;
            }
        }
        7 => {
            // [FL, C, FR, SL, SR, RC, LFE] -> [FL, FR, C, LFE, RC, SL, SR]
            for frame in samples.as_chunks_mut::<7>().0 {
                let (fl, c, fr, sl, sr, rc, lfe) = (
                    frame[0], frame[1], frame[2], frame[3], frame[4], frame[5], frame[6],
                );
                frame[0] = fl;
                frame[1] = fr;
                frame[2] = c;
                frame[3] = lfe;
                frame[4] = rc;
                frame[5] = sl;
                frame[6] = sr;
            }
        }
        8 => {
            // [FL, C, FR, SL, SR, RL, RR, LFE] -> [FL, FR, C, LFE, RL, RR, SL, SR]
            for frame in samples.as_chunks_mut::<8>().0 {
                let (fl, c, fr, sl, sr, rl, rr, lfe) = (
                    frame[0], frame[1], frame[2], frame[3], frame[4], frame[5], frame[6], frame[7],
                );
                frame[0] = fl;
                frame[1] = fr;
                frame[2] = c;
                frame[3] = lfe;
                frame[4] = rl;
                frame[5] = rr;
                frame[6] = sl;
                frame[7] = sr;
            }
        }
        _ => {}
    }
}

fn find_last_ogg_granulepos(
    input: &mut dyn AudioMediaSource,
    start_pos: u64,
    stream_end: u64,
    expected_serial: Option<u32>,
) -> Option<u64> {
    let available = stream_end.saturating_sub(start_pos);
    let tail_len = available.min(MAX_OGG_TAIL_PROBE_BYTES);
    let tail_start = stream_end.saturating_sub(tail_len);
    input.seek(SeekFrom::Start(tail_start)).ok()?;

    let mut tail = vec![0u8; tail_len as usize];
    let mut read_total = 0usize;
    while read_total < tail.len() {
        match input.read(&mut tail[read_total..]) {
            Ok(0) => break,
            Ok(n) => read_total += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    tail.truncate(read_total);
    if tail.len() < 27 {
        return None;
    }

    let mut idx = tail.len() - 27;
    loop {
        if &tail[idx..idx + 4] == b"OggS" && tail[idx + 4] == 0 {
            let serial = u32::from_le_bytes([
                tail[idx + 14],
                tail[idx + 15],
                tail[idx + 16],
                tail[idx + 17],
            ]);
            let serial_ok = expected_serial.is_none_or(|exp| exp == serial);
            let page_segments = tail[idx + 26] as usize;
            let header_ok = idx.saturating_add(27).saturating_add(page_segments) <= tail.len();
            if serial_ok && header_ok {
                let granule = u64::from_le_bytes([
                    tail[idx + 6],
                    tail[idx + 7],
                    tail[idx + 8],
                    tail[idx + 9],
                    tail[idx + 10],
                    tail[idx + 11],
                    tail[idx + 12],
                    tail[idx + 13],
                ]);
                if granule != u64::MAX && granule > 0 {
                    return Some(granule);
                }
            }
        }
        if idx == 0 {
            break;
        }
        idx -= 1;
    }

    None
}

struct OggOpusDecodeStream {
    source_format: AudioFormat,
    reader: PacketReader<Box<dyn AudioMediaSource>>,
    stream_serial: u32,
    decoder: RawOpusPacketDecoder,
    mapping_family: u8,
    output_gain: f32,
    remaining_pre_skip: usize,
    decoded_total_48k: u64,
    info: AudioStreamInfo,
    tags: AudioTags,
    decode_scratch: Vec<f32>,
    pending_samples: Vec<f32>,
    pending_offset: usize,
    decoded_any_frame: bool,
    consecutive_errors: usize,
    eof: bool,
}

impl OggOpusDecodeStream {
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

    fn decode_next_packet(&mut self, ctx: &AudioConversionContext<'_>) -> ToolkitResult<bool> {
        loop {
            ctx.cancel.check()?;
            let packet = match self.reader.read_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => {
                    self.eof = true;
                    return Ok(false);
                }
                Err(err) => {
                    self.consecutive_errors += 1;
                    if !self.decoded_any_frame
                        || self.consecutive_errors > MAX_CONSECUTIVE_DECODE_ERRORS
                    {
                        return Err(ToolkitError::MalformedAudio {
                            format: self.source_format,
                            reason: format!("Ogg Opus read error: {err}"),
                        });
                    }
                    self.eof = true;
                    return Ok(false);
                }
            };

            if packet.stream_serial() != self.stream_serial {
                continue;
            }
            let is_eos = packet.last_in_stream();
            let eos_granule = packet.absgp_page();

            if packet.data.is_empty() {
                if is_eos {
                    self.eof = true;
                    return Ok(false);
                }
                continue;
            }

            let decoded_frames = match self.decoder.decode_into(&packet.data, &mut self.decode_scratch) {
                Ok(frames) => frames,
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
                    if is_eos {
                        self.eof = true;
                        return Ok(false);
                    }
                    continue;
                }
            };

            self.decoded_any_frame = true;
            self.consecutive_errors = 0;

            let channels = self.info.channels as usize;
            let mut start_frame = 0usize;
            let mut end_frame = decoded_frames;

            self.decoded_total_48k = self.decoded_total_48k.saturating_add(decoded_frames as u64);

            // RFC 7845 end-trimming against EOS granule position.
            if is_eos && eos_granule != u64::MAX && self.decoded_total_48k > eos_granule {
                let excess = self
                    .decoded_total_48k
                    .saturating_sub(eos_granule)
                    .min(end_frame as u64) as usize;
                end_frame = end_frame.saturating_sub(excess);
            }

            // RFC 7845 pre_skip trimming from the front of the decoded stream.
            if self.remaining_pre_skip > 0 {
                let available = end_frame.saturating_sub(start_frame);
                let skip = self.remaining_pre_skip.min(available);
                start_frame += skip;
                self.remaining_pre_skip -= skip;
            }

            if is_eos {
                self.eof = true;
            }

            if end_frame > start_frame {
                let start_idx = start_frame * channels;
                let end_idx = end_frame * channels;
                let mut slice = self.decode_scratch[start_idx..end_idx].to_vec();
                if self.mapping_family == 1 && channels >= 3 {
                    remap_vorbis_surround_to_itu(&mut slice, channels);
                }
                let gain = self.output_gain;
                if (gain - 1.0).abs() > f32::EPSILON {
                    for sample in &mut slice {
                        *sample = sanitize_finite(*sample * gain);
                    }
                } else {
                    for sample in &mut slice {
                        *sample = sanitize_finite(*sample);
                    }
                }
                self.pending_samples = slice;
                self.pending_offset = 0;
                return Ok(true);
            }

            if is_eos {
                return Ok(false);
            }
        }
    }
}

impl AudioDecodeStream for OggOpusDecodeStream {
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

pub(crate) fn open_ogg_opus_stream(
    source_format: AudioFormat,
    mut input: Box<dyn AudioMediaSource>,
    ctx: &AudioConversionContext<'_>,
) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
    ctx.cancel.check()?;
    let (payload_pos, _) = skip_id3v2_and_read_tags(input.as_mut(), true);
    let stream_end = input.seek(SeekFrom::End(0))?;
    if stream_end <= payload_pos {
        return Err(ToolkitError::MalformedAudio {
            format: source_format,
            reason: "Opus stream is empty.".to_string(),
        });
    }
    input.seek(SeekFrom::Start(payload_pos))?;

    let mut reader = PacketReader::new(input);
    let head_pkt = reader
        .read_packet()
        .map_err(|err| ToolkitError::MalformedAudio {
            format: source_format,
            reason: format!("Failed to read Ogg Opus header page: {err}"),
        })?
        .ok_or_else(|| ToolkitError::MalformedAudio {
            format: source_format,
            reason: "Missing OpusHead packet.".to_string(),
        })?;
    let stream_serial = head_pkt.stream_serial();
    let head = parse_opus_head(&head_pkt.data, source_format)?;

    if head.channels > ctx.limits.max_channels {
        return Err(ToolkitError::MalformedAudio {
            format: source_format,
            reason: format!(
                "Opus channel count ({}) exceeds safety limit ({}).",
                head.channels, ctx.limits.max_channels
            ),
        });
    }

    let tags = loop {
        ctx.cancel.check()?;
        let pkt = reader
            .read_packet()
            .map_err(|err| ToolkitError::MalformedAudio {
                format: source_format,
                reason: format!("Failed to read OpusTags packet: {err}"),
            })?
            .ok_or_else(|| ToolkitError::MalformedAudio {
                format: source_format,
                reason: "Missing required OpusTags header packet.".to_string(),
            })?;
        if pkt.stream_serial() != stream_serial {
            continue;
        }
        if pkt.data.len() < 8 || &pkt.data[0..8] != b"OpusTags" {
            return Err(ToolkitError::MalformedAudio {
                format: source_format,
                reason: "Second Ogg Opus packet is not OpusTags.".to_string(),
            });
        }
        break parse_vorbis_comment_payload(&pkt.data[8..], ctx.options.strip_metadata);
    };

    // Bounded tail scan for total sample count, then restore current reader position.
    let total_frames = {
        let inner = reader.get_mut();
        let saved_pos = inner.stream_position().unwrap_or(payload_pos);
        let last_granule =
            find_last_ogg_granulepos(inner.as_mut(), payload_pos, stream_end, Some(stream_serial));
        let _ = inner.seek(SeekFrom::Start(saved_pos));
        last_granule.map(|g| g.saturating_sub(head.pre_skip as u64))
    };

    let decoder = RawOpusPacketDecoder::from_head(&head, source_format)?;
    let output_gain = if head.output_gain_q78 == 0 {
        1.0
    } else {
        10.0_f32.powf((head.output_gain_q78 as f32) / (256.0 * 20.0))
    };

    Ok(Box::new(OggOpusDecodeStream {
        source_format,
        reader,
        stream_serial,
        decoder,
        mapping_family: head.mapping_family,
        output_gain,
        remaining_pre_skip: head.pre_skip as usize,
        decoded_total_48k: 0,
        info: AudioStreamInfo {
            source_format,
            sample_rate_hz: OPUS_SAMPLE_RATE_HZ,
            channels: head.channels,
            total_frames,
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

pub(crate) struct ContainerOpusConfig {
    pub(crate) is_isobmff_dops: bool,
    pub(crate) codec_delay_samples: Option<u64>,
    pub(crate) total_frames_hint: Option<u64>,
    pub(crate) enforce_frame_limit: bool,
    pub(crate) fallback_channels: u8,
}

struct ContainerOpusDecodeStream {
    source_format: AudioFormat,
    format_reader: Box<dyn FormatReader>,
    track_id: u32,
    decoder: RawOpusPacketDecoder,
    mapping_family: u8,
    output_gain: f32,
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
                Err(SymphoniaError::IoError(err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                    self.eof = true;
                    break;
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
            if packet.buf().is_empty() {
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
                let skip = self.remaining_pre_skip.min(end_frame as u64) as usize;
                start_frame += skip;
                self.remaining_pre_skip -= skip as u64;
            }
            if let Some(limit) = self.target_total_frames {
                let remaining = limit.saturating_sub(self.emitted_frames);
                if remaining == 0 {
                    self.eof = true;
                    break;
                }
                let avail = end_frame.saturating_sub(start_frame) as u64;
                if avail > remaining {
                    end_frame = start_frame + remaining as usize;
                    self.eof = true;
                }
            }
            if end_frame > start_frame {
                let ch = self.info.channels as usize;
                self.emitted_frames = self
                    .emitted_frames
                    .saturating_add((end_frame - start_frame) as u64);
                let mut slice = self.decode_scratch[start_frame * ch..end_frame * ch].to_vec();
                if self.mapping_family == 1 && ch >= 3 {
                    remap_vorbis_surround_to_itu(&mut slice, ch);
                }
                let gain = self.output_gain;
                if (gain - 1.0).abs() > f32::EPSILON {
                    for sample in &mut slice {
                        *sample = sanitize_finite(*sample * gain);
                    }
                } else {
                    for sample in &mut slice {
                        *sample = sanitize_finite(*sample);
                    }
                }
                self.pending_samples = slice;
                self.pending_offset = 0;
                if let Some(chunk) = self.drain_pending(ctx.limits.max_chunk_frames) {
                    return Ok(Some(chunk));
                }
            }
        }
        Ok(None)
    }
}

pub(crate) fn open_container_opus_stream(
    source_format: AudioFormat,
    format_reader: Box<dyn FormatReader>,
    track_id: u32,
    codec_params: CodecParameters,
    tags: AudioTags,
    config: ContainerOpusConfig,
    ctx: &AudioConversionContext<'_>,
) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
    ctx.cancel.check()?;
    let fallback_ch = config.fallback_channels.max(1);
    let head = if let Some(extra) = codec_params.extra_data.as_deref().filter(|b| !b.is_empty()) {
        if config.is_isobmff_dops {
            parse_isobmff_opus_head(extra, source_format)?
        } else if extra.starts_with(b"OpusHead") {
            parse_opus_head(extra, source_format)?
        } else {
            return Err(ToolkitError::MalformedAudio {
                format: source_format,
                reason: "Opus track CodecPrivate does not start with OpusHead.".to_string(),
            });
        }
    } else if fallback_ch <= 2 {
        let pre_skip = codec_params.delay.unwrap_or(0).min(u16::MAX as u32) as u16;
        let input_sample_rate = codec_params.sample_rate.unwrap_or(OPUS_SAMPLE_RATE_HZ);
        let mut raw_head = Vec::with_capacity(19);
        raw_head.extend_from_slice(b"OpusHead");
        raw_head.push(1);
        raw_head.push(fallback_ch);
        raw_head.extend_from_slice(&pre_skip.to_le_bytes());
        raw_head.extend_from_slice(&input_sample_rate.to_le_bytes());
        raw_head.extend_from_slice(&0i16.to_le_bytes());
        raw_head.push(0);
        OpusHeadInfo {
            channels: fallback_ch,
            pre_skip,
            input_sample_rate,
            output_gain_q78: 0,
            mapping_family: 0,
            raw_head,
        }
    } else {
        let layout = ChannelLayout::surround(fallback_ch as usize, 1).map_err(|err| {
            ToolkitError::MalformedAudio {
                format: source_format,
                reason: format!("Unsupported fallback Opus surround channel count ({fallback_ch}): {err}"),
            }
        })?;
        let pre_skip = codec_params.delay.unwrap_or(0).min(u16::MAX as u32) as u16;
        let input_sample_rate = codec_params.sample_rate.unwrap_or(OPUS_SAMPLE_RATE_HZ);
        let mut raw_head = Vec::with_capacity(21 + layout.mapping.len());
        raw_head.extend_from_slice(b"OpusHead");
        raw_head.push(1);
        raw_head.push(fallback_ch);
        raw_head.extend_from_slice(&pre_skip.to_le_bytes());
        raw_head.extend_from_slice(&input_sample_rate.to_le_bytes());
        raw_head.extend_from_slice(&0i16.to_le_bytes());
        raw_head.push(1);
        raw_head.push(layout.nb_streams as u8);
        raw_head.push(layout.nb_coupled_streams as u8);
        raw_head.extend_from_slice(&layout.mapping);
        OpusHeadInfo {
            channels: fallback_ch,
            pre_skip,
            input_sample_rate,
            output_gain_q78: 0,
            mapping_family: 1,
            raw_head,
        }
    };

    if head.channels == 0 || head.channels > ctx.limits.max_channels {
        return Err(ToolkitError::MalformedAudio {
            format: source_format,
            reason: format!(
                "Opus channel count ({}) exceeds safety limit ({}).",
                head.channels, ctx.limits.max_channels
            ),
        });
    }

    let remaining_pre_skip = config
        .codec_delay_samples
        .filter(|&d| d > 0)
        .unwrap_or(head.pre_skip as u64);
    let output_gain = if head.output_gain_q78 == 0 {
        1.0
    } else {
        10.0_f32.powf((head.output_gain_q78 as f32) / (256.0 * 20.0))
    };
    let decoder = RawOpusPacketDecoder::from_head(&head, source_format)?;
    let target_total_frames = config
        .enforce_frame_limit
        .then_some(config.total_frames_hint)
        .flatten()
        .filter(|&n| n > 0);

    Ok(Box::new(ContainerOpusDecodeStream {
        source_format,
        format_reader,
        track_id,
        decoder,
        mapping_family: head.mapping_family,
        output_gain,
        remaining_pre_skip,
        emitted_frames: 0,
        target_total_frames,
        info: AudioStreamInfo {
            source_format,
            sample_rate_hz: OPUS_SAMPLE_RATE_HZ,
            channels: head.channels,
            total_frames: config.total_frames_hint,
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

impl AudioDecoder for OpusDecoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Opus
    }

    fn open(
        &self,
        input: Box<dyn AudioMediaSource>,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        open_ogg_opus_stream(AudioFormat::Opus, input, ctx)
    }
}

struct OpusEncodeStream<'w> {
    encoder: RustyOpusEncoder,
    packet_writer: Option<PacketWriter<'static, BufWriter<File>>>,
    _staged_path: PathBuf,
    _guard: StagingFileGuard,
    output: &'w mut dyn Write,
    channels: usize,
    pending_pcm: Vec<f32>,
    packet_buf: [u8; OPUS_MAX_PACKET_BYTES],
    pending_packet: Option<(Vec<u8>, u64)>,
    total_input_frames: u64,
    encoded_frames: u64,
}

impl OpusEncodeStream<'_> {
    fn emit_block(&mut self, block: &[f32], granule_pos: u64) -> ToolkitResult<()> {
        let len = self
            .encoder
            .encode(block, OPUS_FRAME_FRAMES, &mut self.packet_buf)
            .map_err(|err| ToolkitError::MalformedAudio {
                format: AudioFormat::Opus,
                reason: format!("Opus encode failed: {err}"),
            })?;
        let data = self.packet_buf[..len].to_vec();
        if let Some((prev_data, prev_granule)) = self.pending_packet.replace((data, granule_pos)) {
            let writer = self.packet_writer.as_mut().ok_or_else(|| {
                ToolkitError::MalformedAudio {
                    format: AudioFormat::Opus,
                    reason: "Opus staging writer is already closed.".to_string(),
                }
            })?;
            writer.write_packet(
                prev_data,
                OPUS_STREAM_SERIAL,
                PacketWriteEndInfo::NormalPacket,
                prev_granule,
            )?;
        }
        Ok(())
    }
}

impl AudioEncodeStream for OpusEncodeStream<'_> {
    fn write_chunk(
        &mut self,
        chunk: &PcmChunk,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if chunk.is_empty() {
            return Ok(());
        }

        self.pending_pcm.extend_from_slice(chunk.interleaved());
        self.total_input_frames = self.total_input_frames.saturating_add(chunk.frames() as u64);

        let block_samples = OPUS_FRAME_FRAMES * self.channels;
        while self.pending_pcm.len() >= block_samples {
            ctx.cancel.check()?;
            let block: Vec<f32> = self.pending_pcm.drain(..block_samples).collect();
            self.encoded_frames = self.encoded_frames.saturating_add(OPUS_FRAME_FRAMES as u64);
            self.emit_block(&block, self.encoded_frames)?;
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>, ctx: &AudioConversionContext<'_>) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        let final_granule = self.total_input_frames.saturating_add(OPUS_PRE_SKIP as u64);
        let block_samples = OPUS_FRAME_FRAMES * self.channels;

        if self.total_input_frames == 0 {
            let silence = vec![0.0f32; block_samples];
            self.emit_block(&silence, final_granule)?;
        } else {
            // Append pre_skip zeros so every real sample flushes through encoder lookahead.
            let flush_zeros = (OPUS_PRE_SKIP as usize) * self.channels;
            self.pending_pcm
                .resize(self.pending_pcm.len().saturating_add(flush_zeros), 0.0);

            let remainder = self.pending_pcm.len() % block_samples;
            if remainder != 0 {
                self.pending_pcm
                    .resize(self.pending_pcm.len() + (block_samples - remainder), 0.0);
            }

            while self.pending_pcm.len() >= block_samples {
                ctx.cancel.check()?;
                let block: Vec<f32> = self.pending_pcm.drain(..block_samples).collect();
                self.encoded_frames = self.encoded_frames.saturating_add(OPUS_FRAME_FRAMES as u64);
                let granule = self.encoded_frames.min(final_granule);
                self.emit_block(&block, granule)?;
            }
        }

        let mut packet_writer = self.packet_writer.take().ok_or_else(|| {
            ToolkitError::MalformedAudio {
                format: AudioFormat::Opus,
                reason: "Opus staging writer is already closed.".to_string(),
            }
        })?;
        if let Some((last_data, _)) = self.pending_packet.take() {
            packet_writer.write_packet(
                last_data,
                OPUS_STREAM_SERIAL,
                PacketWriteEndInfo::EndStream,
                final_granule,
            )?;
        }

        let mut writer = packet_writer.into_inner();
        writer.flush()?;
        let mut file = writer
            .into_inner()
            .map_err(|err| ToolkitError::Io(err.into_error()))?;
        file.seek(SeekFrom::Start(0))?;
        stream_copy_with_cancel(&mut file, self.output, ctx.cancel)?;
        self.output.flush()?;
        Ok(())
    }
}

impl AudioEncoder for OpusEncoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Opus
    }

    fn negotiate_spec(
        &self,
        source_info: &AudioStreamInfo,
        options: &AudioConversionOptions,
    ) -> AudioEncodeSpec {
        let channels = match options.channels {
            AudioChannelMode::Mono => 1,
            AudioChannelMode::Stereo => 2,
            AudioChannelMode::Auto => source_info.channels.clamp(1, 2),
        };
        let max_kbps = if channels == 1 { 256 } else { 320 };
        let bitrate_kbps = options.clamped_bitrate_kbps().clamp(24, max_kbps);

        AudioEncodeSpec {
            sample_rate_hz: OPUS_SAMPLE_RATE_HZ,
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
        let mut encoder = RustyOpusEncoder::new(
            OPUS_SAMPLE_RATE_HZ as i32,
            spec.channels as usize,
            Application::Audio,
        )
        .map_err(|err| ToolkitError::MalformedAudio {
            format: AudioFormat::Opus,
            reason: format!("Failed to initialize Opus encoder: {err}"),
        })?;
        encoder.bitrate_bps = (spec.bitrate_kbps as i32) * 1_000;

        let staged_path = ctx
            .staging_dir
            .file_path(&format!("opus-stage-{}.opus", next_audio_stage_seq()));
        let file = OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .open(&staged_path)?;
        let guard = StagingFileGuard {
            path: staged_path.clone(),
        };
        let buf_writer = BufWriter::with_capacity(STREAM_COPY_CHUNK_BYTES, file);
        let mut packet_writer = PacketWriter::new(buf_writer);

        // RFC 7845 OpusHead (BOS page, granule 0).
        let mut opus_head = Vec::with_capacity(19);
        opus_head.extend_from_slice(b"OpusHead");
        opus_head.push(1); // version
        opus_head.push(spec.channels);
        opus_head.extend_from_slice(&OPUS_PRE_SKIP.to_le_bytes());
        opus_head.extend_from_slice(&spec.source_sample_rate_hz.to_le_bytes());
        opus_head.extend_from_slice(&0i16.to_le_bytes()); // output gain
        opus_head.push(0); // mapping family 0

        packet_writer.write_packet(
            opus_head,
            OPUS_STREAM_SERIAL,
            PacketWriteEndInfo::EndPage,
            0,
        )?;

        // RFC 7845 OpusTags (second header page, NO trailing framing bit).
        let mut opus_tags = Vec::from(&b"OpusTags"[..]);
        opus_tags.extend_from_slice(&build_vorbis_comment_payload(tags, ctx.options.strip_metadata));
        packet_writer.write_packet(
            opus_tags,
            OPUS_STREAM_SERIAL,
            PacketWriteEndInfo::EndPage,
            0,
        )?;

        Ok(Box::new(OpusEncodeStream {
            encoder,
            packet_writer: Some(packet_writer),
            _staged_path: staged_path,
            _guard: guard,
            output,
            channels: spec.channels as usize,
            pending_pcm: Vec::with_capacity(OPUS_FRAME_FRAMES * (spec.channels as usize) * 2),
            packet_buf: [0u8; OPUS_MAX_PACKET_BYTES],
            pending_packet: None,
            total_input_frames: 0,
            encoded_frames: 0,
        }))
    }
}
