use std::{
    collections::VecDeque,
    ffi::OsString,
    io,
    path::{Component, Path, PathBuf},
};

use ctx_history_platform::platform_security::resolve_provider_source_path;

use super::{platform, AuthorityOpenError};

const MAX_RELOCATION_SYMLINK_HOPS: usize = 40;
pub(super) const ROUTE_CHANGED_DURING_OPEN_REASON: &str =
    "provider source directory route changed during open";

#[derive(Debug)]
enum PendingComponent {
    CurDir,
    ParentDir,
    Normal(OsString),
}

#[cfg_attr(
    target_os = "linux",
    allow(
        dead_code,
        reason = "Linux uses openat2 directory relocation; compiled in tests to exercise the non-Linux fallback"
    )
)]
pub(super) fn open_relocated_named_source(
    path: &Path,
    rejected_reason: &'static str,
) -> std::result::Result<platform::OpenedPath, AuthorityOpenError> {
    open_relocated_named_source_with(
        path,
        rejected_reason,
        resolve_provider_source_path,
        |dir| platform::open_absolute(dir).map(|_| ()),
        platform::open_absolute,
    )
}

pub(super) fn open_relocated_named_source_with<R, V, O>(
    path: &Path,
    rejected_reason: &'static str,
    mut resolve_path: R,
    mut validate_dir: V,
    mut open_resolved: O,
) -> std::result::Result<platform::OpenedPath, AuthorityOpenError>
where
    R: FnMut(&Path) -> io::Result<PathBuf>,
    V: FnMut(&Path) -> std::result::Result<(), AuthorityOpenError>,
    O: FnMut(&Path) -> std::result::Result<platform::OpenedPath, AuthorityOpenError>,
{
    let hop_resolved =
        resolve_relocated_path_checking_hops(path, rejected_reason, &mut validate_dir)?;
    let resolved =
        resolve_path(path).map_err(|error| map_resolution_error(error, rejected_reason))?;
    if resolved != hop_resolved {
        return Err(AuthorityOpenError::Rejected(
            ROUTE_CHANGED_DURING_OPEN_REASON,
        ));
    }

    let opened = open_resolved(&resolved)?;
    let (opened_is_dir, opened_stamp) = opened_kind_and_stamp(&opened)?;

    let rechecked_resolved = resolve_path(path).map_err(map_post_open_resolution_error)?;
    if rechecked_resolved != resolved {
        return Err(AuthorityOpenError::Rejected(
            ROUTE_CHANGED_DURING_OPEN_REASON,
        ));
    }
    let rechecked = open_resolved(&rechecked_resolved).map_err(map_post_open_reopen_error)?;
    let (rechecked_is_dir, rechecked_stamp) =
        opened_kind_and_stamp(&rechecked).map_err(map_post_open_reopen_error)?;
    if opened_is_dir != rechecked_is_dir || !platform::same_object(&opened_stamp, &rechecked_stamp)
    {
        return Err(AuthorityOpenError::Rejected(
            ROUTE_CHANGED_DURING_OPEN_REASON,
        ));
    }

    Ok(opened)
}

fn resolve_relocated_path_checking_hops<V>(
    path: &Path,
    rejected_reason: &'static str,
    validate_dir: &mut V,
) -> std::result::Result<PathBuf, AuthorityOpenError>
where
    V: FnMut(&Path) -> std::result::Result<(), AuthorityOpenError>,
{
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::RootDir)) {
        return Err(AuthorityOpenError::Rejected(rejected_reason));
    }
    let mut current = PathBuf::from("/");
    let mut pending = VecDeque::new();
    for component in components {
        push_pending_component(&mut pending, component, rejected_reason)?;
    }

    let mut hops = 0usize;
    while let Some(component) = pending.pop_front() {
        match component {
            PendingComponent::CurDir => {}
            PendingComponent::ParentDir => {
                // Validate the directory before backing out through `..` so a
                // symlink target cannot detour through an unqualified mount.
                validate_dir(&current)?;
                current.pop();
            }
            PendingComponent::Normal(name) => {
                let candidate = current.join(&name);
                let metadata = std::fs::symlink_metadata(&candidate)
                    .map_err(|error| map_resolution_error(error, rejected_reason))?;
                if metadata.file_type().is_symlink() {
                    hops += 1;
                    if hops > MAX_RELOCATION_SYMLINK_HOPS {
                        return Err(AuthorityOpenError::Rejected(rejected_reason));
                    }
                    // Validate the directory containing every symlink hop,
                    // including chained hops, before following the link.
                    validate_dir(&current)?;
                    if !std::fs::metadata(&candidate).is_ok_and(|target| target.is_dir()) {
                        return Err(AuthorityOpenError::Rejected(rejected_reason));
                    }
                    let target = std::fs::read_link(&candidate)
                        .map_err(|error| map_resolution_error(error, rejected_reason))?;
                    let mut target_components = target.components();
                    if target.is_absolute() {
                        if !matches!(target_components.next(), Some(Component::RootDir)) {
                            return Err(AuthorityOpenError::Rejected(rejected_reason));
                        }
                        current = PathBuf::from("/");
                    }
                    let mut prepended = Vec::new();
                    for target_component in target_components {
                        push_pending_component_vec(
                            &mut prepended,
                            target_component,
                            rejected_reason,
                        )?;
                    }
                    for target_component in prepended.into_iter().rev() {
                        pending.push_front(target_component);
                    }
                } else {
                    current = candidate;
                }
            }
        }
    }

    Ok(current)
}

fn push_pending_component(
    pending: &mut VecDeque<PendingComponent>,
    component: Component<'_>,
    rejected_reason: &'static str,
) -> std::result::Result<(), AuthorityOpenError> {
    pending.push_back(to_pending_component(component, rejected_reason)?);
    Ok(())
}

fn push_pending_component_vec(
    pending: &mut Vec<PendingComponent>,
    component: Component<'_>,
    rejected_reason: &'static str,
) -> std::result::Result<(), AuthorityOpenError> {
    pending.push(to_pending_component(component, rejected_reason)?);
    Ok(())
}

fn to_pending_component(
    component: Component<'_>,
    rejected_reason: &'static str,
) -> std::result::Result<PendingComponent, AuthorityOpenError> {
    match component {
        Component::CurDir => Ok(PendingComponent::CurDir),
        Component::ParentDir => Ok(PendingComponent::ParentDir),
        Component::Normal(name) => Ok(PendingComponent::Normal(name.to_os_string())),
        Component::RootDir | Component::Prefix(_) => {
            Err(AuthorityOpenError::Rejected(rejected_reason))
        }
    }
}

fn opened_kind_and_stamp(
    opened: &platform::OpenedPath,
) -> std::result::Result<(bool, platform::ObjectStamp), AuthorityOpenError> {
    match opened {
        platform::OpenedPath::File { file, metadata, .. } => {
            Ok((false, platform::object_stamp(file, metadata)?))
        }
        platform::OpenedPath::Directory { file, metadata, .. } => {
            Ok((true, platform::object_stamp(file, metadata)?))
        }
    }
}

fn map_resolution_error(error: io::Error, rejected_reason: &'static str) -> AuthorityOpenError {
    if error.raw_os_error().is_some() || error.kind() == io::ErrorKind::NotFound {
        AuthorityOpenError::Io(error)
    } else {
        AuthorityOpenError::Rejected(rejected_reason)
    }
}

fn map_post_open_resolution_error(error: io::Error) -> AuthorityOpenError {
    if error.raw_os_error().is_none()
        || matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::InvalidData | io::ErrorKind::PermissionDenied
        )
    {
        AuthorityOpenError::Rejected(ROUTE_CHANGED_DURING_OPEN_REASON)
    } else {
        AuthorityOpenError::Io(error)
    }
}

fn map_post_open_reopen_error(error: AuthorityOpenError) -> AuthorityOpenError {
    match error {
        AuthorityOpenError::Rejected(_) => {
            AuthorityOpenError::Rejected(ROUTE_CHANGED_DURING_OPEN_REASON)
        }
        AuthorityOpenError::Io(ref io_error)
            if matches!(
                io_error.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::InvalidData
                    | io::ErrorKind::PermissionDenied
            ) =>
        {
            AuthorityOpenError::Rejected(ROUTE_CHANGED_DURING_OPEN_REASON)
        }
        AuthorityOpenError::SystemIo { ref source, .. }
            if matches!(
                source.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::InvalidData
                    | io::ErrorKind::PermissionDenied
            ) =>
        {
            AuthorityOpenError::Rejected(ROUTE_CHANGED_DURING_OPEN_REASON)
        }
        other => other,
    }
}
