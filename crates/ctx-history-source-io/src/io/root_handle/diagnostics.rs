use std::{
    ffi::OsStr,
    io,
    path::{Component, Path, PathBuf},
};

use crate::{Result, SourceIoError};

use super::AuthorityOpenError;

pub(super) fn ensure_absolute_traversal_free(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path.as_os_str().is_empty()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(invalid_path(
            path,
            "provider source authority paths must be absolute and traversal-free",
        ));
    }
    Ok(())
}

pub(super) fn validate_relative_path(path: &Path) -> Result<()> {
    if path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
    {
        return Err(invalid_path(
            path,
            "provider source descendants must be traversal-free relative paths",
        ));
    }
    Ok(())
}

pub(super) fn validate_child_name(name: &OsStr, path: &Path) -> Result<()> {
    if name.is_empty()
        || name == OsStr::new(".")
        || name == OsStr::new("..")
        || Path::new(name).components().count() != 1
        || !matches!(
            Path::new(name).components().next(),
            Some(Component::Normal(_))
        )
    {
        return Err(invalid_path(
            path,
            "provider source child names must be single normal components",
        ));
    }
    Ok(())
}

pub(super) fn map_open_error(path: &Path, error: AuthorityOpenError) -> SourceIoError {
    match error {
        AuthorityOpenError::Io(source) => source.into(),
        AuthorityOpenError::SystemIo { operation, source } => {
            provider_source_system_io(path, operation, source)
        }
        AuthorityOpenError::Rejected(reason) => invalid_path(path, reason),
    }
}

fn is_raw_loop_or_not_a_directory(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::NotADirectory {
        return true;
    }
    #[cfg(unix)]
    if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
        return true;
    }
    #[cfg(windows)]
    {
        const ERROR_CANT_RESOLVE_FILENAME: i32 = 1921;
        if error.raw_os_error() == Some(ERROR_CANT_RESOLVE_FILENAME) {
            return true;
        }
    }
    false
}

pub(super) fn is_loop_or_not_a_directory(error: &io::Error) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(err) = current {
        if err
            .downcast_ref::<io::Error>()
            .is_some_and(is_raw_loop_or_not_a_directory)
        {
            return true;
        }
        current = err.source();
    }
    false
}

pub(super) fn map_changed_open_error(path: &Path, error: AuthorityOpenError) -> SourceIoError {
    let is_changed_io = |io_error: &io::Error| {
        matches!(
            io_error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::InvalidData | io::ErrorKind::PermissionDenied
        ) || is_loop_or_not_a_directory(io_error)
    };
    match error {
        AuthorityOpenError::Io(ref error) if is_changed_io(error) => changed_path(path),
        AuthorityOpenError::SystemIo { ref source, .. } if is_changed_io(source) => {
            changed_path(path)
        }
        AuthorityOpenError::Rejected(_) => changed_path(path),
        AuthorityOpenError::Io(source) => source.into(),
        AuthorityOpenError::SystemIo { operation, source } => {
            provider_source_system_io(path, operation, source)
        }
    }
}

pub(super) fn map_changed_source_io_error(path: &Path, error: SourceIoError) -> SourceIoError {
    let is_changed_io = |io_error: &io::Error| {
        matches!(
            io_error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::InvalidData | io::ErrorKind::PermissionDenied
        ) || is_loop_or_not_a_directory(io_error)
    };
    match error {
        SourceIoError::Io(ref io_error) if is_changed_io(io_error) => changed_path(path),
        SourceIoError::SystemIo { ref source, .. } if is_changed_io(source) => changed_path(path),
        SourceIoError::InvalidProviderTranscriptPath { .. } => changed_path(path),
        other => other,
    }
}

#[derive(Debug)]
struct ProviderSourceIoContext {
    path: PathBuf,
    source: io::Error,
}

impl std::fmt::Display for ProviderSourceIoContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "provider source path {:?}: {}",
            self.path, self.source
        )
    }
}

impl std::error::Error for ProviderSourceIoContext {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn provider_source_system_io(
    path: &Path,
    operation: &'static str,
    source: io::Error,
) -> SourceIoError {
    let kind = source.kind();
    SourceIoError::SystemIo {
        operation,
        source: io::Error::new(
            kind,
            ProviderSourceIoContext {
                path: path.to_path_buf(),
                source,
            },
        ),
    }
}

pub(super) fn provider_source_io_result<T>(
    path: &Path,
    operation: &'static str,
    result: io::Result<T>,
) -> Result<T> {
    result.map_err(|source| provider_source_system_io(path, operation, source))
}

pub(super) fn invalid_path(path: &Path, reason: &'static str) -> SourceIoError {
    SourceIoError::InvalidProviderTranscriptPath {
        path: path.to_path_buf(),
        reason,
    }
}

pub(super) fn changed_path(path: &Path) -> SourceIoError {
    SourceIoError::InvalidProviderTranscriptPath {
        path: path.to_path_buf(),
        reason: "provider source changed while its authority handle was retained",
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;

    #[test]
    fn is_loop_or_not_a_directory_walks_wrapped_error_sources() {
        #[cfg(unix)]
        let raw_code = libc::ELOOP;
        #[cfg(windows)]
        let raw_code = 1921; // ERROR_CANT_RESOLVE_FILENAME

        let raw = io::Error::from_raw_os_error(raw_code);
        let wrapped = io::Error::new(
            raw.kind(),
            ProviderSourceIoContext {
                path: PathBuf::from("loop"),
                source: raw,
            },
        );
        assert_eq!(wrapped.raw_os_error(), None);
        assert!(is_loop_or_not_a_directory(&wrapped));
    }
}
