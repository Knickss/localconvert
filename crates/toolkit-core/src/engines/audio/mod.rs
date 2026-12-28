use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::engines::CancellationToken;
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{AudioFormat, EngineTier, FormatRole};
use crate::io::TempJobDir;

pub mod aac_m4a;
pub mod aiff;
pub mod dsp;
pub mod extract_isobmff;
pub mod extract_mkv;
pub mod flac;
pub mod mp3;
pub mod ogg_vorbis;
pub mod opus;
pub mod symphonia_decoder;
pub mod wav;

pub(crate) const STREAM_COPY_CHUNK_BYTES: usize = 64 * 1024;
static AUDIO_STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn next_audio_stage_seq() -> u64 {
    AUDIO_STAGE_COUNTER.fetch_add(1, Ordering::Relaxed)
}

pub(crate) struct StagingFileGuard {
    pub(crate) path: PathBuf,
}

impl Drop for StagingFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub(crate) fn stream_copy_with_cancel(
    reader: &mut File,
    writer: &mut dyn Write,
    cancel: &CancellationToken,
) -> ToolkitResult<u64> {
    let mut buf = vec![0u8; STREAM_COPY_CHUNK_BYTES];
    let mut total = 0u64;
    loop {
        cancel.check()?;
        let read = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        };
        writer.write_all(&buf[..read])?;
        total = total.saturating_add(read as u64);
    }
    Ok(total)
}

pub const MIN_BITRATE_KBPS: u16 = 24;
pub const MAX_BITRATE_KBPS: u16 = 320;
pub const DEFAULT_BITRATE_KBPS: u16 = 192;
pub const MIN_SAMPLE_RATE_HZ: u32 = 8_000;
pub const MAX_SAMPLE_RATE_HZ: u32 = 192_000;
pub const DEFAULT_CHUNK_FRAMES: usize = 4_096;
pub const MAX_CHUNK_FRAMES: usize = 8_192;

fn default_true() -> bool {
    true
}

fn default_bitrate_kbps() -> u16 {
    DEFAULT_BITRATE_KBPS
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioChannelMode {
    #[default]
    Auto,
    Stereo,
    Mono,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioBitDepth {
    #[default]
    Bit16,
    Bit24,
    Float32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioTrimRange {
    #[serde(default)]
    pub start_ms: Option<u64>,
    #[serde(default)]
    pub end_ms: Option<u64>,
}

impl AudioTrimRange {
    pub fn is_empty(&self) -> bool {
        self.start_ms.is_none() && self.end_ms.is_none()
    }

    pub fn is_valid(&self) -> bool {
        match (self.start_ms, self.end_ms) {
            (Some(start), Some(end)) => end > start,
            _ => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioConversionOptions {
    #[serde(default = "default_bitrate_kbps")]
    pub bitrate_kbps: u16,
    #[serde(default)]
    pub sample_rate_hz: Option<u32>,
    #[serde(default)]
    pub channels: AudioChannelMode,
    #[serde(default)]
    pub bit_depth: AudioBitDepth,
    #[serde(default = "default_true")]
    pub strip_metadata: bool,
    #[serde(default)]
    pub trim: Option<AudioTrimRange>,
}

impl Default for AudioConversionOptions {
    fn default() -> Self {
        Self {
            bitrate_kbps: DEFAULT_BITRATE_KBPS,
            sample_rate_hz: None,
            channels: AudioChannelMode::Auto,
            bit_depth: AudioBitDepth::Bit16,
            strip_metadata: true,
            trim: None,
        }
    }
}

impl AudioConversionOptions {
    pub fn clamped_bitrate_kbps(&self) -> u16 {
        self.bitrate_kbps.clamp(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS)
    }

    pub fn with_bitrate_kbps(mut self, bitrate_kbps: u16) -> Self {
        self.bitrate_kbps = bitrate_kbps.clamp(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS);
        self
    }

    pub fn normalized(&self) -> Self {
        let sample_rate_hz = self
            .sample_rate_hz
            .filter(|&sr| sr > 0)
            .map(|sr| sr.clamp(MIN_SAMPLE_RATE_HZ, MAX_SAMPLE_RATE_HZ));
        let trim = self.trim.filter(|range| !range.is_empty() && range.is_valid());
        Self {
            bitrate_kbps: self.clamped_bitrate_kbps(),
            sample_rate_hz,
            channels: self.channels,
            bit_depth: self.bit_depth,
            strip_metadata: self.strip_metadata,
            trim,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioSafetyLimits {
    pub max_sample_rate_hz: u32,
    pub max_channels: u8,
    pub max_duration_secs: u64,
    pub max_chunk_frames: usize,
}

impl AudioSafetyLimits {
    pub const fn desktop() -> Self {
        Self {
            max_sample_rate_hz: 384_000,
            max_channels: 16,
            max_duration_secs: 43_200, // 12 hours
            max_chunk_frames: MAX_CHUNK_FRAMES,
        }
    }

    pub const fn mobile() -> Self {
        Self {
            max_sample_rate_hz: 192_000,
            max_channels: 8,
            max_duration_secs: 14_400, // 4 hours
            max_chunk_frames: DEFAULT_CHUNK_FRAMES,
        }
    }

    pub const fn for_current_platform() -> Self {
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            Self::mobile()
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            Self::desktop()
        }
    }

    pub fn validate_stream_info(
        &self,
        format: AudioFormat,
        info: &AudioStreamInfo,
    ) -> ToolkitResult<()> {
        if info.sample_rate_hz == 0 || info.sample_rate_hz > self.max_sample_rate_hz {
            return Err(ToolkitError::MalformedAudio {
                format,
                reason: format!(
                    "Invalid or unsupported sample rate ({} Hz; max {} Hz).",
                    info.sample_rate_hz, self.max_sample_rate_hz
                ),
            });
        }
        if info.channels == 0 || info.channels > self.max_channels {
            return Err(ToolkitError::MalformedAudio {
                format,
                reason: format!(
                    "Invalid or unsupported channel count ({}; max {}).",
                    info.channels, self.max_channels
                ),
            });
        }
        if let Some(duration_ms) = info.duration_ms() {
            let duration_secs = duration_ms.div_ceil(1000);
            if duration_secs > self.max_duration_secs {
                return Err(ToolkitError::AudioDurationTooLong {
                    duration_secs,
                    max_duration_secs: self.max_duration_secs,
                });
            }
        }
        Ok(())
    }
}

impl Default for AudioSafetyLimits {
    fn default() -> Self {
        Self::for_current_platform()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioStreamInfo {
    pub source_format: AudioFormat,
    pub sample_rate_hz: u32,
    pub channels: u8,
    pub total_frames: Option<u64>,
    pub bits_per_sample: Option<u8>,
}

impl AudioStreamInfo {
    pub fn duration_ms(&self) -> Option<u64> {
        let frames = self.total_frames?;
        if self.sample_rate_hz == 0 {
            return None;
        }
        let ms = (frames as u128).saturating_mul(1000) / (self.sample_rate_hz as u128);
        Some(ms.min(u64::MAX as u128) as u64)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioEncodeSpec {
    pub sample_rate_hz: u32,
    pub source_sample_rate_hz: u32,
    pub channels: u8,
    pub bit_depth: AudioBitDepth,
    pub bitrate_kbps: u16,
    #[serde(default)]
    pub dither: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioTags {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub year: Option<String>,
    #[serde(default)]
    pub track_number: Option<String>,
    #[serde(default)]
    pub genre: Option<String>,
}

impl AudioTags {
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.artist.is_none()
            && self.album.is_none()
            && self.year.is_none()
            && self.track_number.is_none()
            && self.genre.is_none()
    }

    pub fn sanitized(&self) -> Self {
        fn clean(value: &Option<String>) -> Option<String> {
            value
                .as_deref()
                .map(|s| {
                    s.chars()
                        .filter(|ch| !ch.is_control() || *ch == ' ')
                        .collect::<String>()
                        .trim()
                        .to_string()
                })
                .filter(|s| !s.is_empty())
        }

        Self {
            title: clean(&self.title),
            artist: clean(&self.artist),
            album: clean(&self.album),
            year: clean(&self.year),
            track_number: clean(&self.track_number),
            genre: clean(&self.genre),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PcmChunk {
    samples: Vec<f32>,
    channels: usize,
    frames: usize,
}

impl PcmChunk {
    pub fn new_interleaved(samples: Vec<f32>, channels: usize) -> Option<Self> {
        if channels == 0 || !samples.len().is_multiple_of(channels) {
            return None;
        }
        let frames = samples.len() / channels;
        Some(Self {
            samples,
            channels,
            frames,
        })
    }

    pub fn from_planar(planes: &[Vec<f32>]) -> Option<Self> {
        let channels = planes.len();
        if channels == 0 {
            return None;
        }
        let frames = planes[0].len();
        if planes.iter().any(|plane| plane.len() != frames) {
            return None;
        }
        let total = frames.checked_mul(channels)?;
        let mut samples = Vec::with_capacity(total);
        for frame_idx in 0..frames {
            for plane in planes {
                samples.push(plane[frame_idx]);
            }
        }
        Some(Self {
            samples,
            channels,
            frames,
        })
    }

    pub fn to_planar(&self) -> Vec<Vec<f32>> {
        let mut planes = vec![Vec::with_capacity(self.frames); self.channels];
        for frame in self.samples.chunks_exact(self.channels) {
            for (ch, &sample) in frame.iter().enumerate() {
                planes[ch].push(sample);
            }
        }
        planes
    }

    pub fn frames(&self) -> usize {
        self.frames
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn is_empty(&self) -> bool {
        self.frames == 0
    }

    pub fn interleaved(&self) -> &[f32] {
        &self.samples
    }

    pub fn interleaved_mut(&mut self) -> &mut [f32] {
        &mut self.samples
    }
}

pub trait AudioMediaSource: Read + Seek + Send + Sync {}
impl<T: Read + Seek + Send + Sync> AudioMediaSource for T {}

pub struct AudioConversionContext<'a> {
    pub options: &'a AudioConversionOptions,
    pub limits: &'a AudioSafetyLimits,
    pub cancel: &'a CancellationToken,
    pub staging_dir: &'a TempJobDir,
}

pub trait AudioDecodeStream {
    fn stream_info(&self) -> &AudioStreamInfo;

    fn tags(&self) -> &AudioTags;

    fn next_chunk(&mut self, ctx: &AudioConversionContext<'_>) -> ToolkitResult<Option<PcmChunk>>;
}

pub trait AudioDecoder: Send + Sync {
    fn format(&self) -> AudioFormat;

    fn open(
        &self,
        input: Box<dyn AudioMediaSource>,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>>;
}

pub trait AudioEncodeStream {
    fn write_chunk(
        &mut self,
        chunk: &PcmChunk,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<()>;

    fn finish(self: Box<Self>, ctx: &AudioConversionContext<'_>) -> ToolkitResult<()>;
}

pub trait AudioEncoder: Send + Sync {
    fn format(&self) -> AudioFormat;

    fn negotiate_spec(
        &self,
        source_info: &AudioStreamInfo,
        options: &AudioConversionOptions,
    ) -> AudioEncodeSpec;

    fn open<'w>(
        &self,
        spec: AudioEncodeSpec,
        tags: &AudioTags,
        output: &'w mut dyn Write,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioEncodeStream + 'w>>;
}

pub trait DirectAudioEngine: Send + Sync {
    fn name(&self) -> &str;

    fn tier(&self) -> EngineTier;

    fn supports(&self, source: AudioFormat, target: AudioFormat) -> bool;

    fn convert(
        &self,
        source: AudioFormat,
        target: AudioFormat,
        input: Box<dyn AudioMediaSource>,
        output: &mut dyn Write,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<()>;
}

#[derive(Default)]
pub struct AudioConverterRegistry {
    decoders: HashMap<AudioFormat, Arc<dyn AudioDecoder>>,
    encoders: HashMap<AudioFormat, Arc<dyn AudioEncoder>>,
    direct_engines: Vec<Arc<dyn DirectAudioEngine>>,
}

impl AudioConverterRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_builtin_engines() -> Self {
        let mut registry = Self::new();
        registry.register_lossless_engines();
        registry.register_lossy_engines();
        registry.register_video_extraction_engines();
        registry
    }

    pub fn register_video_extraction_engines(&mut self) {
        self.register_decoder(Arc::new(extract_isobmff::Mp4AudioExtractor));
        self.register_decoder(Arc::new(extract_isobmff::MovAudioExtractor));
        self.register_decoder(Arc::new(extract_mkv::MkvAudioExtractor));
        self.register_decoder(Arc::new(extract_mkv::WebmAudioExtractor));
    }

    pub fn register_lossless_engines(&mut self) {
        self.register_decoder(Arc::new(wav::WavDecoder));
        let _ = self.register_encoder(Arc::new(wav::WavEncoder));

        self.register_decoder(Arc::new(aiff::AiffDecoder));
        let _ = self.register_encoder(Arc::new(aiff::AiffEncoder));

        self.register_decoder(Arc::new(flac::FlacDecoder));
        let _ = self.register_encoder(Arc::new(flac::FlacEncoder));
    }

    pub fn register_lossy_engines(&mut self) {
        self.register_decoder(Arc::new(mp3::Mp3Decoder));
        let _ = self.register_encoder(Arc::new(mp3::Mp3Encoder));

        self.register_decoder(Arc::new(ogg_vorbis::OggVorbisDecoder));
        let _ = self.register_encoder(Arc::new(ogg_vorbis::OggVorbisEncoder));

        self.register_decoder(Arc::new(opus::OpusDecoder));
        let _ = self.register_encoder(Arc::new(opus::OpusEncoder));

        self.register_decoder(Arc::new(aac_m4a::AacDecoder));
        let _ = self.register_encoder(Arc::new(aac_m4a::AacEncoder));

        self.register_decoder(Arc::new(aac_m4a::M4aDecoder));
        let _ = self.register_encoder(Arc::new(aac_m4a::M4aEncoder));
    }

    pub fn register_decoder(&mut self, decoder: Arc<dyn AudioDecoder>) {
        self.decoders.insert(decoder.format(), decoder);
    }

    pub fn register_encoder(&mut self, encoder: Arc<dyn AudioEncoder>) -> ToolkitResult<()> {
        let format = encoder.format();
        if format.role() == FormatRole::InputOnly {
            return Err(ToolkitError::CannotRegisterInputOnlyAudioWriter(format));
        }
        self.encoders.insert(format, encoder);
        Ok(())
    }

    pub fn register_direct_engine(&mut self, engine: Arc<dyn DirectAudioEngine>) {
        self.direct_engines.push(engine);
    }

    pub fn has_decoder(&self, format: AudioFormat) -> bool {
        self.decoders.contains_key(&format)
    }

    pub fn has_encoder(&self, format: AudioFormat) -> bool {
        self.encoders.contains_key(&format)
    }

    pub fn can_convert(&self, source: AudioFormat, target: AudioFormat) -> bool {
        if source == target || !target.is_output_supported() {
            return false;
        }
        if self
            .direct_engines
            .iter()
            .any(|engine| engine.supports(source, target))
        {
            return true;
        }
        self.has_decoder(source) && self.has_encoder(target)
    }

    pub fn convert(
        &self,
        source: AudioFormat,
        target: AudioFormat,
        input: Box<dyn AudioMediaSource>,
        output: &mut dyn Write,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<()> {
        self.convert_with_progress(source, target, input, output, ctx, |_, _| {})
    }

    pub fn convert_with_progress<F>(
        &self,
        source: AudioFormat,
        target: AudioFormat,
        input: Box<dyn AudioMediaSource>,
        output: &mut dyn Write,
        ctx: &AudioConversionContext<'_>,
        mut on_progress: F,
    ) -> ToolkitResult<()>
    where
        F: FnMut(u8, &str),
    {
        if source == target || !target.is_output_supported() {
            return Err(ToolkitError::UnsupportedAudioConversion {
                source_format: source,
                target_format: target,
            });
        }

        ctx.cancel.check()?;

        if let Some(engine) = self
            .direct_engines
            .iter()
            .find(|engine| engine.supports(source, target))
        {
            let stage = format!("Converting {} to {}…", source.code(), target.code());
            on_progress(25, &stage);
            engine.convert(source, target, input, output, ctx)?;
            ctx.cancel.check()?;
            on_progress(95, "Finalizing audio…");
            return Ok(());
        }

        let decoder = self
            .decoders
            .get(&source)
            .ok_or(ToolkitError::MissingAudioReader(source))?;
        let encoder = self
            .encoders
            .get(&target)
            .ok_or(ToolkitError::MissingAudioWriter(target))?;

        on_progress(10, "Probing audio stream…");
        let mut decode_stream = decoder.open(input, ctx)?;
        let source_info = *decode_stream.stream_info();
        ctx.limits.validate_stream_info(source, &source_info)?;
        ctx.cancel.check()?;

        let normalized_options = ctx.options.normalized();
        let spec = encoder.negotiate_spec(&source_info, &normalized_options);
        if spec.sample_rate_hz == 0 || spec.sample_rate_hz > ctx.limits.max_sample_rate_hz {
            return Err(ToolkitError::MalformedAudio {
                format: target,
                reason: format!(
                    "Negotiated sample rate ({} Hz) exceeds safety limit ({} Hz).",
                    spec.sample_rate_hz, ctx.limits.max_sample_rate_hz
                ),
            });
        }
        if spec.channels == 0 || spec.channels > ctx.limits.max_channels {
            return Err(ToolkitError::MalformedAudio {
                format: target,
                reason: format!(
                    "Negotiated channel count ({}) exceeds safety limit ({}).",
                    spec.channels, ctx.limits.max_channels
                ),
            });
        }

        let tags = if normalized_options.strip_metadata {
            AudioTags::default()
        } else {
            decode_stream.tags().sanitized()
        };

        let mut dsp_pipeline = dsp::AudioDspPipeline::new(
            &source_info,
            &spec,
            normalized_options.trim,
            ctx.limits.max_chunk_frames,
        )?;
        let mut encode_stream = encoder.open(spec, &tags, output, ctx)?;
        let stream_stage = format!("Transcoding to {}…", target.code());
        let total_frames = match (source_info.total_frames.filter(|&f| f > 0), dsp_pipeline.trim_end_frame()) {
            (Some(total), Some(end)) => Some(total.min(end).max(1)),
            (Some(total), None) => Some(total),
            (None, Some(end)) => Some(end.max(1)),
            (None, None) => None,
        };
        let max_frames = ctx
            .limits
            .max_duration_secs
            .saturating_mul(source_info.sample_rate_hz as u64);
        let mut processed_frames: u64 = 0;
        let mut last_percent: u8 = 15;
        on_progress(last_percent, &stream_stage);

        while let Some(chunk) = decode_stream.next_chunk(ctx)? {
            ctx.cancel.check()?;
            if chunk.is_empty() {
                continue;
            }
            processed_frames = processed_frames.saturating_add(chunk.frames() as u64);
            if max_frames > 0 && processed_frames > max_frames {
                let duration_secs =
                    processed_frames.div_ceil(source_info.sample_rate_hz.max(1) as u64);
                return Err(ToolkitError::AudioDurationTooLong {
                    duration_secs,
                    max_duration_secs: ctx.limits.max_duration_secs,
                });
            }
            dsp_pipeline.push_chunk(&chunk, encode_stream.as_mut(), ctx)?;
            if let Some(total) = total_frames {
                let ratio = (processed_frames as f64 / total as f64).clamp(0.0, 1.0);
                let percent = (15.0 + ratio * 75.0).round() as u8;
                if percent > last_percent {
                    last_percent = percent.min(90);
                    on_progress(last_percent, &stream_stage);
                }
            }
            if dsp_pipeline.is_finished() {
                break;
            }
        }

        ctx.cancel.check()?;
        dsp_pipeline.finish(encode_stream.as_mut(), ctx)?;
        ctx.cancel.check()?;
        on_progress(95, "Finalizing audio…");
        encode_stream.finish(ctx)?;
        ctx.cancel.check()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Mutex;

    use super::*;

    struct MockDecodeStream {
        info: AudioStreamInfo,
        tags: AudioTags,
        chunks: Vec<PcmChunk>,
        cursor: usize,
        cancel_after_first: bool,
    }

    impl AudioDecodeStream for MockDecodeStream {
        fn stream_info(&self) -> &AudioStreamInfo {
            &self.info
        }

        fn tags(&self) -> &AudioTags {
            &self.tags
        }

        fn next_chunk(
            &mut self,
            ctx: &AudioConversionContext<'_>,
        ) -> ToolkitResult<Option<PcmChunk>> {
            if self.cursor >= self.chunks.len() {
                return Ok(None);
            }
            let chunk = self.chunks[self.cursor].clone();
            self.cursor += 1;
            if self.cancel_after_first && self.cursor == 1 {
                ctx.cancel.cancel();
            }
            Ok(Some(chunk))
        }
    }

    struct MockDecoder {
        format: AudioFormat,
        info: AudioStreamInfo,
        tags: AudioTags,
        chunks: Vec<PcmChunk>,
        cancel_after_first: bool,
    }

    impl AudioDecoder for MockDecoder {
        fn format(&self) -> AudioFormat {
            self.format
        }

        fn open(
            &self,
            _input: Box<dyn AudioMediaSource>,
            _ctx: &AudioConversionContext<'_>,
        ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
            Ok(Box::new(MockDecodeStream {
                info: self.info,
                tags: self.tags.clone(),
                chunks: self.chunks.clone(),
                cursor: 0,
                cancel_after_first: self.cancel_after_first,
            }))
        }
    }

    struct MockEncodeStream<'w> {
        output: &'w mut dyn Write,
        frames_written: usize,
        observed_title: Option<String>,
        observed_tags: Arc<Mutex<Option<AudioTags>>>,
    }

    impl AudioEncodeStream for MockEncodeStream<'_> {
        fn write_chunk(
            &mut self,
            chunk: &PcmChunk,
            _ctx: &AudioConversionContext<'_>,
        ) -> ToolkitResult<()> {
            self.frames_written += chunk.frames();
            Ok(())
        }

        fn finish(self: Box<Self>, _ctx: &AudioConversionContext<'_>) -> ToolkitResult<()> {
            *self
                .observed_tags
                .lock()
                .expect("lock observed tags") = self.observed_title.as_ref().map(|t| AudioTags {
                title: Some(t.clone()),
                ..AudioTags::default()
            });
            write!(self.output, "frames={}", self.frames_written)?;
            Ok(())
        }
    }

    struct MockEncoder {
        format: AudioFormat,
        observed_tags: Arc<Mutex<Option<AudioTags>>>,
    }

    impl AudioEncoder for MockEncoder {
        fn format(&self) -> AudioFormat {
            self.format
        }

        fn negotiate_spec(
            &self,
            source_info: &AudioStreamInfo,
            options: &AudioConversionOptions,
        ) -> AudioEncodeSpec {
            let channels = match options.channels {
                AudioChannelMode::Mono => 1,
                AudioChannelMode::Stereo => 2,
                AudioChannelMode::Auto => source_info.channels.min(2),
            };
            AudioEncodeSpec {
                sample_rate_hz: options.sample_rate_hz.unwrap_or(source_info.sample_rate_hz),
                source_sample_rate_hz: source_info.sample_rate_hz,
                channels,
                bit_depth: options.bit_depth,
                bitrate_kbps: options.clamped_bitrate_kbps(),
                dither: false,
            }
        }

        fn open<'w>(
            &self,
            _spec: AudioEncodeSpec,
            tags: &AudioTags,
            output: &'w mut dyn Write,
            _ctx: &AudioConversionContext<'_>,
        ) -> ToolkitResult<Box<dyn AudioEncodeStream + 'w>> {
            Ok(Box::new(MockEncodeStream {
                output,
                frames_written: 0,
                observed_title: tags.title.clone(),
                observed_tags: Arc::clone(&self.observed_tags),
            }))
        }
    }

    struct MockDirectAudioEngine;

    impl DirectAudioEngine for MockDirectAudioEngine {
        fn name(&self) -> &str {
            "mock-direct-audio"
        }

        fn tier(&self) -> EngineTier {
            EngineTier::Embedded
        }

        fn supports(&self, source: AudioFormat, target: AudioFormat) -> bool {
            source == AudioFormat::Mp4 && target == AudioFormat::M4a
        }

        fn convert(
            &self,
            _source: AudioFormat,
            _target: AudioFormat,
            _input: Box<dyn AudioMediaSource>,
            output: &mut dyn Write,
            _ctx: &AudioConversionContext<'_>,
        ) -> ToolkitResult<()> {
            output.write_all(b"direct-mp4-m4a")?;
            Ok(())
        }
    }

    #[test]
    fn audio_options_defaults_clamping_normalization_and_serde() {
        let defaults = AudioConversionOptions::default();
        assert_eq!(defaults.bitrate_kbps, 192);
        assert_eq!(defaults.sample_rate_hz, None);
        assert_eq!(defaults.channels, AudioChannelMode::Auto);
        assert_eq!(defaults.bit_depth, AudioBitDepth::Bit16);
        assert!(defaults.strip_metadata);
        assert!(defaults.trim.is_none());

        assert_eq!(
            AudioConversionOptions::default().with_bitrate_kbps(4).bitrate_kbps,
            MIN_BITRATE_KBPS
        );
        assert_eq!(
            AudioConversionOptions::default().with_bitrate_kbps(999).bitrate_kbps,
            MAX_BITRATE_KBPS
        );

        let normalized = AudioConversionOptions {
            bitrate_kbps: 1,
            sample_rate_hz: Some(999_999),
            channels: AudioChannelMode::Mono,
            bit_depth: AudioBitDepth::Float32,
            strip_metadata: false,
            trim: Some(AudioTrimRange {
                start_ms: Some(5_000),
                end_ms: Some(1_000),
            }),
        }
        .normalized();
        assert_eq!(normalized.bitrate_kbps, MIN_BITRATE_KBPS);
        assert_eq!(normalized.sample_rate_hz, Some(MAX_SAMPLE_RATE_HZ));
        assert!(normalized.trim.is_none());

        let partial = AudioConversionOptions {
            bitrate_kbps: 256,
            sample_rate_hz: Some(48_000),
            channels: AudioChannelMode::Stereo,
            bit_depth: AudioBitDepth::Bit24,
            strip_metadata: false,
            trim: Some(AudioTrimRange {
                start_ms: Some(500),
                end_ms: Some(2_500),
            }),
        };
        let norm = partial.normalized();
        assert_eq!(norm.sample_rate_hz, Some(48_000));
        assert!(norm.trim.is_some());
    }

    #[test]
    fn audio_safety_limits_tags_and_pcm_chunk_roundtrip() {
        let desktop = AudioSafetyLimits::desktop();
        let mobile = AudioSafetyLimits::mobile();

        let valid = AudioStreamInfo {
            source_format: AudioFormat::Wav,
            sample_rate_hz: 48_000,
            channels: 2,
            total_frames: Some(48_000 * 10),
            bits_per_sample: Some(16),
        };
        assert_eq!(valid.duration_ms(), Some(10_000));
        assert!(desktop.validate_stream_info(AudioFormat::Wav, &valid).is_ok());
        assert!(mobile.validate_stream_info(AudioFormat::Wav, &valid).is_ok());

        let too_long = AudioStreamInfo {
            source_format: AudioFormat::Flac,
            sample_rate_hz: 48_000,
            channels: 2,
            total_frames: Some(48_000 * 20_000),
            bits_per_sample: Some(16),
        };
        assert!(matches!(
            mobile.validate_stream_info(AudioFormat::Flac, &too_long),
            Err(ToolkitError::AudioDurationTooLong { .. })
        ));

        let bad_channels = AudioStreamInfo {
            source_format: AudioFormat::Wav,
            sample_rate_hz: 48_000,
            channels: 0,
            total_frames: None,
            bits_per_sample: Some(16),
        };
        assert!(matches!(
            desktop.validate_stream_info(AudioFormat::Wav, &bad_channels),
            Err(ToolkitError::MalformedAudio { .. })
        ));

        let tags = AudioTags {
            title: Some("  Track\0One  ".to_string()),
            artist: Some("   ".to_string()),
            ..AudioTags::default()
        };
        let sanitized = tags.sanitized();
        assert_eq!(sanitized.title.as_deref(), Some("TrackOne"));
        assert_eq!(sanitized.artist, None);

        let chunk = PcmChunk::from_planar(&[vec![0.1, 0.2, 0.3], vec![-0.1, -0.2, -0.3]])
            .expect("valid planar chunk");
        assert_eq!(chunk.frames(), 3);
        assert_eq!(chunk.channels(), 2);
        assert_eq!(chunk.interleaved(), &[0.1, -0.1, 0.2, -0.2, 0.3, -0.3]);
        assert_eq!(
            chunk.to_planar(),
            vec![vec![0.1, 0.2, 0.3], vec![-0.1, -0.2, -0.3]]
        );
        assert!(PcmChunk::new_interleaved(vec![0.1, 0.2, 0.3], 2).is_none());
        assert!(PcmChunk::from_planar(&[vec![0.1, 0.2], vec![0.3]]).is_none());
    }

    #[test]
    fn audio_registry_rejects_input_only_encoders_and_streams_with_cancellation() {
        let mut registry = AudioConverterRegistry::new();
        let observed_tags = Arc::new(Mutex::new(None));

        for video in AudioFormat::INPUT_ONLY {
            let err = registry
                .register_encoder(Arc::new(MockEncoder {
                    format: video,
                    observed_tags: Arc::clone(&observed_tags),
                }))
                .expect_err("input-only encoder must fail");
            assert!(
                matches!(err, ToolkitError::CannotRegisterInputOnlyAudioWriter(f) if f == video)
            );
        }

        let info = AudioStreamInfo {
            source_format: AudioFormat::Wav,
            sample_rate_hz: 48_000,
            channels: 2,
            total_frames: Some(4),
            bits_per_sample: Some(16),
        };
        let chunks = vec![
            PcmChunk::new_interleaved(vec![0.0; 4], 2).expect("chunk 1"),
            PcmChunk::new_interleaved(vec![0.5; 4], 2).expect("chunk 2"),
        ];

        registry.register_decoder(Arc::new(MockDecoder {
            format: AudioFormat::Wav,
            info,
            tags: AudioTags {
                title: Some("  Secret\nTitle  ".to_string()),
                ..AudioTags::default()
            },
            chunks: chunks.clone(),
            cancel_after_first: false,
        }));
        registry
            .register_encoder(Arc::new(MockEncoder {
                format: AudioFormat::Mp3,
                observed_tags: Arc::clone(&observed_tags),
            }))
            .expect("register mp3 encoder");
        registry.register_direct_engine(Arc::new(MockDirectAudioEngine));

        assert!(registry.can_convert(AudioFormat::Wav, AudioFormat::Mp3));
        assert!(registry.can_convert(AudioFormat::Mp4, AudioFormat::M4a));
        assert!(!registry.can_convert(AudioFormat::Wav, AudioFormat::Wav));
        assert!(!registry.can_convert(AudioFormat::Wav, AudioFormat::Mp4));

        let staging = TempJobDir::new("audio-registry-test").expect("staging dir");
        let limits = AudioSafetyLimits::desktop();
        let cancel = CancellationToken::new();

        // Default strip_metadata = true omits tags.
        let strip_opts = AudioConversionOptions::default();
        let ctx_strip = AudioConversionContext {
            options: &strip_opts,
            limits: &limits,
            cancel: &cancel,
            staging_dir: &staging,
        };
        let mut out_strip = Vec::new();
        let mut percents = Vec::new();
        registry
            .convert_with_progress(
                AudioFormat::Wav,
                AudioFormat::Mp3,
                Box::new(Cursor::new(b"wav")),
                &mut out_strip,
                &ctx_strip,
                |pct, _| percents.push(pct),
            )
            .expect("convert wav -> mp3");
        assert_eq!(out_strip, b"frames=4");
        assert_eq!(*observed_tags.lock().expect("lock"), None);
        assert!(percents.windows(2).all(|w| w[1] >= w[0]));
        assert_eq!(percents.first().copied(), Some(10));
        assert_eq!(percents.last().copied(), Some(95));

        // strip_metadata = false forwards sanitized tags.
        let keep_opts = AudioConversionOptions {
            strip_metadata: false,
            ..AudioConversionOptions::default()
        };
        let ctx_keep = AudioConversionContext {
            options: &keep_opts,
            limits: &limits,
            cancel: &cancel,
            staging_dir: &staging,
        };
        let mut out_keep = Vec::new();
        registry
            .convert(
                AudioFormat::Wav,
                AudioFormat::Mp3,
                Box::new(Cursor::new(b"wav")),
                &mut out_keep,
                &ctx_keep,
            )
            .expect("convert keep tags");
        assert_eq!(
            observed_tags
                .lock()
                .expect("lock")
                .as_ref()
                .and_then(|t| t.title.as_deref()),
            Some("SecretTitle")
        );

        // Direct engine fast path.
        let mut direct_out = Vec::new();
        registry
            .convert(
                AudioFormat::Mp4,
                AudioFormat::M4a,
                Box::new(Cursor::new(b"mp4")),
                &mut direct_out,
                &ctx_strip,
            )
            .expect("direct convert");
        assert_eq!(direct_out, b"direct-mp4-m4a");

        // Unknown-length stream exceeding max_duration_secs aborts mid-stream.
        let mut bounded_registry = AudioConverterRegistry::new();
        bounded_registry.register_decoder(Arc::new(MockDecoder {
            format: AudioFormat::Wav,
            info: AudioStreamInfo {
                total_frames: None,
                sample_rate_hz: 2,
                ..info
            },
            tags: AudioTags::default(),
            chunks: vec![
                PcmChunk::new_interleaved(vec![0.0; 4], 2).expect("chunk"),
                PcmChunk::new_interleaved(vec![0.0; 4], 2).expect("chunk"),
            ],
            cancel_after_first: false,
        }));
        bounded_registry
            .register_encoder(Arc::new(MockEncoder {
                format: AudioFormat::Mp3,
                observed_tags: Arc::clone(&observed_tags),
            }))
            .expect("register");
        let tight_limits = AudioSafetyLimits {
            max_duration_secs: 1,
            ..limits
        };
        let tight_ctx = AudioConversionContext {
            options: &strip_opts,
            limits: &tight_limits,
            cancel: &cancel,
            staging_dir: &staging,
        };
        let mut tight_out = Vec::new();
        assert!(matches!(
            bounded_registry.convert(
                AudioFormat::Wav,
                AudioFormat::Mp3,
                Box::new(Cursor::new(b"wav")),
                &mut tight_out,
                &tight_ctx
            ),
            Err(ToolkitError::AudioDurationTooLong { .. })
        ));

        // Pre-canceled and mid-stream canceled conversions.
        cancel.cancel();
        let mut pre_canceled_out = Vec::new();
        assert!(matches!(
            registry.convert(
                AudioFormat::Wav,
                AudioFormat::Mp3,
                Box::new(Cursor::new(b"wav")),
                &mut pre_canceled_out,
                &ctx_strip
            ),
            Err(ToolkitError::Canceled)
        ));

        let mut mid_registry = AudioConverterRegistry::new();
        mid_registry.register_decoder(Arc::new(MockDecoder {
            format: AudioFormat::Wav,
            info,
            tags: AudioTags::default(),
            chunks,
            cancel_after_first: true,
        }));
        mid_registry
            .register_encoder(Arc::new(MockEncoder {
                format: AudioFormat::Mp3,
                observed_tags,
            }))
            .expect("register");
        let fresh_cancel = CancellationToken::new();
        let mid_ctx = AudioConversionContext {
            options: &strip_opts,
            limits: &limits,
            cancel: &fresh_cancel,
            staging_dir: &staging,
        };
        let mut mid_out = Vec::new();
        assert!(matches!(
            mid_registry.convert(
                AudioFormat::Wav,
                AudioFormat::Mp3,
                Box::new(Cursor::new(b"wav")),
                &mut mid_out,
                &mid_ctx
            ),
            Err(ToolkitError::Canceled)
        ));
        assert!(mid_out.is_empty());
    }
}
