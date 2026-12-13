//! Core-derived serving projection primitives.

#[cfg(test)]
pub(crate) use ctx_attribution_index::*;

pub use projection::{
    CorePageProjectionMetrics, PreparedCorePageProjection, ProjectedCoreBatch,
    ProjectedCoreRecordEvidence, ProjectionError, ProjectionOmission, ProjectionOmissionReason,
    ServingModelViolation, prepare_core_page_projection, project_core_batch, project_tombstone,
    projected_core_record_evidence,
};

pub mod projection;
