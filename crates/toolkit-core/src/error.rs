use thiserror::Error;

use crate::formats::{AudioFormat, DocFormat, ImageFormat, VideoFormat};

#[derive(Debug, Error)]
pub enum ToolkitError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Unsupported or unrecognized document format")]
    UnsupportedFormat,

    #[error("Conversion from {source_format} to {target_format} is not supported")]
    UnsupportedConversion {
        source_format: DocFormat,
        target_format: DocFormat,
    },

    #[error("No reader registered for format {0}")]
    MissingReader(DocFormat),

    #[error("No writer registered for format {0}")]
    MissingWriter(DocFormat),

    #[error("Cannot register a writer for input-only format {0}")]
    CannotRegisterInputOnlyWriter(DocFormat),

    #[error("Malformed {format} document: {reason}")]
    MalformedDocument { format: DocFormat, reason: String },

    #[error("The PDF document is encrypted or password-protected")]
    EncryptedPdf,

    #[error("The PDF appears to be scanned or image-only with no extractable text layer")]
    ScannedPdfNoTextLayer,

    #[error("Unsupported or unrecognized image format")]
    UnsupportedImageFormat,

    #[error("Conversion from {source_format} to {target_format} is not supported")]
    UnsupportedImageConversion {
        source_format: ImageFormat,
        target_format: ImageFormat,
    },

    #[error("No image reader registered for format {0}")]
    MissingImageReader(ImageFormat),

    #[error("No image writer registered for format {0}")]
    MissingImageWriter(ImageFormat),

    #[error("Cannot register a writer for input-only image format {0}")]
    CannotRegisterInputOnlyImageWriter(ImageFormat),

    #[error("Malformed {format} image: {reason}")]
    MalformedImage { format: ImageFormat, reason: String },

    #[error("Unsupported {format} image feature: {reason}")]
    UnsupportedImageFeature { format: ImageFormat, reason: String },

    #[error("Image dimensions {width}x{height} exceed safety limits (max dimension {max_dimension}px, max {max_pixels} pixels)")]
    ImageDimensionsTooLarge {
        width: u32,
        height: u32,
        max_dimension: u32,
        max_pixels: u64,
    },

    #[error("Unsupported or unrecognized audio format")]
    UnsupportedAudioFormat,

    #[error("Conversion from {source_format} to {target_format} is not supported")]
    UnsupportedAudioConversion {
        source_format: AudioFormat,
        target_format: AudioFormat,
    },

    #[error("No audio reader registered for format {0}")]
    MissingAudioReader(AudioFormat),

    #[error("No audio writer registered for format {0}")]
    MissingAudioWriter(AudioFormat),

    #[error("Cannot register a writer for input-only audio format {0}")]
    CannotRegisterInputOnlyAudioWriter(AudioFormat),

    #[error("Malformed {format} audio: {reason}")]
    MalformedAudio { format: AudioFormat, reason: String },

    #[error("Unsupported {format} audio codec: {codec}")]
    UnsupportedAudioCodec { format: AudioFormat, codec: String },

    #[error("The {format} container contains no audio track")]
    NoAudioTrack { format: AudioFormat },

    #[error("Audio duration ({duration_secs}s) exceeds safety limit ({max_duration_secs}s)")]
    AudioDurationTooLong {
        duration_secs: u64,
        max_duration_secs: u64,
    },

    #[error("Encoded {format} output exceeds container size limit ({max_bytes} bytes)")]
    AudioOutputTooLarge { format: AudioFormat, max_bytes: u64 },

    #[error("Unsupported or unrecognized video format")]
    UnsupportedVideoFormat,

    #[error("Conversion from {source_format} to {target_format} is not supported")]
    UnsupportedVideoConversion {
        source_format: VideoFormat,
        target_format: VideoFormat,
    },

    #[error("No video engine registered for {source_format} to {target_format}")]
    MissingVideoEngine {
        source_format: VideoFormat,
        target_format: VideoFormat,
    },

    #[error("Cannot register a writer for input-only video format {0}")]
    CannotRegisterInputOnlyVideoWriter(VideoFormat),

    #[error("Malformed {format} video: {reason}")]
    MalformedVideo { format: VideoFormat, reason: String },

    #[error("Unsupported {format} video codec: {codec}")]
    UnsupportedVideoCodec { format: VideoFormat, codec: String },

    #[error("The {format} container contains no video track")]
    NoVideoTrack { format: VideoFormat },

    #[error("Video dimensions {width}x{height} exceed safety limits (max dimension {max_dimension}px, max {max_pixels} pixels)")]
    VideoDimensionsTooLarge {
        width: u32,
        height: u32,
        max_dimension: u32,
        max_pixels: u64,
    },

    #[error("Video duration ({duration_secs}s) exceeds safety limit ({max_duration_secs}s)")]
    VideoDurationTooLong {
        duration_secs: u64,
        max_duration_secs: u64,
    },

    #[error("Encoded {format} output exceeds container size limit ({max_bytes} bytes)")]
    VideoOutputTooLarge { format: VideoFormat, max_bytes: u64 },

    #[error("Invalid video trim range (start {start_ms}ms, end {end_ms:?})")]
    InvalidVideoTrimRange { start_ms: u64, end_ms: Option<u64> },

    #[error("Operation canceled")]
    Canceled,

    #[error("Cannot open platform URI directly inside toolkit-core: {0}")]
    UnresolvedPlatformUri(String),
}

pub type ToolkitResult<T> = Result<T, ToolkitError>;
