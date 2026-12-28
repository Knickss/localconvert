use std::io::{ErrorKind, Read, Seek, SeekFrom};

use symphonia::core::codecs::{
    CodecParameters, CodecType, Decoder, DecoderOptions, CODEC_TYPE_NULL, CODEC_TYPE_PCM_F32BE,
    CODEC_TYPE_PCM_F32LE, CODEC_TYPE_PCM_F64BE, CODEC_TYPE_PCM_F64LE,
};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{MetadataOptions, MetadataRevision, StandardTagKey, Value};
use symphonia::core::probe::Hint;
use symphonia::core::units::TimeBase;

use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::AudioFormat;

use super::dsp::audio_buffer_ref_to_interleaved_f32;
use super::{
    AudioConversionContext, AudioDecodeStream, AudioMediaSource, AudioStreamInfo, AudioTags,
    PcmChunk,
};

const MAX_CONSECUTIVE_DECODE_ERRORS: usize = 16;

struct SymphoniaMediaSourceAdapter {
    inner: Box<dyn AudioMediaSource>,
    byte_len: Option<u64>,
}

impl SymphoniaMediaSourceAdapter {
    fn new(mut inner: Box<dyn AudioMediaSource>) -> Self {
        let byte_len = inner.seek(SeekFrom::End(0)).ok();
        let _ = inner.seek(SeekFrom::Start(0));
        Self { inner, byte_len }
    }
}

impl Read for SymphoniaMediaSourceAdapter {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Seek for SymphoniaMediaSourceAdapter {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

impl MediaSource for SymphoniaMediaSourceAdapter {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.byte_len
    }
}

fn tag_value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::SignedInt(v) => Some(v.to_string()),
        Value::UnsignedInt(v) => Some(v.to_string()),
        Value::Float(v) => Some(v.to_string()),
        _ => None,
    }
}

fn apply_revision_tags(revision: &MetadataRevision, tags: &mut AudioTags) {
    let mut album_artist: Option<String> = None;
    let mut performer: Option<String> = None;
    let mut release_date: Option<String> = None;
    let mut original_date: Option<String> = None;

    for tag in revision.tags() {
        let Some(value) = tag_value_to_string(&tag.value) else {
            continue;
        };
        let trimmed = value.trim_matches(|ch: char| ch == '\0' || ch.is_whitespace());
        if trimmed.is_empty() {
            continue;
        }
        match tag.std_key {
            Some(StandardTagKey::TrackTitle) if tags.title.is_none() => {
                tags.title = Some(trimmed.to_string());
            }
            Some(StandardTagKey::Artist) if tags.artist.is_none() => {
                tags.artist = Some(trimmed.to_string());
            }
            Some(StandardTagKey::AlbumArtist) if album_artist.is_none() => {
                album_artist = Some(trimmed.to_string());
            }
            Some(StandardTagKey::Performer) if performer.is_none() => {
                performer = Some(trimmed.to_string());
            }
            Some(StandardTagKey::Album) if tags.album.is_none() => {
                tags.album = Some(trimmed.to_string());
            }
            Some(StandardTagKey::Date) if tags.year.is_none() => {
                tags.year = Some(trimmed.to_string());
            }
            Some(StandardTagKey::ReleaseDate) if release_date.is_none() => {
                release_date = Some(trimmed.to_string());
            }
            Some(StandardTagKey::OriginalDate) if original_date.is_none() => {
                original_date = Some(trimmed.to_string());
            }
            Some(StandardTagKey::TrackNumber) if tags.track_number.is_none() => {
                tags.track_number = Some(trimmed.to_string());
            }
            Some(StandardTagKey::Genre) if tags.genre.is_none() => {
                tags.genre = Some(trimmed.to_string());
            }
            None => match tag.key.to_ascii_uppercase().as_str() {
                "TITLE" if tags.title.is_none() => tags.title = Some(trimmed.to_string()),
                "ARTIST" if tags.artist.is_none() => tags.artist = Some(trimmed.to_string()),
                "ALBUM_ARTIST" | "ALBUMARTIST" if album_artist.is_none() => {
                    album_artist = Some(trimmed.to_string())
                }
                "PERFORMER" if performer.is_none() => performer = Some(trimmed.to_string()),
                "ALBUM" if tags.album.is_none() => tags.album = Some(trimmed.to_string()),
                "DATE_RELEASED" | "DATE" | "YEAR" if release_date.is_none() => {
                    release_date = Some(trimmed.to_string())
                }
                "PART_NUMBER" | "TRACKNUMBER" | "TRACK" if tags.track_number.is_none() => {
                    tags.track_number = Some(trimmed.to_string())
                }
                "GENRE" if tags.genre.is_none() => tags.genre = Some(trimmed.to_string()),
                _ => {}
            },
            _ => {}
        }
    }

    if tags.artist.is_none() {
        tags.artist = album_artist.or(performer);
    }
    if tags.year.is_none() {
        tags.year = release_date.or(original_date);
    }
}

fn merge_tags(primary: &mut AudioTags, fallback: AudioTags) {
    if primary.title.is_none() {
        primary.title = fallback.title;
    }
    if primary.artist.is_none() {
        primary.artist = fallback.artist;
    }
    if primary.album.is_none() {
        primary.album = fallback.album;
    }
    if primary.year.is_none() {
        primary.year = fallback.year;
    }
    if primary.track_number.is_none() {
        primary.track_number = fallback.track_number;
    }
    if primary.genre.is_none() {
        primary.genre = fallback.genre;
    }
}

fn codec_bits_per_sample(
    codec: CodecType,
    bits_per_sample: Option<u32>,
    bits_per_coded_sample: Option<u32>,
) -> Option<u8> {
    if matches!(
        codec,
        CODEC_TYPE_PCM_F32LE | CODEC_TYPE_PCM_F32BE | CODEC_TYPE_PCM_F64LE | CODEC_TYPE_PCM_F64BE
    ) {
        return None;
    }
    bits_per_sample
        .or(bits_per_coded_sample)
        .and_then(|bits| u8::try_from(bits).ok())
        .filter(|&bits| bits > 0)
}

pub(crate) fn estimate_frames_from_time_base(
    n_frames: Option<u64>,
    time_base: Option<TimeBase>,
    sample_rate_hz: u32,
) -> Option<u64> {
    if sample_rate_hz == 0 {
        return None;
    }
    let ticks = n_frames?;
    match time_base {
        Some(tb) if tb.denom > 0 => {
            if tb.numer == 1 && tb.denom == sample_rate_hz {
                Some(ticks)
            } else {
                let scaled = (ticks as u128)
                    .saturating_mul(tb.numer as u128)
                    .saturating_mul(sample_rate_hz as u128)
                    / (tb.denom as u128);
                Some(scaled.min(u64::MAX as u128) as u64)
            }
        }
        Some(_) => None,
        None => Some(ticks),
    }
}

const PCM_BATCH_TARGET_FRAMES: usize = 1_024;

pub struct SymphoniaDecodeStream {
    source_format: AudioFormat,
    format_reader: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    info: AudioStreamInfo,
    tags: AudioTags,
    pending_samples: Vec<f32>,
    pending_offset: usize,
    decoded_any_frame: bool,
    consecutive_errors: usize,
    eof: bool,
}

impl SymphoniaDecodeStream {
    fn drain_pending(&mut self, max_frames: usize) -> Option<PcmChunk> {
        let channels = self.info.channels as usize;
        if channels == 0 {
            return None;
        }
        let available_samples = self.pending_samples.len().saturating_sub(self.pending_offset);
        let available_frames = available_samples / channels;
        if available_frames == 0 {
            return None;
        }

        let take_frames = available_frames.min(max_frames.max(1));
        let take_samples = take_frames * channels;
        let start = self.pending_offset;
        let end = start + take_samples;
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
            let packet = match self.format_reader.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                    self.eof = true;
                    return Ok(false);
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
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
                Err(SymphoniaError::Unsupported(msg)) => {
                    return Err(ToolkitError::UnsupportedAudioCodec {
                        format: self.source_format,
                        codec: msg.to_string(),
                    });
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

            let decoded = match self.decoder.decode(&packet) {
                Ok(audio_buf) => audio_buf,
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
                Err(SymphoniaError::Unsupported(msg)) => {
                    return Err(ToolkitError::UnsupportedAudioCodec {
                        format: self.source_format,
                        codec: msg.to_string(),
                    });
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(err) => {
                    return Err(ToolkitError::MalformedAudio {
                        format: self.source_format,
                        reason: err.to_string(),
                    });
                }
            };

            let spec = *decoded.spec();
            if self.info.sample_rate_hz == 0 {
                self.info.sample_rate_hz = spec.rate;
            }
            if self.info.channels == 0 {
                let ch = u8::try_from(spec.channels.count()).map_err(|_| {
                    ToolkitError::MalformedAudio {
                        format: self.source_format,
                        reason: "Channel count exceeds supported range.".to_string(),
                    }
                })?;
                self.info.channels = ch;
            }

            let frames = audio_buffer_ref_to_interleaved_f32(
                decoded,
                self.info.channels as usize,
                self.source_format,
                &mut self.pending_samples,
            )?;
            if frames > 0 {
                self.decoded_any_frame = true;
                self.consecutive_errors = 0;
                return Ok(true);
            }
        }
    }
}

impl AudioDecodeStream for SymphoniaDecodeStream {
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
        let target_frames = PCM_BATCH_TARGET_FRAMES.min(ctx.limits.max_chunk_frames.max(1));
        while !self.eof {
            if !self.decode_next_packet(ctx)? {
                break;
            }
            let channels = self.info.channels as usize;
            if let Some(pending_frames) = self
                .pending_samples
                .len()
                .saturating_sub(self.pending_offset)
                .checked_div(channels)
            {
                if pending_frames >= target_frames {
                    break;
                }
            }
        }
        Ok(self.drain_pending(ctx.limits.max_chunk_frames))
    }
}

pub(crate) fn probe_symphonia_format(
    format: AudioFormat,
    input: Box<dyn AudioMediaSource>,
    fallback_tags: AudioTags,
    ctx: &AudioConversionContext<'_>,
) -> ToolkitResult<(Box<dyn FormatReader>, AudioTags)> {
    ctx.cancel.check()?;
    let adapter = SymphoniaMediaSourceAdapter::new(input);
    let mss = MediaSourceStream::new(Box::new(adapter), Default::default());

    let mut hint = Hint::new();
    hint.with_extension(format.primary_extension());

    let mut probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions {
                enable_gapless: true,
                ..Default::default()
            },
            &MetadataOptions::default(),
        )
        .map_err(|err| match err {
            SymphoniaError::Unsupported(msg) => {
                let lower = msg.to_ascii_lowercase();
                if lower.contains("no suitable format reader")
                    || lower.contains("missing ftyp")
                    || lower.contains("missing moov")
                    || lower.contains("not a matroska")
                    || lower.contains("missing segment")
                    || lower.contains("end of stream")
                {
                    ToolkitError::MalformedAudio {
                        format,
                        reason: msg.to_string(),
                    }
                } else {
                    ToolkitError::UnsupportedAudioCodec {
                        format,
                        codec: msg.to_string(),
                    }
                }
            }
            other => ToolkitError::MalformedAudio {
                format,
                reason: other.to_string(),
            },
        })?;

    let mut tags = AudioTags::default();
    if !ctx.options.strip_metadata {
        if let Some(rev) = probed.format.metadata().current() {
            apply_revision_tags(rev, &mut tags);
        }
        if let Some(meta_log) = probed.metadata.get() {
            if let Some(rev) = meta_log.current() {
                apply_revision_tags(rev, &mut tags);
            }
        }
        merge_tags(&mut tags, fallback_tags);
    }

    Ok((probed.format, tags))
}

pub(crate) fn open_symphonia_track_stream(
    format: AudioFormat,
    format_reader: Box<dyn FormatReader>,
    track_id: u32,
    codec_params: CodecParameters,
    tags: AudioTags,
    ctx: &AudioConversionContext<'_>,
) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
    ctx.cancel.check()?;
    let decoder = symphonia::default::get_codecs()
        .make(&codec_params, &DecoderOptions::default())
        .map_err(|err| match err {
            SymphoniaError::Unsupported(msg) => ToolkitError::UnsupportedAudioCodec {
                format,
                codec: msg.to_string(),
            },
            other => ToolkitError::MalformedAudio {
                format,
                reason: other.to_string(),
            },
        })?;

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
    let bits_per_sample = codec_bits_per_sample(
        codec_params.codec,
        codec_params.bits_per_sample,
        codec_params.bits_per_coded_sample,
    );

    let mut stream = SymphoniaDecodeStream {
        source_format: format,
        format_reader,
        decoder,
        track_id,
        info: AudioStreamInfo {
            source_format: format,
            sample_rate_hz,
            channels,
            total_frames,
            bits_per_sample,
        },
        tags,
        pending_samples: Vec::new(),
        pending_offset: 0,
        decoded_any_frame: false,
        consecutive_errors: 0,
        eof: false,
    };

    if stream.info.sample_rate_hz == 0 || stream.info.channels == 0 {
        let rate_was_missing = stream.info.sample_rate_hz == 0;
        let _ = stream.decode_next_packet(ctx)?;
        if stream.info.sample_rate_hz == 0 || stream.info.channels == 0 {
            return Err(ToolkitError::MalformedAudio {
                format,
                reason: "Could not determine sample rate or channel count from audio stream."
                    .to_string(),
            });
        }
        if rate_was_missing {
            stream.info.total_frames = estimate_frames_from_time_base(
                codec_params.n_frames,
                codec_params.time_base,
                stream.info.sample_rate_hz,
            );
        }
    }

    Ok(Box::new(stream))
}

pub fn open_symphonia_stream(
    format: AudioFormat,
    input: Box<dyn AudioMediaSource>,
    fallback_tags: AudioTags,
    ctx: &AudioConversionContext<'_>,
) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
    let (format_reader, tags) = probe_symphonia_format(format, input, fallback_tags, ctx)?;

    let (track_id, codec_params) = format_reader
        .tracks()
        .iter()
        .find(|track| track.codec_params.codec != CODEC_TYPE_NULL)
        .map(|track| (track.id, track.codec_params.clone()))
        .ok_or(ToolkitError::NoAudioTrack { format })?;

    open_symphonia_track_stream(format, format_reader, track_id, codec_params, tags, ctx)
}
