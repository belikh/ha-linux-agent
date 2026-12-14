use std::path::{Path, PathBuf};

/// Locate an executable binary by name on `PATH` (or verify a path containing
/// a directory separator). Returns `None` if not found or not executable.
pub fn which_in_path(bin: &str) -> Option<PathBuf> {
    if bin.is_empty() {
        return None;
    }
    let candidate = Path::new(bin);
    if candidate.components().count() > 1 {
        return is_executable_file(candidate).then(|| candidate.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(bin);
        if is_executable_file(&full) {
            return Some(full);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_standard_shell_binary() {
        assert!(which_in_path("sh").is_some());
    }

    #[test]
    fn returns_none_for_missing_or_empty_binary() {
        assert!(which_in_path("").is_none());
        assert!(which_in_path("ha-linux-agent-definitely-does-not-exist-xyz").is_none());
    }

    #[test]
    fn checks_explicit_executable_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mybin");
        std::fs::write(&file, "#!/bin/sh\n").unwrap();
        // Not executable yet.
        assert!(which_in_path(file.to_str().unwrap()).is_none());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&file).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&file, perms).unwrap();
            assert_eq!(which_in_path(file.to_str().unwrap()), Some(file));
        }
    }
}
