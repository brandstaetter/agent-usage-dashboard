//! Resolution of trusted local programs named on the command line.
//!
//! A bare program name is looked up on `PATH` once, when an adapter is
//! constructed, and the resulting absolute path is reused for every later
//! spawn. A long-running dashboard therefore keeps running the program the
//! user started it with even if `PATH` or its directories change afterwards.

use std::{
    env,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

/// Returns the absolute path of `program` when it is a bare name found on
/// `PATH`. Names that already carry a directory, and names that cannot be
/// found, are returned unchanged so spawning reports the failure as before.
pub(crate) fn resolve(program: &OsStr) -> PathBuf {
    let path = env::var_os("PATH").unwrap_or_default();
    #[cfg(windows)]
    let found = {
        let path_ext = env::var_os("PATHEXT").unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into());
        resolve_windows_program(program, &path, &path_ext)
    };
    #[cfg(not(windows))]
    let found = resolve_unix_program(program, &path);
    found.map_or_else(|| PathBuf::from(program), PathBuf::from)
}

#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn resolve_unix_program(program: &OsStr, path: &OsStr) -> Option<OsString> {
    let requested = Path::new(program);
    if requested.components().count() != 1 || requested.is_absolute() {
        return None;
    }
    env::split_paths(path)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(requested))
        .find(|candidate| is_executable_file(candidate))
        .map(PathBuf::into_os_string)
}

fn is_executable_file(candidate: &Path) -> bool {
    let Ok(metadata) = candidate.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn resolve_windows_program(
    program: &OsStr,
    path: &OsStr,
    path_ext: &OsStr,
) -> Option<OsString> {
    let requested = Path::new(program);
    if requested.components().count() > 1 || requested.is_absolute() {
        return requested.is_file().then(|| program.to_owned());
    }

    let extensions = path_ext.to_string_lossy();
    for directory in env::split_paths(path) {
        let base = directory.join(requested);
        if requested.extension().is_none() {
            for extension in extensions.split(';').filter(|value| !value.is_empty()) {
                let mut candidate = base.as_os_str().to_owned();
                candidate.push(extension);
                let candidate = PathBuf::from(candidate);
                if candidate.is_file() {
                    return Some(candidate.into_os_string());
                }
            }
        }
        if base.is_file() {
            return Some(base.into_os_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use tempfile::tempdir;

    #[test]
    fn windows_resolver_finds_cmd_from_bare_name_by_pathext_order() {
        let temp = tempdir().unwrap();
        let command = temp.path().join("npx.cmd");
        fs::write(&command, b"fake").unwrap();
        let found = resolve_windows_program(
            OsStr::new("npx"),
            temp.path().as_os_str(),
            OsStr::new(".EXE;.cmd"),
        );
        assert_eq!(found.as_deref(), Some(command.as_os_str()));
    }

    #[test]
    fn windows_resolver_prefers_pathext_command_over_posix_shim() {
        let temp = tempdir().unwrap();
        let posix_shim = temp.path().join("npx");
        let windows_command = temp.path().join("npx.cmd");
        fs::write(&posix_shim, b"#!/bin/sh\n").unwrap();
        fs::write(&windows_command, b"@echo off\r\n").unwrap();

        let found = resolve_windows_program(
            OsStr::new("npx"),
            temp.path().as_os_str(),
            OsStr::new(".COM;.EXE;.BAT;.cmd"),
        );

        assert_eq!(
            fs::canonicalize(found.unwrap()).unwrap(),
            fs::canonicalize(windows_command).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_resolver_returns_first_executable_and_skips_plain_files_and_relative_entries() {
        use std::os::unix::fs::PermissionsExt;
        let first = tempdir().unwrap();
        let second = tempdir().unwrap();
        fs::write(first.path().join("codex"), b"not executable").unwrap();
        let executable = second.path().join("codex");
        fs::write(&executable, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let path = env::join_paths([Path::new("relative"), first.path(), second.path()]).unwrap();

        assert_eq!(
            resolve_unix_program(OsStr::new("codex"), &path).as_deref(),
            Some(executable.as_os_str())
        );
        assert_eq!(resolve_unix_program(OsStr::new("missing"), &path), None);
        assert_eq!(resolve_unix_program(OsStr::new("./codex"), &path), None);
        assert_eq!(
            resolve_unix_program(executable.as_os_str(), &path),
            None,
            "explicit paths are used exactly as given"
        );
    }

    #[test]
    fn unknown_programs_and_explicit_paths_are_returned_unchanged() {
        let missing = OsStr::new("agent-usage-dashboard-program-that-does-not-exist");
        assert_eq!(resolve(missing), PathBuf::from(missing));
        let explicit = Path::new("tools").join("codex");
        assert_eq!(resolve(explicit.as_os_str()), explicit);
    }
}
