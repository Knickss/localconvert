use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::AudioFormat;

use super::dsp::{quantize_i16, quantize_i24, should_enable_dither, TpdfDither};
use super::{
    next_audio_stage_seq, stream_copy_with_cancel, AudioBitDepth, AudioChannelMode,
    AudioConversionContext, AudioConversionOptions, AudioDecodeStream, AudioDecoder,
    AudioEncodeSpec, AudioEncodeStream, AudioEncoder, AudioMediaSource, AudioStreamInfo,
    AudioTags, PcmChunk, StagingFileGuard, STREAM_COPY_CHUNK_BYTES,
};

const MAX_AIFF_CHUNKS: usize = 256;
const MAX_AIFF_TEXT_BYTES: u64 = 64 * 1024;
const MAX_IFF_SIZE: u64 = u32::MAX as u64;

pub struct AiffDecoder;
pub struct AiffEncoder;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AiffSampleEncoding {
    PcmBe8,
    PcmBe16,
    PcmBe24,
    PcmBe32,
    PcmLe8,
    PcmLe16,
    PcmLe24,
    PcmLe32,
    FloatBe32,
    FloatBe64,
    ALaw,
    MuLaw,
}

impl AiffSampleEncoding {
    fn bytes_per_sample(self) -> u64 {
        match self {
            AiffSampleEncoding::PcmBe8
            | AiffSampleEncoding::PcmLe8
            | AiffSampleEncoding::ALaw
            | AiffSampleEncoding::MuLaw => 1,
            AiffSampleEncoding::PcmBe16 | AiffSampleEncoding::PcmLe16 => 2,
            AiffSampleEncoding::PcmBe24 | AiffSampleEncoding::PcmLe24 => 3,
            AiffSampleEncoding::PcmBe32
            | AiffSampleEncoding::PcmLe32
            | AiffSampleEncoding::FloatBe32 => 4,
            AiffSampleEncoding::FloatBe64 => 8,
        }
    }

    fn bits_per_sample(self) -> Option<u8> {
        match self {
            AiffSampleEncoding::PcmBe8 | AiffSampleEncoding::PcmLe8 => Some(8),
            AiffSampleEncoding::PcmBe16 | AiffSampleEncoding::PcmLe16 => Some(16),
            AiffSampleEncoding::PcmBe24 | AiffSampleEncoding::PcmLe24 => Some(24),
            AiffSampleEncoding::PcmBe32 | AiffSampleEncoding::PcmLe32 => Some(32),
            AiffSampleEncoding::FloatBe32
            | AiffSampleEncoding::FloatBe64
            | AiffSampleEncoding::ALaw
            | AiffSampleEncoding::MuLaw => None,
        }
    }
}

#[inline]
fn decode_alaw(code: u8) -> f32 {
    let x = code ^ 0x55;
    let sign = if (x & 0x80) != 0 { -1 } else { 1 };
    let exponent = ((x >> 4) & 0x07) as i32;
    let mantissa = (x & 0x0F) as i32;
    let sample = if exponent == 0 {
        (mantissa << 4) + 8
    } else {
        ((mantissa << 4) + 0x108) << (exponent - 1)
    };
    (sign * sample) as f32 / 32_768.0
}

#[inline]
fn decode_mulaw(code: u8) -> f32 {
    let x = !code;
    let sign = if (x & 0x80) != 0 { -1 } else { 1 };
    let exponent = ((x >> 4) & 0x07) as i32;
    let mantissa = (x & 0x0F) as i32;
    let sample = (((mantissa << 3) + 0x84) << exponent) - 0x84;
    (sign * sample) as f32 / 32_768.0
}

fn parse_ieee80_extended(bytes: &[u8]) -> Option<u32> {
    if bytes.len() < 10 {
        return None;
    }
    let sign = (bytes[0] & 0x80) != 0;
    let exponent = (((bytes[0] & 0x7F) as i32) << 8) | (bytes[1] as i32);
    let mantissa = u64::from_be_bytes([
        bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9],
    ]);
    if sign || (exponent == 0 && mantissa == 0) || exponent == 0x7FFF {
        return None;
    }
    let exp = exponent - 16_383 - 63;
    let val = (mantissa as f64) * 2.0_f64.powi(exp);
    if !val.is_finite() || val < 1.0 || val > u32::MAX as f64 {
        return None;
    }
    Some(val.round() as u32)
}

fn encode_f80_be(sample_rate_hz: u32) -> [u8; 10] {
    if sample_rate_hz == 0 {
        return [0u8; 10];
    }
    let leading_zeros = sample_rate_hz.leading_zeros();
    let exponent = 16_383u16 + (31u16 - leading_zeros as u16);
    let mantissa = (sample_rate_hz as u64) << (32 + leading_zeros);
    let mut out = [0u8; 10];
    out[0..2].copy_from_slice(&exponent.to_be_bytes());
    out[2..10].copy_from_slice(&mantissa.to_be_bytes());
    out
}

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
        if hdr[3] == 0xFF || hdr[4] == 0xFF || hdr[6..10].iter().any(|&b| (b & 0x80) != 0) {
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

fn parse_comm_encoding(
    is_aifc: bool,
    compression: [u8; 4],
    sample_size_bits: u16,
) -> ToolkitResult<AiffSampleEncoding> {
    if !is_aifc {
        return match sample_size_bits {
            8 => Ok(AiffSampleEncoding::PcmBe8),
            16 => Ok(AiffSampleEncoding::PcmBe16),
            24 => Ok(AiffSampleEncoding::PcmBe24),
            32 => Ok(AiffSampleEncoding::PcmBe32),
            _ => Err(ToolkitError::MalformedAudio {
                format: AudioFormat::Aiff,
                reason: format!("Unsupported AIFF PCM bit depth: {sample_size_bits}."),
            }),
        };
    }

    match &compression {
        b"NONE" | b"none" | b"TWOS" | b"twos" => match sample_size_bits {
            8 => Ok(AiffSampleEncoding::PcmBe8),
            16 => Ok(AiffSampleEncoding::PcmBe16),
            24 => Ok(AiffSampleEncoding::PcmBe24),
            32 => Ok(AiffSampleEncoding::PcmBe32),
            _ => Err(ToolkitError::MalformedAudio {
                format: AudioFormat::Aiff,
                reason: format!("Unsupported AIFC integer PCM bit depth: {sample_size_bits}."),
            }),
        },
        b"sowt" | b"SOWT" => match sample_size_bits {
            8 => Ok(AiffSampleEncoding::PcmLe8),
            16 => Ok(AiffSampleEncoding::PcmLe16),
            24 => Ok(AiffSampleEncoding::PcmLe24),
            32 => Ok(AiffSampleEncoding::PcmLe32),
            _ => Err(ToolkitError::MalformedAudio {
                format: AudioFormat::Aiff,
                reason: format!("Unsupported AIFC sowt bit depth: {sample_size_bits}."),
            }),
        },
        b"in24" | b"IN24" => Ok(AiffSampleEncoding::PcmBe24),
        b"in32" | b"IN32" => Ok(AiffSampleEncoding::PcmBe32),
        b"fl32" | b"FL32" => Ok(AiffSampleEncoding::FloatBe32),
        b"fl64" | b"FL64" => Ok(AiffSampleEncoding::FloatBe64),
        b"alaw" | b"ALAW" => Ok(AiffSampleEncoding::ALaw),
        b"ulaw" | b"ULAW" => Ok(AiffSampleEncoding::MuLaw),
        other => Err(ToolkitError::UnsupportedAudioCodec {
            format: AudioFormat::Aiff,
            codec: String::from_utf8_lossy(other).into_owned(),
        }),
    }
}

struct AiffDecodeStream {
    input: Box<dyn AudioMediaSource>,
    info: AudioStreamInfo,
    tags: AudioTags,
    encoding: AiffSampleEncoding,
    frame_bytes: u64,
    frames_remaining: u64,
    raw_buf: Vec<u8>,
}

impl AudioDecodeStream for AiffDecodeStream {
    fn stream_info(&self) -> &AudioStreamInfo {
        &self.info
    }

    fn tags(&self) -> &AudioTags {
        &self.tags
    }

    fn next_chunk(&mut self, ctx: &AudioConversionContext<'_>) -> ToolkitResult<Option<PcmChunk>> {
        ctx.cancel.check()?;
        if self.frames_remaining == 0 {
            return Ok(None);
        }

        let channels = self.info.channels as usize;
        let max_frames = ctx.limits.max_chunk_frames.max(1) as u64;
        let take_frames = self.frames_remaining.min(max_frames) as usize;
        let bytes_needed = (take_frames as u64)
            .checked_mul(self.frame_bytes)
            .ok_or_else(|| ToolkitError::MalformedAudio {
                format: AudioFormat::Aiff,
                reason: "AIFF read size overflow.".to_string(),
            })? as usize;

        self.raw_buf.resize(bytes_needed, 0);
        self.input
            .read_exact(&mut self.raw_buf[..bytes_needed])
            .map_err(|_| ToolkitError::MalformedAudio {
                format: AudioFormat::Aiff,
                reason: "Unexpected EOF while reading AIFF audio samples.".to_string(),
            })?;

        let sample_count = take_frames
            .checked_mul(channels)
            .ok_or_else(|| ToolkitError::MalformedAudio {
                format: AudioFormat::Aiff,
                reason: "AIFF sample buffer size overflow.".to_string(),
            })?;
        let mut samples = Vec::with_capacity(sample_count);

        match self.encoding {
            AiffSampleEncoding::PcmBe8 | AiffSampleEncoding::PcmLe8 => {
                for &b in &self.raw_buf[..bytes_needed] {
                    samples.push((b as i8) as f32 / 128.0);
                }
            }
            AiffSampleEncoding::PcmBe16 => {
                for &c in self.raw_buf[..bytes_needed].as_chunks::<2>().0 {
                    samples.push(i16::from_be_bytes(c) as f32 / 32_768.0);
                }
            }
            AiffSampleEncoding::PcmLe16 => {
                for &c in self.raw_buf[..bytes_needed].as_chunks::<2>().0 {
                    samples.push(i16::from_le_bytes(c) as f32 / 32_768.0);
                }
            }
            AiffSampleEncoding::PcmBe24 => {
                for &c in self.raw_buf[..bytes_needed].as_chunks::<3>().0 {
                    let raw = ((c[0] as i32) << 24) | ((c[1] as i32) << 16) | ((c[2] as i32) << 8);
                    let signed = raw >> 8;
                    samples.push(signed as f32 / 8_388_608.0);
                }
            }
            AiffSampleEncoding::PcmLe24 => {
                for &c in self.raw_buf[..bytes_needed].as_chunks::<3>().0 {
                    let raw = ((c[2] as i32) << 24) | ((c[1] as i32) << 16) | ((c[0] as i32) << 8);
                    let signed = raw >> 8;
                    samples.push(signed as f32 / 8_388_608.0);
                }
            }
            AiffSampleEncoding::PcmBe32 => {
                for &c in self.raw_buf[..bytes_needed].as_chunks::<4>().0 {
                    let signed = i32::from_be_bytes(c);
                    samples.push((signed as f64 / 2_147_483_648.0) as f32);
                }
            }
            AiffSampleEncoding::PcmLe32 => {
                for &c in self.raw_buf[..bytes_needed].as_chunks::<4>().0 {
                    let signed = i32::from_le_bytes(c);
                    samples.push((signed as f64 / 2_147_483_648.0) as f32);
                }
            }
            AiffSampleEncoding::FloatBe32 => {
                for &c in self.raw_buf[..bytes_needed].as_chunks::<4>().0 {
                    let val = f32::from_be_bytes(c);
                    samples.push(super::dsp::sanitize_finite(val));
                }
            }
            AiffSampleEncoding::FloatBe64 => {
                for &c in self.raw_buf[..bytes_needed].as_chunks::<8>().0 {
                    let val = f64::from_be_bytes(c);
                    samples.push(super::dsp::sanitize_finite(val as f32));
                }
            }
            AiffSampleEncoding::ALaw => {
                for &b in &self.raw_buf[..bytes_needed] {
                    samples.push(decode_alaw(b));
                }
            }
            AiffSampleEncoding::MuLaw => {
                for &b in &self.raw_buf[..bytes_needed] {
                    samples.push(decode_mulaw(b));
                }
            }
        }

        self.frames_remaining -= take_frames as u64;
        let chunk = PcmChunk::new_interleaved(samples, channels).ok_or_else(|| {
            ToolkitError::MalformedAudio {
                format: AudioFormat::Aiff,
                reason: "Decoded AIFF chunk is not aligned to channel count.".to_string(),
            }
        })?;
        Ok(Some(chunk))
    }
}

impl AudioDecoder for AiffDecoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Aiff
    }

    fn open(
        &self,
        mut input: Box<dyn AudioMediaSource>,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        ctx.cancel.check()?;
        let stream_end = input.seek(SeekFrom::End(0))?;
        let start = skip_leading_id3v2(input.as_mut(), stream_end);
        if stream_end.saturating_sub(start) < 12 {
            return Err(ToolkitError::MalformedAudio {
                format: AudioFormat::Aiff,
                reason: "AIFF file is too short.".to_string(),
            });
        }

        input.seek(SeekFrom::Start(start))?;
        let mut form_hdr = [0u8; 12];
        input.read_exact(&mut form_hdr)?;
        if &form_hdr[0..4] != b"FORM" {
            return Err(ToolkitError::MalformedAudio {
                format: AudioFormat::Aiff,
                reason: "Missing FORM container marker.".to_string(),
            });
        }
        let is_aifc = match &form_hdr[8..12] {
            b"AIFF" => false,
            b"AIFC" => true,
            _ => {
                return Err(ToolkitError::MalformedAudio {
                    format: AudioFormat::Aiff,
                    reason: "Unsupported FORM type (expected AIFF or AIFC).".to_string(),
                });
            }
        };

        let mut comm_info: Option<(u8, u32, u32, AiffSampleEncoding)> = None;
        let mut ssnd_info: Option<(u64, u64)> = None;
        let mut tags = AudioTags::default();

        for _ in 0..MAX_AIFF_CHUNKS {
            ctx.cancel.check()?;
            let pos = input.stream_position()?;
            if stream_end.saturating_sub(pos) < 8 {
                break;
            }
            let mut ch_hdr = [0u8; 8];
            input.read_exact(&mut ch_hdr)?;
            let chunk_id = &ch_hdr[0..4];
            let chunk_size = u32::from_be_bytes([ch_hdr[4], ch_hdr[5], ch_hdr[6], ch_hdr[7]]) as u64;
            let payload_start = pos.saturating_add(8);
            let payload_end = payload_start.saturating_add(chunk_size);
            if payload_end > stream_end {
                return Err(ToolkitError::MalformedAudio {
                    format: AudioFormat::Aiff,
                    reason: "AIFF chunk extends past end of file.".to_string(),
                });
            }
            let next_pos = payload_end.saturating_add(chunk_size & 1).min(stream_end);

            match chunk_id {
                b"COMM" => {
                    let min_len = if is_aifc { 22 } else { 18 };
                    if chunk_size < min_len {
                        return Err(ToolkitError::MalformedAudio {
                            format: AudioFormat::Aiff,
                            reason: "AIFF COMM chunk is truncated.".to_string(),
                        });
                    }
                    let mut comm = [0u8; 22];
                    input.read_exact(&mut comm[..min_len as usize])?;
                    let channels_raw = i16::from_be_bytes([comm[0], comm[1]]);
                    let channels = u8::try_from(channels_raw)
                        .ok()
                        .filter(|&c| c > 0)
                        .ok_or_else(|| ToolkitError::MalformedAudio {
                            format: AudioFormat::Aiff,
                            reason: format!("Invalid AIFF channel count: {channels_raw}."),
                        })?;
                    let num_sample_frames =
                        u32::from_be_bytes([comm[2], comm[3], comm[4], comm[5]]);
                    let sample_bits_raw = i16::from_be_bytes([comm[6], comm[7]]);
                    let sample_bits = u16::try_from(sample_bits_raw).unwrap_or(0);
                    let sample_rate = parse_ieee80_extended(&comm[8..18]).ok_or_else(|| {
                        ToolkitError::MalformedAudio {
                            format: AudioFormat::Aiff,
                            reason: "Invalid 80-bit IEEE extended sample rate in COMM chunk."
                                .to_string(),
                        }
                    })?;
                    let compression = if is_aifc {
                        [comm[18], comm[19], comm[20], comm[21]]
                    } else {
                        *b"NONE"
                    };
                    let encoding = parse_comm_encoding(is_aifc, compression, sample_bits)?;
                    comm_info = Some((channels, num_sample_frames, sample_rate, encoding));
                }
                b"SSND" => {
                    if chunk_size < 8 {
                        return Err(ToolkitError::MalformedAudio {
                            format: AudioFormat::Aiff,
                            reason: "AIFF SSND chunk is truncated.".to_string(),
                        });
                    }
                    let mut ssnd_hdr = [0u8; 8];
                    input.read_exact(&mut ssnd_hdr)?;
                    let offset = u32::from_be_bytes([
                        ssnd_hdr[0],
                        ssnd_hdr[1],
                        ssnd_hdr[2],
                        ssnd_hdr[3],
                    ]) as u64;
                    let block_size = u32::from_be_bytes([
                        ssnd_hdr[4],
                        ssnd_hdr[5],
                        ssnd_hdr[6],
                        ssnd_hdr[7],
                    ]);
                    if block_size != 0 {
                        return Err(ToolkitError::UnsupportedAudioCodec {
                            format: AudioFormat::Aiff,
                            codec: "block-aligned SSND".to_string(),
                        });
                    }
                    let audio_start = payload_start
                        .checked_add(8)
                        .and_then(|v| v.checked_add(offset))
                        .ok_or_else(|| ToolkitError::MalformedAudio {
                            format: AudioFormat::Aiff,
                            reason: "AIFF SSND offset overflow.".to_string(),
                        })?;
                    if audio_start > payload_end {
                        return Err(ToolkitError::MalformedAudio {
                            format: AudioFormat::Aiff,
                            reason: "AIFF SSND offset exceeds chunk size.".to_string(),
                        });
                    }
                    let audio_bytes = payload_end.saturating_sub(audio_start);
                    ssnd_info = Some((audio_start, audio_bytes));
                }
                b"NAME" if !ctx.options.strip_metadata && chunk_size <= MAX_AIFF_TEXT_BYTES => {
                    let mut buf = vec![0u8; chunk_size as usize];
                    input.read_exact(&mut buf)?;
                    let text = String::from_utf8_lossy(&buf)
                        .trim_end_matches('\0')
                        .trim()
                        .to_string();
                    if !text.is_empty() {
                        tags.title = Some(text);
                    }
                }
                b"AUTH" if !ctx.options.strip_metadata && chunk_size <= MAX_AIFF_TEXT_BYTES => {
                    let mut buf = vec![0u8; chunk_size as usize];
                    input.read_exact(&mut buf)?;
                    let text = String::from_utf8_lossy(&buf)
                        .trim_end_matches('\0')
                        .trim()
                        .to_string();
                    if !text.is_empty() {
                        tags.artist = Some(text);
                    }
                }
                _ => {}
            }

            if input.seek(SeekFrom::Start(next_pos)).is_err() {
                break;
            }
        }

        let (channels, num_sample_frames, sample_rate_hz, encoding) =
            comm_info.ok_or_else(|| ToolkitError::MalformedAudio {
                format: AudioFormat::Aiff,
                reason: "AIFF file is missing required COMM chunk.".to_string(),
            })?;
        let (audio_start, audio_bytes) =
            ssnd_info.ok_or_else(|| ToolkitError::MalformedAudio {
                format: AudioFormat::Aiff,
                reason: "AIFF file is missing required SSND chunk.".to_string(),
            })?;

        let frame_bytes = (channels as u64)
            .checked_mul(encoding.bytes_per_sample())
            .filter(|&v| v > 0)
            .ok_or_else(|| ToolkitError::MalformedAudio {
                format: AudioFormat::Aiff,
                reason: "Invalid AIFF frame byte size.".to_string(),
            })?;
        let available_frames = audio_bytes / frame_bytes;
        let total_frames = if num_sample_frames > 0 {
            (num_sample_frames as u64).min(available_frames)
        } else {
            available_frames
        };

        input.seek(SeekFrom::Start(audio_start))?;

        Ok(Box::new(AiffDecodeStream {
            input,
            info: AudioStreamInfo {
                source_format: AudioFormat::Aiff,
                sample_rate_hz,
                channels,
                total_frames: Some(total_frames),
                bits_per_sample: encoding.bits_per_sample(),
            },
            tags,
            encoding,
            frame_bytes,
            frames_remaining: total_frames,
            raw_buf: Vec::new(),
        }))
    }
}

fn write_aiff_text_chunk(writer: &mut BufWriter<File>, id: &[u8; 4], text: &str) -> ToolkitResult<u64> {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return Ok(0);
    }
    let clipped_len = bytes.len().min(MAX_AIFF_TEXT_BYTES as usize);
    let size = u32::try_from(clipped_len).map_err(|_| ToolkitError::AudioOutputTooLarge {
        format: AudioFormat::Aiff,
        max_bytes: MAX_IFF_SIZE,
    })?;
    writer.write_all(id)?;
    writer.write_all(&size.to_be_bytes())?;
    writer.write_all(&bytes[..clipped_len])?;
    let mut written = 8u64 + clipped_len as u64;
    if clipped_len & 1 == 1 {
        writer.write_all(&[0])?;
        written += 1;
    }
    Ok(written)
}

struct AiffEncodeStream<'w> {
    writer: Option<BufWriter<File>>,
    _staged_path: PathBuf,
    _guard: StagingFileGuard,
    output: &'w mut dyn Write,
    bit_depth: AudioBitDepth,
    dither: Option<TpdfDither>,
    ssnd_size_offset: u64,
    header_bytes_before_ssnd_audio: u64,
    frames_written: u64,
    audio_bytes_written: u64,
    byte_buf: Vec<u8>,
}

impl AudioEncodeStream for AiffEncodeStream<'_> {
    fn write_chunk(
        &mut self,
        chunk: &PcmChunk,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if chunk.is_empty() {
            return Ok(());
        }

        let bytes_per_sample = match self.bit_depth {
            AudioBitDepth::Bit16 => 2u64,
            AudioBitDepth::Bit24 | AudioBitDepth::Float32 => 3u64,
        };
        let added_frames = chunk.frames() as u64;
        let next_frames = self
            .frames_written
            .checked_add(added_frames)
            .ok_or(ToolkitError::AudioOutputTooLarge {
                format: AudioFormat::Aiff,
                max_bytes: MAX_IFF_SIZE,
            })?;
        if next_frames > MAX_IFF_SIZE {
            return Err(ToolkitError::AudioOutputTooLarge {
                format: AudioFormat::Aiff,
                max_bytes: MAX_IFF_SIZE,
            });
        }

        let added_bytes = (chunk.interleaved().len() as u64)
            .checked_mul(bytes_per_sample)
            .ok_or(ToolkitError::AudioOutputTooLarge {
                format: AudioFormat::Aiff,
                max_bytes: MAX_IFF_SIZE,
            })?;
        let next_audio_bytes = self
            .audio_bytes_written
            .checked_add(added_bytes)
            .ok_or(ToolkitError::AudioOutputTooLarge {
                format: AudioFormat::Aiff,
                max_bytes: MAX_IFF_SIZE,
            })?;
        let padded_audio = next_audio_bytes.saturating_add(next_audio_bytes & 1);
        let next_form_payload = self
            .header_bytes_before_ssnd_audio
            .saturating_sub(8)
            .checked_add(padded_audio)
            .ok_or(ToolkitError::AudioOutputTooLarge {
                format: AudioFormat::Aiff,
                max_bytes: MAX_IFF_SIZE,
            })?;
        if next_form_payload > MAX_IFF_SIZE || next_audio_bytes.saturating_add(8) > MAX_IFF_SIZE {
            return Err(ToolkitError::AudioOutputTooLarge {
                format: AudioFormat::Aiff,
                max_bytes: MAX_IFF_SIZE,
            });
        }

        self.byte_buf.clear();
        self.byte_buf.reserve(added_bytes as usize);
        match self.bit_depth {
            AudioBitDepth::Bit16 => {
                for &sample in chunk.interleaved() {
                    let quantized = quantize_i16(sample, self.dither.as_mut());
                    self.byte_buf.extend_from_slice(&quantized.to_be_bytes());
                }
            }
            AudioBitDepth::Bit24 | AudioBitDepth::Float32 => {
                for &sample in chunk.interleaved() {
                    let quantized = quantize_i24(sample, self.dither.as_mut());
                    let be = quantized.to_be_bytes();
                    self.byte_buf.extend_from_slice(&be[1..4]);
                }
            }
        }

        let writer = self.writer.as_mut().ok_or_else(|| {
            ToolkitError::MalformedAudio {
                format: AudioFormat::Aiff,
                reason: "AIFF encoder stream is already closed.".to_string(),
            }
        })?;
        writer.write_all(&self.byte_buf)?;

        self.frames_written = next_frames;
        self.audio_bytes_written = next_audio_bytes;
        Ok(())
    }

    fn finish(mut self: Box<Self>, ctx: &AudioConversionContext<'_>) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        let mut writer = self.writer.take().ok_or_else(|| {
            ToolkitError::MalformedAudio {
                format: AudioFormat::Aiff,
                reason: "AIFF encoder stream is already closed.".to_string(),
            }
        })?;

        // Even-pad odd SSND payload; SSND ckSize excludes pad byte while FORM ckSize includes it.
        if self.audio_bytes_written & 1 == 1 {
            writer.write_all(&[0])?;
        }
        writer.flush()?;

        let mut file = writer
            .into_inner()
            .map_err(|err| ToolkitError::Io(err.into_error()))?;
        let total_file_len = file.seek(SeekFrom::End(0))?;
        let form_size = total_file_len.saturating_sub(8);
        let ssnd_size = self.audio_bytes_written.saturating_add(8);
        if form_size > MAX_IFF_SIZE || ssnd_size > MAX_IFF_SIZE || self.frames_written > MAX_IFF_SIZE {
            return Err(ToolkitError::AudioOutputTooLarge {
                format: AudioFormat::Aiff,
                max_bytes: MAX_IFF_SIZE,
            });
        }

        // Back-patch FORM size at offset 4, COMM.numSampleFrames at offset 22, SSND size at recorded offset.
        file.seek(SeekFrom::Start(4))?;
        file.write_all(&(form_size as u32).to_be_bytes())?;
        file.seek(SeekFrom::Start(22))?;
        file.write_all(&(self.frames_written as u32).to_be_bytes())?;
        file.seek(SeekFrom::Start(self.ssnd_size_offset))?;
        file.write_all(&(ssnd_size as u32).to_be_bytes())?;
        file.flush()?;

        file.seek(SeekFrom::Start(0))?;
        stream_copy_with_cancel(&mut file, self.output, ctx.cancel)?;
        self.output.flush()?;
        Ok(())
    }
}

impl AudioEncoder for AiffEncoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Aiff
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
        let bit_depth = match options.bit_depth {
            AudioBitDepth::Bit16 => AudioBitDepth::Bit16,
            AudioBitDepth::Bit24 | AudioBitDepth::Float32 => AudioBitDepth::Bit24,
        };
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
        let sample_bits: u16 = match spec.bit_depth {
            AudioBitDepth::Bit16 => 16,
            AudioBitDepth::Bit24 | AudioBitDepth::Float32 => 24,
        };

        let staged_path = ctx
            .staging_dir
            .file_path(&format!("aiff-stage-{}.aiff", next_audio_stage_seq()));
        let file = OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .open(&staged_path)?;
        let guard = StagingFileGuard {
            path: staged_path.clone(),
        };

        let mut writer = BufWriter::with_capacity(STREAM_COPY_CHUNK_BYTES, file);
        // FORM header (12 bytes): offset 4 is form ckSize placeholder.
        writer.write_all(b"FORM")?;
        writer.write_all(&0u32.to_be_bytes())?;
        writer.write_all(b"AIFF")?;

        // COMM chunk (26 bytes): offset 22 is numSampleFrames placeholder.
        writer.write_all(b"COMM")?;
        writer.write_all(&18u32.to_be_bytes())?;
        writer.write_all(&(spec.channels as u16).to_be_bytes())?;
        writer.write_all(&0u32.to_be_bytes())?;
        writer.write_all(&sample_bits.to_be_bytes())?;
        writer.write_all(&encode_f80_be(spec.sample_rate_hz))?;

        let mut header_bytes = 12u64 + 26u64;
        if !ctx.options.strip_metadata && !tags.is_empty() {
            if let Some(title) = tags.title.as_deref() {
                header_bytes += write_aiff_text_chunk(&mut writer, b"NAME", title)?;
            }
            if let Some(artist) = tags.artist.as_deref() {
                header_bytes += write_aiff_text_chunk(&mut writer, b"AUTH", artist)?;
            }
        }

        let ssnd_size_offset = header_bytes + 4;
        writer.write_all(b"SSND")?;
        writer.write_all(&8u32.to_be_bytes())?; // placeholder (8 + audio_bytes)
        writer.write_all(&0u32.to_be_bytes())?; // offset
        writer.write_all(&0u32.to_be_bytes())?; // blockSize
        header_bytes += 16;

        Ok(Box::new(AiffEncodeStream {
            writer: Some(writer),
            _staged_path: staged_path,
            _guard: guard,
            output,
            bit_depth: spec.bit_depth,
            dither: spec.dither.then(TpdfDither::new),
            ssnd_size_offset,
            header_bytes_before_ssnd_audio: header_bytes,
            frames_written: 0,
            audio_bytes_written: 0,
            byte_buf: Vec::new(),
        }))
    }
}
