use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager, RunEvent, State};
use tauri_plugin_opener::OpenerExt;
use toolkit_core::engines::{
    AudioConversionOptions, AudioConverterRegistry, ConversionOptions, ConverterRegistry,
    ImageConversionOptions, ImageConverterRegistry, VideoConversionOptions,
    VideoConverterRegistry,
};
use toolkit_core::formats::{
    AudioCapabilityMatrix, AudioFormat, CapabilityMatrix, DocFormat, ImageCapabilityMatrix,
    ImageFormat, VideoCapabilityMatrix, VideoFormat,
};
use toolkit_core::io::{default_staging_root, sweep_orphaned_staging_dirs, InputSource};
use toolkit_core::jobs::{
    inspect_local_audio_paths, inspect_local_image_paths, inspect_local_paths,
    inspect_local_video_paths, AudioFileInspection, AudioJobRequest, FileInspection,
    ImageFileInspection, ImageJobRequest, JobProgressEvent, JobRequest, JobScheduler,
    PlatformResourceProfile, VideoFileInspection, VideoJobRequest,
};

struct AppState {
    scheduler: Arc<JobScheduler>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchConversionRequest {
    job_id: String,
    source_path: String,
    source_format: Option<DocFormat>,
    target_format: DocFormat,
    output_dir: Option<String>,
    #[serde(default)]
    options: ConversionOptions,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImageBatchConversionRequest {
    job_id: String,
    source_path: String,
    source_format: Option<ImageFormat>,
    target_format: ImageFormat,
    output_dir: Option<String>,
    #[serde(default)]
    options: ImageConversionOptions,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AudioBatchConversionRequest {
    job_id: String,
    source_path: String,
    source_format: Option<AudioFormat>,
    target_format: AudioFormat,
    output_dir: Option<String>,
    #[serde(default)]
    options: AudioConversionOptions,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VideoBatchConversionRequest {
    job_id: String,
    source_path: String,
    source_format: Option<VideoFormat>,
    target_format: VideoFormat,
    output_dir: Option<String>,
    #[serde(default)]
    options: VideoConversionOptions,
}

#[tauri::command]
fn get_conversion_matrix() -> CapabilityMatrix {
    CapabilityMatrix::default()
}

#[tauri::command]
fn get_image_conversion_matrix() -> ImageCapabilityMatrix {
    ImageCapabilityMatrix::default()
}

#[tauri::command]
fn get_audio_conversion_matrix() -> AudioCapabilityMatrix {
    AudioCapabilityMatrix::default()
}

#[tauri::command]
fn get_video_conversion_matrix() -> VideoCapabilityMatrix {
    VideoCapabilityMatrix::default()
}

#[tauri::command]
async fn inspect_files(paths: Vec<String>) -> Result<Vec<FileInspection>, String> {
    tauri::async_runtime::spawn_blocking(move || inspect_local_paths(&paths))
        .await
        .map_err(|err| format!("Failed to inspect files: {err}"))
}

#[tauri::command]
async fn inspect_image_files(paths: Vec<String>) -> Result<Vec<ImageFileInspection>, String> {
    tauri::async_runtime::spawn_blocking(move || inspect_local_image_paths(&paths))
        .await
        .map_err(|err| format!("Failed to inspect image files: {err}"))
}

#[tauri::command]
async fn inspect_audio_files(paths: Vec<String>) -> Result<Vec<AudioFileInspection>, String> {
    tauri::async_runtime::spawn_blocking(move || inspect_local_audio_paths(&paths))
        .await
        .map_err(|err| format!("Failed to inspect audio files: {err}"))
}

#[tauri::command]
async fn inspect_video_files(paths: Vec<String>) -> Result<Vec<VideoFileInspection>, String> {
    tauri::async_runtime::spawn_blocking(move || inspect_local_video_paths(&paths))
        .await
        .map_err(|err| format!("Failed to inspect video files: {err}"))
}

#[tauri::command]
fn start_batch_conversion(
    state: State<'_, AppState>,
    requests: Vec<BatchConversionRequest>,
    on_progress: Channel<JobProgressEvent>,
) -> Result<Vec<String>, String> {
    let job_requests: Vec<JobRequest> = requests
        .into_iter()
        .map(|req| JobRequest {
            job_id: req.job_id,
            input: InputSource::from_path(req.source_path),
            source_format: req.source_format,
            target_format: req.target_format,
            output_dir: req
                .output_dir
                .filter(|dir| !dir.trim().is_empty())
                .map(PathBuf::from),
            options: req.options,
        })
        .collect();

    let job_ids = state.scheduler.submit_batch(job_requests, move |event| {
        let _ = on_progress.send(event);
    });

    Ok(job_ids)
}

#[tauri::command]
fn start_image_batch_conversion(
    state: State<'_, AppState>,
    requests: Vec<ImageBatchConversionRequest>,
    on_progress: Channel<JobProgressEvent>,
) -> Result<Vec<String>, String> {
    let job_requests: Vec<ImageJobRequest> = requests
        .into_iter()
        .map(|req| ImageJobRequest {
            job_id: req.job_id,
            input: InputSource::from_path(req.source_path),
            source_format: req.source_format,
            target_format: req.target_format,
            output_dir: req
                .output_dir
                .filter(|dir| !dir.trim().is_empty())
                .map(PathBuf::from),
            options: req.options,
        })
        .collect();

    let job_ids = state.scheduler.submit_image_batch(job_requests, move |event| {
        let _ = on_progress.send(event);
    });

    Ok(job_ids)
}

#[tauri::command]
fn start_audio_batch_conversion(
    state: State<'_, AppState>,
    requests: Vec<AudioBatchConversionRequest>,
    on_progress: Channel<JobProgressEvent>,
) -> Result<Vec<String>, String> {
    let job_requests: Vec<AudioJobRequest> = requests
        .into_iter()
        .map(|req| AudioJobRequest {
            job_id: req.job_id,
            input: InputSource::from_path(req.source_path),
            source_format: req.source_format,
            target_format: req.target_format,
            output_dir: req
                .output_dir
                .filter(|dir| !dir.trim().is_empty())
                .map(PathBuf::from),
            options: req.options,
        })
        .collect();

    let job_ids = state.scheduler.submit_audio_batch(job_requests, move |event| {
        let _ = on_progress.send(event);
    });

    Ok(job_ids)
}

#[tauri::command]
fn start_video_batch_conversion(
    state: State<'_, AppState>,
    requests: Vec<VideoBatchConversionRequest>,
    on_progress: Channel<JobProgressEvent>,
) -> Result<Vec<String>, String> {
    let job_requests: Vec<VideoJobRequest> = requests
        .into_iter()
        .map(|req| VideoJobRequest {
            job_id: req.job_id,
            input: InputSource::from_path(req.source_path),
            source_format: req.source_format,
            target_format: req.target_format,
            output_dir: req
                .output_dir
                .filter(|dir| !dir.trim().is_empty())
                .map(PathBuf::from),
            options: req.options,
        })
        .collect();

    let job_ids = state.scheduler.submit_video_batch(job_requests, move |event| {
        let _ = on_progress.send(event);
    });

    Ok(job_ids)
}

#[tauri::command]
fn cancel_job(state: State<'_, AppState>, job_id: String) -> bool {
    state.scheduler.cancel_job(&job_id)
}

#[tauri::command]
fn cancel_jobs(state: State<'_, AppState>, job_ids: Vec<String>) -> usize {
    state.scheduler.cancel_jobs(&job_ids)
}

#[tauri::command]
fn cancel_all_jobs(state: State<'_, AppState>) -> usize {
    state.scheduler.cancel_all()
}

#[tauri::command]
fn reveal_in_folder(app: AppHandle, path: String) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("Output path is empty.".to_string());
    }
    let target = Path::new(&path);
    app.opener()
        .reveal_item_in_dir(target)
        .map_err(|err| format!("Unable to reveal file in folder: {err}"))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let staging_root = app
                .path()
                .app_cache_dir()
                .ok()
                .map(|dir| dir.join("localconvert-staging"))
                .unwrap_or_else(default_staging_root);

            let _ = sweep_orphaned_staging_dirs(&staging_root);
            let default_root = default_staging_root();
            if default_root != staging_root {
                let _ = sweep_orphaned_staging_dirs(&default_root);
            }

            let registry = Arc::new(ConverterRegistry::with_builtin_engines());
            let image_registry = Arc::new(ImageConverterRegistry::with_builtin_engines());
            let audio_registry = Arc::new(AudioConverterRegistry::with_builtin_engines());
            let video_registry = Arc::new(VideoConverterRegistry::with_builtin_engines());
            let profile = PlatformResourceProfile::for_current_platform();
            let scheduler = Arc::new(JobScheduler::with_domain_registries(
                registry,
                image_registry,
                audio_registry,
                video_registry,
                profile,
                staging_root,
            ));

            app.manage(AppState { scheduler });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_conversion_matrix,
            get_image_conversion_matrix,
            get_audio_conversion_matrix,
            get_video_conversion_matrix,
            inspect_files,
            inspect_image_files,
            inspect_audio_files,
            inspect_video_files,
            start_batch_conversion,
            start_image_batch_conversion,
            start_audio_batch_conversion,
            start_video_batch_conversion,
            cancel_job,
            cancel_jobs,
            cancel_all_jobs,
            reveal_in_folder
        ])
        .build(tauri::generate_context!())
        .expect("error while building LocalConvert");

    app.run(|app_handle, event| {
        if let RunEvent::Exit = event {
            if let Some(state) = app_handle.try_state::<AppState>() {
                state.scheduler.cancel_all();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use toolkit_core::formats::FormatRole;
    use toolkit_core::jobs::JobErrorCode;

    use super::*;

    #[test]
    fn conversion_matrix_serializes_with_expected_camel_case_schema() {
        let matrix = get_conversion_matrix();
        let value = serde_json::to_value(&matrix).expect("serialize CapabilityMatrix");

        let formats = value
            .get("formats")
            .and_then(|v| v.as_array())
            .expect("formats array");
        assert_eq!(formats.len(), 12);

        let first_format = formats.first().expect("first format");
        assert!(first_format.get("displayName").is_some());
        assert!(first_format.get("primaryExtension").is_some());
        assert!(first_format.get("isOutputSupported").is_some());
        assert!(first_format.get("defaultTarget").is_some());
        assert_eq!(
            first_format.get("role").and_then(|v| v.as_str()),
            Some("two_way")
        );

        let pairs = value
            .get("pairs")
            .and_then(|v| v.as_array())
            .expect("pairs array");
        assert_eq!(pairs.len(), 88);

        let first_pair = pairs.first().expect("first pair");
        assert!(first_pair.get("sourceFormat").is_some());
        assert!(first_pair.get("targetFormat").is_some());
        assert!(first_pair.get("sourceRole").is_some());
        assert!(first_pair.get("engineTier").is_some());
        assert!(first_pair.get("configurableOptions").is_some());
        assert_eq!(
            first_pair.get("engineTier").and_then(|v| v.as_str()),
            Some("embedded")
        );
    }

    #[test]
    fn file_inspection_serializes_with_expected_camel_case_schema() {
        let inspection = FileInspection {
            path: "D:\\docs\\report.pdf".to_string(),
            name: "report.pdf".to_string(),
            parent_dir: Some("D:\\docs".to_string()),
            size_bytes: Some(4096),
            detected_format: Some(DocFormat::Pdf),
            source_role: Some(FormatRole::TwoWay),
            default_target: Some(DocFormat::Docx),
            supported: true,
            is_directory: false,
            error: None,
        };
        let value = serde_json::to_value(&inspection).expect("serialize FileInspection");
        assert_eq!(value.get("parentDir").and_then(|v| v.as_str()), Some("D:\\docs"));
        assert_eq!(value.get("sizeBytes").and_then(|v| v.as_u64()), Some(4096));
        assert_eq!(value.get("detectedFormat").and_then(|v| v.as_str()), Some("pdf"));
        assert_eq!(value.get("sourceRole").and_then(|v| v.as_str()), Some("two_way"));
        assert_eq!(value.get("defaultTarget").and_then(|v| v.as_str()), Some("docx"));
        assert_eq!(value.get("isDirectory").and_then(|v| v.as_bool()), Some(false));
    }

    #[test]
    fn job_progress_events_serialize_with_expected_tagged_schema() {
        let queued = serde_json::to_value(JobProgressEvent::Queued {
            job_id: "j-1".to_string(),
        })
        .expect("serialize queued");
        assert_eq!(queued.get("kind").and_then(|v| v.as_str()), Some("queued"));
        assert_eq!(queued.get("jobId").and_then(|v| v.as_str()), Some("j-1"));

        let running = serde_json::to_value(JobProgressEvent::Running {
            job_id: "j-1".to_string(),
            percent: 60,
            stage: "Typesetting PDF…".to_string(),
        })
        .expect("serialize running");
        assert_eq!(running.get("kind").and_then(|v| v.as_str()), Some("running"));
        assert_eq!(running.get("percent").and_then(|v| v.as_u64()), Some(60));
        assert_eq!(
            running.get("stage").and_then(|v| v.as_str()),
            Some("Typesetting PDF…")
        );

        let completed = serde_json::to_value(JobProgressEvent::Completed {
            job_id: "j-1".to_string(),
            output_path: PathBuf::from("D:\\docs\\report.docx"),
            output_size: 2048,
        })
        .expect("serialize completed");
        assert_eq!(completed.get("kind").and_then(|v| v.as_str()), Some("completed"));
        assert_eq!(
            completed.get("outputPath").and_then(|v| v.as_str()),
            Some("D:\\docs\\report.docx")
        );
        assert_eq!(completed.get("outputSize").and_then(|v| v.as_u64()), Some(2048));

        let failed = serde_json::to_value(JobProgressEvent::Failed {
            job_id: "j-2".to_string(),
            message: "Password protected".to_string(),
            error_code: JobErrorCode::EncryptedPdf,
        })
        .expect("serialize failed");
        assert_eq!(failed.get("kind").and_then(|v| v.as_str()), Some("failed"));
        assert_eq!(
            failed.get("errorCode").and_then(|v| v.as_str()),
            Some("encrypted_pdf")
        );

        let canceled = serde_json::to_value(JobProgressEvent::Canceled {
            job_id: "j-3".to_string(),
        })
        .expect("serialize canceled");
        assert_eq!(canceled.get("kind").and_then(|v| v.as_str()), Some("canceled"));
        assert_eq!(canceled.get("jobId").and_then(|v| v.as_str()), Some("j-3"));
    }

    #[test]
    fn image_conversion_matrix_serializes_with_expected_camel_case_schema() {
        let matrix = get_image_conversion_matrix();
        let value = serde_json::to_value(&matrix).expect("serialize ImageCapabilityMatrix");

        let formats = value
            .get("formats")
            .and_then(|v| v.as_array())
            .expect("formats array");
        assert_eq!(formats.len(), 10);

        let png = formats
            .iter()
            .find(|f| f.get("id").and_then(|v| v.as_str()) == Some("png"))
            .expect("png format");
        assert!(png.get("displayName").is_some());
        assert!(png.get("primaryExtension").is_some());
        assert_eq!(png.get("isOutputSupported").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            png.get("supportsLossyQuality").and_then(|v| v.as_bool()),
            Some(false)
        );
        assert_eq!(png.get("supportsAlpha").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(png.get("defaultTarget").and_then(|v| v.as_str()), Some("webp"));
        assert_eq!(png.get("role").and_then(|v| v.as_str()), Some("two_way"));

        let heic = formats
            .iter()
            .find(|f| f.get("id").and_then(|v| v.as_str()) == Some("heic"))
            .expect("heic format");
        assert_eq!(heic.get("role").and_then(|v| v.as_str()), Some("input_only"));
        assert_eq!(
            heic.get("isOutputSupported").and_then(|v| v.as_bool()),
            Some(false)
        );

        let pairs = value
            .get("pairs")
            .and_then(|v| v.as_array())
            .expect("pairs array");
        assert_eq!(pairs.len(), 72);

        let first_pair = pairs.first().expect("first pair");
        assert!(first_pair.get("sourceFormat").is_some());
        assert!(first_pair.get("targetFormat").is_some());
        assert!(first_pair.get("sourceRole").is_some());
        assert!(first_pair.get("engineTier").is_some());
        assert!(first_pair.get("configurableOptions").is_some());
        assert_eq!(
            first_pair.get("engineTier").and_then(|v| v.as_str()),
            Some("embedded")
        );
    }

    #[test]
    fn image_file_inspection_serializes_with_expected_camel_case_schema() {
        let inspection = ImageFileInspection {
            path: "D:\\images\\photo.heic".to_string(),
            name: "photo.heic".to_string(),
            parent_dir: Some("D:\\images".to_string()),
            size_bytes: Some(2_048_000),
            detected_format: Some(ImageFormat::Heic),
            source_role: Some(FormatRole::InputOnly),
            default_target: Some(ImageFormat::Jpg),
            width: Some(4032),
            height: Some(3024),
            supported: true,
            is_directory: false,
            error: None,
        };
        let value = serde_json::to_value(&inspection).expect("serialize ImageFileInspection");
        assert_eq!(value.get("parentDir").and_then(|v| v.as_str()), Some("D:\\images"));
        assert_eq!(value.get("sizeBytes").and_then(|v| v.as_u64()), Some(2_048_000));
        assert_eq!(
            value.get("detectedFormat").and_then(|v| v.as_str()),
            Some("heic")
        );
        assert_eq!(
            value.get("sourceRole").and_then(|v| v.as_str()),
            Some("input_only")
        );
        assert_eq!(
            value.get("defaultTarget").and_then(|v| v.as_str()),
            Some("jpg")
        );
        assert_eq!(value.get("width").and_then(|v| v.as_u64()), Some(4032));
        assert_eq!(value.get("height").and_then(|v| v.as_u64()), Some(3024));
        assert_eq!(value.get("isDirectory").and_then(|v| v.as_bool()), Some(false));
    }

    #[test]
    fn image_batch_conversion_request_deserializes_camel_case_with_defaults() {
        use toolkit_core::engines::image::DEFAULT_QUALITY;
        use toolkit_core::engines::{ImageResizeSpec, RgbColor};

        let full_json = r#"{
            "jobId": "img-1",
            "sourcePath": "D:\\images\\logo.png",
            "sourceFormat": "png",
            "targetFormat": "jpg",
            "outputDir": "D:\\out",
            "options": {
                "quality": 75,
                "resize": {
                    "mode": "fit_within",
                    "maxWidth": 1200,
                    "maxHeight": 800,
                    "doNotUpscale": true
                },
                "background": { "r": 0, "g": 0, "b": 0 },
                "stripMetadata": false,
                "icoMultiSize": false
            }
        }"#;
        let full: ImageBatchConversionRequest =
            serde_json::from_str(full_json).expect("deserialize full request");
        assert_eq!(full.job_id, "img-1");
        assert_eq!(full.source_format, Some(ImageFormat::Png));
        assert_eq!(full.target_format, ImageFormat::Jpg);
        assert_eq!(full.output_dir.as_deref(), Some("D:\\out"));
        assert_eq!(full.options.quality, 75);
        assert_eq!(
            full.options.resize,
            ImageResizeSpec::FitWithin {
                max_width: Some(1200),
                max_height: Some(800),
                do_not_upscale: true,
            }
        );
        assert_eq!(full.options.background, RgbColor::BLACK);
        assert!(!full.options.strip_metadata);
        assert!(!full.options.ico_multi_size);

        let partial_json = r#"{
            "jobId": "img-2",
            "sourcePath": "D:\\images\\icon.svg",
            "targetFormat": "png",
            "options": {
                "stripMetadata": true
            }
        }"#;
        let partial: ImageBatchConversionRequest =
            serde_json::from_str(partial_json).expect("deserialize partial request");
        assert_eq!(partial.source_format, None);
        assert_eq!(partial.output_dir, None);
        assert_eq!(partial.options.quality, DEFAULT_QUALITY);
        assert_eq!(partial.options.resize, ImageResizeSpec::Original);
        assert_eq!(partial.options.background, RgbColor::WHITE);
        assert!(partial.options.strip_metadata);
        assert!(partial.options.ico_multi_size);

        let minimal_json = r#"{
            "jobId": "img-3",
            "sourcePath": "D:\\images\\shot.heic",
            "targetFormat": "webp"
        }"#;
        let minimal: ImageBatchConversionRequest =
            serde_json::from_str(minimal_json).expect("deserialize minimal request");
        assert_eq!(minimal.options, ImageConversionOptions::default());
    }

    #[test]
    fn image_job_error_codes_serialize_as_snake_case() {
        assert_eq!(
            serde_json::to_value(JobErrorCode::ImageDimensionsTooLarge)
                .expect("serialize ImageDimensionsTooLarge")
                .as_str(),
            Some("image_dimensions_too_large")
        );
        assert_eq!(
            serde_json::to_value(JobErrorCode::MalformedImage)
                .expect("serialize MalformedImage")
                .as_str(),
            Some("malformed_image")
        );
        assert_eq!(
            serde_json::to_value(JobErrorCode::UnsupportedImageFeature)
                .expect("serialize UnsupportedImageFeature")
                .as_str(),
            Some("unsupported_image_feature")
        );
    }

    #[test]
    fn audio_conversion_matrix_serializes_with_expected_camel_case_schema() {
        let matrix = get_audio_conversion_matrix();
        let value = serde_json::to_value(&matrix).expect("serialize AudioCapabilityMatrix");

        let formats = value
            .get("formats")
            .and_then(|v| v.as_array())
            .expect("formats array");
        assert_eq!(formats.len(), 12);

        let mp3 = formats
            .iter()
            .find(|f| f.get("id").and_then(|v| v.as_str()) == Some("mp3"))
            .expect("mp3 format");
        assert!(mp3.get("displayName").is_some());
        assert!(mp3.get("primaryExtension").is_some());
        assert_eq!(mp3.get("isOutputSupported").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(mp3.get("isLossy").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(mp3.get("supportsBitDepth").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(mp3.get("isVideoContainer").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(mp3.get("defaultTarget").and_then(|v| v.as_str()), Some("wav"));
        assert_eq!(mp3.get("role").and_then(|v| v.as_str()), Some("two_way"));

        let wav = formats
            .iter()
            .find(|f| f.get("id").and_then(|v| v.as_str()) == Some("wav"))
            .expect("wav format");
        assert_eq!(wav.get("isLossy").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(wav.get("supportsBitDepth").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(wav.get("defaultTarget").and_then(|v| v.as_str()), Some("flac"));

        let mp4 = formats
            .iter()
            .find(|f| f.get("id").and_then(|v| v.as_str()) == Some("mp4"))
            .expect("mp4 format");
        assert_eq!(mp4.get("role").and_then(|v| v.as_str()), Some("input_only"));
        assert_eq!(mp4.get("isOutputSupported").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(mp4.get("isVideoContainer").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(mp4.get("defaultTarget").and_then(|v| v.as_str()), Some("mp3"));

        let pairs = value
            .get("pairs")
            .and_then(|v| v.as_array())
            .expect("pairs array");
        assert_eq!(pairs.len(), 88);

        let first_pair = pairs.first().expect("first pair");
        assert!(first_pair.get("sourceFormat").is_some());
        assert!(first_pair.get("targetFormat").is_some());
        assert!(first_pair.get("sourceRole").is_some());
        assert!(first_pair.get("engineTier").is_some());
        assert!(first_pair.get("configurableOptions").is_some());
        assert_eq!(
            first_pair.get("engineTier").and_then(|v| v.as_str()),
            Some("embedded")
        );
    }

    #[test]
    fn audio_file_inspection_serializes_with_expected_camel_case_schema() {
        let inspection = AudioFileInspection {
            path: "D:\\audio\\lecture.mp4".to_string(),
            name: "lecture.mp4".to_string(),
            parent_dir: Some("D:\\audio".to_string()),
            size_bytes: Some(8_400_000),
            detected_format: Some(AudioFormat::Mp4),
            source_role: Some(FormatRole::InputOnly),
            default_target: Some(AudioFormat::Mp3),
            duration_ms: Some(222_000),
            sample_rate_hz: Some(44_100),
            channels: Some(2),
            bitrate_kbps: Some(128),
            supported: true,
            is_directory: false,
            error: None,
        };
        let value = serde_json::to_value(&inspection).expect("serialize AudioFileInspection");
        assert_eq!(value.get("parentDir").and_then(|v| v.as_str()), Some("D:\\audio"));
        assert_eq!(value.get("sizeBytes").and_then(|v| v.as_u64()), Some(8_400_000));
        assert_eq!(
            value.get("detectedFormat").and_then(|v| v.as_str()),
            Some("mp4")
        );
        assert_eq!(
            value.get("sourceRole").and_then(|v| v.as_str()),
            Some("input_only")
        );
        assert_eq!(
            value.get("defaultTarget").and_then(|v| v.as_str()),
            Some("mp3")
        );
        assert_eq!(value.get("durationMs").and_then(|v| v.as_u64()), Some(222_000));
        assert_eq!(value.get("sampleRateHz").and_then(|v| v.as_u64()), Some(44_100));
        assert_eq!(value.get("channels").and_then(|v| v.as_u64()), Some(2));
        assert_eq!(value.get("bitrateKbps").and_then(|v| v.as_u64()), Some(128));
        assert_eq!(value.get("supported").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(value.get("isDirectory").and_then(|v| v.as_bool()), Some(false));
        assert!(value.get("error").is_some_and(serde_json::Value::is_null));
    }

    #[test]
    fn audio_batch_conversion_request_deserializes_camel_case_with_defaults() {
        use toolkit_core::engines::{AudioBitDepth, AudioChannelMode, AudioTrimRange, DEFAULT_BITRATE_KBPS};

        let full_json = r#"{
            "jobId": "aud-1",
            "sourcePath": "D:\\audio\\meeting.mp4",
            "sourceFormat": "mp4",
            "targetFormat": "opus",
            "outputDir": "D:\\out",
            "options": {
                "bitrateKbps": 96,
                "sampleRateHz": 48000,
                "channels": "mono",
                "bitDepth": "bit24",
                "stripMetadata": false,
                "trim": { "startMs": 1000, "endMs": 5000 }
            }
        }"#;
        let full: AudioBatchConversionRequest =
            serde_json::from_str(full_json).expect("deserialize full audio request");
        assert_eq!(full.job_id, "aud-1");
        assert_eq!(full.source_format, Some(AudioFormat::Mp4));
        assert_eq!(full.target_format, AudioFormat::Opus);
        assert_eq!(full.output_dir.as_deref(), Some("D:\\out"));
        assert_eq!(full.options.bitrate_kbps, 96);
        assert_eq!(full.options.sample_rate_hz, Some(48_000));
        assert_eq!(full.options.channels, AudioChannelMode::Mono);
        assert_eq!(full.options.bit_depth, AudioBitDepth::Bit24);
        assert!(!full.options.strip_metadata);
        assert_eq!(
            full.options.trim,
            Some(AudioTrimRange {
                start_ms: Some(1000),
                end_ms: Some(5000),
            })
        );

        let partial_json = r#"{
            "jobId": "aud-2",
            "sourcePath": "D:\\audio\\song.flac",
            "targetFormat": "mp3",
            "options": {
                "stripMetadata": false
            }
        }"#;
        let partial: AudioBatchConversionRequest =
            serde_json::from_str(partial_json).expect("deserialize partial audio request");
        assert_eq!(partial.source_format, None);
        assert_eq!(partial.output_dir, None);
        assert_eq!(partial.options.bitrate_kbps, DEFAULT_BITRATE_KBPS);
        assert_eq!(partial.options.sample_rate_hz, None);
        assert_eq!(partial.options.channels, AudioChannelMode::Auto);
        assert_eq!(partial.options.bit_depth, AudioBitDepth::Bit16);
        assert!(!partial.options.strip_metadata);
        assert_eq!(partial.options.trim, None);

        let minimal_json = r#"{
            "jobId": "aud-3",
            "sourcePath": "D:\\audio\\voice.opus",
            "targetFormat": "wav"
        }"#;
        let minimal: AudioBatchConversionRequest =
            serde_json::from_str(minimal_json).expect("deserialize minimal audio request");
        assert_eq!(minimal.options, AudioConversionOptions::default());
    }

    #[test]
    fn audio_job_error_codes_serialize_as_snake_case() {
        assert_eq!(
            serde_json::to_value(JobErrorCode::NoAudioTrack)
                .expect("serialize NoAudioTrack")
                .as_str(),
            Some("no_audio_track")
        );
        assert_eq!(
            serde_json::to_value(JobErrorCode::MalformedAudio)
                .expect("serialize MalformedAudio")
                .as_str(),
            Some("malformed_audio")
        );
        assert_eq!(
            serde_json::to_value(JobErrorCode::UnsupportedAudioCodec)
                .expect("serialize UnsupportedAudioCodec")
                .as_str(),
            Some("unsupported_audio_codec")
        );
        assert_eq!(
            serde_json::to_value(JobErrorCode::AudioDurationTooLong)
                .expect("serialize AudioDurationTooLong")
                .as_str(),
            Some("audio_duration_too_long")
        );
        assert_eq!(
            serde_json::to_value(JobErrorCode::AudioOutputTooLarge)
                .expect("serialize AudioOutputTooLarge")
                .as_str(),
            Some("audio_output_too_large")
        );
    }

    #[test]
    fn video_conversion_matrix_serializes_with_expected_camel_case_schema() {
        let matrix = get_video_conversion_matrix();
        let value = serde_json::to_value(&matrix).expect("serialize VideoCapabilityMatrix");

        let formats = value
            .get("formats")
            .and_then(|v| v.as_array())
            .expect("formats array");
        assert_eq!(formats.len(), 9);

        let mp4 = formats
            .iter()
            .find(|f| f.get("id").and_then(|v| v.as_str()) == Some("mp4"))
            .expect("mp4 format");
        assert!(mp4.get("displayName").is_some());
        assert!(mp4.get("primaryExtension").is_some());
        assert_eq!(mp4.get("isOutputSupported").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(mp4.get("supportsAudio").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            mp4.get("supportsStreamCopy").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(mp4.get("defaultTarget").and_then(|v| v.as_str()), Some("webm"));
        assert_eq!(mp4.get("role").and_then(|v| v.as_str()), Some("two_way"));

        let gif = formats
            .iter()
            .find(|f| f.get("id").and_then(|v| v.as_str()) == Some("gif"))
            .expect("gif format");
        assert_eq!(gif.get("supportsAudio").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(gif.get("supportsStreamCopy").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(gif.get("defaultTarget").and_then(|v| v.as_str()), Some("mp4"));
        assert_eq!(gif.get("role").and_then(|v| v.as_str()), Some("two_way"));

        let three_gp = formats
            .iter()
            .find(|f| f.get("id").and_then(|v| v.as_str()) == Some("3gp"))
            .expect("3gp format");
        assert_eq!(three_gp.get("role").and_then(|v| v.as_str()), Some("input_only"));
        assert_eq!(
            three_gp.get("isOutputSupported").and_then(|v| v.as_bool()),
            Some(false)
        );
        assert_eq!(
            three_gp.get("defaultTarget").and_then(|v| v.as_str()),
            Some("mp4")
        );

        let ts = formats
            .iter()
            .find(|f| f.get("id").and_then(|v| v.as_str()) == Some("ts"))
            .expect("ts format");
        assert_eq!(ts.get("role").and_then(|v| v.as_str()), Some("input_only"));
        assert_eq!(ts.get("isOutputSupported").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(
            ts.get("supportsStreamCopy").and_then(|v| v.as_bool()),
            Some(true)
        );

        let pairs = value
            .get("pairs")
            .and_then(|v| v.as_array())
            .expect("pairs array");
        assert_eq!(pairs.len(), 48);

        let first_pair = pairs.first().expect("first pair");
        assert!(first_pair.get("sourceFormat").is_some());
        assert!(first_pair.get("targetFormat").is_some());
        assert!(first_pair.get("sourceRole").is_some());
        assert!(first_pair.get("engineTier").is_some());
        assert!(first_pair.get("configurableOptions").is_some());
        assert_eq!(
            first_pair.get("engineTier").and_then(|v| v.as_str()),
            Some("embedded")
        );
    }

    #[test]
    fn video_file_inspection_serializes_with_expected_camel_case_schema() {
        let inspection = VideoFileInspection {
            path: "D:\\videos\\clip.mov".to_string(),
            name: "clip.mov".to_string(),
            parent_dir: Some("D:\\videos".to_string()),
            size_bytes: Some(25_794_969),
            detected_format: Some(VideoFormat::Mov),
            source_role: Some(FormatRole::TwoWay),
            default_target: Some(VideoFormat::Mp4),
            width: Some(1920),
            height: Some(1080),
            duration_ms: Some(84_000),
            fps: Some(29.97),
            frame_count: Some(2517),
            video_codec: Some("HEVC".to_string()),
            audio_codec: Some("AAC".to_string()),
            has_audio_track: true,
            supported: true,
            is_directory: false,
            error: None,
        };
        let value = serde_json::to_value(&inspection).expect("serialize VideoFileInspection");
        let obj = value.as_object().expect("json object");
        assert_eq!(obj.len(), 18);
        assert_eq!(obj.get("path").and_then(|v| v.as_str()), Some("D:\\videos\\clip.mov"));
        assert_eq!(obj.get("name").and_then(|v| v.as_str()), Some("clip.mov"));
        assert_eq!(obj.get("parentDir").and_then(|v| v.as_str()), Some("D:\\videos"));
        assert_eq!(obj.get("sizeBytes").and_then(|v| v.as_u64()), Some(25_794_969));
        assert_eq!(obj.get("detectedFormat").and_then(|v| v.as_str()), Some("mov"));
        assert_eq!(obj.get("sourceRole").and_then(|v| v.as_str()), Some("two_way"));
        assert_eq!(obj.get("defaultTarget").and_then(|v| v.as_str()), Some("mp4"));
        assert_eq!(obj.get("width").and_then(|v| v.as_u64()), Some(1920));
        assert_eq!(obj.get("height").and_then(|v| v.as_u64()), Some(1080));
        assert_eq!(obj.get("durationMs").and_then(|v| v.as_u64()), Some(84_000));
        assert_eq!(obj.get("fps").and_then(|v| v.as_f64()), Some(29.97));
        assert_eq!(obj.get("frameCount").and_then(|v| v.as_u64()), Some(2517));
        assert_eq!(obj.get("videoCodec").and_then(|v| v.as_str()), Some("HEVC"));
        assert_eq!(obj.get("audioCodec").and_then(|v| v.as_str()), Some("AAC"));
        assert_eq!(obj.get("hasAudioTrack").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(obj.get("supported").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(obj.get("isDirectory").and_then(|v| v.as_bool()), Some(false));
        assert!(obj.get("error").is_some_and(serde_json::Value::is_null));
    }

    #[test]
    fn video_batch_conversion_request_deserializes_camel_case_with_defaults() {
        use toolkit_core::engines::{VideoQualityPreset, VideoResolutionPreset, VideoTrimRange};

        let full_json = r#"{
            "jobId": "vid-1",
            "sourcePath": "D:\\videos\\phone.3gp",
            "sourceFormat": "3gp",
            "targetFormat": "mp4",
            "outputDir": "D:\\out",
            "options": {
                "quality": "compact",
                "resolution": "720p",
                "fps": 24,
                "muteAudio": true,
                "stripMetadata": false,
                "trim": { "startMs": 1000, "endMs": 5500 },
                "gifLoop": false
            }
        }"#;
        let full: VideoBatchConversionRequest =
            serde_json::from_str(full_json).expect("deserialize full video request");
        assert_eq!(full.job_id, "vid-1");
        assert_eq!(full.source_format, Some(VideoFormat::ThreeGp));
        assert_eq!(full.target_format, VideoFormat::Mp4);
        assert_eq!(full.output_dir.as_deref(), Some("D:\\out"));
        assert_eq!(full.options.quality, VideoQualityPreset::Compact);
        assert_eq!(full.options.resolution, VideoResolutionPreset::P720);
        assert_eq!(full.options.fps, Some(24));
        assert!(full.options.mute_audio);
        assert!(!full.options.strip_metadata);
        assert_eq!(
            full.options.trim,
            Some(VideoTrimRange {
                start_ms: Some(1000),
                end_ms: Some(5500),
            })
        );
        assert!(!full.options.gif_loop);

        let partial_json = r#"{
            "jobId": "vid-2",
            "sourcePath": "D:\\videos\\demo.mkv",
            "targetFormat": "gif",
            "options": {
                "fps": 15
            }
        }"#;
        let partial: VideoBatchConversionRequest =
            serde_json::from_str(partial_json).expect("deserialize partial video request");
        assert_eq!(partial.source_format, None);
        assert_eq!(partial.output_dir, None);
        assert_eq!(partial.options.quality, VideoQualityPreset::Auto);
        assert_eq!(partial.options.resolution, VideoResolutionPreset::Original);
        assert_eq!(partial.options.fps, Some(15));
        assert!(!partial.options.mute_audio);
        assert!(partial.options.strip_metadata);
        assert_eq!(partial.options.trim, None);
        assert!(partial.options.gif_loop);

        let minimal_json = r#"{
            "jobId": "vid-3",
            "sourcePath": "D:\\videos\\stream.ts",
            "targetFormat": "webm"
        }"#;
        let minimal: VideoBatchConversionRequest =
            serde_json::from_str(minimal_json).expect("deserialize minimal video request");
        assert_eq!(minimal.options, VideoConversionOptions::default());
    }

    #[test]
    fn video_job_error_codes_serialize_as_snake_case() {
        assert_eq!(
            serde_json::to_value(JobErrorCode::NoVideoTrack)
                .expect("serialize NoVideoTrack")
                .as_str(),
            Some("no_video_track")
        );
        assert_eq!(
            serde_json::to_value(JobErrorCode::MalformedVideo)
                .expect("serialize MalformedVideo")
                .as_str(),
            Some("malformed_video")
        );
        assert_eq!(
            serde_json::to_value(JobErrorCode::UnsupportedVideoCodec)
                .expect("serialize UnsupportedVideoCodec")
                .as_str(),
            Some("unsupported_video_codec")
        );
        assert_eq!(
            serde_json::to_value(JobErrorCode::VideoDimensionsTooLarge)
                .expect("serialize VideoDimensionsTooLarge")
                .as_str(),
            Some("video_dimensions_too_large")
        );
        assert_eq!(
            serde_json::to_value(JobErrorCode::VideoDurationTooLong)
                .expect("serialize VideoDurationTooLong")
                .as_str(),
            Some("video_duration_too_long")
        );
        assert_eq!(
            serde_json::to_value(JobErrorCode::VideoOutputTooLarge)
                .expect("serialize VideoOutputTooLarge")
                .as_str(),
            Some("video_output_too_large")
        );
        assert_eq!(
            serde_json::to_value(JobErrorCode::InvalidVideoTrimRange)
                .expect("serialize InvalidVideoTrimRange")
                .as_str(),
            Some("invalid_video_trim_range")
        );
    }
}
