use std::fs::OpenOptions;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::PathBuf;

use rusty_flac::Encoder as RustyFlacEncoder;

use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::AudioFormat;

use super::dsp::{quantize_i16, quantize_i24, should_enable_dither, TpdfDither};
use super::symphonia_decoder::open_symphonia_stream;
use super::{
    next_audio_stage_seq, stream_copy_with_cancel, AudioBitDepth, AudioChannelMode,
    AudioConversionContext, AudioConversionOptions, AudioDecodeStream, AudioDecoder,
    AudioEncodeSpec, AudioEncodeStream, AudioEncoder, AudioMediaSource, AudioStreamInfo,
    AudioTags, PcmChunk, StagingFileGuard, STREAM_COPY_CHUNK_BYTES,
};

const MAX_FLAC_SAMPLE_RATE_HZ: u32 = 655_350;
const MAX_FLAC_CHANNELS: u8 = 8;
const MAX_FLAC_METADATA_BLOCK_LEN: usize = 0x00FF_FFFF;

pub struct FlacDecoder;
pub struct FlacEncoder;

fn build_vorbis_comment_block(tags: &AudioTags) -> Option<Vec<u8>> {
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
    if comments.is_empty() {
        return None;
    }

    let mut payload = Vec::new();
    // Empty vendor string (little-endian length 0).
    payload.extend_from_slice(&0u32.to_le_bytes());
    let count = u32::try_from(comments.len()).ok()?;
    payload.extend_from_slice(&count.to_le_bytes());
    for comment in comments {
        let bytes = comment.as_bytes();
        let len = u32::try_from(bytes.len()).ok()?;
        if payload.len().saturating_add(4).saturating_add(bytes.len()) > MAX_FLAC_METADATA_BLOCK_LEN {
            break;
        }
        payload.extend_from_slice(&len.to_le_bytes());
        payload.extend_from_slice(bytes);
    }

    if payload.len() > MAX_FLAC_METADATA_BLOCK_LEN {
        return None;
    }

    let len_be = (payload.len() as u32).to_be_bytes();
    let mut block = Vec::with_capacity(4 + payload.len());
    // is_last = 1 (0x80) | block_type = VORBIS_COMMENT (4) => 0x84
    block.push(0x84);
    block.extend_from_slice(&len_be[1..4]);
    block.extend_from_slice(&payload);
    Some(block)
}

impl AudioDecoder for FlacDecoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Flac
    }

    fn open(
        &self,
        input: Box<dyn AudioMediaSource>,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        open_symphonia_stream(AudioFormat::Flac, input, AudioTags::default(), ctx)
    }
}

struct FlacEncodeStream<'w> {
    encoder: Option<RustyFlacEncoder>,
    writer: Option<BufWriter<std::fs::File>>,
    _staged_path: PathBuf,
    _guard: StagingFileGuard,
    output: &'w mut dyn Write,
    bit_depth: AudioBitDepth,
    dither: Option<TpdfDither>,
    sample_buf: Vec<i32>,
}

impl AudioEncodeStream for FlacEncodeStream<'_> {
    fn write_chunk(
        &mut self,
        chunk: &PcmChunk,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if chunk.is_empty() {
            return Ok(());
        }

        self.sample_buf.clear();
        self.sample_buf.reserve(chunk.interleaved().len());
        match self.bit_depth {
            AudioBitDepth::Bit16 => {
                for &sample in chunk.interleaved() {
                    self.sample_buf
                        .push(quantize_i16(sample, self.dither.as_mut()) as i32);
                }
            }
            AudioBitDepth::Bit24 | AudioBitDepth::Float32 => {
                for &sample in chunk.interleaved() {
                    self.sample_buf
                        .push(quantize_i24(sample, self.dither.as_mut()));
                }
            }
        }

        let encoder = self.encoder.as_mut().ok_or_else(|| {
            ToolkitError::MalformedAudio {
                format: AudioFormat::Flac,
                reason: "FLAC encoder stream is already closed.".to_string(),
            }
        })?;
        encoder
            .push_interleaved(&self.sample_buf)
            .map_err(|err| ToolkitError::MalformedAudio {
                format: AudioFormat::Flac,
                reason: format!("FLAC encode error: {err}"),
            })?;

        let writer = self.writer.as_mut().ok_or_else(|| {
            ToolkitError::MalformedAudio {
                format: AudioFormat::Flac,
                reason: "FLAC output staging stream is already closed.".to_string(),
            }
        })?;
        for frame in encoder.take_frames() {
            ctx.cancel.check()?;
            writer.write_all(&frame.data)?;
        }

        Ok(())
    }

    fn finish(mut self: Box<Self>, ctx: &AudioConversionContext<'_>) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        let encoder = self.encoder.take().ok_or_else(|| {
            ToolkitError::MalformedAudio {
                format: AudioFormat::Flac,
                reason: "FLAC encoder stream is already closed.".to_string(),
            }
        })?;
        let mut writer = self.writer.take().ok_or_else(|| {
            ToolkitError::MalformedAudio {
                format: AudioFormat::Flac,
                reason: "FLAC output staging stream is already closed.".to_string(),
            }
        })?;

        let (tail_frames, final_info) = encoder.finish_frames();
        for frame in tail_frames {
            ctx.cancel.check()?;
            writer.write_all(&frame.data)?;
        }
        writer.flush()?;

        let mut file = writer
            .into_inner()
            .map_err(|err| ToolkitError::Io(err.into_error()))?;
        // Overwrite the 34-byte STREAMINFO body at fixed offset 8 (after "fLaC" + 4-byte block header).
        file.seek(SeekFrom::Start(8))?;
        file.write_all(&final_info.to_bytes())?;
        file.flush()?;

        file.seek(SeekFrom::Start(0))?;
        stream_copy_with_cancel(&mut file, self.output, ctx.cancel)?;
        self.output.flush()?;
        Ok(())
    }
}

impl AudioEncoder for FlacEncoder {
    fn format(&self) -> AudioFormat {
        AudioFormat::Flac
    }

    fn negotiate_spec(
        &self,
        source_info: &AudioStreamInfo,
        options: &AudioConversionOptions,
    ) -> AudioEncodeSpec {
        let sample_rate_hz = options
            .sample_rate_hz
            .unwrap_or(source_info.sample_rate_hz)
            .clamp(1, MAX_FLAC_SAMPLE_RATE_HZ);
        let channels = match options.channels {
            AudioChannelMode::Mono => 1,
            AudioChannelMode::Stereo => 2,
            AudioChannelMode::Auto => {
                if source_info.channels <= MAX_FLAC_CHANNELS {
                    source_info.channels
                } else {
                    2
                }
            }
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
        let bps: u32 = match spec.bit_depth {
            AudioBitDepth::Bit16 => 16,
            AudioBitDepth::Bit24 | AudioBitDepth::Float32 => 24,
        };

        let mut encoder = RustyFlacEncoder::new(spec.sample_rate_hz, spec.channels as u32, bps)
            .map_err(|err| ToolkitError::MalformedAudio {
                format: AudioFormat::Flac,
                reason: format!("Failed to initialize FLAC encoder: {err}"),
            })?;
        encoder.set_compression_level(5);

        let comment_block = if ctx.options.strip_metadata || tags.is_empty() {
            None
        } else {
            build_vorbis_comment_block(tags)
        };

        let staged_path = ctx
            .staging_dir
            .file_path(&format!("flac-stage-{}.flac", next_audio_stage_seq()));
        let file = OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .open(&staged_path)?;
        let guard = StagingFileGuard {
            path: staged_path.clone(),
        };

        let mut writer = BufWriter::with_capacity(STREAM_COPY_CHUNK_BYTES, file);
        let placeholder = encoder.stream_info_placeholder().to_bytes();
        writer.write_all(b"fLaC")?;
        let streaminfo_flag = if comment_block.is_some() { 0x00u8 } else { 0x80u8 };
        writer.write_all(&[streaminfo_flag, 0x00, 0x00, 0x22])?;
        writer.write_all(&placeholder)?;
        if let Some(block) = comment_block {
            writer.write_all(&block)?;
        }

        Ok(Box::new(FlacEncodeStream {
            encoder: Some(encoder),
            writer: Some(writer),
            _staged_path: staged_path,
            _guard: guard,
            output,
            bit_depth: spec.bit_depth,
            dither: spec.dither.then(TpdfDither::new),
            sample_buf: Vec::new(),
        }))
    }
}
