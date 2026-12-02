use std::{
    fs,
    io::BufRead,
    path::{Path, PathBuf},
};

use serde_json::Value;

use crate::error::ProviderJsonlInventoryLimit;
use crate::{Result, SourceIoError, MAX_PROVIDER_JSONL_LINE_BYTES};

mod root_handle;
#[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
pub(crate) use root_handle::boot_stable_volume_uuid;
#[allow(
    unused_imports,
    reason = "provider adapters migrate to these capability types in follow-up slices"
)]
pub use root_handle::{
    is_non_regular_source_rejection, is_symlink_source_rejection, open_provider_source_file,
    open_provider_source_path, OpenedProviderSourceFile, OpenedProviderSourcePath,
    ProviderSourceDirectory, ProviderSourceRoot, NON_REGULAR_PROVIDER_SOURCE_REASON,
    REPARSE_PROVIDER_SOURCE_REASON, SYMLINK_PROVIDER_SOURCE_REASON,
};
pub(crate) use root_handle::{retained_jsonl_file_v1_identity, retained_ordinary_file_v2_identity};

/// Maximum directories admitted by one provider JSONL inventory.
///
/// Codex's ordinary layout uses only a few year/month/day levels. This leaves
/// ample room for unusually partitioned archives while bounding the stack.
pub const PROVIDER_JSONL_INVENTORY_MAX_DIRECTORIES: usize = 32_768;
/// Maximum child depth below the requested provider root.
pub const PROVIDER_JSONL_INVENTORY_MAX_DEPTH: usize = 64;
/// Maximum regular `.jsonl` paths retained by one provider inventory.
///
/// This preserves the prior Codex ceiling and is more than three times the file
/// count of the qualified 75 GiB physical corpus.
pub const PROVIDER_JSONL_INVENTORY_MAX_ELIGIBLE_PATHS: usize = 131_072;
/// Maximum filesystem entries inspected, including non-JSONL entries.
pub const PROVIDER_JSONL_INVENTORY_MAX_METADATA_ENTRIES: usize = 262_144;
/// Maximum encoded path length retained during provider inventory.
pub const PROVIDER_JSONL_INVENTORY_MAX_PATH_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderJsonlInventoryLimits {
    /// Maximum directories, including the requested root directory.
    pub max_directories: usize,
    /// Maximum child depth below the requested root, whose depth is zero.
    pub max_depth: usize,
    /// Maximum regular `.jsonl` files returned to the caller.
    pub max_eligible_paths: usize,
    /// Maximum inspected entries, including the requested root and junk files.
    pub max_metadata_entries: usize,
}

impl Default for ProviderJsonlInventoryLimits {
    fn default() -> Self {
        Self {
            max_directories: PROVIDER_JSONL_INVENTORY_MAX_DIRECTORIES,
            max_depth: PROVIDER_JSONL_INVENTORY_MAX_DEPTH,
            max_eligible_paths: PROVIDER_JSONL_INVENTORY_MAX_ELIGIBLE_PATHS,
            max_metadata_entries: PROVIDER_JSONL_INVENTORY_MAX_METADATA_ENTRIES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderJsonlInventory {
    paths: Vec<PathBuf>,
    directories: usize,
    metadata_entries: usize,
}

impl ProviderJsonlInventory {
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    pub fn into_paths(self) -> Vec<PathBuf> {
        self.paths
    }

    pub fn directories(&self) -> usize {
        self.directories
    }

    pub fn metadata_entries(&self) -> usize {
        self.metadata_entries
    }
}

#[derive(Debug)]
struct PendingJsonlDirectory {
    relative_path: PathBuf,
    depth: usize,
}

#[derive(Debug)]
struct ProviderJsonlInventoryState {
    limits: ProviderJsonlInventoryLimits,
    paths: Vec<PathBuf>,
    directories: usize,
    metadata_entries: usize,
}

impl ProviderJsonlInventoryState {
    fn new(limits: ProviderJsonlInventoryLimits) -> Self {
        Self {
            limits,
            paths: Vec::new(),
            directories: 0,
            metadata_entries: 0,
        }
    }

    fn admit_metadata_entry(&mut self) -> Result<()> {
        self.metadata_entries = admit_inventory_unit(
            ProviderJsonlInventoryLimit::MetadataEntries,
            self.metadata_entries,
            self.limits.max_metadata_entries,
        )?;
        Ok(())
    }

    fn admit_directory(&mut self, depth: usize) -> Result<()> {
        if depth > self.limits.max_depth {
            return Err(inventory_limit_error(
                ProviderJsonlInventoryLimit::Depth,
                self.limits.max_depth,
            ));
        }
        self.directories = admit_inventory_unit(
            ProviderJsonlInventoryLimit::Directories,
            self.directories,
            self.limits.max_directories,
        )?;
        Ok(())
    }

    fn admit_eligible_path(&mut self, path: PathBuf) -> Result<()> {
        admit_inventory_unit(
            ProviderJsonlInventoryLimit::EligiblePaths,
            self.paths.len(),
            self.limits.max_eligible_paths,
        )?;
        self.paths.push(path);
        Ok(())
    }

    fn finish(mut self) -> ProviderJsonlInventory {
        self.paths.sort();
        ProviderJsonlInventory {
            paths: self.paths,
            directories: self.directories,
            metadata_entries: self.metadata_entries,
        }
    }
}

fn admit_inventory_unit(
    limit: ProviderJsonlInventoryLimit,
    current: usize,
    maximum: usize,
) -> Result<usize> {
    let observed = current.saturating_add(1);
    if observed > maximum {
        return Err(SourceIoError::ProviderJsonlInventoryLimitExceeded {
            limit,
            maximum,
            observed,
        });
    }
    Ok(observed)
}

fn inventory_limit_error(limit: ProviderJsonlInventoryLimit, maximum: usize) -> SourceIoError {
    SourceIoError::ProviderJsonlInventoryLimitExceeded {
        limit,
        maximum,
        observed: maximum.saturating_add(1),
    }
}

fn path_is_jsonl(path: &Path) -> bool {
    path.extension().and_then(|extension| extension.to_str()) == Some("jsonl")
}

fn ensure_inventory_path_bound(path: &Path) -> Result<()> {
    if path.as_os_str().as_encoded_bytes().len() > PROVIDER_JSONL_INVENTORY_MAX_PATH_BYTES {
        return Err(SourceIoError::InvalidPayload(format!(
            "provider source path exceeds {PROVIDER_JSONL_INVENTORY_MAX_PATH_BYTES} encoded bytes"
        )));
    }
    Ok(())
}

/// Inventories one provider JSONL file or tree without recursive traversal.
///
/// The result is lexically sorted and contains only admitted regular `.jsonl`
/// files. Every encountered child, including non-JSONL and non-regular
/// entries, consumes the metadata-entry budget. Links are never followed:
/// link-like and non-regular entries are skipped rather than failing the
/// inventory.
pub fn inventory_provider_jsonl_paths(
    root: &Path,
    limits: ProviderJsonlInventoryLimits,
) -> Result<ProviderJsonlInventory> {
    inventory_provider_paths(
        root,
        limits,
        path_is_jsonl,
        &mut |_, error| Err(error),
        false,
    )
}

/// Inventories every regular file under one provider source without recursive
/// traversal. This is used for format-neutral source accounting; provider
/// readers should use the narrower JSONL inventory above when appropriate.
pub fn inventory_provider_regular_paths(
    root: &Path,
    limits: ProviderJsonlInventoryLimits,
) -> Result<ProviderJsonlInventory> {
    inventory_provider_regular_paths_with_file_errors(root, limits, &mut |_, error| Err(error))
}

/// Inventories regular files with caller-owned handling of file-open errors.
///
/// Only errors for known regular children reach the callback. Root, directory,
/// enumeration, and inventory-limit failures remain fatal. Links are skipped
/// without traversal, just as in [`inventory_provider_regular_paths`].
pub fn inventory_provider_regular_paths_with_file_errors(
    root: &Path,
    limits: ProviderJsonlInventoryLimits,
    file_error: &mut dyn FnMut(&Path, SourceIoError) -> Result<()>,
) -> Result<ProviderJsonlInventory> {
    inventory_provider_paths(root, limits, |_| true, file_error, false)
}

/// Inventories regular files for non-authoritative telemetry/progress
/// accounting while tolerating live appends, directory child additions, and
/// disappearing transient files. Symlink, non-regular, root, and inventory-limit
/// guards remain enforced.
pub fn inventory_provider_regular_paths_allow_churn_with_file_errors(
    root: &Path,
    limits: ProviderJsonlInventoryLimits,
    file_error: &mut dyn FnMut(&Path, SourceIoError) -> Result<()>,
) -> Result<ProviderJsonlInventory> {
    inventory_provider_paths(root, limits, |_| true, file_error, true)
}

fn is_not_found_source_io_error(error: &SourceIoError) -> bool {
    matches!(
        error,
        SourceIoError::Io(source) | SourceIoError::SystemIo { source, .. }
            if source.kind() == std::io::ErrorKind::NotFound
    )
}

fn inventory_provider_paths(
    root: &Path,
    limits: ProviderJsonlInventoryLimits,
    is_eligible: impl Fn(&Path) -> bool,
    file_error: &mut dyn FnMut(&Path, SourceIoError) -> Result<()>,
    allow_churn: bool,
) -> Result<ProviderJsonlInventory> {
    let mut state = ProviderJsonlInventoryState::new(limits);
    state.admit_metadata_entry()?;
    ensure_inventory_path_bound(root)?;
    let opened_root = open_provider_source_path(root)?;
    if let OpenedProviderSourcePath::File(file) = opened_root {
        if is_eligible(root) {
            state.admit_eligible_path(root.to_path_buf())?;
        }
        if allow_churn {
            file.revalidate_same_object()?;
        } else {
            file.revalidate()?;
        }
        return Ok(state.finish());
    }
    let OpenedProviderSourcePath::Directory(root_directory) = opened_root else {
        return Err(SourceIoError::SystemInvariant(
            "provider source root classification is incomplete",
        ));
    };
    let authority = root_directory.authority_root();

    state.admit_directory(0)?;
    let mut stack = vec![PendingJsonlDirectory {
        relative_path: PathBuf::new(),
        depth: 0,
    }];
    while let Some(pending) = stack.pop() {
        let directory = match authority.open_directory(&pending.relative_path) {
            Ok(directory) => directory,
            Err(error)
                if allow_churn
                    && !pending.relative_path.as_os_str().is_empty()
                    && is_not_found_source_io_error(&error) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        let maximum_entries = state.limits.max_metadata_entries.saturating_add(1);
        let children = directory.entries(maximum_entries)?;

        let child_depth = pending.depth.saturating_add(1);
        let mut child_directories = Vec::new();
        for name in children {
            state.admit_metadata_entry()?;
            let relative_path = pending.relative_path.join(&name);
            let path = root.join(&relative_path);
            ensure_inventory_path_bound(&path)?;
            let opened = match directory.open_child(&name) {
                Ok(opened) => opened,
                Err(error) if allow_churn && is_not_found_source_io_error(&error) => {
                    continue;
                }
                // Link-like and non-regular entries (sockets, FIFOs, device
                // nodes) are never followed and hold no provider content, so
                // they are skipped instead of failing the whole inventory.
                Err(error)
                    if is_symlink_source_rejection(&error)
                        || is_non_regular_source_rejection(&error) =>
                {
                    continue;
                }
                Err(error) => match fs::symlink_metadata(&path) {
                    Ok(metadata) if metadata.is_file() => {
                        file_error(&path, error)?;
                        continue;
                    }
                    Err(meta_error)
                        if allow_churn && meta_error.kind() == std::io::ErrorKind::NotFound =>
                    {
                        continue;
                    }
                    Ok(_) => return Err(error),
                    Err(meta_error) => return Err(meta_error.into()),
                },
            };
            match opened {
                OpenedProviderSourcePath::Directory(_) => {
                    state.admit_directory(child_depth)?;
                    child_directories.push(PendingJsonlDirectory {
                        relative_path,
                        depth: child_depth,
                    });
                }
                OpenedProviderSourcePath::File(_) if is_eligible(&path) => {
                    state.admit_eligible_path(path)?;
                }
                OpenedProviderSourcePath::File(_) => {}
            }
        }
        if allow_churn {
            directory.revalidate_same_object()?;
        } else {
            directory.revalidate()?;
        }
        for child in child_directories.into_iter().rev() {
            stack.push(child);
        }
    }
    if allow_churn {
        authority.revalidate_same_object()?;
    } else {
        authority.revalidate()?;
    }
    Ok(state.finish())
}

#[cfg(any(test, feature = "test-support"))]
pub fn collect_jsonl_paths_bounded(
    root: &Path,
    paths: &mut Vec<PathBuf>,
    max_paths: usize,
) -> Result<()> {
    let inventory = inventory_provider_jsonl_paths(
        root,
        ProviderJsonlInventoryLimits {
            max_eligible_paths: max_paths,
            ..ProviderJsonlInventoryLimits::default()
        },
    )?;
    paths.extend(inventory.into_paths());
    Ok(())
}

/// Returns the length of an ordinary provider file without following links or
/// opening its contents.
///
/// Volatile accounting-only files such as SQLite `-shm` sidecars must
/// contribute to source totals without becoming revision authority or
/// introducing read-time mutation failures.
pub fn provider_regular_file_len(path: &Path) -> Result<u64> {
    let file = open_provider_source_file(path)?;
    let length = file.len();
    file.revalidate()?;
    Ok(length)
}

/// Returns the opening length of an ordinary provider file while tolerating
/// append-only growth on the same object.
pub fn provider_regular_file_len_allow_append(path: &Path) -> Result<u64> {
    let file = open_provider_source_file(path)?;
    let length = file.len();
    file.revalidate_same_object_leaf()?;
    Ok(length)
}

pub fn ensure_regular_provider_transcript_file(path: &Path) -> Result<()> {
    provider_regular_file_len(path)?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn ensure_supported_windows_provider_path_prefix(path: &Path) -> Result<()> {
    use std::path::{Component, Prefix};

    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Ok(());
    };
    if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
        return Err(SourceIoError::InvalidProviderTranscriptPath {
            path: path.to_path_buf(),
            reason:
                "network, UNC, device, and other unsupported Windows provider roots are rejected",
        });
    }
    if !matches!(components.next(), Some(Component::RootDir)) {
        return Err(SourceIoError::InvalidProviderTranscriptPath {
            path: path.to_path_buf(),
            reason: "drive-relative provider transcript paths are rejected",
        });
    }
    Ok(())
}

pub fn ensure_provider_path_parents_are_not_symlinks(path: &Path) -> Result<()> {
    #[cfg(target_os = "windows")]
    ensure_supported_windows_provider_path_prefix(path)?;

    let parent_count = path.components().count().saturating_sub(1);
    let mut current = PathBuf::new();
    for component in path.components().take(parent_count) {
        current.push(component.as_os_str());
        #[cfg(target_os = "windows")]
        if matches!(component, std::path::Component::Prefix(_)) {
            continue;
        }
        if current.as_os_str().is_empty() {
            continue;
        }
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if provider_metadata_is_link_like(&metadata) {
            return Err(SourceIoError::InvalidProviderTranscriptPath {
                path: path.to_path_buf(),
                reason: "symlinked provider transcript path components are rejected",
            });
        }
    }
    Ok(())
}

pub fn path_has_component(path: &Path, expected: &str) -> bool {
    path.components()
        .any(|component| component.as_os_str() == expected)
}

pub fn provider_metadata_is_link_like(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::MetadataExt;

        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(target_os = "windows"))]
    false
}

pub fn read_text_file_limited(path: &Path, max_bytes: usize, label: &str) -> Result<String> {
    let file = open_provider_source_file(path)?;
    let bytes = file.read_all_bounded(max_bytes).map_err(|error| {
        if matches!(error, SourceIoError::InvalidPayload(_)) {
            SourceIoError::InvalidPayload(format!(
                "{label} exceeds the size limit ({})",
                ctx_history_platform::resource_format::format_bytes(max_bytes as u64)
            ))
        } else {
            error
        }
    })?;
    String::from_utf8(bytes)
        .map_err(|err| SourceIoError::InvalidPayload(format!("{label} is not valid UTF-8: {err}")))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderJsonlLineRead {
    Eof,
    Line { bytes: usize },
    Oversized { bytes: usize },
}

pub fn read_provider_jsonl_line_or_skip_oversized(
    reader: &mut impl BufRead,
    buffer: &mut Vec<u8>,
) -> Result<ProviderJsonlLineRead> {
    buffer.clear();
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(if total > 0 {
                ProviderJsonlLineRead::Line { bytes: total }
            } else {
                ProviderJsonlLineRead::Eof
            });
        }
        if let Some(newline_index) = available.iter().position(|byte| *byte == b'\n') {
            let bytes_to_consume = newline_index + 1;
            if total.saturating_add(bytes_to_consume) > MAX_PROVIDER_JSONL_LINE_BYTES {
                reader.consume(bytes_to_consume);
                buffer.clear();
                return Ok(ProviderJsonlLineRead::Oversized {
                    bytes: total.saturating_add(bytes_to_consume),
                });
            }
            buffer.extend_from_slice(&available[..bytes_to_consume]);
            reader.consume(bytes_to_consume);
            return Ok(ProviderJsonlLineRead::Line {
                bytes: total.saturating_add(bytes_to_consume),
            });
        }

        let bytes_to_consume = available.len();
        if total.saturating_add(bytes_to_consume) > MAX_PROVIDER_JSONL_LINE_BYTES {
            reader.consume(bytes_to_consume);
            let discarded = discard_provider_jsonl_line(reader)?;
            buffer.clear();
            return Ok(ProviderJsonlLineRead::Oversized {
                bytes: total
                    .saturating_add(bytes_to_consume)
                    .saturating_add(discarded),
            });
        }
        buffer.extend_from_slice(available);
        reader.consume(bytes_to_consume);
        total = total.saturating_add(bytes_to_consume);
    }
}

pub fn discard_provider_jsonl_line(reader: &mut impl BufRead) -> Result<usize> {
    let mut discarded = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(discarded);
        }
        let bytes_to_consume = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|index| index + 1)
            .unwrap_or(available.len());
        let found_newline = available
            .get(bytes_to_consume.saturating_sub(1))
            .is_some_and(|byte| *byte == b'\n');
        reader.consume(bytes_to_consume);
        discarded = discarded.saturating_add(bytes_to_consume);
        if found_newline {
            return Ok(discarded);
        }
    }
}

pub fn read_json_file_limited(path: &Path, max_bytes: usize, label: &str) -> Result<Value> {
    let text = read_text_file_limited(path, max_bytes, label)?;
    serde_json::from_str(&text).map_err(SourceIoError::from)
}

#[cfg(any(test, feature = "test-support"))]
#[path = "io_tests.rs"]
mod tests;
