//! User-only filesystem helpers for the dashboard's own files.
//!
//! On Unix, directories the dashboard creates are `0700` and its files are
//! `0600`. Directories that already exist are never modified: a caller may
//! have pointed `--data-dir` at a location whose permissions it manages. On
//! other platforms the per-user profile ACLs apply and these helpers only
//! create and write.

use std::{
    fs, io,
    io::Write,
    path::{Path, PathBuf},
};

/// Creates `path` and any missing parents, private to the current user.
pub(crate) fn create_private_dir_all(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Removes group and other access from an existing file. Missing files and
/// files the current user may not change are left alone.
pub(crate) fn restrict_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = fs::metadata(path)
            && metadata.is_file()
            && metadata.permissions().mode() & 0o077 != 0
        {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// Replaces `path` with `contents` through a private sibling temporary file
/// and a rename, so readers never observe a truncated file.
pub(crate) fn write_private_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    let file_name = path
        .file_name()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut temporary_name = std::ffi::OsString::from(".");
    temporary_name.push(file_name);
    temporary_name.push(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
    let temporary: PathBuf = path.with_file_name(temporary_name);

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = options.open(&temporary).and_then(|mut file| {
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    });
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn atomic_write_replaces_contents_and_leaves_no_temporary_file() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("config.toml");
        write_private_atomic(&path, b"first").unwrap();
        write_private_atomic(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn created_directories_and_files_are_user_only() {
        let temp = tempdir().unwrap();
        let nested = temp.path().join("a").join("b");
        create_private_dir_all(&nested).unwrap();
        assert_eq!(mode(&temp.path().join("a")), 0o700);
        assert_eq!(mode(&nested), 0o700);

        let file = nested.join("file");
        write_private_atomic(&file, b"x").unwrap();
        assert_eq!(mode(&file), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn restrict_file_tightens_files_but_never_directories() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempdir().unwrap();
        let file = temp.path().join("usage.sqlite3");
        fs::write(&file, b"x").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        restrict_file(&file);
        assert_eq!(mode(&file), 0o600);

        let directory = temp.path().join("shared");
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
        restrict_file(&directory);
        assert_eq!(mode(&directory), 0o755);
        restrict_file(&temp.path().join("missing"));
    }
}
