use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager, RunEvent, State};
use tauri_plugin_opener::OpenerExt;
use toolkit_core::engines::{ConversionOptions, ConverterRegistry};
use toolkit_core::formats::{CapabilityMatrix, DocFormat};
use toolkit_core::io::{default_staging_root, sweep_orphaned_staging_dirs, InputSource};
use toolkit_core::jobs::{
    inspect_local_paths, FileInspection, JobProgressEvent, JobRequest, JobScheduler,
    PlatformResourceProfile,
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

#[tauri::command]
fn get_conversion_matrix() -> CapabilityMatrix {
    CapabilityMatrix::default()
}

#[tauri::command]
async fn inspect_files(paths: Vec<String>) -> Result<Vec<FileInspection>, String> {
    tauri::async_runtime::spawn_blocking(move || inspect_local_paths(&paths))
        .await
        .map_err(|err| format!("Failed to inspect files: {err}"))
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
fn cancel_job(state: State<'_, AppState>, job_id: String) -> bool {
    state.scheduler.cancel_job(&job_id)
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
            let profile = PlatformResourceProfile::for_current_platform();
            let scheduler = Arc::new(JobScheduler::with_staging_root(
                registry,
                profile,
                staging_root,
            ));

            app.manage(AppState { scheduler });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_conversion_matrix,
            inspect_files,
            start_batch_conversion,
            cancel_job,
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
}
