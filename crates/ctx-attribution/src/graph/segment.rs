//! Work-graph model and projection over Flat-store serving primitives.

pub(crate) use ctx_attribution_index::*;

#[doc(hidden)]
pub mod model;

pub use model::{ServingCitationQueryExt, ServingRecordQueryExt, ServingResourceQueryExt};
pub mod projection {
    pub use ctx_attribution_derivation::graph::segment::projection::*;
}
pub use ctx_attribution_derivation::graph::identity::GraphRecordId;

pub use ctx_attribution_derivation::graph::segment::{
    CorePageProjectionMetrics, PreparedCorePageProjection, ProjectedCoreBatch,
    ProjectedCoreRecordEvidence, ProjectionError, ProjectionOmission, ProjectionOmissionReason,
    ServingModelViolation, prepare_core_page_projection, project_core_batch, project_tombstone,
    projected_core_record_evidence,
};
