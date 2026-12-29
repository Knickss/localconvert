use std::collections::HashMap;
use std::io::{Read, Seek, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::engines::CancellationToken;
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{
    AudioCodecSummary, EngineTier, FormatRole, VideoCodecId, VideoFormat,
};
use crate::io::TempJobDir;

pub mod codecs;
pub mod containers;
pub mod frame;
pub mod gif_video;
pub mod nal_bitstream;
pub mod remux;
pub mod transcode;
pub mod transform;

static VIDEO_STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn next_video_stage_seq() -> u64 {
    VIDEO_STAGE_COUNTER.fetch_add(1, Ordering::Relaxed)
}

pub const MIN_VIDEO_FPS: u16 = 1;
pub const MAX_VIDEO_FPS: u16 = 120;
pub const DEFAULT_GIF_FPS: u16 = 15;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoQualityPreset {
    #[default]
    Auto,
    High,
    Balanced,
    Compact,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoResolutionPreset {
    #[default]
    #[serde(rename = "original")]
    Original,
    #[serde(rename = "1080p")]
    P1080,
    #[serde(rename = "720p")]
    P720,
    #[serde(rename = "480p")]
    P480,
    #[serde(rename = "360p")]
    P360,
}

impl VideoResolutionPreset {
    pub const fn max_bounds(self) -> Option<(u32, u32)> {
        match self {
            VideoResolutionPreset::Original => None,
            VideoResolutionPreset::P1080 => Some((1920, 1080)),
            VideoResolutionPreset::P720 => Some((1280, 720)),
            VideoResolutionPreset::P480 => Some((854, 480)),
            VideoResolutionPreset::P360 => Some((640, 360)),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoTrimRange {
    #[serde(default)]
    pub start_ms: Option<u64>,
    #[serde(default)]
    pub end_ms: Option<u64>,
}

impl VideoTrimRange {
    pub fn is_empty(&self) -> bool {
        self.start_ms.is_none() && self.end_ms.is_none()
    }

    pub fn is_valid(&self) -> bool {
        match (self.start_ms, self.end_ms) {
            (Some(start), Some(end)) => end > start,
            (None, Some(0)) => false,
            _ => true,
        }
    }

    pub fn validate(&self) -> ToolkitResult<()> {
        if self.is_valid() {
            Ok(())
        } else {
            Err(ToolkitError::InvalidVideoTrimRange {
                start_ms: self.start_ms.unwrap_or(0),
                end_ms: self.end_ms,
            })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoConversionOptions {
    #[serde(default)]
    pub quality: VideoQualityPreset,
    #[serde(default)]
    pub resolution: VideoResolutionPreset,
    #[serde(default)]
    pub fps: Option<u16>,
    #[serde(default)]
    pub mute_audio: bool,
    #[serde(default = "default_true")]
    pub strip_metadata: bool,
    #[serde(default)]
    pub trim: Option<VideoTrimRange>,
    #[serde(default = "default_true")]
    pub gif_loop: bool,
}

impl Default for VideoConversionOptions {
    fn default() -> Self {
        Self {
            quality: VideoQualityPreset::Auto,
            resolution: VideoResolutionPreset::Original,
            fps: None,
            mute_audio: false,
            strip_metadata: true,
            trim: None,
            gif_loop: true,
        }
    }
}

impl VideoConversionOptions {
    pub fn validate(&self) -> ToolkitResult<()> {
        if let Some(trim) = self.trim {
            trim.validate()?;
        }
        Ok(())
    }

    pub fn normalized(&self) -> Self {
        let fps = self
            .fps
            .filter(|&f| f > 0)
            .map(|f| f.clamp(MIN_VIDEO_FPS, MAX_VIDEO_FPS));
        let trim = self.trim.filter(|range| !range.is_empty() && range.is_valid());
        Self {
            quality: self.quality,
            resolution: self.resolution,
            fps,
            mute_audio: self.mute_audio,
            strip_metadata: self.strip_metadata,
            trim,
            gif_loop: self.gif_loop,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoSafetyLimits {
    pub max_dimension: u32,
    pub max_pixels: u64,
    pub max_duration_secs: u64,
    pub max_gif_frames: usize,
    pub max_default_gif_width: u32,
}

impl VideoSafetyLimits {
    pub const fn desktop() -> Self {
        Self {
            max_dimension: 4_096,
            max_pixels: 8_900_000,
            max_duration_secs: 7_200, // 2 hours
            max_gif_frames: 600,
            max_default_gif_width: 960,
        }
    }

    pub const fn mobile() -> Self {
        Self {
            max_dimension: 2_560,
            max_pixels: 3_700_000,
            max_duration_secs: 1_800, // 30 minutes
            max_gif_frames: 300,
            max_default_gif_width: 640,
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

    pub fn validate_dimensions(&self, width: u32, height: u32) -> ToolkitResult<()> {
        let pixels = (width as u64).saturating_mul(height as u64);
        if width == 0
            || height == 0
            || width > self.max_dimension
            || height > self.max_dimension
            || pixels > self.max_pixels
        {
            return Err(ToolkitError::VideoDimensionsTooLarge {
                width,
                height,
                max_dimension: self.max_dimension,
                max_pixels: self.max_pixels,
            });
        }
        Ok(())
    }

    pub fn validate_duration_ms(&self, duration_ms: u64) -> ToolkitResult<()> {
        let duration_secs = duration_ms.div_ceil(1000);
        if duration_secs > self.max_duration_secs {
            return Err(ToolkitError::VideoDurationTooLong {
                duration_secs,
                max_duration_secs: self.max_duration_secs,
            });
        }
        Ok(())
    }
}

impl Default for VideoSafetyLimits {
    fn default() -> Self {
        Self::for_current_platform()
    }
}

pub trait VideoMediaSource: Read + Seek + Send + Sync {}
impl<T: Read + Seek + Send + Sync> VideoMediaSource for T {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackKind {
    Video,
    Audio,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DemuxedPacket {
    pub track: TrackKind,
    pub pts_us: i64,
    pub dts_us: i64,
    pub duration_us: Option<u64>,
    pub is_keyframe: bool,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoTrackConfig {
    pub codec: VideoCodecId,
    pub coded_width: u32,
    pub coded_height: u32,
    pub rotation_degrees: u16,
    pub fps: Option<f64>,
    pub timescale: u32,
    pub codec_config: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTrackConfig {
    pub codec: AudioCodecSummary,
    pub sample_rate_hz: u32,
    pub channels: u8,
    pub bits_per_sample: Option<u8>,
    pub codec_config: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoContainerInfo {
    pub format: VideoFormat,
    pub duration_ms: Option<u64>,
    pub video_track: Option<VideoTrackConfig>,
    pub audio_track: Option<AudioTrackConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Yuv420Frame {
    pub width: u32,
    pub height: u32,
    pub y_plane: Vec<u8>,
    pub u_plane: Vec<u8>,
    pub v_plane: Vec<u8>,
    pub y_stride: usize,
    pub u_stride: usize,
    pub v_stride: usize,
    pub pts_us: i64,
    pub duration_us: Option<u64>,
}

impl Yuv420Frame {
    pub fn new_packed(width: u32, height: u32, pts_us: i64) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let w = width as usize;
        let h = height as usize;
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);
        let y_len = w.checked_mul(h)?;
        let c_len = cw.checked_mul(ch)?;
        Some(Self {
            width,
            height,
            y_plane: vec![0u8; y_len],
            u_plane: vec![128u8; c_len],
            v_plane: vec![128u8; c_len],
            y_stride: w,
            u_stride: cw,
            v_stride: cw,
            pts_us,
            duration_us: None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub pts_us: i64,
    pub duration_us: Option<u64>,
}

impl RgbaFrame {
    pub fn new(width: u32, height: u32, pixels: Vec<u8>, pts_us: i64) -> Option<Self> {
        let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
        if width == 0 || height == 0 || pixels.len() != expected {
            return None;
        }
        Some(Self {
            width,
            height,
            pixels,
            pts_us,
            duration_us: None,
        })
    }
}

pub struct VideoConversionContext<'a> {
    pub options: &'a VideoConversionOptions,
    pub limits: &'a VideoSafetyLimits,
    pub cancel: &'a CancellationToken,
    pub staging_dir: &'a TempJobDir,
}

pub trait VideoDemuxStream {
    fn info(&self) -> &VideoContainerInfo;

    fn next_packet(
        &mut self,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Option<DemuxedPacket>>;

    /// Seeks the demuxer to the nearest random-access keyframe at or before `target_us`.
    /// Returns `Ok(true)` when supported and repositioned, or `Ok(false)` for sequential demuxers.
    fn seek_to_keyframe(
        &mut self,
        _target_us: i64,
        _ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<bool> {
        Ok(false)
    }
}

pub trait VideoDemuxer: Send + Sync {
    fn format(&self) -> VideoFormat;

    fn open(
        &self,
        input: Box<dyn VideoMediaSource>,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoDemuxStream>>;
}

pub trait VideoMuxStream {
    fn write_packet(
        &mut self,
        packet: &DemuxedPacket,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<()>;

    fn finish(self: Box<Self>, ctx: &VideoConversionContext<'_>) -> ToolkitResult<()>;
}

pub trait VideoMuxer: Send + Sync {
    fn format(&self) -> VideoFormat;

    fn open<'w>(
        &self,
        video_track: &VideoTrackConfig,
        audio_track: Option<&AudioTrackConfig>,
        output: &'w mut dyn Write,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoMuxStream + 'w>>;
}

pub trait VideoFrameDecodeSession {
    fn push_packet(
        &mut self,
        packet: &DemuxedPacket,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<Yuv420Frame>>;

    fn flush(&mut self, ctx: &VideoConversionContext<'_>) -> ToolkitResult<Vec<Yuv420Frame>>;
}

pub trait VideoFrameDecoder: Send + Sync {
    fn codec(&self) -> VideoCodecId;

    fn open(
        &self,
        config: &VideoTrackConfig,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoFrameDecodeSession>>;
}

pub trait VideoFrameEncodeSession {
    fn track_config(&self) -> &VideoTrackConfig;

    fn push_frame(
        &mut self,
        frame: &Yuv420Frame,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<DemuxedPacket>>;

    fn finish(
        self: Box<Self>,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<DemuxedPacket>>;
}

pub trait VideoFrameEncoder: Send + Sync {
    fn codec(&self) -> VideoCodecId;

    fn open(
        &self,
        width: u32,
        height: u32,
        fps: f64,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoFrameEncodeSession>>;
}

/// Pluggable MediaEngine boundary for direct container-to-container or specialized video engines.
pub trait DirectVideoEngine: Send + Sync {
    fn name(&self) -> &str;

    fn tier(&self) -> EngineTier;

    fn supports(&self, source: VideoFormat, target: VideoFormat) -> bool;

    fn convert(
        &self,
        source: VideoFormat,
        target: VideoFormat,
        input: Box<dyn VideoMediaSource>,
        output: &mut dyn Write,
        ctx: &VideoConversionContext<'_>,
        on_progress: &mut dyn FnMut(u8, &str),
    ) -> ToolkitResult<()>;
}

#[derive(Default)]
pub struct VideoConverterRegistry {
    demuxers: HashMap<VideoFormat, Arc<dyn VideoDemuxer>>,
    muxers: HashMap<VideoFormat, Arc<dyn VideoMuxer>>,
    frame_decoders: HashMap<VideoCodecId, Arc<dyn VideoFrameDecoder>>,
    frame_encoders: HashMap<VideoCodecId, Arc<dyn VideoFrameEncoder>>,
    direct_engines: Vec<Arc<dyn DirectVideoEngine>>,
}

impl VideoConverterRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_builtin_engines() -> Self {
        let mut registry = Self::new();
        registry.register_modern_container_engines();
        registry.register_legacy_container_engines();
        registry.register_core_video_codecs();
        registry.register_open_web_and_gif_engines();
        registry
    }

    pub fn register_open_web_and_gif_engines(&mut self) {
        self.register_demuxer(Arc::new(gif_video::GifDemuxer));
        let _ = self.register_muxer(Arc::new(gif_video::GifMuxer));

        self.register_frame_decoder(Arc::new(codecs::vp9::Vp9FrameDecoder));
        self.register_frame_decoder(Arc::new(codecs::vp8::Vp8FrameDecoder));
        self.register_frame_decoder(Arc::new(codecs::av1::Av1FrameDecoder));
        self.register_frame_decoder(Arc::new(gif_video::GifFrameDecoder));

        self.register_frame_encoder(Arc::new(codecs::vp9::Vp9FrameEncoder));
        self.register_frame_encoder(Arc::new(gif_video::GifFrameEncoder));
    }

    pub fn register_modern_container_engines(&mut self) {
        self.register_demuxer(Arc::new(containers::isobmff::Mp4Demuxer));
        self.register_demuxer(Arc::new(containers::isobmff::MovDemuxer));
        self.register_demuxer(Arc::new(containers::isobmff::ThreeGpDemuxer));
        self.register_demuxer(Arc::new(containers::ebml::MkvDemuxer));
        self.register_demuxer(Arc::new(containers::ebml::WebmDemuxer));

        let _ = self.register_muxer(Arc::new(containers::isobmff::Mp4Muxer));
        let _ = self.register_muxer(Arc::new(containers::isobmff::MovMuxer));
        let _ = self.register_muxer(Arc::new(containers::ebml::MkvMuxer));
        let _ = self.register_muxer(Arc::new(containers::ebml::WebmMuxer));
    }

    pub fn register_legacy_container_engines(&mut self) {
        self.register_demuxer(Arc::new(containers::avi::AviDemuxer));
        self.register_demuxer(Arc::new(containers::mpegts::TsDemuxer));
        self.register_demuxer(Arc::new(containers::flv::FlvDemuxer));

        let _ = self.register_muxer(Arc::new(containers::avi::AviMuxer));
    }

    pub fn register_core_video_codecs(&mut self) {
        self.register_frame_decoder(Arc::new(codecs::h264::H264FrameDecoder));
        self.register_frame_decoder(Arc::new(codecs::mjpeg::MjpegFrameDecoder));
        self.register_frame_decoder(Arc::new(codecs::mjpeg::RawDibFrameDecoder));
        self.register_frame_decoder(Arc::new(codecs::hevc::HevcFrameDecoder));

        self.register_frame_encoder(Arc::new(codecs::h264::H264FrameEncoder));
        self.register_frame_encoder(Arc::new(codecs::mjpeg::MjpegFrameEncoder));
    }

    pub fn register_demuxer(&mut self, demuxer: Arc<dyn VideoDemuxer>) {
        self.demuxers.insert(demuxer.format(), demuxer);
    }

    pub fn register_muxer(&mut self, muxer: Arc<dyn VideoMuxer>) -> ToolkitResult<()> {
        let format = muxer.format();
        if format.role() == FormatRole::InputOnly {
            return Err(ToolkitError::CannotRegisterInputOnlyVideoWriter(format));
        }
        self.muxers.insert(format, muxer);
        Ok(())
    }

    pub fn register_frame_decoder(&mut self, decoder: Arc<dyn VideoFrameDecoder>) {
        self.frame_decoders.insert(decoder.codec(), decoder);
    }

    pub fn register_frame_encoder(&mut self, encoder: Arc<dyn VideoFrameEncoder>) {
        self.frame_encoders.insert(encoder.codec(), encoder);
    }

    pub fn register_direct_engine(&mut self, engine: Arc<dyn DirectVideoEngine>) {
        self.direct_engines.push(engine);
    }

    pub fn has_demuxer(&self, format: VideoFormat) -> bool {
        self.demuxers.contains_key(&format)
    }

    pub fn has_muxer(&self, format: VideoFormat) -> bool {
        self.muxers.contains_key(&format)
    }

    pub fn has_frame_decoder(&self, codec: &VideoCodecId) -> bool {
        self.frame_decoders.contains_key(codec)
    }

    pub fn has_frame_encoder(&self, codec: &VideoCodecId) -> bool {
        self.frame_encoders.contains_key(codec)
    }

    pub fn demuxer(&self, format: VideoFormat) -> Option<&Arc<dyn VideoDemuxer>> {
        self.demuxers.get(&format)
    }

    pub fn muxer(&self, format: VideoFormat) -> Option<&Arc<dyn VideoMuxer>> {
        self.muxers.get(&format)
    }

    pub fn frame_decoder(&self, codec: &VideoCodecId) -> Option<&Arc<dyn VideoFrameDecoder>> {
        self.frame_decoders.get(codec)
    }

    pub fn frame_encoder(&self, codec: &VideoCodecId) -> Option<&Arc<dyn VideoFrameEncoder>> {
        self.frame_encoders.get(codec)
    }

    pub fn can_convert(&self, source: VideoFormat, target: VideoFormat) -> bool {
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
        self.has_demuxer(source) && self.has_muxer(target)
    }

    pub fn convert(
        &self,
        source: VideoFormat,
        target: VideoFormat,
        input: Box<dyn VideoMediaSource>,
        output: &mut dyn Write,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<()> {
        self.convert_with_progress(source, target, input, output, ctx, |_, _| {})
    }

    pub fn convert_with_progress<F>(
        &self,
        source: VideoFormat,
        target: VideoFormat,
        input: Box<dyn VideoMediaSource>,
        output: &mut dyn Write,
        ctx: &VideoConversionContext<'_>,
        mut on_progress: F,
    ) -> ToolkitResult<()>
    where
        F: FnMut(u8, &str),
    {
        if source == target || !target.is_output_supported() {
            return Err(ToolkitError::UnsupportedVideoConversion {
                source_format: source,
                target_format: target,
            });
        }

        ctx.options.validate()?;
        ctx.cancel.check()?;

        if let Some(engine) = self
            .direct_engines
            .iter()
            .find(|engine| engine.supports(source, target))
        {
            engine.convert(source, target, input, output, ctx, &mut on_progress)?;
            ctx.cancel.check()?;
            return Ok(());
        }

        let demuxer = self
            .demuxers
            .get(&source)
            .ok_or(ToolkitError::MissingVideoEngine {
                source_format: source,
                target_format: target,
            })?;
        let muxer = self
            .muxers
            .get(&target)
            .ok_or(ToolkitError::MissingVideoEngine {
                source_format: source,
                target_format: target,
            })?;

        on_progress(5, "Opening video container…");
        let mut demux_stream = demuxer.open(input, ctx)?;
        let container_info = demux_stream.info().clone();
        let video_track = container_info
            .video_track
            .ok_or(ToolkitError::NoVideoTrack { format: source })?;
        if video_track.coded_width > ctx.limits.max_dimension
            || video_track.coded_height > ctx.limits.max_dimension
        {
            return Err(ToolkitError::VideoDimensionsTooLarge {
                width: video_track.coded_width,
                height: video_track.coded_height,
                max_dimension: ctx.limits.max_dimension,
                max_pixels: ctx.limits.max_pixels,
            });
        }
        if video_track.coded_width > 0 && video_track.coded_height > 0 {
            ctx.limits
                .validate_dimensions(video_track.coded_width, video_track.coded_height)?;
        }
        if let Some(duration_ms) = container_info.duration_ms {
            ctx.limits.validate_duration_ms(duration_ms)?;
        }
        ctx.cancel.check()?;

        if remux::can_stream_copy_video(source, target, &video_track, ctx.options) {
            return remux::remux_stream(
                source,
                target,
                demux_stream.as_mut(),
                muxer.as_ref(),
                output,
                ctx,
                &mut on_progress,
            );
        }

        transcode::transcode_stream(
            self,
            source,
            target,
            demux_stream.as_mut(),
            muxer.as_ref(),
            output,
            ctx,
            &mut on_progress,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    struct MockMuxer {
        format: VideoFormat,
    }

    impl VideoMuxer for MockMuxer {
        fn format(&self) -> VideoFormat {
            self.format
        }

        fn open<'w>(
            &self,
            _video_track: &VideoTrackConfig,
            _audio_track: Option<&AudioTrackConfig>,
            _output: &'w mut dyn Write,
            _ctx: &VideoConversionContext<'_>,
        ) -> ToolkitResult<Box<dyn VideoMuxStream + 'w>> {
            Err(ToolkitError::MissingVideoEngine {
                source_format: self.format,
                target_format: self.format,
            })
        }
    }

    struct MockDirectVideoEngine {
        cancel_during_run: bool,
    }

    impl DirectVideoEngine for MockDirectVideoEngine {
        fn name(&self) -> &str {
            "mock-video"
        }

        fn tier(&self) -> EngineTier {
            EngineTier::Embedded
        }

        fn supports(&self, source: VideoFormat, target: VideoFormat) -> bool {
            source == VideoFormat::Mkv && target == VideoFormat::Mp4
        }

        fn convert(
            &self,
            _source: VideoFormat,
            _target: VideoFormat,
            _input: Box<dyn VideoMediaSource>,
            output: &mut dyn Write,
            ctx: &VideoConversionContext<'_>,
            on_progress: &mut dyn FnMut(u8, &str),
        ) -> ToolkitResult<()> {
            on_progress(50, "Remuxing packets…");
            if self.cancel_during_run {
                ctx.cancel.cancel();
            }
            ctx.cancel.check()?;
            output.write_all(b"mock-mp4")?;
            on_progress(95, "Finalizing output…");
            Ok(())
        }
    }

    #[test]
    fn options_defaults_serde_and_validation() {
        let defaults = VideoConversionOptions::deserialize(
            serde::de::value::MapDeserializer::<_, serde::de::value::Error>::new(
                std::iter::empty::<(&str, &str)>(),
            ),
        )
        .expect("deserialize empty options");
        assert_eq!(defaults.quality, VideoQualityPreset::Auto);
        assert_eq!(defaults.resolution, VideoResolutionPreset::Original);
        assert_eq!(defaults.fps, None);
        assert!(!defaults.mute_audio);
        assert!(defaults.strip_metadata);
        assert!(defaults.gif_loop);
        assert_eq!(defaults.trim, None);

        let quality = VideoQualityPreset::deserialize(
            serde::de::value::StrDeserializer::<serde::de::value::Error>::new("compact"),
        )
        .expect("deserialize quality");
        let resolution = VideoResolutionPreset::deserialize(
            serde::de::value::StrDeserializer::<serde::de::value::Error>::new("720p"),
        )
        .expect("deserialize resolution");
        let parsed = VideoConversionOptions {
            quality,
            resolution,
            fps: Some(240),
            ..VideoConversionOptions::default()
        };
        assert_eq!(parsed.quality, VideoQualityPreset::Compact);
        assert_eq!(parsed.resolution.max_bounds(), Some((1280, 720)));
        assert_eq!(parsed.normalized().fps, Some(MAX_VIDEO_FPS));

        let invalid_trim = VideoConversionOptions {
            trim: Some(VideoTrimRange {
                start_ms: Some(5000),
                end_ms: Some(3000),
            }),
            ..VideoConversionOptions::default()
        };
        assert!(matches!(
            invalid_trim.validate(),
            Err(ToolkitError::InvalidVideoTrimRange {
                start_ms: 5000,
                end_ms: Some(3000)
            })
        ));
    }

    #[test]
    fn safety_limits_validate_dimensions_and_duration() {
        let desktop = VideoSafetyLimits::desktop();
        assert!(desktop.validate_dimensions(3840, 2160).is_ok());
        assert!(matches!(
            desktop.validate_dimensions(4096, 4096),
            Err(ToolkitError::VideoDimensionsTooLarge { .. })
        ));
        assert!(matches!(
            desktop.validate_duration_ms(7_201_000),
            Err(ToolkitError::VideoDurationTooLong { .. })
        ));

        let mobile = VideoSafetyLimits::mobile();
        assert!(mobile.validate_dimensions(1920, 1080).is_ok());
        assert!(matches!(
            mobile.validate_dimensions(3840, 2160),
            Err(ToolkitError::VideoDimensionsTooLarge { .. })
        ));
        assert!(matches!(
            mobile.validate_duration_ms(1_801_000),
            Err(ToolkitError::VideoDurationTooLong { .. })
        ));
    }

    #[test]
    fn registry_rejects_input_only_muxers_and_dispatches_direct_engine() {
        let mut registry = VideoConverterRegistry::new();
        for rescue in VideoFormat::INPUT_ONLY {
            let err = registry
                .register_muxer(Arc::new(MockMuxer { format: rescue }))
                .expect_err("input-only muxer must be rejected");
            assert!(matches!(err, ToolkitError::CannotRegisterInputOnlyVideoWriter(f) if f == rescue));
        }

        let staging = TempJobDir::new("video-registry-test").expect("create staging");
        let options = VideoConversionOptions::default();
        let limits = VideoSafetyLimits::desktop();
        let cancel = CancellationToken::new();
        let ctx = VideoConversionContext {
            options: &options,
            limits: &limits,
            cancel: &cancel,
            staging_dir: &staging,
        };

        let mut out = Vec::new();
        let missing = registry
            .convert(
                VideoFormat::Mkv,
                VideoFormat::Mp4,
                Box::new(Cursor::new(Vec::new())),
                &mut out,
                &ctx,
            )
            .expect_err("missing engine");
        assert!(matches!(missing, ToolkitError::MissingVideoEngine { .. }));

        registry.register_direct_engine(Arc::new(MockDirectVideoEngine {
            cancel_during_run: false,
        }));
        assert!(registry.can_convert(VideoFormat::Mkv, VideoFormat::Mp4));
        assert!(!registry.can_convert(VideoFormat::Mkv, VideoFormat::Mkv));
        assert!(!registry.can_convert(VideoFormat::Mkv, VideoFormat::Ts));

        let mut events = Vec::new();
        registry
            .convert_with_progress(
                VideoFormat::Mkv,
                VideoFormat::Mp4,
                Box::new(Cursor::new(Vec::new())),
                &mut out,
                &ctx,
                |pct, stage| events.push((pct, stage.to_string())),
            )
            .expect("direct convert");
        assert_eq!(out, b"mock-mp4");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0, 50);
        assert_eq!(events[1].0, 95);

        let bad_opts = VideoConversionOptions {
            trim: Some(VideoTrimRange {
                start_ms: Some(2000),
                end_ms: Some(2000),
            }),
            ..VideoConversionOptions::default()
        };
        let bad_ctx = VideoConversionContext {
            options: &bad_opts,
            limits: &limits,
            cancel: &cancel,
            staging_dir: &staging,
        };
        let err = registry
            .convert(
                VideoFormat::Mkv,
                VideoFormat::Mp4,
                Box::new(Cursor::new(Vec::new())),
                &mut Vec::new(),
                &bad_ctx,
            )
            .expect_err("invalid trim");
        assert!(matches!(err, ToolkitError::InvalidVideoTrimRange { .. }));

        let mut cancel_reg = VideoConverterRegistry::new();
        cancel_reg.register_direct_engine(Arc::new(MockDirectVideoEngine {
            cancel_during_run: true,
        }));
        let fresh_cancel = CancellationToken::new();
        let cancel_ctx = VideoConversionContext {
            options: &options,
            limits: &limits,
            cancel: &fresh_cancel,
            staging_dir: &staging,
        };
        let canceled_err = cancel_reg
            .convert(
                VideoFormat::Mkv,
                VideoFormat::Mp4,
                Box::new(Cursor::new(Vec::new())),
                &mut Vec::new(),
                &cancel_ctx,
            )
            .expect_err("canceled");
        assert!(matches!(canceled_err, ToolkitError::Canceled));
    }

    #[test]
    fn builtin_registry_wires_modern_containers() {
        let registry = VideoConverterRegistry::with_builtin_engines();
        for src in [
            VideoFormat::Mp4,
            VideoFormat::Mov,
            VideoFormat::ThreeGp,
            VideoFormat::Mkv,
            VideoFormat::Webm,
        ] {
            assert!(registry.has_demuxer(src), "missing demuxer for {src}");
        }
        for dst in [
            VideoFormat::Mp4,
            VideoFormat::Mov,
            VideoFormat::Mkv,
            VideoFormat::Webm,
        ] {
            assert!(registry.has_muxer(dst), "missing muxer for {dst}");
        }
        for rescue in VideoFormat::INPUT_ONLY {
            assert!(!registry.has_muxer(rescue), "unexpected muxer for {rescue}");
        }
        assert!(registry.can_convert(VideoFormat::Mkv, VideoFormat::Mp4));
        assert!(registry.can_convert(VideoFormat::Mp4, VideoFormat::Mov));
        assert!(registry.can_convert(VideoFormat::ThreeGp, VideoFormat::Mp4));
        assert!(registry.can_convert(VideoFormat::Webm, VideoFormat::Mkv));
    }

    #[test]
    fn builtin_registry_wires_legacy_containers() {
        let registry = VideoConverterRegistry::with_builtin_engines();
        for src in [VideoFormat::Avi, VideoFormat::Ts, VideoFormat::Flv] {
            assert!(registry.has_demuxer(src), "missing demuxer for {src}");
        }
        assert!(registry.has_muxer(VideoFormat::Avi));
        assert!(!registry.has_muxer(VideoFormat::Ts));
        assert!(!registry.has_muxer(VideoFormat::Flv));
        assert!(!registry.has_muxer(VideoFormat::ThreeGp));
        assert!(registry.can_convert(VideoFormat::Ts, VideoFormat::Mp4));
        assert!(registry.can_convert(VideoFormat::Ts, VideoFormat::Mkv));
        assert!(registry.can_convert(VideoFormat::Ts, VideoFormat::Mov));
        assert!(registry.can_convert(VideoFormat::Flv, VideoFormat::Mp4));
        assert!(registry.can_convert(VideoFormat::Flv, VideoFormat::Mkv));
        assert!(registry.can_convert(VideoFormat::Avi, VideoFormat::Mp4));
    }
}
