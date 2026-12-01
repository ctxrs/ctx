//! Durable control and physical storage for immutable lexical generations.
//!
//! Lexical query, lineage policy, and writer orchestration remain in
//! `ctx-history-index`; this crate owns only their non-lineage persisted
//! generation substrate.

mod certification;
mod clone;
pub use clone::observed_low_candidate_space;
mod durable_directory;
mod error;
mod generation;
mod identity;
mod lock;
mod manifest;
mod physical;
#[cfg(any(test, feature = "test-support"))]
mod publication_probe;
mod read_root;
mod retention;
mod storage_size;
pub use storage_size::GenerationStorageSize;

#[cfg(any(test, feature = "test-support"))]
pub use certification::managed_links::{ManagedUnlinkStage, ManagedUnlinkTestGuard};
#[cfg(windows)]
pub use certification::{acquire_terminal_publication_guard, TerminalPublicationGuard};
pub use certification::{
    active_generation_storage_metadata, cache_recertified_physical_integrity,
    certify_activated_generation, certify_candidate_physical_integrity,
    reclaim_candidate_with_certifications, reclaim_unreferenced_certifications,
    scrub_and_certify_physical_integrity, verify_candidate_physical_integrity_read_only,
    verify_certified_physical_integrity, verify_or_certify_physical_integrity,
    verify_physical_integrity_read_only, ActiveGenerationPointerFence,
    ActiveGenerationStorageMetadata, CertifiedPhysicalIntegrity,
};
#[cfg(any(test, feature = "test-support"))]
pub use certification::{
    certification_file_for_active, MAX_CERTIFICATION_BYTES, MAX_CERTIFIED_ARTIFACTS,
};
#[cfg(any(test, feature = "test-support"))]
pub use clone::{
    candidate_clone_metrics, reset_candidate_clone_metrics, CandidateCloneMetrics,
    PortableCloneMetrics, PortableCloneStage, PortableCloneTestGuard, PortableCloneTestOptions,
};
pub use clone::{create_authenticated_candidate_generation, CandidateActivationFence};
#[cfg(all(
    any(test, feature = "test-support"),
    any(target_os = "linux", target_os = "macos")
))]
pub use clone::{CloneMetrics, CloneStage, CloneTestHookGuard, CloneTestOptions};
pub use ctx_history_platform::open_file_limit_hint;
pub use durable_directory::{
    durable_atomic_replace_file, reclaim_abandoned_atomic_writes, DurableAtomicWriteOutcome,
    DurableMmapDirectory,
};
#[cfg(any(test, feature = "test-support"))]
pub use durable_directory::{AtomicWriteStage, AtomicWriteTestHookGuard};
pub use error::{tantivy_file_limit_hint, tantivy_io_error, GenerationError, Result};
#[cfg(windows)]
pub use generation::publish_active_generation_pointer_validated_predecessor_fence;
pub use generation::{
    create_candidate_generation, lexical_index_settings, load_active_generation_id_from_read_root,
    load_active_generation_pointer, open_slot_index, publish_active_generation_pointer,
    publish_active_generation_pointer_validated, reclaim_inactive_generation_directories,
    slot_path, sync_directory, sync_generation, ActiveGenerationPointer, CandidateGeneration,
    GenerationSlot, PointerPublicationOutcome, RetainedGenerationDirectories,
};
#[cfg(any(test, feature = "test-support"))]
pub use generation::{ReclamationStage, ReclamationTestHookGuard};
pub use identity::{hex, is_generation_id, sha256_hex};
pub use lock::acquire_generation_writer_lock_with_retry;
pub use manifest::{
    ensure_generation_control_files_private_with_writer_lock_held,
    ensure_generation_control_state_private, load_manifest_bytes, load_manifest_metadata,
    load_manifest_summary_bytes, reclaim_unreferenced_manifests, write_manifest_bytes,
    write_manifest_summary_bytes,
};
pub use physical::{
    active_index_files, physical_integrity_audit, physical_integrity_audit_with_candidate_proof,
    physical_integrity_digest, prime_candidate_physical_proof, validate_candidate_managed_files,
    verify_candidate_physical_fence, verify_physical_integrity, CandidatePhysicalProof,
    PhysicalIntegrityAudit,
};
#[cfg(any(test, feature = "test-support"))]
pub use physical::{checksum_walks, hashed_artifact_bytes, reset_physical_verification_activity};

#[doc(hidden)]
pub mod read_metrics;
#[cfg(any(test, feature = "test-support"))]
pub use publication_probe::{
    AtomicPublicationStage, AtomicReplacementFailureProbe, PublicationIoProbe,
    PublicationIoProbeGuard,
};
pub use read_root::GenerationReadRoot;
#[cfg(any(test, feature = "test-support"))]
pub use read_root::{GenerationRootTraversalStage, GenerationRootTraversalTestHookGuard};
pub use retention::{
    acquire_generation_read_lease, acquire_generation_read_lease_from_root,
    acquire_generation_retention_lease, acquire_retained_generation_read_lease,
    acquire_retained_generation_read_lease_from_root, load_generation_retention_lease,
    quarantine_invalid_retention_lease_with_writer_lock_held, release_generation_retention_lease,
    GenerationReadLease, GenerationRetentionLease,
};
#[doc(hidden)]
pub use retention::{try_generation_directory_reclaim_authority, GenerationReclaimAuthority};

pub const MANIFEST_DIRECTORY: &str = "ctx-generations";
pub const INDEX_GENERATIONS_DIRECTORY: &str = "index-generations";
pub const ACTIVE_GENERATION_POINTER_FILE: &str = "active-generation.json";
pub const GENERATION_WRITER_LOCK_FILE: &str = ".ctx-generation-writer.lock";

/// Returns whether a sibling in `index-generations/` is an owned generation
/// directory. Other siblings are writer staging and coordination state.
pub fn is_generation_directory_name(name: &str) -> bool {
    name.strip_prefix("generation-").is_some_and(|suffix| {
        suffix.len() == 32
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

pub fn manifest_path(root: &std::path::Path, generation_id: &str) -> std::path::PathBuf {
    root.join(MANIFEST_DIRECTORY)
        .join(format!("{generation_id}.json"))
}

pub fn manifest_summary_path(root: &std::path::Path, generation_id: &str) -> std::path::PathBuf {
    root.join(MANIFEST_DIRECTORY)
        .join(format!("{generation_id}.summary.json"))
}
