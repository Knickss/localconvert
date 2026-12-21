use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::engines::ReadSeek;
use crate::error::{ToolkitError, ToolkitResult};

const STAGING_DIR_NAME: &str = "localconvert-staging";
static JOB_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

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
    if candidate != input_path && !candidate.exists() {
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
        if next != input_path && !next.exists() {
            return next;
        }
        counter += 1;
    }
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
}
