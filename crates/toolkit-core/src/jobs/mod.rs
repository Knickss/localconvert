use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use serde::{Deserialize, Serialize};

use crate::engines::{
    AudioConversionContext, AudioConversionOptions, AudioConverterRegistry, AudioSafetyLimits,
    CancellationToken, ConversionContext, ConversionOptions, ConverterRegistry,
    ImageConversionContext, ImageConversionOptions, ImageConverterRegistry, ImageSafetyLimits,
    VideoConversionContext, VideoConversionOptions, VideoConverterRegistry, VideoSafetyLimits,
};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{
    detect_audio_format, detect_format, detect_format_from_path, detect_image_format,
    detect_video_format, probe_audio_header_from_file, probe_image_header, probe_video_header,
    AudioFormat, DocFormat, FormatRole, ImageFormat, VideoFormat,
};
use crate::io::{
    commit_staged_file_atomically, default_staging_root, normalize_path_reservation_key,
    resolve_non_destructive_output_path_with, InputSource, TempJobDir,
};

const MAX_COMMIT_COLLISION_RETRIES: usize = 32;
static FALLBACK_JOB_COUNTER: AtomicU64 = AtomicU64::new(0);

fn default_max_concurrent_video_jobs() -> usize {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        1
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        thread::available_parallelism()
            .map(|n| (n.get() / 2).clamp(1, 4))
            .unwrap_or(1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformResourceProfile {
    max_concurrent_jobs: usize,
    io_buffer_bytes: usize,
    #[serde(default)]
    image_safety_limits: ImageSafetyLimits,
    #[serde(default)]
    audio_safety_limits: AudioSafetyLimits,
    #[serde(default)]
    video_safety_limits: VideoSafetyLimits,
    #[serde(default = "default_max_concurrent_video_jobs")]
    max_concurrent_video_jobs: usize,
}

impl PlatformResourceProfile {
    pub fn desktop() -> Self {
        let logical_cpus = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let max_concurrent_jobs = logical_cpus.saturating_sub(1).max(1);
        Self {
            max_concurrent_jobs,
            io_buffer_bytes: 256 * 1024,
            image_safety_limits: ImageSafetyLimits::desktop(),
            audio_safety_limits: AudioSafetyLimits::desktop(),
            video_safety_limits: VideoSafetyLimits::desktop(),
            max_concurrent_video_jobs: (logical_cpus / 2).clamp(1, 4),
        }
    }

    pub fn mobile() -> Self {
        let max_concurrent_jobs = thread::available_parallelism()
            .map(|n| (n.get() / 4).clamp(1, 2))
            .unwrap_or(1);
        Self {
            max_concurrent_jobs,
            io_buffer_bytes: 64 * 1024,
            image_safety_limits: ImageSafetyLimits::mobile(),
            audio_safety_limits: AudioSafetyLimits::mobile(),
            video_safety_limits: VideoSafetyLimits::mobile(),
            max_concurrent_video_jobs: 1,
        }
    }

    pub fn for_current_platform() -> Self {
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            Self::mobile()
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            Self::desktop()
        }
    }

    pub fn custom(max_concurrent_jobs: usize, io_buffer_bytes: usize) -> Self {
        let max_concurrent_jobs = max_concurrent_jobs.max(1);
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let max_concurrent_video_jobs = 1;
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let max_concurrent_video_jobs = max_concurrent_jobs.clamp(1, 4);
        Self {
            max_concurrent_jobs,
            io_buffer_bytes: io_buffer_bytes.max(8 * 1024),
            image_safety_limits: ImageSafetyLimits::for_current_platform(),
            audio_safety_limits: AudioSafetyLimits::for_current_platform(),
            video_safety_limits: VideoSafetyLimits::for_current_platform(),
            max_concurrent_video_jobs,
        }
    }

    pub fn with_image_safety_limits(mut self, limits: ImageSafetyLimits) -> Self {
        self.image_safety_limits = limits;
        self
    }

    pub fn with_audio_safety_limits(mut self, limits: AudioSafetyLimits) -> Self {
        self.audio_safety_limits = limits;
        self
    }

    pub fn with_video_safety_limits(mut self, limits: VideoSafetyLimits) -> Self {
        self.video_safety_limits = limits;
        self
    }

    pub fn with_max_concurrent_video_jobs(mut self, max: usize) -> Self {
        self.max_concurrent_video_jobs = max.clamp(1, self.max_concurrent_jobs);
        self
    }

    pub fn max_concurrent_jobs(&self) -> usize {
        self.max_concurrent_jobs
    }

    pub fn io_buffer_bytes(&self) -> usize {
        self.io_buffer_bytes
    }

    pub fn image_safety_limits(&self) -> ImageSafetyLimits {
        self.image_safety_limits
    }

    pub fn audio_safety_limits(&self) -> AudioSafetyLimits {
        self.audio_safety_limits
    }

    pub fn video_safety_limits(&self) -> VideoSafetyLimits {
        self.video_safety_limits
    }

    pub fn max_concurrent_video_jobs(&self) -> usize {
        self.max_concurrent_video_jobs
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileInspection {
    pub path: String,
    pub name: String,
    pub parent_dir: Option<String>,
    pub size_bytes: Option<u64>,
    pub detected_format: Option<DocFormat>,
    pub source_role: Option<FormatRole>,
    pub default_target: Option<DocFormat>,
    pub supported: bool,
    pub is_directory: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageFileInspection {
    pub path: String,
    pub name: String,
    pub parent_dir: Option<String>,
    pub size_bytes: Option<u64>,
    pub detected_format: Option<ImageFormat>,
    pub source_role: Option<FormatRole>,
    pub default_target: Option<ImageFormat>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub supported: bool,
    pub is_directory: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioFileInspection {
    pub path: String,
    pub name: String,
    pub parent_dir: Option<String>,
    pub size_bytes: Option<u64>,
    pub detected_format: Option<AudioFormat>,
    pub source_role: Option<FormatRole>,
    pub default_target: Option<AudioFormat>,
    pub duration_ms: Option<u64>,
    pub sample_rate_hz: Option<u32>,
    pub channels: Option<u8>,
    pub bitrate_kbps: Option<u32>,
    pub supported: bool,
    pub is_directory: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoFileInspection {
    pub path: String,
    pub name: String,
    pub parent_dir: Option<String>,
    pub size_bytes: Option<u64>,
    pub detected_format: Option<VideoFormat>,
    pub source_role: Option<FormatRole>,
    pub default_target: Option<VideoFormat>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<u64>,
    pub fps: Option<f64>,
    pub frame_count: Option<u64>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub has_audio_track: bool,
    pub supported: bool,
    pub is_directory: bool,
    pub error: Option<String>,
}

fn extract_path_parts(path: &Path) -> (String, String, Option<String>) {
    let path_string = path.to_string_lossy().into_owned();
    let name = path
        .file_name()
        .and_then(|segment| segment.to_str())
        .filter(|segment| !segment.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| path_string.clone());
    let parent_dir = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| parent.to_string_lossy().into_owned());
    (path_string, name, parent_dir)
}

fn format_io_access_error(err: &std::io::Error) -> String {
    match err.kind() {
        std::io::ErrorKind::NotFound => "File could not be found.".to_string(),
        std::io::ErrorKind::PermissionDenied => "Permission denied when reading file.".to_string(),
        _ => format!("Unable to access file: {err}"),
    }
}

pub fn inspect_local_path(path: &Path) -> FileInspection {
    let (path_string, name, parent_dir) = extract_path_parts(path);

    let metadata = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) => {
            return FileInspection {
                path: path_string,
                name,
                parent_dir,
                size_bytes: None,
                detected_format: None,
                source_role: None,
                default_target: None,
                supported: false,
                is_directory: false,
                error: Some(format_io_access_error(&err)),
            };
        }
    };

    if metadata.is_dir() {
        return FileInspection {
            path: path_string,
            name,
            parent_dir,
            size_bytes: None,
            detected_format: None,
            source_role: None,
            default_target: None,
            supported: false,
            is_directory: true,
            error: Some("Folders cannot be converted directly.".to_string()),
        };
    }

    let size_bytes = Some(metadata.len());
    match detect_format_from_path(path) {
        Some(fmt) => FileInspection {
            path: path_string,
            name,
            parent_dir,
            size_bytes,
            detected_format: Some(fmt),
            source_role: Some(fmt.role()),
            default_target: Some(fmt.default_target()),
            supported: true,
            is_directory: false,
            error: None,
        },
        None => FileInspection {
            path: path_string,
            name,
            parent_dir,
            size_bytes,
            detected_format: None,
            source_role: None,
            default_target: None,
            supported: false,
            is_directory: false,
            error: Some("Unsupported or unrecognized document format.".to_string()),
        },
    }
}

pub fn inspect_local_paths<S: AsRef<str>>(paths: &[S]) -> Vec<FileInspection> {
    paths
        .iter()
        .map(|entry| inspect_local_path(Path::new(entry.as_ref())))
        .collect()
}

pub fn inspect_local_image_path(path: &Path) -> ImageFileInspection {
    let (path_string, name, parent_dir) = extract_path_parts(path);

    let metadata = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) => {
            return ImageFileInspection {
                path: path_string,
                name,
                parent_dir,
                size_bytes: None,
                detected_format: None,
                source_role: None,
                default_target: None,
                width: None,
                height: None,
                supported: false,
                is_directory: false,
                error: Some(format_io_access_error(&err)),
            };
        }
    };

    if metadata.is_dir() {
        return ImageFileInspection {
            path: path_string,
            name,
            parent_dir,
            size_bytes: None,
            detected_format: None,
            source_role: None,
            default_target: None,
            width: None,
            height: None,
            supported: false,
            is_directory: true,
            error: Some("Folders cannot be converted directly.".to_string()),
        };
    }

    let size_bytes = Some(metadata.len());
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) => {
            return ImageFileInspection {
                path: path_string,
                name,
                parent_dir,
                size_bytes,
                detected_format: None,
                source_role: None,
                default_target: None,
                width: None,
                height: None,
                supported: false,
                is_directory: false,
                error: Some(format_io_access_error(&err)),
            };
        }
    };

    let filename_hint = path.file_name().and_then(|s| s.to_str());
    match probe_image_header(&mut file, filename_hint) {
        Some(meta) => ImageFileInspection {
            path: path_string,
            name,
            parent_dir,
            size_bytes,
            detected_format: Some(meta.format),
            source_role: Some(meta.format.role()),
            default_target: Some(meta.format.default_target()),
            width: meta.width,
            height: meta.height,
            supported: true,
            is_directory: false,
            error: None,
        },
        None => ImageFileInspection {
            path: path_string,
            name,
            parent_dir,
            size_bytes,
            detected_format: None,
            source_role: None,
            default_target: None,
            width: None,
            height: None,
            supported: false,
            is_directory: false,
            error: Some("Unsupported or unrecognized image format.".to_string()),
        },
    }
}

pub fn inspect_local_image_paths<S: AsRef<str>>(paths: &[S]) -> Vec<ImageFileInspection> {
    paths
        .iter()
        .map(|entry| inspect_local_image_path(Path::new(entry.as_ref())))
        .collect()
}

pub fn inspect_local_audio_path(path: &Path) -> AudioFileInspection {
    let (path_string, name, parent_dir) = extract_path_parts(path);

    let metadata = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) => {
            return AudioFileInspection {
                path: path_string,
                name,
                parent_dir,
                size_bytes: None,
                detected_format: None,
                source_role: None,
                default_target: None,
                duration_ms: None,
                sample_rate_hz: None,
                channels: None,
                bitrate_kbps: None,
                supported: false,
                is_directory: false,
                error: Some(format_io_access_error(&err)),
            };
        }
    };

    if metadata.is_dir() {
        return AudioFileInspection {
            path: path_string,
            name,
            parent_dir,
            size_bytes: None,
            detected_format: None,
            source_role: None,
            default_target: None,
            duration_ms: None,
            sample_rate_hz: None,
            channels: None,
            bitrate_kbps: None,
            supported: false,
            is_directory: true,
            error: Some("Folders cannot be converted directly.".to_string()),
        };
    }

    let size_bytes = Some(metadata.len());
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) => {
            return AudioFileInspection {
                path: path_string,
                name,
                parent_dir,
                size_bytes,
                detected_format: None,
                source_role: None,
                default_target: None,
                duration_ms: None,
                sample_rate_hz: None,
                channels: None,
                bitrate_kbps: None,
                supported: false,
                is_directory: false,
                error: Some(format_io_access_error(&err)),
            };
        }
    };

    let filename_hint = path.file_name().and_then(|s| s.to_str());
    match probe_audio_header_from_file(file, filename_hint) {
        Some(meta) if !meta.has_audio_track => {
            let error = if meta.format.is_video_container() {
                "This video file contains no audio track to extract.".to_string()
            } else {
                "This audio file contains no playable audio track.".to_string()
            };
            AudioFileInspection {
                path: path_string,
                name,
                parent_dir,
                size_bytes,
                detected_format: Some(meta.format),
                source_role: Some(meta.format.role()),
                default_target: Some(meta.format.default_target()),
                duration_ms: None,
                sample_rate_hz: None,
                channels: None,
                bitrate_kbps: None,
                supported: false,
                is_directory: false,
                error: Some(error),
            }
        }
        Some(meta) => AudioFileInspection {
            path: path_string,
            name,
            parent_dir,
            size_bytes,
            detected_format: Some(meta.format),
            source_role: Some(meta.format.role()),
            default_target: Some(meta.format.default_target()),
            duration_ms: meta.duration_ms,
            sample_rate_hz: meta.sample_rate_hz,
            channels: meta.channels,
            bitrate_kbps: meta.bitrate_kbps,
            supported: true,
            is_directory: false,
            error: None,
        },
        None => AudioFileInspection {
            path: path_string,
            name,
            parent_dir,
            size_bytes,
            detected_format: None,
            source_role: None,
            default_target: None,
            duration_ms: None,
            sample_rate_hz: None,
            channels: None,
            bitrate_kbps: None,
            supported: false,
            is_directory: false,
            error: Some("Unsupported or unrecognized audio format.".to_string()),
        },
    }
}

pub fn inspect_local_audio_paths<S: AsRef<str>>(paths: &[S]) -> Vec<AudioFileInspection> {
    paths
        .iter()
        .map(|entry| inspect_local_audio_path(Path::new(entry.as_ref())))
        .collect()
}

pub fn inspect_local_video_path(path: &Path) -> VideoFileInspection {
    let (path_string, name, parent_dir) = extract_path_parts(path);

    let metadata = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) => {
            return VideoFileInspection {
                path: path_string,
                name,
                parent_dir,
                size_bytes: None,
                detected_format: None,
                source_role: None,
                default_target: None,
                width: None,
                height: None,
                duration_ms: None,
                fps: None,
                frame_count: None,
                video_codec: None,
                audio_codec: None,
                has_audio_track: false,
                supported: false,
                is_directory: false,
                error: Some(format_io_access_error(&err)),
            };
        }
    };

    if metadata.is_dir() {
        return VideoFileInspection {
            path: path_string,
            name,
            parent_dir,
            size_bytes: None,
            detected_format: None,
            source_role: None,
            default_target: None,
            width: None,
            height: None,
            duration_ms: None,
            fps: None,
            frame_count: None,
            video_codec: None,
            audio_codec: None,
            has_audio_track: false,
            supported: false,
            is_directory: true,
            error: Some("Folders cannot be converted directly.".to_string()),
        };
    }

    let size_bytes = Some(metadata.len());
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) => {
            return VideoFileInspection {
                path: path_string,
                name,
                parent_dir,
                size_bytes,
                detected_format: None,
                source_role: None,
                default_target: None,
                width: None,
                height: None,
                duration_ms: None,
                fps: None,
                frame_count: None,
                video_codec: None,
                audio_codec: None,
                has_audio_track: false,
                supported: false,
                is_directory: false,
                error: Some(format_io_access_error(&err)),
            };
        }
    };

    let filename_hint = path.file_name().and_then(|s| s.to_str());
    match probe_video_header(&mut file, filename_hint) {
        Some(meta) if !meta.has_video_track => {
            let error = if meta.has_audio_track {
                "This media file contains no video track. Use the Audio tab to convert it."
                    .to_string()
            } else {
                "This media file contains no playable video track.".to_string()
            };
            VideoFileInspection {
                path: path_string,
                name,
                parent_dir,
                size_bytes,
                detected_format: Some(meta.format),
                source_role: Some(meta.format.role()),
                default_target: Some(meta.format.default_target()),
                width: None,
                height: None,
                duration_ms: None,
                fps: None,
                frame_count: None,
                video_codec: None,
                audio_codec: meta.audio_codec.map(|c| c.label().to_string()),
                has_audio_track: meta.has_audio_track,
                supported: false,
                is_directory: false,
                error: Some(error),
            }
        }
        Some(meta) => VideoFileInspection {
            path: path_string,
            name,
            parent_dir,
            size_bytes,
            detected_format: Some(meta.format),
            source_role: Some(meta.format.role()),
            default_target: Some(meta.format.default_target()),
            width: meta.width,
            height: meta.height,
            duration_ms: meta.duration_ms,
            fps: meta.fps,
            frame_count: meta.frame_count,
            video_codec: meta.video_codec.map(|c| c.label().to_string()),
            audio_codec: meta.audio_codec.map(|c| c.label().to_string()),
            has_audio_track: meta.has_audio_track,
            supported: true,
            is_directory: false,
            error: None,
        },
        None => {
            // detect_video_format intentionally returns None for .m4a and audio-only .mp4;
            // reuse the open handle to give users an actionable Audio-tab hint.
            let _ = file.seek(SeekFrom::Start(0));
            let is_audio_only = detect_audio_format(&mut file, None).is_some();
            let error = if is_audio_only {
                "This media file contains no video track. Use the Audio tab to convert it."
                    .to_string()
            } else {
                "Unsupported or unrecognized video format.".to_string()
            };
            VideoFileInspection {
                path: path_string,
                name,
                parent_dir,
                size_bytes,
                detected_format: None,
                source_role: None,
                default_target: None,
                width: None,
                height: None,
                duration_ms: None,
                fps: None,
                frame_count: None,
                video_codec: None,
                audio_codec: None,
                has_audio_track: is_audio_only,
                supported: false,
                is_directory: false,
                error: Some(error),
            }
        }
    }
}

pub fn inspect_local_video_paths<S: AsRef<str>>(paths: &[S]) -> Vec<VideoFileInspection> {
    paths
        .iter()
        .map(|entry| inspect_local_video_path(Path::new(entry.as_ref())))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobErrorCode {
    EncryptedPdf,
    ScannedPdfNoTextLayer,
    UnsupportedFormat,
    UnsupportedConversion,
    MalformedDocument,
    ImageDimensionsTooLarge,
    MalformedImage,
    UnsupportedImageFeature,
    NoAudioTrack,
    MalformedAudio,
    UnsupportedAudioCodec,
    AudioDurationTooLong,
    AudioOutputTooLarge,
    NoVideoTrack,
    MalformedVideo,
    UnsupportedVideoCodec,
    VideoDimensionsTooLarge,
    VideoDurationTooLong,
    VideoOutputTooLarge,
    InvalidVideoTrimRange,
    IoError,
    InternalError,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JobProgressEvent {
    #[serde(rename_all = "camelCase")]
    Queued { job_id: String },
    #[serde(rename_all = "camelCase")]
    Running {
        job_id: String,
        percent: u8,
        stage: String,
    },
    #[serde(rename_all = "camelCase")]
    Completed {
        job_id: String,
        output_path: PathBuf,
        output_size: u64,
    },
    #[serde(rename_all = "camelCase")]
    Failed {
        job_id: String,
        message: String,
        error_code: JobErrorCode,
    },
    #[serde(rename_all = "camelCase")]
    Canceled { job_id: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobRequest {
    pub job_id: String,
    pub input: InputSource,
    pub source_format: Option<DocFormat>,
    pub target_format: DocFormat,
    pub output_dir: Option<PathBuf>,
    #[serde(default)]
    pub options: ConversionOptions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageJobRequest {
    pub job_id: String,
    pub input: InputSource,
    pub source_format: Option<ImageFormat>,
    pub target_format: ImageFormat,
    pub output_dir: Option<PathBuf>,
    #[serde(default)]
    pub options: ImageConversionOptions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioJobRequest {
    pub job_id: String,
    pub input: InputSource,
    pub source_format: Option<AudioFormat>,
    pub target_format: AudioFormat,
    pub output_dir: Option<PathBuf>,
    #[serde(default)]
    pub options: AudioConversionOptions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoJobRequest {
    pub job_id: String,
    pub input: InputSource,
    pub source_format: Option<VideoFormat>,
    pub target_format: VideoFormat,
    pub output_dir: Option<PathBuf>,
    #[serde(default)]
    pub options: VideoConversionOptions,
}

pub fn classify_error(err: &ToolkitError) -> (JobErrorCode, String) {
    match err {
        ToolkitError::EncryptedPdf => (
            JobErrorCode::EncryptedPdf,
            "This PDF is password-protected and cannot be converted without unlocking it first."
                .to_string(),
        ),
        ToolkitError::ScannedPdfNoTextLayer => (
            JobErrorCode::ScannedPdfNoTextLayer,
            "This PDF appears to be scanned or image-only with no extractable text layer."
                .to_string(),
        ),
        ToolkitError::UnsupportedFormat => (
            JobErrorCode::UnsupportedFormat,
            "This file format is not supported or could not be recognized.".to_string(),
        ),
        ToolkitError::UnsupportedConversion {
            source_format,
            target_format,
        } => (
            JobErrorCode::UnsupportedConversion,
            format!("Converting from {source_format} to {target_format} is not supported."),
        ),
        ToolkitError::MalformedDocument { format, reason } => (
            JobErrorCode::MalformedDocument,
            format!("Could not read {format} document: {reason}"),
        ),
        ToolkitError::UnsupportedImageFormat => (
            JobErrorCode::UnsupportedFormat,
            "This image format is not supported or could not be recognized.".to_string(),
        ),
        ToolkitError::UnsupportedImageConversion {
            source_format,
            target_format,
        } => (
            JobErrorCode::UnsupportedConversion,
            format!("Converting from {source_format} to {target_format} is not supported."),
        ),
        ToolkitError::MalformedImage { format, reason } => (
            JobErrorCode::MalformedImage,
            format!("Could not read {format} image: {reason}"),
        ),
        ToolkitError::UnsupportedImageFeature { format, reason } => (
            JobErrorCode::UnsupportedImageFeature,
            format!("Unsupported {format} image feature: {reason}"),
        ),
        ToolkitError::ImageDimensionsTooLarge {
            width,
            height,
            max_dimension,
            max_pixels,
        } => {
            let pixel_limit = if *max_pixels >= 1_000_000 && *max_pixels % 1_000_000 == 0 {
                format!("{} MP", max_pixels / 1_000_000)
            } else {
                format!("{max_pixels} pixels")
            };
            (
                JobErrorCode::ImageDimensionsTooLarge,
                format!(
                    "This image ({width} × {height} px) exceeds safety limits (max {max_dimension} px per side, {pixel_limit})."
                ),
            )
        }
        ToolkitError::UnsupportedAudioFormat => (
            JobErrorCode::UnsupportedFormat,
            "This audio format is not supported or could not be recognized.".to_string(),
        ),
        ToolkitError::UnsupportedAudioConversion {
            source_format,
            target_format,
        } => (
            JobErrorCode::UnsupportedConversion,
            format!("Converting from {source_format} to {target_format} is not supported."),
        ),
        ToolkitError::NoAudioTrack { format } => {
            let message = if format.is_video_container() {
                format!("This {format} video contains no audio track to extract.")
            } else {
                format!("This {format} file contains no playable audio track.")
            };
            (JobErrorCode::NoAudioTrack, message)
        }
        ToolkitError::MalformedAudio { format, reason } => (
            JobErrorCode::MalformedAudio,
            format!("Could not read {format} audio: {reason}"),
        ),
        ToolkitError::UnsupportedAudioCodec { format, codec } => (
            JobErrorCode::UnsupportedAudioCodec,
            format!("Unsupported audio codec ({codec}) inside this {format} file."),
        ),
        ToolkitError::AudioDurationTooLong {
            duration_secs,
            max_duration_secs,
        } => {
            let limit = if *max_duration_secs >= 3600 && max_duration_secs.is_multiple_of(3600) {
                format!("{} hours", max_duration_secs / 3600)
            } else {
                format!("{max_duration_secs}s")
            };
            (
                JobErrorCode::AudioDurationTooLong,
                format!("This audio ({duration_secs}s) exceeds the safety duration limit ({limit})."),
            )
        }
        ToolkitError::AudioOutputTooLarge { format, max_bytes } => {
            const GIB: u64 = 1024 * 1024 * 1024;
            let limit = if *max_bytes >= GIB && max_bytes.is_multiple_of(GIB) {
                format!("{} GiB", max_bytes / GIB)
            } else {
                format!("{max_bytes} bytes")
            };
            (
                JobErrorCode::AudioOutputTooLarge,
                format!(
                    "Encoded {format} output exceeds the container size limit ({limit}). Try FLAC or a compressed format instead."
                ),
            )
        }
        ToolkitError::UnsupportedVideoFormat => (
            JobErrorCode::UnsupportedFormat,
            "This video format is not supported or could not be recognized.".to_string(),
        ),
        ToolkitError::UnsupportedVideoConversion {
            source_format,
            target_format,
        } => (
            JobErrorCode::UnsupportedConversion,
            format!("Converting from {source_format} to {target_format} is not supported."),
        ),
        ToolkitError::NoVideoTrack { format } => (
            JobErrorCode::NoVideoTrack,
            format!(
                "This {format} file contains no video track. Use the Audio tab to convert audio-only media."
            ),
        ),
        ToolkitError::MalformedVideo { format, reason } => (
            JobErrorCode::MalformedVideo,
            format!("Could not read {format} video: {reason}"),
        ),
        ToolkitError::UnsupportedVideoCodec { format, codec } => (
            JobErrorCode::UnsupportedVideoCodec,
            format!("Unsupported video codec ({codec}) inside this {format} file."),
        ),
        ToolkitError::VideoDimensionsTooLarge {
            width,
            height,
            max_dimension,
            max_pixels,
        } => {
            let pixel_limit = if *max_pixels >= 1_000_000 {
                if max_pixels.is_multiple_of(1_000_000) {
                    format!("{} MP", max_pixels / 1_000_000)
                } else {
                    format!("{:.1} MP", (*max_pixels as f64) / 1_000_000.0)
                }
            } else {
                format!("{max_pixels} pixels")
            };
            (
                JobErrorCode::VideoDimensionsTooLarge,
                format!(
                    "This video ({width} × {height} px) exceeds safety limits (max {max_dimension} px per side, {pixel_limit})."
                ),
            )
        }
        ToolkitError::VideoDurationTooLong {
            duration_secs,
            max_duration_secs,
        } => {
            let limit = if *max_duration_secs >= 3600 && max_duration_secs.is_multiple_of(3600) {
                let hours = max_duration_secs / 3600;
                if hours == 1 {
                    "1 hour".to_string()
                } else {
                    format!("{hours} hours")
                }
            } else if *max_duration_secs >= 60 && max_duration_secs.is_multiple_of(60) {
                let mins = max_duration_secs / 60;
                if mins == 1 {
                    "1 minute".to_string()
                } else {
                    format!("{mins} minutes")
                }
            } else {
                format!("{max_duration_secs}s")
            };
            (
                JobErrorCode::VideoDurationTooLong,
                format!("This video ({duration_secs}s) exceeds the safety duration limit ({limit})."),
            )
        }
        ToolkitError::VideoOutputTooLarge { format, max_bytes } => {
            const GIB: u64 = 1024 * 1024 * 1024;
            let limit = if *max_bytes >= GIB && max_bytes.is_multiple_of(GIB) {
                format!("{} GiB", max_bytes / GIB)
            } else {
                format!("{max_bytes} bytes")
            };
            (
                JobErrorCode::VideoOutputTooLarge,
                format!(
                    "Encoded {format} output exceeds the container size limit ({limit}). Try MP4, MKV, or a more compact preset."
                ),
            )
        }
        ToolkitError::InvalidVideoTrimRange { start_ms, end_ms } => {
            let message = match end_ms {
                Some(end) if *end <= *start_ms => format!(
                    "Invalid trim range: end time ({end} ms) must be after start time ({start_ms} ms)."
                ),
                _ => format!(
                    "Invalid trim range (start {start_ms} ms) is outside the video duration."
                ),
            };
            (JobErrorCode::InvalidVideoTrimRange, message)
        }
        ToolkitError::Io(io_err) => {
            let message = match io_err.kind() {
                std::io::ErrorKind::NotFound => "The source file could not be found.".to_string(),
                std::io::ErrorKind::PermissionDenied => {
                    "Permission denied while accessing the file or output folder.".to_string()
                }
                _ => format!("File error: {io_err}"),
            };
            (JobErrorCode::IoError, message)
        }
        other => (JobErrorCode::InternalError, other.to_string()),
    }
}

type ProgressCallback = Arc<dyn Fn(JobProgressEvent) + Send + Sync + 'static>;

enum QueuedPayload {
    Document(JobRequest),
    Image(ImageJobRequest),
    Audio(AudioJobRequest),
    Video(VideoJobRequest),
}

impl QueuedPayload {
    fn job_id(&self) -> &str {
        match self {
            QueuedPayload::Document(req) => &req.job_id,
            QueuedPayload::Image(req) => &req.job_id,
            QueuedPayload::Audio(req) => &req.job_id,
            QueuedPayload::Video(req) => &req.job_id,
        }
    }

    fn set_job_id(&mut self, job_id: String) {
        match self {
            QueuedPayload::Document(req) => req.job_id = job_id,
            QueuedPayload::Image(req) => req.job_id = job_id,
            QueuedPayload::Audio(req) => req.job_id = job_id,
            QueuedPayload::Video(req) => req.job_id = job_id,
        }
    }

    fn is_video(&self) -> bool {
        matches!(self, QueuedPayload::Video(_))
    }
}

struct QueuedJob {
    payload: QueuedPayload,
    cancel: CancellationToken,
    on_event: ProgressCallback,
}

struct QueueInner {
    pending: VecDeque<QueuedJob>,
    active_tokens: HashMap<String, CancellationToken>,
    active_video_jobs: usize,
    shutdown: bool,
}

struct SchedulerState {
    queue: Mutex<QueueInner>,
    condvar: Condvar,
    reserved_outputs: Mutex<HashSet<PathBuf>>,
    doc_registry: Arc<ConverterRegistry>,
    image_registry: Arc<ImageConverterRegistry>,
    audio_registry: Arc<AudioConverterRegistry>,
    video_registry: Arc<VideoConverterRegistry>,
    staging_root: PathBuf,
    profile: PlatformResourceProfile,
}

struct ActiveTokenGuard<'a> {
    state: &'a SchedulerState,
    job_id: String,
}

impl Drop for ActiveTokenGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.queue.lock() {
            guard.active_tokens.remove(&self.job_id);
        }
    }
}

struct ActiveVideoSlotGuard<'a> {
    state: &'a SchedulerState,
}

impl Drop for ActiveVideoSlotGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.queue.lock() {
            guard.active_video_jobs = guard.active_video_jobs.saturating_sub(1);
        }
        self.state.condvar.notify_all();
    }
}

struct PathReservationGuard<'a> {
    reserved: &'a Mutex<HashSet<PathBuf>>,
    key: PathBuf,
}

impl Drop for PathReservationGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.reserved.lock() {
            guard.remove(&self.key);
        }
    }
}

pub struct JobScheduler {
    state: Arc<SchedulerState>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl JobScheduler {
    pub fn new(registry: Arc<ConverterRegistry>, profile: PlatformResourceProfile) -> Self {
        Self::with_staging_root(registry, profile, default_staging_root())
    }

    pub fn with_staging_root(
        registry: Arc<ConverterRegistry>,
        profile: PlatformResourceProfile,
        staging_root: PathBuf,
    ) -> Self {
        Self::with_registries(
            registry,
            Arc::new(ImageConverterRegistry::with_builtin_engines()),
            profile,
            staging_root,
        )
    }

    pub fn with_registries(
        doc_registry: Arc<ConverterRegistry>,
        image_registry: Arc<ImageConverterRegistry>,
        profile: PlatformResourceProfile,
        staging_root: PathBuf,
    ) -> Self {
        Self::with_all_registries(
            doc_registry,
            image_registry,
            Arc::new(AudioConverterRegistry::with_builtin_engines()),
            profile,
            staging_root,
        )
    }

    pub fn with_all_registries(
        doc_registry: Arc<ConverterRegistry>,
        image_registry: Arc<ImageConverterRegistry>,
        audio_registry: Arc<AudioConverterRegistry>,
        profile: PlatformResourceProfile,
        staging_root: PathBuf,
    ) -> Self {
        Self::with_domain_registries(
            doc_registry,
            image_registry,
            audio_registry,
            Arc::new(VideoConverterRegistry::with_builtin_engines()),
            profile,
            staging_root,
        )
    }

    pub fn with_domain_registries(
        doc_registry: Arc<ConverterRegistry>,
        image_registry: Arc<ImageConverterRegistry>,
        audio_registry: Arc<AudioConverterRegistry>,
        video_registry: Arc<VideoConverterRegistry>,
        profile: PlatformResourceProfile,
        staging_root: PathBuf,
    ) -> Self {
        let state = Arc::new(SchedulerState {
            queue: Mutex::new(QueueInner {
                pending: VecDeque::new(),
                active_tokens: HashMap::new(),
                active_video_jobs: 0,
                shutdown: false,
            }),
            condvar: Condvar::new(),
            reserved_outputs: Mutex::new(HashSet::new()),
            doc_registry,
            image_registry,
            audio_registry,
            video_registry,
            staging_root,
            profile,
        });

        let mut workers = Vec::with_capacity(profile.max_concurrent_jobs());
        for worker_idx in 0..profile.max_concurrent_jobs() {
            let worker_state = Arc::clone(&state);
            let builder = thread::Builder::new().name(format!("lc-worker-{worker_idx}"));
            let handle = builder
                .spawn(move || worker_loop(worker_state))
                .expect("spawn conversion worker thread");
            workers.push(handle);
        }

        Self {
            state,
            workers: Mutex::new(workers),
        }
    }

    pub fn profile(&self) -> PlatformResourceProfile {
        self.state.profile
    }

    pub fn active_job_count(&self) -> usize {
        self.state
            .queue
            .lock()
            .map(|guard| guard.active_tokens.len())
            .unwrap_or(0)
    }

    pub fn submit_batch<F>(&self, requests: Vec<JobRequest>, on_event: F) -> Vec<String>
    where
        F: Fn(JobProgressEvent) + Send + Sync + 'static,
    {
        let payloads = requests.into_iter().map(QueuedPayload::Document).collect();
        self.submit_payloads(payloads, on_event)
    }

    pub fn submit_image_batch<F>(&self, requests: Vec<ImageJobRequest>, on_event: F) -> Vec<String>
    where
        F: Fn(JobProgressEvent) + Send + Sync + 'static,
    {
        let payloads = requests.into_iter().map(QueuedPayload::Image).collect();
        self.submit_payloads(payloads, on_event)
    }

    pub fn submit_audio_batch<F>(&self, requests: Vec<AudioJobRequest>, on_event: F) -> Vec<String>
    where
        F: Fn(JobProgressEvent) + Send + Sync + 'static,
    {
        let payloads = requests.into_iter().map(QueuedPayload::Audio).collect();
        self.submit_payloads(payloads, on_event)
    }

    pub fn submit_video_batch<F>(&self, requests: Vec<VideoJobRequest>, on_event: F) -> Vec<String>
    where
        F: Fn(JobProgressEvent) + Send + Sync + 'static,
    {
        let payloads = requests.into_iter().map(QueuedPayload::Video).collect();
        self.submit_payloads(payloads, on_event)
    }

    fn submit_payloads<F>(&self, payloads: Vec<QueuedPayload>, on_event: F) -> Vec<String>
    where
        F: Fn(JobProgressEvent) + Send + Sync + 'static,
    {
        if payloads.is_empty() {
            return Vec::new();
        }

        let callback: ProgressCallback = Arc::new(on_event);
        let mut accepted_ids = Vec::with_capacity(payloads.len());

        {
            let mut guard = self
                .state
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.shutdown {
                return Vec::new();
            }

            for mut payload in payloads {
                let job_id = if payload.job_id().trim().is_empty() {
                    let seq = FALLBACK_JOB_COUNTER.fetch_add(1, Ordering::Relaxed);
                    format!("job-{seq}")
                } else {
                    payload.job_id().to_string()
                };
                payload.set_job_id(job_id.clone());

                let cancel = CancellationToken::new();
                guard.active_tokens.insert(job_id.clone(), cancel.clone());
                guard.pending.push_back(QueuedJob {
                    payload,
                    cancel,
                    on_event: Arc::clone(&callback),
                });
                accepted_ids.push(job_id);
            }
        }

        for job_id in &accepted_ids {
            callback(JobProgressEvent::Queued {
                job_id: job_id.clone(),
            });
        }

        self.state.condvar.notify_all();
        accepted_ids
    }

    pub fn cancel_job(&self, job_id: &str) -> bool {
        let mut found = false;
        let mut canceled_pending: Option<(String, ProgressCallback)> = None;

        {
            let mut guard = self
                .state
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(token) = guard.active_tokens.get(job_id) {
                token.cancel();
                found = true;
            }
            if let Some(pos) = guard
                .pending
                .iter()
                .position(|job| job.payload.job_id() == job_id)
            {
                if let Some(removed) = guard.pending.remove(pos) {
                    removed.cancel.cancel();
                    let removed_id = removed.payload.job_id().to_string();
                    guard.active_tokens.remove(&removed_id);
                    canceled_pending = Some((removed_id, removed.on_event));
                    found = true;
                }
            }
        }

        if let Some((id, callback)) = canceled_pending {
            callback(JobProgressEvent::Canceled { job_id: id });
        }

        found
    }

    pub fn cancel_jobs(&self, job_ids: &[String]) -> usize {
        if job_ids.is_empty() {
            return 0;
        }

        let target_ids: HashSet<&str> = job_ids.iter().map(String::as_str).collect();
        let mut canceled_pending: Vec<(String, ProgressCallback)> = Vec::new();
        let mut canceled_count: usize = 0;

        {
            let mut guard = self
                .state
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for &id in &target_ids {
                if let Some(token) = guard.active_tokens.get(id) {
                    token.cancel();
                    canceled_count += 1;
                }
            }

            let pending_count = guard.pending.len();
            let mut remaining = VecDeque::with_capacity(pending_count);
            while let Some(job) = guard.pending.pop_front() {
                if target_ids.contains(job.payload.job_id()) {
                    job.cancel.cancel();
                    let removed_id = job.payload.job_id().to_string();
                    if guard.active_tokens.remove(&removed_id).is_none() {
                        canceled_count += 1;
                    }
                    canceled_pending.push((removed_id, job.on_event));
                } else {
                    remaining.push_back(job);
                }
            }
            guard.pending = remaining;
        }

        for (job_id, callback) in canceled_pending {
            callback(JobProgressEvent::Canceled { job_id });
        }

        canceled_count
    }

    pub fn cancel_all(&self) -> usize {
        let mut drained: Vec<(String, ProgressCallback)> = Vec::new();
        let total_canceled: usize;

        {
            let mut guard = self
                .state
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            total_canceled = guard.active_tokens.len();
            for token in guard.active_tokens.values() {
                token.cancel();
            }
            while let Some(job) = guard.pending.pop_front() {
                job.cancel.cancel();
                let removed_id = job.payload.job_id().to_string();
                guard.active_tokens.remove(&removed_id);
                drained.push((removed_id, job.on_event));
            }
        }

        for (job_id, callback) in drained {
            callback(JobProgressEvent::Canceled { job_id });
        }

        total_canceled
    }
}

impl Drop for JobScheduler {
    fn drop(&mut self) {
        let _ = self.cancel_all();
        {
            let mut guard = self
                .state
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.shutdown = true;
        }
        self.state.condvar.notify_all();

        if let Ok(mut workers) = self.workers.lock() {
            for handle in workers.drain(..) {
                let _ = handle.join();
            }
        }
    }
}

fn next_runnable_job_index(guard: &QueueInner, max_video_jobs: usize) -> Option<usize> {
    if guard.active_video_jobs < max_video_jobs {
        (!guard.pending.is_empty()).then_some(0)
    } else {
        guard.pending.iter().position(|job| !job.payload.is_video())
    }
}

fn worker_loop(state: Arc<SchedulerState>) {
    let max_video_jobs = state.profile.max_concurrent_video_jobs();
    loop {
        let next = {
            let mut guard = state
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if let Some(pos) = next_runnable_job_index(&guard, max_video_jobs) {
                    if let Some(job) = guard.pending.remove(pos) {
                        let is_video = job.payload.is_video();
                        if is_video {
                            guard.active_video_jobs += 1;
                        }
                        break Some((job, is_video));
                    }
                }
                if guard.shutdown && (guard.pending.is_empty() || guard.active_video_jobs == 0) {
                    break None;
                }
                guard = state
                    .condvar
                    .wait(guard)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };

        match next {
            Some((job, acquired_video_slot)) => execute_job(&state, job, acquired_video_slot),
            None => return,
        }
    }
}

fn execute_job(state: &SchedulerState, job: QueuedJob, acquired_video_slot: bool) {
    let job_id = job.payload.job_id().to_string();
    let active_guard = ActiveTokenGuard {
        state,
        job_id: job_id.clone(),
    };
    let video_slot = acquired_video_slot.then(|| ActiveVideoSlotGuard { state });

    if job.cancel.is_canceled() {
        drop(active_guard);
        drop(video_slot);
        (job.on_event)(JobProgressEvent::Canceled { job_id });
        return;
    }

    let result = match &job.payload {
        QueuedPayload::Document(req) => {
            run_document_job_inner(state, req, &job.cancel, &job.on_event)
        }
        QueuedPayload::Image(req) => run_image_job_inner(state, req, &job.cancel, &job.on_event),
        QueuedPayload::Audio(req) => run_audio_job_inner(state, req, &job.cancel, &job.on_event),
        QueuedPayload::Video(req) => run_video_job_inner(state, req, &job.cancel, &job.on_event),
    };

    drop(active_guard);
    drop(video_slot);

    match result {
        Ok((output_path, output_size)) => {
            (job.on_event)(JobProgressEvent::Completed {
                job_id,
                output_path,
                output_size,
            });
        }
        Err(ToolkitError::Canceled) => {
            (job.on_event)(JobProgressEvent::Canceled { job_id });
        }
        Err(err) => {
            let (error_code, message) = classify_error(&err);
            (job.on_event)(JobProgressEvent::Failed {
                job_id,
                message,
                error_code,
            });
        }
    }
}

fn run_document_job_inner(
    state: &SchedulerState,
    req: &JobRequest,
    cancel: &CancellationToken,
    on_event: &ProgressCallback,
) -> ToolkitResult<(PathBuf, u64)> {
    let job_id = &req.job_id;

    cancel.check()?;
    let staging_dir = TempJobDir::in_root(&state.staging_root, job_id)?;

    on_event(JobProgressEvent::Running {
        job_id: job_id.clone(),
        percent: 5,
        stage: "Preparing file…".to_string(),
    });

    let mut reader = req.input.open_seekable()?;
    cancel.check()?;

    let source_format = match req.source_format {
        Some(fmt) => fmt,
        None => {
            let detected = detect_format(&mut reader, Some(req.input.display_name()))
                .ok_or(ToolkitError::UnsupportedFormat)?;
            reader.seek(SeekFrom::Start(0))?;
            detected
        }
    };

    if !req.target_format.is_output_supported() || source_format == req.target_format {
        return Err(ToolkitError::UnsupportedConversion {
            source_format,
            target_format: req.target_format,
        });
    }

    let staged_output_path = staging_dir.file_path("converted.out");
    let ctx = ConversionContext {
        options: &req.options,
        cancel,
        staging_dir: &staging_dir,
    };

    {
        let file = File::create(&staged_output_path)?;
        let mut writer = BufWriter::with_capacity(state.profile.io_buffer_bytes(), file);
        state.doc_registry.convert_with_progress(
            source_format,
            req.target_format,
            &mut *reader,
            &mut writer,
            &ctx,
            |percent, stage| {
                if !cancel.is_canceled() {
                    on_event(JobProgressEvent::Running {
                        job_id: job_id.clone(),
                        percent,
                        stage: stage.to_string(),
                    });
                }
            },
        )?;
        writer.flush()?;
    }

    cancel.check()?;
    on_event(JobProgressEvent::Running {
        job_id: job_id.clone(),
        percent: 90,
        stage: "Saving output file…".to_string(),
    });

    commit_output_atomically(
        state,
        &staged_output_path,
        &req.input,
        req.output_dir.as_deref(),
        req.target_format.primary_extension(),
        cancel,
    )
}

fn run_image_job_inner(
    state: &SchedulerState,
    req: &ImageJobRequest,
    cancel: &CancellationToken,
    on_event: &ProgressCallback,
) -> ToolkitResult<(PathBuf, u64)> {
    let job_id = &req.job_id;

    cancel.check()?;
    let staging_dir = TempJobDir::in_root(&state.staging_root, job_id)?;

    on_event(JobProgressEvent::Running {
        job_id: job_id.clone(),
        percent: 5,
        stage: "Preparing file…".to_string(),
    });

    let mut reader = req.input.open_seekable()?;
    cancel.check()?;

    let source_format = match req.source_format {
        Some(fmt) => fmt,
        None => {
            let detected = detect_image_format(&mut reader, Some(req.input.display_name()))
                .ok_or(ToolkitError::UnsupportedImageFormat)?;
            reader.seek(SeekFrom::Start(0))?;
            detected
        }
    };

    if !req.target_format.is_output_supported() || source_format == req.target_format {
        return Err(ToolkitError::UnsupportedImageConversion {
            source_format,
            target_format: req.target_format,
        });
    }

    let normalized_options = req.options.normalized();
    let limits = state.profile.image_safety_limits();
    let staged_output_path = staging_dir.file_path("converted.out");
    let ctx = ImageConversionContext {
        options: &normalized_options,
        limits: &limits,
        cancel,
        staging_dir: &staging_dir,
    };

    {
        let file = File::create(&staged_output_path)?;
        let mut writer = BufWriter::with_capacity(state.profile.io_buffer_bytes(), file);
        state.image_registry.convert_with_progress(
            source_format,
            req.target_format,
            &mut *reader,
            &mut writer,
            &ctx,
            |percent, stage| {
                if !cancel.is_canceled() {
                    on_event(JobProgressEvent::Running {
                        job_id: job_id.clone(),
                        percent,
                        stage: stage.to_string(),
                    });
                }
            },
        )?;
        writer.flush()?;
    }
    drop(reader);

    cancel.check()?;
    on_event(JobProgressEvent::Running {
        job_id: job_id.clone(),
        percent: 95,
        stage: "Saving output file…".to_string(),
    });

    commit_output_atomically(
        state,
        &staged_output_path,
        &req.input,
        req.output_dir.as_deref(),
        req.target_format.primary_extension(),
        cancel,
    )
}

fn run_audio_job_inner(
    state: &SchedulerState,
    req: &AudioJobRequest,
    cancel: &CancellationToken,
    on_event: &ProgressCallback,
) -> ToolkitResult<(PathBuf, u64)> {
    let job_id = &req.job_id;

    cancel.check()?;
    let staging_dir = TempJobDir::in_root(&state.staging_root, job_id)?;

    on_event(JobProgressEvent::Running {
        job_id: job_id.clone(),
        percent: 5,
        stage: "Preparing audio…".to_string(),
    });

    let mut reader = req.input.open_audio_source()?;
    cancel.check()?;

    let source_format = match req.source_format {
        Some(fmt) => fmt,
        None => {
            let detected = detect_audio_format(&mut reader, Some(req.input.display_name()))
                .ok_or(ToolkitError::UnsupportedAudioFormat)?;
            reader.seek(SeekFrom::Start(0))?;
            detected
        }
    };

    if !req.target_format.is_output_supported() || source_format == req.target_format {
        return Err(ToolkitError::UnsupportedAudioConversion {
            source_format,
            target_format: req.target_format,
        });
    }

    let normalized_options = req.options.normalized();
    let limits = state.profile.audio_safety_limits();
    let staged_output_path = staging_dir.file_path("converted.out");
    let ctx = AudioConversionContext {
        options: &normalized_options,
        limits: &limits,
        cancel,
        staging_dir: &staging_dir,
    };

    {
        let file = File::create(&staged_output_path)?;
        let mut writer = BufWriter::with_capacity(state.profile.io_buffer_bytes(), file);
        state.audio_registry.convert_with_progress(
            source_format,
            req.target_format,
            reader,
            &mut writer,
            &ctx,
            |percent, stage| {
                if !cancel.is_canceled() {
                    on_event(JobProgressEvent::Running {
                        job_id: job_id.clone(),
                        percent,
                        stage: stage.to_string(),
                    });
                }
            },
        )?;
        writer.flush()?;
    }

    cancel.check()?;
    on_event(JobProgressEvent::Running {
        job_id: job_id.clone(),
        percent: 96,
        stage: "Saving output file…".to_string(),
    });

    commit_output_atomically(
        state,
        &staged_output_path,
        &req.input,
        req.output_dir.as_deref(),
        req.target_format.primary_extension(),
        cancel,
    )
}

fn run_video_job_inner(
    state: &SchedulerState,
    req: &VideoJobRequest,
    cancel: &CancellationToken,
    on_event: &ProgressCallback,
) -> ToolkitResult<(PathBuf, u64)> {
    let job_id = &req.job_id;

    cancel.check()?;
    let staging_dir = TempJobDir::in_root(&state.staging_root, job_id)?;

    on_event(JobProgressEvent::Running {
        job_id: job_id.clone(),
        percent: 2,
        stage: "Preparing video…".to_string(),
    });

    let mut reader = req.input.open_video_source()?;
    cancel.check()?;

    let source_format = match req.source_format {
        Some(fmt) => fmt,
        None => {
            let detected = detect_video_format(&mut reader, Some(req.input.display_name()))
                .ok_or(ToolkitError::UnsupportedVideoFormat)?;
            reader.seek(SeekFrom::Start(0))?;
            detected
        }
    };

    if !req.target_format.is_output_supported() || source_format == req.target_format {
        return Err(ToolkitError::UnsupportedVideoConversion {
            source_format,
            target_format: req.target_format,
        });
    }

    // Validate before normalizing because normalized() silently drops invalid trims.
    req.options.validate()?;
    let normalized_options = req.options.normalized();
    let limits = state.profile.video_safety_limits();
    let staged_output_path = staging_dir.file_path("converted.out");
    let ctx = VideoConversionContext {
        options: &normalized_options,
        limits: &limits,
        cancel,
        staging_dir: &staging_dir,
    };

    {
        let file = File::create(&staged_output_path)?;
        let mut writer = BufWriter::with_capacity(state.profile.io_buffer_bytes(), file);
        state.video_registry.convert_with_progress(
            source_format,
            req.target_format,
            reader,
            &mut writer,
            &ctx,
            |percent, stage| {
                if !cancel.is_canceled() {
                    on_event(JobProgressEvent::Running {
                        job_id: job_id.clone(),
                        percent,
                        stage: stage.to_string(),
                    });
                }
            },
        )?;
        writer.flush()?;
    }

    cancel.check()?;
    on_event(JobProgressEvent::Running {
        job_id: job_id.clone(),
        percent: 96,
        stage: "Saving output file…".to_string(),
    });

    commit_output_atomically(
        state,
        &staged_output_path,
        &req.input,
        req.output_dir.as_deref(),
        req.target_format.primary_extension(),
        cancel,
    )
}

fn commit_output_atomically(
    state: &SchedulerState,
    staged_output_path: &Path,
    input: &InputSource,
    output_dir: Option<&Path>,
    target_ext: &str,
    cancel: &CancellationToken,
) -> ToolkitResult<(PathBuf, u64)> {
    let input_path = match input {
        InputSource::LocalPath { path, .. } => path.as_path(),
        InputSource::ContentUri { uri, .. } => {
            return Err(ToolkitError::UnresolvedPlatformUri(uri.clone()));
        }
    };

    let mut last_err: Option<ToolkitError> = None;

    for _ in 0..MAX_COMMIT_COLLISION_RETRIES {
        cancel.check()?;

        let (final_path, _reservation) = reserve_output_path(
            &state.reserved_outputs,
            input_path,
            output_dir,
            target_ext,
        );

        match commit_staged_file_atomically(
            staged_output_path,
            &final_path,
            cancel,
            state.profile.io_buffer_bytes(),
        ) {
            Ok(output_size) => return Ok((final_path, output_size)),
            Err(ToolkitError::Io(io_err)) if io_err.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(ToolkitError::Io(io_err));
                continue;
            }
            Err(err) => return Err(err),
        }
    }

    Err(last_err.unwrap_or_else(|| {
        ToolkitError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "Unable to reserve a unique output filename",
        ))
    }))
}

fn reserve_output_path<'a>(
    reserved_outputs: &'a Mutex<HashSet<PathBuf>>,
    input_path: &Path,
    output_dir: Option<&Path>,
    target_ext: &str,
) -> (PathBuf, PathReservationGuard<'a>) {
    let mut guard = reserved_outputs
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let candidate = resolve_non_destructive_output_path_with(input_path, output_dir, target_ext, |p| {
        let key = normalize_path_reservation_key(p);
        guard.contains(&key)
    });
    let key = normalize_path_reservation_key(&candidate);
    guard.insert(key.clone());
    (
        candidate,
        PathReservationGuard {
            reserved: reserved_outputs,
            key,
        },
    )
}
