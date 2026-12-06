//! Cross-platform OS file explorer integration with path existence and access validation.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{CoreError, CoreResult};

/// Validates that `path` exists, is a directory, and is readable, returning a normalized
/// canonical path suitable for passing to the OS file explorer.
pub fn validate_directory_path(path: &Path) -> CoreResult<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(CoreError::Validation("경로가 비어 있습니다.".to_string()));
    }

    if !path.exists() {
        return Err(CoreError::NotFound(format!(
            "경로가 존재하지 않습니다: {}",
            path.display()
        )));
    }

    if !path.is_dir() {
        return Err(CoreError::Validation(format!(
            "폴더 경로가 아닙니다: {}",
            path.display()
        )));
    }

    if let Err(err) = fs::read_dir(path) {
        return Err(CoreError::Validation(format!(
            "경로에 접근할 수 없습니다 ({}): {err}",
            path.display()
        )));
    }

    let canonical = fs::canonicalize(path).map_err(|err| {
        CoreError::Validation(format!(
            "경로에 접근할 수 없습니다 ({}): {err}",
            path.display()
        ))
    })?;

    Ok(normalize_explorer_path(canonical))
}

fn normalize_explorer_path(path: PathBuf) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        let raw = path.to_string_lossy();
        if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            if !stripped.starts_with("UNC\\") {
                return PathBuf::from(stripped);
            }
        }
    }
    path
}

/// Validates `path` and opens it in the host OS standard file explorer
/// (Windows Explorer, macOS Finder, or `xdg-open` on Linux).
pub fn open_directory_in_os_explorer(path: &Path) -> CoreResult<PathBuf> {
    let clean_dir = validate_directory_path(path)?;

    #[cfg(target_os = "windows")]
    {
        Command::new("explorer").arg(&clean_dir).spawn()?;
    }

    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(&clean_dir).spawn()?;
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open").arg(&clean_dir).spawn()?;
    }

    Ok(clean_dir)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn validate_directory_path_accepts_existing_dir_and_rejects_invalid_paths() {
        let tmp = tempdir().unwrap();
        let valid = validate_directory_path(tmp.path()).unwrap();
        assert!(valid.is_dir());

        let missing = tmp.path().join("does_not_exist");
        let err_missing = validate_directory_path(&missing).unwrap_err();
        assert!(matches!(err_missing, CoreError::NotFound(_)));

        let file_path = tmp.path().join("sample.txt");
        fs::write(&file_path, "hello").unwrap();
        let err_file = validate_directory_path(&file_path).unwrap_err();
        assert!(matches!(err_file, CoreError::Validation(_)));

        let err_empty = validate_directory_path(Path::new("")).unwrap_err();
        assert!(matches!(err_empty, CoreError::Validation(_)));
    }
}
