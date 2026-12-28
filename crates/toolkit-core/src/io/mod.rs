use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::engines::{AudioMediaSource, CancellationToken, ReadSeek, VideoMediaSource};
use crate::error::{ToolkitError, ToolkitResult};

const STAGING_DIR_NAME: &str = "localconvert-staging";
static JOB_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);
static ATOMIC_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputSource {
    LocalPath {
        path: PathBuf,
        display_name: String,
    },
    ContentUri {
        uri: String,
        display_name: String,
        byte_size: Option<u64>,
    },
}

impl InputSource {
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let display_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("document")
            .to_string();
        Self::LocalPath { path, display_name }
    }

    pub fn display_name(&self) -> &str {
        match self {
            InputSource::LocalPath { display_name, .. }
            | InputSource::ContentUri { display_name, .. } => display_name,
        }
    }

    pub fn extension_hint(&self) -> Option<&str> {
        Path::new(self.display_name())
            .extension()
            .and_then(|ext| ext.to_str())
    }

    pub fn open_seekable(&self) -> ToolkitResult<Box<dyn ReadSeek>> {
        match self {
            InputSource::LocalPath { path, .. } => Ok(Box::new(File::open(path)?)),
            InputSource::ContentUri { uri, .. } => {
                Err(ToolkitError::UnresolvedPlatformUri(uri.clone()))
            }
        }
    }

    pub fn open_audio_source(&self) -> ToolkitResult<Box<dyn AudioMediaSource>> {
        match self {
            InputSource::LocalPath { path, .. } => Ok(Box::new(File::open(path)?)),
            InputSource::ContentUri { uri, .. } => {
                Err(ToolkitError::UnresolvedPlatformUri(uri.clone()))
            }
        }
    }

    pub fn open_video_source(&self) -> ToolkitResult<Box<dyn VideoMediaSource>> {
        match self {
            InputSource::LocalPath { path, .. } => Ok(Box::new(File::open(path)?)),
            InputSource::ContentUri { uri, .. } => {
                Err(ToolkitError::UnresolvedPlatformUri(uri.clone()))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutputTarget {
    LocalPath { path: PathBuf },
    ContentUri { uri: String, display_name: String },
}

pub fn resolve_non_destructive_output_path(
    input_path: &Path,
    output_dir: Option<&Path>,
    target_ext: &str,
) -> PathBuf {
    resolve_non_destructive_output_path_with(input_path, output_dir, target_ext, |_| false)
}

pub fn resolve_non_destructive_output_path_with<F>(
    input_path: &Path,
    output_dir: Option<&Path>,
    target_ext: &str,
    mut is_taken: F,
) -> PathBuf
where
    F: FnMut(&Path) -> bool,
{
    let dir = output_dir
        .or_else(|| input_path.parent())
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let stem = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("converted");

    let ext = target_ext.trim().trim_start_matches('.');
    let filename = if ext.is_empty() {
        stem.to_string()
    } else {
        format!("{stem}.{ext}")
    };

    let candidate = dir.join(filename);
    if !paths_match(&candidate, input_path) && !candidate.exists() && !is_taken(&candidate) {
        return candidate;
    }

    let mut counter: u64 = 1;
    loop {
        let numbered = if ext.is_empty() {
            format!("{stem} ({counter})")
        } else {
            format!("{stem} ({counter}).{ext}")
        };
        let next = dir.join(numbered);
        if !paths_match(&next, input_path) && !next.exists() && !is_taken(&next) {
            return next;
        }
        counter += 1;
    }
}

pub fn normalize_path_reservation_key(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let mut normalized = PathBuf::new();
        for component in path.components() {
            let text = component.as_os_str().to_string_lossy().to_lowercase();
            normalized.push(text);
        }
        normalized
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

fn paths_match(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        normalize_path_reservation_key(a) == normalize_path_reservation_key(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

struct FileCleanupGuard {
    path: PathBuf,
    armed: bool,
}

impl FileCleanupGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for FileCleanupGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Commits a finished staged output file to `final_path` atomically.
///
/// Writes through a unique sibling temporary file in the destination directory
/// (using zero-copy rename when on the same volume, or chunked copy with
/// cooperative cancellation when moving across volumes), then renames into
/// `final_path` so canceled or failed jobs never leave partial user files.
pub fn commit_staged_file_atomically(
    staged_path: &Path,
    final_path: &Path,
    cancel: &CancellationToken,
    io_buffer_bytes: usize,
) -> ToolkitResult<u64> {
    cancel.check()?;

    let parent = final_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let pid = std::process::id();
    let mut sibling_tmp = loop {
        let seq = ATOMIC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".localconvert-{pid}-{seq}.tmp"));
        if !candidate.exists() {
            break candidate;
        }
    };

    let mut guard = FileCleanupGuard::new(sibling_tmp.clone());

    if fs::rename(staged_path, &sibling_tmp).is_err() {
        let mut reader = File::open(staged_path)?;
        let mut writer = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&sibling_tmp)
        {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                let seq = ATOMIC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
                sibling_tmp = parent.join(format!(".localconvert-{pid}-{seq}-retry.tmp"));
                guard = FileCleanupGuard::new(sibling_tmp.clone());
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&sibling_tmp)?
            }
            Err(err) => return Err(err.into()),
        };

        let mut buffer = vec![0u8; io_buffer_bytes.max(8 * 1024)];
        loop {
            cancel.check()?;
            let read = match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err.into()),
            };
            writer.write_all(&buffer[..read])?;
        }
        writer.flush()?;
        drop(writer);
    }

    cancel.check()?;
    fs::rename(&sibling_tmp, final_path)?;
    guard.disarm();

    Ok(fs::metadata(final_path)?.len())
}

pub fn default_staging_root() -> PathBuf {
    std::env::temp_dir().join(STAGING_DIR_NAME)
}

#[derive(Debug)]
pub struct TempJobDir {
    path: PathBuf,
}

impl TempJobDir {
    pub fn new(job_id: &str) -> ToolkitResult<Self> {
        Self::in_root(&default_staging_root(), job_id)
    }

    pub fn in_root(staging_root: &Path, job_id: &str) -> ToolkitResult<Self> {
        fs::create_dir_all(staging_root)?;
        let sanitized = sanitize_job_id(job_id);
        let pid = std::process::id();
        let seq = JOB_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir_name = format!("{sanitized}-{pid}-{seq}");
        let path = staging_root.join(dir_name);
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn file_path(&self, name: &str) -> PathBuf {
        let file_name = Path::new(name)
            .file_name()
            .and_then(|segment| segment.to_str())
            .filter(|segment| !segment.is_empty() && *segment != "." && *segment != "..")
            .unwrap_or("temp.bin");
        self.path.join(file_name)
    }
}

impl Drop for TempJobDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub fn sweep_orphaned_staging_dirs(staging_root: &Path) -> ToolkitResult<usize> {
    if !staging_root.exists() {
        return Ok(0);
    }

    let mut removed = 0;
    for entry in fs::read_dir(staging_root)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            fs::remove_dir_all(&path)?;
            removed += 1;
        } else if path.is_file() {
            fs::remove_file(&path)?;
            removed += 1;
        }
    }
    Ok(removed)
}

pub fn sweep_default_staging_root() -> ToolkitResult<usize> {
    sweep_orphaned_staging_dirs(&default_staging_root())
}

fn sanitize_job_id(job_id: &str) -> String {
    let cleaned: String = job_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "job".to_string()
    } else {
        trimmed.chars().take(48).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_job_dir_sanitizes_and_cleans_on_drop() {
        let test_root = std::env::temp_dir().join(format!(
            "localconvert-test-root-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&test_root);

        let created_path = {
            let job_dir = TempJobDir::in_root(&test_root, "../../escape/job 42")
                .expect("create TempJobDir");
            assert!(job_dir.path().starts_with(&test_root));
            assert!(job_dir.path().exists());

            let staged_file = job_dir.file_path("../secret.txt");
            assert_eq!(staged_file.parent(), Some(job_dir.path()));
            fs::write(&staged_file, b"temporary").expect("write staged file");
            assert!(staged_file.exists());

            job_dir.path().to_path_buf()
        };

        assert!(!created_path.exists());
        let _ = fs::remove_dir_all(&test_root);
    }

    #[test]
    fn sweep_orphaned_staging_dirs_removes_stale_entries() {
        let test_root = std::env::temp_dir().join(format!(
            "localconvert-sweep-root-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&test_root);
        fs::create_dir_all(test_root.join("orphan-1")).expect("create orphan dir");
        fs::write(test_root.join("orphan-1").join("leftover.bin"), b"data")
            .expect("write leftover");
        fs::write(test_root.join("stray.tmp"), b"tmp").expect("write stray file");

        let removed = sweep_orphaned_staging_dirs(&test_root).expect("sweep staging root");
        assert_eq!(removed, 2);
        assert_eq!(fs::read_dir(&test_root).expect("read dir").count(), 0);

        let _ = fs::remove_dir_all(&test_root);
    }

    #[test]
    fn non_destructive_output_path_avoids_overwrite_and_collisions() {
        let test_root = std::env::temp_dir().join(format!(
            "localconvert-out-root-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&test_root);
        fs::create_dir_all(&test_root).expect("create out root");

        let input = test_root.join("contract.pdf");
        fs::write(&input, b"input").expect("write input");

        // Same extension as input must disambiguate even though it's the input file itself.
        let same_ext = resolve_non_destructive_output_path(&input, None, "pdf");
        assert_eq!(same_ext, test_root.join("contract (1).pdf"));

        // Different extension starts cleanly at contract.docx, then increments on collision.
        let first = resolve_non_destructive_output_path(&input, None, "docx");
        assert_eq!(first, test_root.join("contract.docx"));
        fs::write(&first, b"existing").expect("write existing output");

        let second = resolve_non_destructive_output_path(&input, None, "docx");
        assert_eq!(second, test_root.join("contract (1).docx"));

        let _ = fs::remove_dir_all(&test_root);
    }

    #[test]
    fn non_destructive_output_path_with_respects_reservations() {
        let test_root = std::env::temp_dir().join(format!(
            "localconvert-out-reserve-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&test_root);
        fs::create_dir_all(&test_root).expect("create reserve root");

        let input = test_root.join("report.md");
        let reserved = normalize_path_reservation_key(&test_root.join("report.pdf"));
        let candidate = resolve_non_destructive_output_path_with(&input, None, "pdf", |path| {
            normalize_path_reservation_key(path) == reserved
        });
        assert_eq!(candidate, test_root.join("report (1).pdf"));

        #[cfg(windows)]
        {
            let upper_input = test_root.join("REPORT.PDF");
            let same_ext = resolve_non_destructive_output_path(&upper_input, None, "pdf");
            assert_eq!(same_ext, test_root.join("REPORT (1).pdf"));
        }

        let _ = fs::remove_dir_all(&test_root);
    }

    #[test]
    fn atomic_commit_moves_content_and_cleans_up_on_cancel() {
        let test_root = std::env::temp_dir().join(format!(
            "localconvert-atomic-commit-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&test_root);
        fs::create_dir_all(&test_root).expect("create atomic root");

        let staged = test_root.join("staged.bin");
        let final_ok = test_root.join("sub").join("output.pdf");
        fs::write(&staged, b"complete payload").expect("write staged file");

        let cancel = CancellationToken::new();
        let written = commit_staged_file_atomically(&staged, &final_ok, &cancel, 8192)
            .expect("atomic commit succeeds");
        assert_eq!(written, 16);
        assert_eq!(
            fs::read(&final_ok).expect("read committed file"),
            b"complete payload"
        );
        let leftover_tmps = fs::read_dir(final_ok.parent().expect("parent"))
            .expect("read output dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftover_tmps, 0);

        let staged_cancel = test_root.join("staged-cancel.bin");
        let final_cancel = test_root.join("sub").join("canceled.pdf");
        fs::write(&staged_cancel, b"should not commit").expect("write cancel staged file");
        cancel.cancel();
        let err = commit_staged_file_atomically(&staged_cancel, &final_cancel, &cancel, 8192)
            .expect_err("canceled commit must fail");
        assert!(matches!(err, ToolkitError::Canceled));
        assert!(!final_cancel.exists());

        let _ = fs::remove_dir_all(&test_root);
    }
}
