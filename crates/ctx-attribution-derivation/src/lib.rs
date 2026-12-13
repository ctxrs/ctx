//! Attribution facts and evidence previews derived from retained Core records.
//!
//! Callers own snapshot pins, index publication, queries, and rendering. This
//! library prepares bounded factual units and previews from supplied records.

pub mod core_materialization;
pub mod envelope;
pub mod evidence_preview;
pub mod feed_model;
pub mod ingest;
mod protocol;
pub mod worker_budget;

pub use core_materialization::{CoreProjectionPreparer, PreparedCoreEventDeltaPage};
pub use evidence_preview::{VerifiedEvidenceRecord, project_evidence_previews};

pub mod graph;

#[cfg(test)]
mod test_support {
    pub(crate) fn core_record() -> crate::protocol::CoreRecord {
        use ctx_history_core::*;
        let source = SourceKey::derive(
            "zed",
            "zed_threads_sqlite",
            "zed-nativepath-sqlite-v0",
            1,
            SourceAnchor::provider_native(
                "thread-database",
                TypedKey::utf8("attribution-fixture.db").unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
        let native_session =
            NativeSessionKey::native_id("session", TypedKey::utf8("authored-session").unwrap())
                .unwrap();
        let session_id = derive_session_id(SessionIdentityInput {
            source: &source,
            logical_session_kind: "thread",
            native_session_key: &native_session,
        })
        .unwrap();
        let native_item = NativeItemKey::native_id("message", TypedKey::U64(1)).unwrap();
        let event_id = derive_event_id(EventIdentityInput {
            source: &source,
            session_id,
            logical_item_kind: "message",
            native_item_key: &native_item,
            subrecord_selector: None,
        })
        .unwrap();
        let mut record = CoreRecord::new_selected(
            event_id,
            session_id,
            source,
            1,
            "message",
            "authored-attribution-fixture-v1",
            "Authored attribution test message".to_owned(),
        )
        .unwrap();
        record.root_session_id = Some(session_id);
        record.validate_contract().unwrap();
        record
    }
}
