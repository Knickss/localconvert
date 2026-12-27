use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use hound::{SampleFormat, WavSpec, WavWriter};

use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::AudioFormat;

use super::dsp::{quantize_f32, quantize_i16, quantize_i24, should_enable_dither, TpdfDither};
use super::symphonia_decoder::open_symphonia_stream;
use super::{
    next_audio_stage_seq, stream_copy_with_cancel, AudioBitDepth, AudioChannelMode,
    AudioConversionContext, AudioConversionOptions, AudioDecodeStream, AudioDecoder,
    AudioEncodeSpec, AudioEncodeStream, AudioEncoder, AudioMediaSource, AudioStreamInfo,
    AudioTags, PcmChunk, StagingFileGuard, STREAM_COPY_CHUNK_BYTES,
};

const MAX_RIFF_CHUNKS: usize = 256;
const MAX_INFO_TEXT_BYTES: u64 = 64 * 1024;
const MAX_RIFF_PAYLOAD_BYTES: u64 = u32::MAX as u64;

pub struct WavDecoder;
pub struct WavEncoder;

fn skip_leading_id3v2<R: Read + Seek + ?Sized>(reader: &mut R, stream_end: u64) -> u64 {
    let mut pos = 0u64;
    for _ in 0..4 {
        if stream_end.saturating_sub(pos) < 10 || reader.seek(SeekFrom::Start(pos)).is_err() {
            break;
        }
        let mut hdr = [0u8; 10];
        if reader.read_exact(&mut hdr).is_err() || &hdr[0..3] != b"ID3" {
            break;
        }
        if hdr[3] == 0xFF || hdr[4] == 0xFF {
            break;
        }
        if hdr[6..10].iter().any(|&b| (b & 0x80) != 0) {
            break;
        }
        let size = (((hdr[6] & 0x7F) as u64) << 21)
            | (((hdr[7] & 0x7F) as u64) << 14)
            | (((hdr[8] & 0x7F) as u64) << 7)
            | ((hdr[9] & 0x7F) as u64);
        let footer = if (hdr[5] & 0x10) != 0 { 10u64 } else { 0u64 };
        let Some(next) = pos
            .checked_add(10)
            .and_then(|v| v.checked_add(size))
            .and_then(|v| v.checked_add(footer))
        else {
            break;
        };
        if next > stream_end {
            break;
        }
        pos = next;
    }
    pos
}

fn scan_wav_list_info_tags(input: &mut dyn AudioMediaSource) -> AudioTags {
    let mut tags = AudioTags::default();
    let Ok(stream_end) = input.seek(SeekFrom::End(0)) else {
        return tags;
    };
    let start = skip_leading_id3v2(input, stream_end);
    if stream_end.saturating_sub(start) < 12 || input.seek(SeekFrom::Start(start)).is_err() {
        let _ = input.seek(SeekFrom::Start(0));
        return tags;
    }

    let mut header = [0u8; 12];
    if input.read_exact(&mut header).is_err()
        || (&header[0..4] != b"RIFF" && &header[0..4] != b"RF64")
        || &header[8..12] != b"WAVE"
    {
        let _ = input.seek(SeekFrom::Start(0));
        return tags;
    }

    for _ in 0..MAX_RIFF_CHUNKS {
        let Ok(pos) = input.stream_position() else {
            break;
        };
        if stream_end.saturating_sub(pos) < 8 {
            break;
        }
        let mut ch_hdr = [0u8; 8];
        if input.read_exact(&mut ch_hdr).is_err() {
            break;
        }
        let chunk_id = &ch_hdr[0..4];
        let chunk_size = u32::from_le_bytes([ch_hdr[4], ch_hdr[5], ch_hdr[6], ch_hdr[7]]) as u64;
        let payload_start = pos.saturating_add(8);
        let padded_size = chunk_size.saturating_add(chunk_size & 1);
        let next_pos = payload_start.saturating_add(padded_size);

        if chunk_id == b"LIST" && chunk_size >= 4 && next_pos <= stream_end {
            let mut form = [0u8; 4];
            if input.read_exact(&mut form).is_ok() && &form == b"INFO" {
                let list_end = payload_start.saturating_add(chunk_size);
                for _ in 0..64 {
                    let Ok(sub_pos) = input.stream_position() else {
                        break;
                    };
                    if list_end.saturating_sub(sub_pos) < 8 {
                        break;
                    }
                    let mut sub_hdr = [0u8; 8];
                    if input.read_exact(&mut sub_hdr).is_err() {
                        break;
                    }
                    let sub_id = &sub_hdr[0..4];
                    let sub_size =
                        u32::from_le_bytes([sub_hdr[4], sub_hdr[5], sub_hdr[6], sub_hdr[7]]) as u64;
                    let sub_payload_start = sub_pos.saturating_add(8);
                    let sub_next = sub_payload_start
                        .saturating_add(sub_size)
                        .saturating_add(sub_size & 1);
                    if sub_next > list_end {
                        break;
                    }
                    if sub_size <= MAX_INFO_TEXT_BYTES {
                        let mut buf = vec![0u8; sub_size as usize];
                        if input.read_exact(&mut buf).is_ok() {
                            while buf.last() == Some(&0) {
                                buf.pop();
                            }
                            let text = String::from_utf8_lossy(&buf).trim().to_string();
                            if !text.is_empty() {
                                match sub_id {
                                    b"INAM" if tags.title.is_none() => tags.title = Some(text),
                                    b"IART" if tags.artist.is_none() => tags.artist = Some(text),
                                    b"IPRD" if tags.album.is_none() => tags.album = Some(text),
                                    b"ICRD" if tags.year.is_none() => tags.year = Some(text),
                                    b"IPRT" | b"TRCK" if tags.track_number.is_none() => {
                                        tags.track_number = Some(text)
                                    }
                                    b"IGNR" | b"GENR" if tags.genre.is_none() => {
                                        tags.genre = Some(text)
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    if input.seek(SeekFrom::Start(sub_next)).is_err() {
                        break;
                    }
                }
            }
        }

        if next_pos > stream_end || input.seek(SeekFrom::Start(next_pos)).is_err() {
            break;
        }
    }

    let _ = input.seek(SeekFrom::Start(0));
    tags
}

fn build_list_info_chunk(tags: &AudioTags) -> Option<Vec<u8>> {
    let entries: &[(&[u8; 4], &Option<String>)] = &[
        (b"INAM", &tags.title),
        (b"IART", &tags.artist),
        (b"IPRD", &tags.album),
        (b"ICRD", &tags.year),
        (b"IPRT", &tags.track_number),
        (b"IGNR", &tags.genre),
    ];

    let mut payload = Vec::new();
    payload.extend_from_slice(b"INFO");

    let mut wrote_any = false;
    for &(id, value) in entries {
        let Some(text) = value.as_deref() else {
            continue;
        };
        let bytes = text.as_bytes();
        if bytes.is_empty() {
            continue;
        }
        let max_text = MAX_INFO_TEXT_BYTES.saturating_sub(1) as usize;
        let clipped_len = bytes.len().min(max_text);
        let chunk_len = clipped_len + 1; // null-terminated
        let chunk_size_u32 = u32::try_from(chunk_len).ok()?;
        payload.extend_from_slice(id);
        payload.extend_from_slice(&chunk_size_u32.to_le_bytes());
        payload.extend_from_slice(&bytes[..clipped_len]);
        payload.push(0);
        if chunk_len & 1 == 1 {
            payload.push(0);
        }
        wrote_any = true;
    }

    if !wrote_any {
        return None;
    }

    let list_size = u32::try_from(payload.len()).ok()?;
    let mut chunk = Vec::with_capacity(8 + payload.len());
    chunk.extend_from_slice(b"LIST");
    chunk.extend_from_slice(&list_size.to_le_bytes());
    chunk.extend_from_slice(&payload);
    Some(chunk)
}

fn find_wav_data_chunk_offset(file: &mut File) -> ToolkitResult<u64> {
    let file_len = file.seek(SeekFrom::End(0))?;
    file.seek(SeekFrom::Start(12))?;
    for _ in 0..MAX_RIFF_CHUNKS {
        let pos = file.stream_position()?;
        if file_len.saturating_sub(pos) < 8 {
            break;
        }
        let mut hdr = [0u8; 8];
        file.read_exact(&mut hdr)?;
        if &hdr[0..4] == b"data" {
            return Ok(pos);
        }
        let size = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
        let next = pos
            .saturating_add(8)
            .saturating_add(size)
            .saturating_add(size & 1);
        if next > file_len {
            break;
        }
        file.seek(SeekFrom::Start(next))?;
    }
    Err(ToolkitError::MalformedAudio {
        format: AudioFormat::Wav,
        reason: "Staged WAV output is missing its data chunk.".to_string(),
    })
}

impl AudioDecoder for WavDecoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Wav
    }

    fn open(
        &self,
        mut input: Box<dyn AudioMediaSource>,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        let scanned_tags = if ctx.options.strip_metadata {
            AudioTags::default()
        } else {
            scan_wav_list_info_tags(input.as_mut())
        };
        open_symphonia_stream(AudioFormat::Wav, input, scanned_tags, ctx)
    }
}

struct WavEncodeStream<'w> {
    writer: Option<WavWriter<BufWriter<File>>>,
    staged_path: PathBuf,
    _guard: StagingFileGuard,
    output: &'w mut dyn Write,
    bit_depth: AudioBitDepth,
    dither: Option<TpdfDither>,
    list_info_chunk: Option<Vec<u8>>,
    bytes_per_sample: u64,
    estimated_riff_payload_bytes: u64,
}

impl AudioEncodeStream for WavEncodeStream<'_> {
    fn write_chunk(
        &mut self,
        chunk: &PcmChunk,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if chunk.is_empty() {
            return Ok(());
        }

        let sample_count = chunk.interleaved().len() as u64;
        let added_bytes = sample_count
            .checked_mul(self.bytes_per_sample)
            .ok_or(ToolkitError::AudioOutputTooLarge {
                format: AudioFormat::Wav,
                max_bytes: MAX_RIFF_PAYLOAD_BYTES,
            })?;
        let next_payload = self
            .estimated_riff_payload_bytes
            .checked_add(added_bytes)
            .ok_or(ToolkitError::AudioOutputTooLarge {
                format: AudioFormat::Wav,
                max_bytes: MAX_RIFF_PAYLOAD_BYTES,
            })?;
        // Include 1-byte odd RIFF pad if needed.
        let padded_payload = next_payload.saturating_add(next_payload & 1);
        if padded_payload > MAX_RIFF_PAYLOAD_BYTES {
            return Err(ToolkitError::AudioOutputTooLarge {
                format: AudioFormat::Wav,
                max_bytes: MAX_RIFF_PAYLOAD_BYTES,
            });
        }

        let writer = self.writer.as_mut().ok_or_else(|| {
            ToolkitError::MalformedAudio {
                format: AudioFormat::Wav,
                reason: "WAV encoder stream is already closed.".to_string(),
            }
        })?;

        match self.bit_depth {
            AudioBitDepth::Bit16 => {
                for &sample in chunk.interleaved() {
                    writer
                        .write_sample(quantize_i16(sample, self.dither.as_mut()))
                        .map_err(|err| ToolkitError::MalformedAudio {
                            format: AudioFormat::Wav,
                            reason: format!("WAV write error: {err}"),
                        })?;
                }
            }
            AudioBitDepth::Bit24 => {
                for &sample in chunk.interleaved() {
                    writer
                        .write_sample(quantize_i24(sample, self.dither.as_mut()))
                        .map_err(|err| ToolkitError::MalformedAudio {
                            format: AudioFormat::Wav,
                            reason: format!("WAV write error: {err}"),
                        })?;
                }
            }
            AudioBitDepth::Float32 => {
                for &sample in chunk.interleaved() {
                    writer
                        .write_sample(quantize_f32(sample))
                        .map_err(|err| ToolkitError::MalformedAudio {
                            format: AudioFormat::Wav,
                            reason: format!("WAV write error: {err}"),
                        })?;
                }
            }
        }

        self.estimated_riff_payload_bytes = next_payload;
        Ok(())
    }

    fn finish(mut self: Box<Self>, ctx: &AudioConversionContext<'_>) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        let writer = self.writer.take().ok_or_else(|| {
            ToolkitError::MalformedAudio {
                format: AudioFormat::Wav,
                reason: "WAV encoder stream is already closed.".to_string(),
            }
        })?;
        writer
            .finalize()
            .map_err(|err| ToolkitError::MalformedAudio {
                format: AudioFormat::Wav,
                reason: format!("Failed to finalize WAV header: {err}"),
            })?;

        let mut staged = File::open(&self.staged_path)?;
        let Some(list_info) = self.list_info_chunk.take() else {
            stream_copy_with_cancel(&mut staged, self.output, ctx.cancel)?;
            self.output.flush()?;
            return Ok(());
        };

        let staged_len = staged.seek(SeekFrom::End(0))?;
        let new_riff_payload = staged_len
            .saturating_sub(8)
            .checked_add(list_info.len() as u64)
            .ok_or(ToolkitError::AudioOutputTooLarge {
                format: AudioFormat::Wav,
                max_bytes: MAX_RIFF_PAYLOAD_BYTES,
            })?;
        if new_riff_payload > MAX_RIFF_PAYLOAD_BYTES {
            return Err(ToolkitError::AudioOutputTooLarge {
                format: AudioFormat::Wav,
                max_bytes: MAX_RIFF_PAYLOAD_BYTES,
            });
        }

        let data_offset = find_wav_data_chunk_offset(&mut staged)?;
        let pre_data_len = data_offset.saturating_sub(12);

        self.output.write_all(b"RIFF")?;
        self.output
            .write_all(&(new_riff_payload as u32).to_le_bytes())?;
        self.output.write_all(b"WAVE")?;

        staged.seek(SeekFrom::Start(12))?;
        let mut remaining = pre_data_len;
        let mut buf = vec![0u8; STREAM_COPY_CHUNK_BYTES];
        while remaining > 0 {
            ctx.cancel.check()?;
            let to_read = (remaining as usize).min(buf.len());
            let read = staged.read(&mut buf[..to_read])?;
            if read == 0 {
                return Err(ToolkitError::MalformedAudio {
                    format: AudioFormat::Wav,
                    reason: "Unexpected EOF copying staged WAV header chunks.".to_string(),
                });
            }
            self.output.write_all(&buf[..read])?;
            remaining -= read as u64;
        }

        self.output.write_all(&list_info)?;
        staged.seek(SeekFrom::Start(data_offset))?;
        stream_copy_with_cancel(&mut staged, self.output, ctx.cancel)?;
        self.output.flush()?;
        Ok(())
    }
}

impl AudioEncoder for WavEncoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Wav
    }

    fn negotiate_spec(
        &self,
        source_info: &AudioStreamInfo,
        options: &AudioConversionOptions,
    ) -> AudioEncodeSpec {
        let sample_rate_hz = options.sample_rate_hz.unwrap_or(source_info.sample_rate_hz);
        let channels = match options.channels {
            AudioChannelMode::Mono => 1,
            AudioChannelMode::Stereo => 2,
            AudioChannelMode::Auto => source_info.channels,
        };
        let bit_depth = options.bit_depth;
        let dither = should_enable_dither(source_info, sample_rate_hz, channels, bit_depth);
        AudioEncodeSpec {
            sample_rate_hz,
            source_sample_rate_hz: source_info.sample_rate_hz,
            channels,
            bit_depth,
            bitrate_kbps: options.clamped_bitrate_kbps(),
            dither,
        }
    }

    fn open<'w>(
        &self,
        spec: AudioEncodeSpec,
        tags: &AudioTags,
        output: &'w mut dyn Write,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioEncodeStream + 'w>> {
        let (bits_per_sample, sample_format, bytes_per_sample) = match spec.bit_depth {
            AudioBitDepth::Bit16 => (16u16, SampleFormat::Int, 2u64),
            AudioBitDepth::Bit24 => (24u16, SampleFormat::Int, 3u64),
            AudioBitDepth::Float32 => (32u16, SampleFormat::Float, 4u64),
        };

        let wav_spec = WavSpec {
            channels: spec.channels as u16,
            sample_rate: spec.sample_rate_hz,
            bits_per_sample,
            sample_format,
        };

        let list_info_chunk = if ctx.options.strip_metadata || tags.is_empty() {
            None
        } else {
            build_list_info_chunk(tags)
        };
        // Reserve room for WAVE (4) + fmt (max 48) + fact (12) + data hdr (8) + LIST/INFO.
        let header_overhead = 4u64 + 48 + 12 + 8 + list_info_chunk.as_ref().map_or(0, |v| v.len() as u64);

        let staged_path = ctx
            .staging_dir
            .file_path(&format!("wav-stage-{}.wav", next_audio_stage_seq()));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged_path)?;
        let guard = StagingFileGuard {
            path: staged_path.clone(),
        };

        let writer = WavWriter::new(BufWriter::with_capacity(STREAM_COPY_CHUNK_BYTES, file), wav_spec)
            .map_err(|err| ToolkitError::MalformedAudio {
                format: AudioFormat::Wav,
                reason: format!("Failed to initialize WAV writer: {err}"),
            })?;

        Ok(Box::new(WavEncodeStream {
            writer: Some(writer),
            staged_path,
            _guard: guard,
            output,
            bit_depth: spec.bit_depth,
            dither: spec.dither.then(TpdfDither::new),
            list_info_chunk,
            bytes_per_sample,
            estimated_riff_payload_bytes: header_overhead,
        }))
    }
}
