use super::*;
use std::fs;

use ctx_history_core::{
    derive_event_id, derive_session_id, CaptureProvider, CertifiedSource, CoreRecord,
    EventIdentityInput, EventRole, EventType, NativeItemKey, NativeSessionKey, ScannedSourceCounts,
    SessionIdentityInput, SourceAnchor, SourceKey, SourceObservation, TypedKey,
};
use ctx_history_index::{CoreEventRecord, GenerationWriter, WriterOptions};
use ctx_semantic_index::{
    semantic_model_contract, SemanticBatchEmbedder, SemanticChunkDocument, SemanticDocumentBuilder,
    SemanticEventDocument, SemanticVectorStore,
};
use ctx_semantic_model::SEMANTIC_DIMENSIONS;

#[test]
fn source_status_reports_semantic_startup_failure_without_losing_lexical_readiness() {
    let (_temp, data_root, _) = core_publication_fixture();
    fs::write(
        data_root.join(ctx_app_config::CONFIG_FILE),
        "[daemon]\nenabled = true\n\n[search]\nsemantic = true\n",
    )
    .unwrap();
    let config = crate::composition::load_runtime_config(&data_root).unwrap();
    let detail = "failed to load ONNX Runtime: library is missing";
    super::super::paths_status::write_daemon_job_status(
        &daemon_semantic_job_path(&data_root),
        &json!({
            "status": "skipped", "reason": "model_load_failed",
            "last_error": detail, "failure_class": "retryable", "retryable": true,
        }),
    )
    .unwrap();

    let report = source_epoch_status_report(&data_root, &config)
        .unwrap()
        .report;
    assert_eq!(report["lexical"]["status"], "ready", "{report:#}");
    assert_eq!(
        report["daemon"]["jobs"]["semantic_index"]["status"],
        "failed"
    );
    assert_eq!(report["semantic"]["status"], "unavailable");
    assert_eq!(report["semantic"]["reason"], "model_load_failed");
    assert_eq!(report["semantic"]["last_error"], detail);
    assert_eq!(
        report["semantic"]["flat_f32"]["reason"],
        "projection_missing"
    );
}

fn core_publication_fixture() -> (tempfile::TempDir, std::path::PathBuf, String) {
    let temp = tempfile::tempdir().unwrap();
    let data_root = temp.path().join("data");
    let publication = ctx_history_index::GenerationWriter::open(
        data_root.join("search/lexical"),
        ctx_history_index::WriterOptions::default(),
    )
    .unwrap()
    .into_writer()
    .unwrap()
    .commit(|_| true)
    .unwrap();
    let generation_id = publication.generation_id.clone();
    let catalog = ctx_history_refresh::explicit_source_catalog_authority_for_test(0);
    super::super::paths_status::write_daemon_job_status(
        &daemon_core_refresh_job_path(&data_root),
        &json!({
            "mode": "background",
            "owner": "daemon",
            "kind": "core_refresh",
            "status": "completed",
            "request_id": "core-publication",
            "request_state": "published",
            "previous_generation": null,
            "published_generation": generation_id,
            "requested_explicit_source_catalog": catalog.to_json(),
            "published_explicit_source_catalog": catalog.to_json(),
            "generation_changed": true,
            "certified_source_count": 0,
            "certified_source_bytes": 0,
            "receipt": {
                "previous_generation": null,
                "published_generation": generation_id,
                "generation_changed": true,
                "published_explicit_source_catalog": catalog.to_json(),
                "current": {
                    "current_source_count": 0,
                    "current_indexed_documents": 0,
                    "current_complete_records": 0,
                    "current_retained_records": 0,
                    "current_rejected_records": 0,
                    "current_ignored_records": 0,
                    "current_certified_source_bytes": 0,
                    "current_sources_with_rejections": 0,
                    "removed_source_count": 0,
                },
            },
            "progress": {
                "phase": "committed",
                "completed_sources": 0,
                "total_sources": 0,
            },
            "daemon_mode": "full",
            "trigger": "periodic",
            "trigger_provenance": "daemon_scheduler",
        }),
    )
    .unwrap();
    (temp, data_root, generation_id)
}

struct StatusSemanticBuilder;

const EMPTY_DOCUMENT_TOKEN: &str = "semantic-empty-status-document-fixture";

impl SemanticDocumentBuilder for StatusSemanticBuilder {
    fn build_document(
        &mut self,
        record: &CoreEventRecord,
    ) -> anyhow::Result<Option<SemanticEventDocument>> {
        let text = record.core_record.content.meaningful_text();
        if text.trim().is_empty() || text.contains(EMPTY_DOCUMENT_TOKEN) {
            return Ok(None);
        }
        Ok(Some(SemanticEventDocument::new(
            record.event_id.as_uuid(),
            Some(record.session_id.as_uuid()),
            record.event_sequence,
            record.occurred_at_unix_ms.unwrap_or_default(),
            EventType::Message,
            Some(EventRole::User),
            "status_test".to_owned(),
            Some(CaptureProvider::Codex),
            Some(record.source_format.clone()),
            record.core_record.agent_scope,
            Vec::new(),
            format!("user:\n{text}"),
        )))
    }
}

struct StatusSemanticEmbedder;

impl SemanticBatchEmbedder for StatusSemanticEmbedder {
    fn document_fits(&mut self, _text: &str) -> anyhow::Result<bool> {
        Ok(true)
    }

    fn embed_chunks(&mut self, chunks: &[SemanticChunkDocument]) -> anyhow::Result<Vec<Vec<f32>>> {
        Ok(chunks
            .iter()
            .map(|_| {
                let mut vector = vec![0.0; SEMANTIC_DIMENSIONS];
                vector[0] = 1.0;
                vector
            })
            .collect())
    }
}

#[test]
fn public_semantic_counters_accept_the_exact_json_integer_maximum() {
    for field in [
        "semantic_documents",
        "projected_documents",
        "filtered_documents",
    ] {
        assert_eq!(
            validate_public_semantic_counter(field, MAX_SAFE_PUBLIC_JSON_COUNTER).unwrap(),
            MAX_SAFE_PUBLIC_JSON_COUNTER
        );
    }
    let projected = PublicSemanticDocumentCounts::new(
        MAX_SAFE_PUBLIC_JSON_COUNTER,
        MAX_SAFE_PUBLIC_JSON_COUNTER,
    )
    .unwrap();
    assert_eq!(projected.projected_documents, MAX_SAFE_PUBLIC_JSON_COUNTER);
    assert_eq!(projected.filtered_documents, 0);
    let filtered = PublicSemanticDocumentCounts::new(MAX_SAFE_PUBLIC_JSON_COUNTER, 0).unwrap();
    assert_eq!(filtered.projected_documents, 0);
    assert_eq!(filtered.filtered_documents, MAX_SAFE_PUBLIC_JSON_COUNTER);
}

#[test]
fn public_semantic_counters_reject_exact_json_integer_maximum_plus_one() {
    let rejected = MAX_SAFE_PUBLIC_JSON_COUNTER + 1;
    for field in [
        "semantic_documents",
        "projected_documents",
        "filtered_documents",
    ] {
        let error = validate_public_semantic_counter(field, rejected).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("{field} exceeds maximum {MAX_SAFE_PUBLIC_JSON_COUNTER}")
        );
    }
    assert!(PublicSemanticDocumentCounts::new(rejected, rejected).is_err());
}

#[test]
fn semantic_status_reports_ready_only_with_exact_projected_and_filtered_counts() {
    let temp = tempfile::tempdir().unwrap();
    let data_root = temp.path().join("data");
    fs::create_dir_all(&data_root).unwrap();
    fs::write(
        data_root.join(ctx_app_config::CONFIG_FILE),
        "[search]\nsemantic = true\n",
    )
    .unwrap();
    let source = SourceKey::derive(
        "codex",
        "codex_session_jsonl",
        "session",
        1,
        SourceAnchor::provider_native(
            "session-file",
            TypedKey::utf8("semantic-status.jsonl").unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    let native_session_key =
        NativeSessionKey::native_id("session", TypedKey::utf8("semantic-status").unwrap()).unwrap();
    let session_id = derive_session_id(SessionIdentityInput {
        source: &source,
        logical_session_kind: "thread",
        native_session_key: &native_session_key,
    })
    .unwrap();
    let mut writer =
        GenerationWriter::open(data_root.join("search/lexical"), WriterOptions::default())
            .unwrap()
            .into_writer()
            .unwrap();
    writer.begin_source(source.clone()).unwrap();
    for (sequence, body) in [
        (1_u64, "ordinary semantic question"),
        (
            2,
            "<environment_context>status control</environment_context>",
        ),
        (3, EMPTY_DOCUMENT_TOKEN),
    ] {
        let event_id = derive_event_id(EventIdentityInput {
            source: &source,
            session_id,
            logical_item_kind: "message",
            native_item_key: &NativeItemKey::native_id("message", TypedKey::U64(sequence)).unwrap(),
            subrecord_selector: None,
        })
        .unwrap();
        let mut record = CoreRecord::new_selected(
            event_id,
            session_id,
            source.clone(),
            sequence,
            "message",
            "semantic-status-v1",
            body,
        )
        .unwrap();
        record.provider_session_id = Some("semantic-status".to_owned());
        record.native_event_id = Some(TypedKey::U64(sequence));
        record.role = Some("user".to_owned());
        record.validate_contract().unwrap();
        writer.add_core_record(record).unwrap();
    }
    let observation =
        SourceObservation::new(source.clone(), "regular-file-v1", vec![1_u8]).unwrap();
    writer
        .certify_source(
            CertifiedSource::certify(
                observation.clone(),
                observation,
                "semantic-status-parser-v1",
                [1; 32],
                ScannedSourceCounts {
                    complete_records: 3,
                    retained_records: 3,
                    indexed_documents: 3,
                    certified_bytes: 3,
                    ..ScannedSourceCounts::default()
                },
            )
            .unwrap(),
        )
        .unwrap();
    writer.commit(|_| true).unwrap();
    let index = VerifiedIndex::open_pinned(data_root.join("search/lexical")).unwrap();
    let mut store = SemanticVectorStore::open(
        &source_backed_semantic_vector_path(&data_root),
        semantic_model_contract(),
    )
    .unwrap();
    for _ in 0..16 {
        let outcome = store
            .reconcile_source_backed_index(
                &index,
                &mut StatusSemanticBuilder,
                &mut StatusSemanticEmbedder,
            )
            .unwrap();
        if outcome.ready() {
            break;
        }
    }

    let config = crate::composition::load_runtime_config(&data_root).unwrap();
    let status = source_epoch_status_report(&data_root, &config).unwrap();
    let semantic = &status.report["semantic"];
    let size = &status.report["lexical"]["storage"];
    let components = [
        "docstore_bytes",
        "terms_bytes",
        "postings_bytes",
        "positions_bytes",
        "fast_fields_bytes",
        "other_bytes",
    ];
    let mut total = 0;
    for field in components {
        let bytes = size[field].as_u64().unwrap();
        assert!(bytes > 0, "{field}: {size}");
        total += bytes;
    }
    assert_eq!(size["total_bytes"], total);
    assert_eq!(semantic["status"], "ready");
    assert_eq!(
        semantic["builtin_throttling"],
        serde_json::json!({
            "configured": true,
            "effective": true,
            "config_source": "default",
        })
    );
    assert_eq!(semantic["flat_f32"]["semantic_documents"], 3);
    assert_eq!(semantic["flat_f32"]["projected_documents"], 1);
    assert_eq!(semantic["flat_f32"]["filtered_documents"], 2);
    assert_eq!(semantic["flat_f32"]["active_events"], 1);
}

#[test]
fn status_reports_external_executor_throttling_as_not_applicable_with_null_effective_value() {
    let temp = tempfile::tempdir().unwrap();
    let data_root = temp.path().join("data");
    fs::create_dir_all(&data_root).unwrap();
    fs::write(
        data_root.join(ctx_app_config::CONFIG_FILE),
        "[semantic]\nexecutor = \"https://embed.example.test\"\n",
    )
    .unwrap();

    let config = crate::composition::load_runtime_config(&data_root).unwrap();
    let status = source_epoch_status_report(&data_root, &config).unwrap();

    assert_eq!(
        status.report["semantic"]["builtin_throttling"],
        serde_json::json!({
            "configured": true,
            "effective": null,
            "config_source": "default",
            "reason": "external_executor",
        })
    );
}

#[test]
fn status_contract_has_no_resolver_or_source_manifest_authority() {
    let production = include_str!("source_status.rs");
    assert!(!production.contains("resolver_report"));
    assert!(!production.contains("\"resolver\""));
    assert!(!production.contains("source_manifest"));
}

#[test]
fn pristine_source_status_is_read_only_and_exposes_stable_paths() {
    let temp = tempfile::tempdir().unwrap();
    let data_root = temp.path().join("missing");

    let status = source_epoch_status_report(&data_root, &DaemonRuntimeConfig::default())
        .expect("source status");

    assert!(!data_root.exists());
    assert_eq!(
        status.report["lexical"]["path"],
        json!(data_root.join("search/lexical"))
    );
    assert_eq!(
        status.report["semantic"]["flat_f32"]["path"],
        json!(data_root.join("search/semantic"))
    );
    assert!(status.report.get("prior_epoch").is_none());
    assert!(status.report["lexical"].get("storage").is_none());
    assert!(status.report["lexical"].get("storage_error").is_none());
}

#[test]
fn refresh_report_preserves_optional_active_source_record_and_byte_progress() {
    let job = json!({
        "request_state": "running",
        "request_id": "logical-request",
        "logical_request_id": "logical-request",
        "logical_phase": "attached",
        "physical_attempt_id": "physical-attempt",
        "physical_attempt_state": "running",
        "progress_owner_request_id": "progress-owner",
        "progress_owner_attempt_state": "running",
        "structured_outcome": {"code": "exact-engine-value"},
        "last_failure": {"request_id": "previous-request", "finished_at_ms": 1,
            "error_code": "resource_unavailable", "last_error": "free index volume space",
            "refresh_failure_reason": "io_storage_full"},
        "progress": {
            "phase": "refreshing",
            "completed_sources": 2,
            "total_sources": 6,
            "current_source": "source.db",
            "completed_records": 1234,
            "completed_bytes": 4 * 1024 * 1024,
        },
    });
    let daemon = json!({"running": true});

    let report = refresh_report(Some(&job), None, &daemon);

    assert_eq!(report["progress"]["current_source"], "source.db");
    assert_eq!(report["status"], "pending");
    assert_eq!(report["last_failure"], job["last_failure"]);
    assert!(report.get("last_error").is_none());
    assert_eq!(report["progress"]["completed_records"], 1234);
    assert_eq!(report["progress"]["completed_bytes"], 4 * 1024 * 1024);
    for field in [
        "logical_request_id",
        "logical_phase",
        "physical_attempt_id",
        "physical_attempt_state",
        "progress_owner_request_id",
        "progress_owner_attempt_state",
        "structured_outcome",
    ] {
        assert_eq!(report[field], job[field], "field={field}");
    }
}

#[test]
fn refresh_report_preserves_automatic_retry_and_projects_its_attention_state() {
    let paused_route = "aa".repeat(32);
    let confirming_route = "bb".repeat(32);
    for (state, expected_status, expected_reason) in [
        ("confirming", "pending", "automatic_retry_confirming"),
        ("paused", "paused", "automatic_retry_paused"),
        ("mixed", "partial", "automatic_retry_partially_paused"),
    ] {
        let retryable_routes = if state == "paused" {
            Vec::new()
        } else if state == "confirming" {
            vec![paused_route.clone()]
        } else {
            vec![confirming_route.clone()]
        };
        let blocked_routes = if state == "confirming" {
            Vec::new()
        } else {
            vec![paused_route.clone()]
        };
        let affected_routes = retryable_routes
            .iter()
            .chain(blocked_routes.iter())
            .cloned()
            .collect::<Vec<_>>();
        let structured_outcome = json!({
            "code": "source_refresh_failed",
            "class": "internal",
            "retryable": !retryable_routes.is_empty(),
            "affected_routes": affected_routes,
            "retryable_routes": retryable_routes,
            "blocked_routes": blocked_routes,
        });
        let mut automatic_retry = json!({
            "state": state,
            "reason": if state == "confirming" {
                "internal_failure_confirmation"
            } else {
                "repeated_internal_failure"
            },
            "confirmation_limit": 2,
            "routes": {
                (paused_route.clone()): {
                    "state": if state == "confirming" { "confirming" } else { "paused" },
                    "matching_failures": if state == "confirming" { 1 } else { 2 },
                    "source_observation": "cc".repeat(32),
                    "failure_fingerprint": "dd".repeat(32),
                    "build_version": "0.0.0-test",
                }
            },
            "resume_on": ["source_change", "ctx_upgrade", "manual_import"],
        });
        if state == "mixed" {
            automatic_retry["routes"][confirming_route.as_str()] = json!({
                "state": "confirming",
                "matching_failures": 1,
                "source_observation": "ee".repeat(32),
                "failure_fingerprint": "ff".repeat(32),
                "build_version": "0.0.0-test",
            });
        }
        let job = json!({
            "request_state": "failed",
            "structured_outcome": structured_outcome,
            "automatic_retry": automatic_retry,
        });

        let report = refresh_report(
            Some(&job),
            Some("generation-1"),
            &json!({"enabled": true, "running": true}),
        );

        assert_eq!(report["status"], expected_status, "state={state}");
        assert_eq!(report["reason"], expected_reason, "state={state}");
        assert_eq!(report["structured_outcome"], structured_outcome);
        assert_eq!(report["automatic_retry"], automatic_retry);
    }
}

#[test]
fn retained_retry_checkpoint_follows_current_policy_and_runtime_ownership() {
    for checkpoint in ["confirming", "paused", "mixed"] {
        let mut job = json!({
            "request_state": "failed",
            "last_error": "retained failure",
            "automatic_retry": {"state": checkpoint, "routes": {}},
        });
        for (enabled, running, request_state, expected_status, expected_reason) in [
            (
                false,
                false,
                "failed",
                "partial",
                "refresh_requires_explicit_request",
            ),
            (
                false,
                true,
                "failed",
                "partial",
                "refresh_requires_explicit_request",
            ),
            (false, true, "running", "pending", "core_refresh_pending"),
            (
                false,
                true,
                "admission_pending",
                "pending",
                "core_refresh_pending",
            ),
            (false, true, "queued", "pending", "core_refresh_pending"),
            (
                true,
                false,
                "failed",
                "partial",
                "automatic_retry_daemon_unavailable",
            ),
        ] {
            job["request_state"] = json!(request_state);
            let report = refresh_report(
                Some(&job),
                Some("generation-1"),
                &json!({"enabled": enabled, "running": running}),
            );
            assert_eq!(report["status"], expected_status, "{report:#}");
            assert_eq!(report["reason"], expected_reason, "{report:#}");
            assert_eq!(report["automatic_retry"], job["automatic_retry"]);
            assert_eq!(report["last_error"], job["last_error"]);
            assert_eq!(report["request_state"], job["request_state"]);
        }
    }
}

#[test]
fn retained_retry_checkpoint_terminal_root_keeps_admitted_successors_pending() {
    for checkpoint in ["confirming", "paused", "mixed"] {
        for terminal in ["published", "failed"] {
            for successor_state in ["admission_pending", "queued", "failed"] {
                let job = json!({
                    "request_id": "019fcaaa-0000-7000-8000-000000000321",
                    "request_state": terminal,
                    "published_generation": "generation-1",
                    "last_error": "retained failure",
                    "automatic_retry": {"state": checkpoint, "routes": {}},
                    "queued_successors": [{
                        "request_id": "019fcaaa-0000-7000-8000-000000000322",
                        "request_state": successor_state,
                        "trigger": "import",
                        "refresh_intent": {
                            "kind": "selected_import",
                            "selection": {"kind": "all"},
                        },
                    }],
                });
                for running in [true, false] {
                    let report = refresh_report(
                        Some(&job),
                        Some("generation-1"),
                        &json!({"enabled": false, "running": running}),
                    );
                    let (status, reason) = if running && successor_state != "failed" {
                        ("pending", "core_refresh_pending")
                    } else {
                        ("partial", "refresh_requires_explicit_request")
                    };
                    assert_eq!(report["status"], status, "{job:#}: {report:#}");
                    assert_eq!(report["reason"], reason, "{job:#}: {report:#}");
                    assert_eq!(report["request_id"], job["request_id"]);
                    assert_eq!(report["request_state"], job["request_state"]);
                    assert_eq!(report["automatic_retry"], job["automatic_retry"]);
                    assert_eq!(report["last_error"], job["last_error"]);
                }
            }
        }
    }
}

#[test]
fn paused_route_does_not_claim_an_unrelated_active_refresh_is_fully_paused() {
    let route = "aa".repeat(32);
    let automatic_retry = json!({
        "state": "paused",
        "reason": "repeated_internal_failure",
        "confirmation_limit": 2,
        "routes": {
            (route): {
                "state": "paused",
                "matching_failures": 2,
                "source_observation": "bb".repeat(32),
                "failure_fingerprint": "cc".repeat(32),
                "build_version": "0.0.0-test",
            }
        },
        "resume_on": ["source_change", "ctx_upgrade", "manual_import"],
    });
    let job = json!({
        "request_state": "running",
        "automatic_retry": automatic_retry,
    });

    let report = refresh_report(
        Some(&job),
        Some("generation-1"),
        &json!({"enabled": true, "running": true}),
    );

    assert_eq!(report["status"], "partial");
    assert_eq!(report["reason"], "automatic_retry_partially_paused");
    assert_eq!(report["automatic_retry"], automatic_retry);
}

#[test]
fn source_daemon_report_preserves_semantic_terminal_job_facts() {
    let temp = tempfile::tempdir().unwrap();
    let data_root = temp.path().join("data");
    fs::create_dir_all(&data_root).unwrap();
    fs::write(
        data_root.join(ctx_app_config::CONFIG_FILE),
        "[daemon]\nenabled = true\n\n[search]\nsemantic = true\n",
    )
    .unwrap();
    super::super::paths_status::write_daemon_job_status(
        &daemon_semantic_job_path(&data_root),
        &json!({
            "status": "skipped",
            "reason": "model_cache_missing",
            "last_run_at_ms": 1,
        }),
    )
    .unwrap();

    let config = crate::composition::load_runtime_config(&data_root).unwrap();
    let daemon = source_daemon_report(&data_root, &config);
    let jobs = daemon["jobs"].as_object().unwrap();
    assert!(jobs.contains_key("core_refresh"), "{daemon:#}");
    assert!(jobs.contains_key("semantic_index"), "{daemon:#}");
    assert!(!jobs.contains_key("history_refresh"), "{daemon:#}");
    assert_eq!(
        daemon["jobs"]["semantic_index"]["last_run_status"],
        "skipped"
    );
    assert_eq!(
        daemon["jobs"]["semantic_index"]["last_run_reason"],
        "model_cache_missing"
    );
    if super::super::semantic_query_service_supported() {
        assert_eq!(daemon["jobs"]["semantic_index"]["status"], "skipped");
        assert_eq!(
            daemon["jobs"]["semantic_index"]["reason"],
            "model_cache_missing"
        );
    }
}

#[test]
fn lexical_state_depends_only_on_verified_generation_policy_identity() {
    assert_eq!(lexical_state(true, false, None), ("ready", None));
    assert_eq!(
        lexical_state(false, false, None),
        ("awaiting_upgrade", Some("generation_upgrade_required"))
    );
}

#[test]
fn refresh_report_uses_typed_pending_ready_stale_and_unavailable_states() {
    let daemon = json!({"running": true});
    for request_state in ["admission_pending", "queued", "running"] {
        let pending = refresh_report(
            Some(&json!({"request_state": request_state})),
            Some("generation-1"),
            &daemon,
        );
        assert_eq!(pending["status"], "pending", "{request_state}");
    }
    let ready = refresh_report(
        Some(&json!({
            "request_state": "published",
            "published_generation": "generation-1",
        })),
        Some("generation-1"),
        &daemon,
    );
    let stale = refresh_report(
        Some(&json!({
            "request_state": "published",
            "published_generation": "generation-0",
            "certified_source_count": 2,
            "certified_source_bytes": 4096,
            "timings_us": {"discovery": 11, "scan_stage": 22, "commit": 33},
        })),
        Some("generation-1"),
        &daemon,
    );
    let unavailable = refresh_report(None, None, &json!({"running": false}));

    assert_eq!(ready["status"], "ready");
    assert_eq!(stale["status"], "stale");
    assert_eq!(stale["certified_source_count"], 2);
    assert_eq!(stale["certified_source_bytes"], 4096);
    assert_eq!(stale["timings_us"]["commit"], 33);
    assert_eq!(unavailable["status"], "unavailable");
    assert_eq!(unavailable["reason"], "daemon_unavailable");
}

#[test]
fn refresh_report_keeps_published_sources_distinct_from_route_inventory() {
    let report = refresh_report(
        Some(&json!({
            "request_state": "published",
            "published_generation": "generation-1",
            "source_count": 1,
            "scanned_routes": 38,
            "unsupported_routes": 37,
            "progress": {
                "phase": "published",
                "completed_sources": 38,
                "total_sources": 38,
                "total_sources_known": true,
            },
            "receipt": {
                "outcome": "completed",
                "current": {"current_source_count": 2},
            },
        })),
        Some("generation-1"),
        &json!({"running": true}),
    );

    assert_eq!(report["source_count"], 1);
    assert_eq!(report["current"]["current_source_count"], 2);
    assert_eq!(report["scanned_routes"], 38);
    assert_eq!(report["unsupported_routes"], 37);
    assert_eq!(report["progress"]["total_sources"], 38);
}

#[test]
fn admission_pending_is_active_with_existing_and_empty_generations() {
    let (_temp, data_root, generation_id) = core_publication_fixture();
    super::super::paths_status::write_daemon_job_status(
        &daemon_core_refresh_job_path(&data_root),
        &json!({
            "status": "running",
            "request_id": "admission-existing",
            "request_state": "admission_pending",
            "published_generation": generation_id,
        }),
    )
    .unwrap();

    let existing = source_epoch_status_report(&data_root, &DaemonRuntimeConfig::default()).unwrap();
    assert_eq!(existing.report["refresh"]["status"], "pending");
    assert_eq!(existing.report["lexical"]["status"], "ready");
    assert_eq!(
        existing.report["lexical"]["request_state"],
        "admission_pending"
    );

    let empty = tempfile::tempdir().unwrap();
    let empty_root = empty.path().join("data");
    super::super::paths_status::write_daemon_job_status(
        &daemon_core_refresh_job_path(&empty_root),
        &json!({
            "status": "running",
            "request_id": "admission-empty",
            "request_state": "admission_pending",
        }),
    )
    .unwrap();
    let empty = source_epoch_status_report(&empty_root, &DaemonRuntimeConfig::default()).unwrap();
    assert_eq!(empty.report["refresh"]["status"], "pending");
    assert_eq!(empty.report["lexical"]["status"], "pending");
    assert_eq!(
        empty.report["lexical"]["reason"],
        "generation_not_published"
    );
}

#[test]
fn authoritative_empty_stays_query_ready_when_the_latest_refresh_failed() {
    let (_temp, data_root, generation_id) = core_publication_fixture();
    super::super::paths_status::write_daemon_job_status(
        &daemon_core_refresh_job_path(&data_root),
        &json!({
            "status": "failed",
            "request_id": "failed-after-authoritative-empty",
            "request_state": "failed",
            "published_generation": generation_id,
            "last_error": "all_provider_terminal_coverage_unavailable",
        }),
    )
    .unwrap();

    let status = source_epoch_status_report(&data_root, &DaemonRuntimeConfig::default()).unwrap();
    assert_eq!(status.report["lexical"]["status"], "ready");
    assert_eq!(status.report["history_epoch"]["status"], "ready");
    assert_eq!(status.report["refresh"]["status"], "unavailable");
    assert_eq!(status.report["refresh"]["reason"], "core_refresh_failed");
    assert_eq!(status.indexed_items, Some(0));
}

#[test]
fn published_record_rejections_are_ready_but_remain_diagnostic() {
    let daemon = json!({"running": true});
    let report = refresh_report(
        Some(&json!({
            "request_state": "published",
            "published_generation": "generation-1",
            "receipt": {
                "outcome": "completed_with_rejections",
                "source_failure_total": 0,
                "rejected_record_total": 1,
                "current": {
                    "current_rejected_records": 1,
                },
            },
            "structured_outcome": {"retryable": false},
        })),
        Some("generation-1"),
        &daemon,
    );

    assert_eq!(report["status"], "ready", "{report:#}");
    assert_eq!(report["outcome"], "completed_with_rejections");
    assert_eq!(report["current"]["current_rejected_records"], 1);
    assert_eq!(
        current_rejected_record_count(&json!({"refresh": report})),
        1
    );
}

#[test]
fn automatic_refresh_diagnostics_expose_bounded_local_drilldown() {
    let daemon = json!({"running": true});
    let report = refresh_report(
        Some(&json!({
            "request_state": "published",
            "published_generation": "generation-1",
            "receipt": {
                "outcome": "completed_with_rejections_and_source_failures",
                "source_failure_total": 2,
                "source_failures_omitted": 1,
                "rejected_record_total": 3,
                "rejection_diagnostics_omitted": 2,
                "current": {"current_rejected_records": 3},
                "route_results": {
                    "route-1": [
                        "s",
                        false,
                        2,
                        0,
                        [[
                            "source-failure-1",
                            "codex",
                            "r",
                            true,
                            "logical-source:source-failure-1",
                            "missing or conflicting Codex session owner"
                        ]],
                        3,
                        [[
                            "source-rejection-1",
                            "codex",
                            "/local/codex/rollout.jsonl",
                            37,
                            "unspecified",
                            "m",
                            "Codex record is not valid projectable JSON"
                        ]]
                    ]
                }
            },
        })),
        Some("generation-1"),
        &daemon,
    );

    let diagnostics = &report["diagnostics"];
    assert_eq!(diagnostics["source_failure_total"], 2);
    assert_eq!(diagnostics["source_failures_shown"], 1);
    assert_eq!(diagnostics["source_failures_omitted"], 1);
    assert_eq!(diagnostics["source_failures"][0]["class"], "unreadable");
    assert_eq!(diagnostics["source_failures"][0]["carried_forward"], true);
    assert_eq!(diagnostics["rejected_record_total"], 3);
    assert_eq!(diagnostics["rejection_diagnostics_shown"], 1);
    assert_eq!(diagnostics["rejection_diagnostics_omitted"], 2);
    assert_eq!(
        diagnostics["record_rejections"][0]["source_selector"],
        "/local/codex/rollout.jsonl"
    );
    assert_eq!(diagnostics["record_rejections"][0]["line"], 37);
    assert_eq!(
        diagnostics["record_rejections"][0]["class"],
        "malformed_record"
    );
}

#[test]
fn health_consumes_authoritative_refresh_diagnostic_totals() {
    let refresh = json!({
        "source_failure_total": 91,
        "rejected_record_total": 92,
        "diagnostics": {
            "source_failure_total": 2,
            "rejected_record_total": 3,
        },
    });

    assert_eq!(refresh_diagnostic_totals(&refresh), (2, 3));
}

#[test]
fn source_failures_and_combined_diagnostics_remain_partial() {
    let daemon = json!({"running": true});
    for (outcome, rejected_records) in [
        ("completed_with_source_failures", 0),
        ("completed_with_rejections_and_source_failures", 1),
    ] {
        let report = refresh_report(
            Some(&json!({
                "request_state": "published",
                "published_generation": "generation-1",
                "receipt": {
                    "outcome": outcome,
                    "source_failure_total": 1,
                    "rejected_record_total": rejected_records,
                    "current": {
                        "current_rejected_records": rejected_records,
                    },
                },
            })),
            Some("generation-1"),
            &daemon,
        );
        assert_eq!(report["status"], "partial", "{outcome}: {report:#}");
        assert_eq!(report["outcome"], outcome);
    }
}

#[test]
fn retryable_published_failure_remains_partial() {
    let daemon = json!({"running": true});
    let report = refresh_report(
        Some(&json!({
            "request_state": "published",
            "published_generation": "generation-1",
            "receipt": {
                "outcome": "completed_with_rejections",
                "source_failure_total": 0,
                "current": {"current_rejected_records": 1},
            },
            "structured_outcome": {"retryable": true},
        })),
        Some("generation-1"),
        &daemon,
    );

    assert_eq!(report["status"], "partial", "{report:#}");
}

#[test]
fn catalog_status_reports_automatic_roots_and_request_scoped_explicit_overlays() {
    let temp = tempfile::tempdir().unwrap();
    let index_root = temp.path().join("search/lexical");
    let generation_id = ctx_history_index::GenerationWriter::open(
        &index_root,
        ctx_history_index::WriterOptions::default(),
    )
    .unwrap()
    .into_writer()
    .unwrap()
    .commit(|_| true)
    .unwrap()
    .generation_id;
    let index = VerifiedIndex::open_pinned(&index_root).unwrap();
    let ready = catalog_report(Some(&generation_id), Some(&index));
    assert_eq!(ready["status"], "ready");
    assert_eq!(ready["authority"], "automatic_provider_registry");
    assert_eq!(ready["explicit_import_authority"], "request_scoped_overlay");
    assert_eq!(ready["persisted_explicit_roots"], false);

    let pending = catalog_report(None, None);
    assert_eq!(pending["status"], "pending");
}

#[test]
fn lexical_report_exposes_upgrade_scope_and_live_progress_only_during_upgrade() {
    let temp = tempfile::tempdir().unwrap();
    let index_root = temp.path().join("search/lexical");
    let source = SourceKey::derive(
        "codex",
        "codex_session_jsonl",
        "session",
        1,
        SourceAnchor::provider_native(
            "session-file",
            TypedKey::utf8("upgrade-progress.jsonl").unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    let native_session_key =
        NativeSessionKey::native_id("session", TypedKey::utf8("upgrade-session-1").unwrap())
            .unwrap();
    let session_id = derive_session_id(SessionIdentityInput {
        source: &source,
        logical_session_kind: "thread",
        native_session_key: &native_session_key,
    })
    .unwrap();
    let event_id = derive_event_id(EventIdentityInput {
        source: &source,
        session_id,
        logical_item_kind: "message",
        native_item_key: &NativeItemKey::native_id("message", TypedKey::U64(1)).unwrap(),
        subrecord_selector: None,
    })
    .unwrap();
    let mut record = CoreRecord::new_selected(
        event_id,
        session_id,
        source.clone(),
        1,
        "message",
        "upgrade-status-v1",
        "upgrade scope test",
    )
    .unwrap();
    record.provider_session_id = Some("upgrade-session-1".to_owned());
    record.native_event_id = Some(TypedKey::U64(1));
    record.role = Some("user".to_owned());
    record.validate_contract().unwrap();

    let mut writer = GenerationWriter::open(&index_root, WriterOptions::default())
        .unwrap()
        .into_writer()
        .unwrap();
    writer.begin_source(source.clone()).unwrap();
    writer.add_core_record(record).unwrap();
    let observation = SourceObservation::new(source, "regular-file-v1", vec![1_u8]).unwrap();
    writer
        .certify_source(
            CertifiedSource::certify(
                observation.clone(),
                observation,
                "upgrade-status-parser-v1",
                [2; 32],
                ScannedSourceCounts {
                    complete_records: 1,
                    retained_records: 1,
                    indexed_documents: 1,
                    certified_bytes: 4096,
                    ..ScannedSourceCounts::default()
                },
            )
            .unwrap(),
        )
        .unwrap();
    writer.commit(|_| true).unwrap();

    let current_policy = current_source_generation_policy();
    let current_policy_hash = current_source_generation_policy_hash().unwrap();
    let current_policy_json = serde_json::to_value(&current_policy).unwrap();

    // When policy matches, lexical.upgrade is omitted.
    let (ready, _) = lexical_report(
        temp.path(),
        None,
        &current_policy_hash,
        current_policy_json.clone(),
        false,
    );
    assert_eq!(ready["status"], "ready");
    assert!(ready.get("upgrade").is_none());

    // When policy mismatches and no active rebuild is running (even if a stale
    // published job exists), awaiting_upgrade exposes manifest scope without
    // leaking stale progress counters.
    let stale_job = json!({
        "request_state": "published",
        "progress": {
            "phase": "published",
            "processed_bytes": 999,
            "estimated_remaining_millis": 1234,
        }
    });
    let (awaiting, _) = lexical_report(
        temp.path(),
        Some(&stale_job),
        "different-policy-hash",
        current_policy_json.clone(),
        false,
    );
    assert_eq!(awaiting["status"], "awaiting_upgrade");
    assert_eq!(awaiting["reason"], "generation_upgrade_required");
    assert_eq!(
        awaiting["upgrade"]["estimate_source"],
        "active_generation_manifest"
    );
    assert_eq!(awaiting["upgrade"]["estimated_total_sources"], 1);
    assert_eq!(awaiting["upgrade"]["estimated_total_source_bytes"], 4096);
    assert_eq!(awaiting["upgrade"]["estimated_total_documents"], 1);
    assert!(awaiting["upgrade"].get("processed_bytes").is_none());
    assert!(awaiting["upgrade"]
        .get("estimated_remaining_millis")
        .is_none());

    // While a rebuild is actively running, lexical.upgrade includes both the
    // manifest-derived estimated total and live progress/ETA fields.
    let running_job = json!({
        "request_state": "running",
        "progress": {
            "phase": "parsing",
            "whole_run_stage": "reading",
            "completed_sources": 2,
            "total_sources": 5,
            "total_sources_known": true,
            "completed_records": 42,
            "processed_bytes": 2048,
            "processed_sessions": 3,
            "processed_messages": 20,
            "processed_tool_calls": 4,
            "elapsed_millis": 15_000,
            "estimated_remaining_millis": 45_000,
        }
    });
    let (rebuilding, _) = lexical_report(
        temp.path(),
        Some(&running_job),
        "different-policy-hash",
        current_policy_json.clone(),
        false,
    );
    assert_eq!(rebuilding["status"], "rebuilding");
    assert_eq!(rebuilding["upgrade"]["estimated_total_sources"], 1);
    assert_eq!(rebuilding["upgrade"]["estimated_total_source_bytes"], 4096);
    assert_eq!(rebuilding["upgrade"]["phase"], "parsing");
    assert_eq!(rebuilding["upgrade"]["whole_run_stage"], "reading");
    assert_eq!(rebuilding["upgrade"]["completed_routes"], 2);
    assert_eq!(rebuilding["upgrade"]["total_routes"], 5);
    assert_eq!(rebuilding["upgrade"]["processed_bytes"], 2048);
    assert_eq!(rebuilding["upgrade"]["completed_records"], 42);
    assert_eq!(rebuilding["upgrade"]["estimated_remaining_millis"], 45_000);

    // While running without a qualified ETA yet, estimated_remaining_millis
    // stays explicitly null.
    let unqualified_job = json!({
        "request_state": "running",
        "progress": {
            "phase": "parsing",
            "whole_run_stage": "reading",
            "processed_bytes": 512,
            "estimated_remaining_millis": null,
        }
    });
    let (rebuilding_no_eta, _) = lexical_report(
        temp.path(),
        Some(&unqualified_job),
        "different-policy-hash",
        current_policy_json.clone(),
        true,
    );
    assert_eq!(
        rebuilding_no_eta["upgrade"]["estimated_remaining_millis"],
        Value::Null
    );

    // Physical corruption (ChecksumMismatch) is not an upgrade rebuild, so
    // lexical.upgrade must stay absent even when the active manifest parses.
    let pointer: serde_json::Value =
        serde_json::from_slice(&fs::read(index_root.join("active-generation.json")).unwrap())
            .unwrap();
    let active_dir = pointer["active"]["directory"].as_str().unwrap();
    let active_generation_dir = index_root.join("index-generations").join(active_dir);
    let store_path = fs::read_dir(&active_generation_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("store"))
        .expect("published generation should have a .store segment file");
    let original_store = fs::read(&store_path).unwrap();
    let original_store_perms = fs::metadata(&store_path).unwrap().permissions();
    let mut writable_store_perms = original_store_perms.clone();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        writable_store_perms.set_mode(writable_store_perms.mode() | 0o200);
    }
    #[cfg(not(unix))]
    writable_store_perms.set_readonly(false);
    fs::set_permissions(&store_path, writable_store_perms.clone()).unwrap();
    let mut corrupted_store = original_store.clone();
    corrupted_store[0] ^= 0x5a;
    fs::write(&store_path, &corrupted_store).unwrap();
    fs::set_permissions(&store_path, original_store_perms.clone()).unwrap();
    let (corrupted_report, _) = lexical_report(
        temp.path(),
        Some(&running_job),
        &current_policy_hash,
        current_policy_json.clone(),
        true,
    );
    assert_eq!(corrupted_report["status"], "unavailable");
    assert_eq!(corrupted_report["search_available"], false);
    assert_eq!(corrupted_report["reason"], "generation_verification_failed");
    assert!(
        corrupted_report.get("upgrade").is_none(),
        "ChecksumMismatch corruption must not report lexical.upgrade: {corrupted_report}"
    );
    fs::set_permissions(&store_path, writable_store_perms).unwrap();
    fs::write(&store_path, &original_store).unwrap();
    fs::set_permissions(&store_path, original_store_perms).unwrap();

    // Induce an IndexSettingsMismatch (a rebuild-requiring incompatibility whose
    // active manifest is still readable): lexical.search_available stays false,
    // while lexical.upgrade still surfaces manifest totals and live progress/ETA.
    let meta_path = active_generation_dir.join("meta.json");
    let mut meta: serde_json::Value =
        serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
    meta["index_settings"]["docstore_compression"] = json!("zstd(compression_level=1)");
    meta["index_settings"]["docstore_blocksize"] = json!(64 * 1024);
    fs::write(&meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();

    let (settings_idle, _) = lexical_report(
        temp.path(),
        None,
        &current_policy_hash,
        current_policy_json.clone(),
        false,
    );
    assert_eq!(settings_idle["status"], "unavailable");
    assert_eq!(settings_idle["search_available"], false);
    assert_eq!(settings_idle["reason"], "generation_verification_failed");
    assert_eq!(
        settings_idle["upgrade"]["estimate_source"],
        "active_generation_manifest"
    );
    assert_eq!(settings_idle["upgrade"]["estimated_total_sources"], 1);
    assert_eq!(
        settings_idle["upgrade"]["estimated_total_source_bytes"],
        4096
    );
    assert_eq!(settings_idle["upgrade"]["estimated_total_documents"], 1);
    assert!(settings_idle["upgrade"].get("processed_bytes").is_none());

    let (settings_running, _) = lexical_report(
        temp.path(),
        Some(&running_job),
        &current_policy_hash,
        current_policy_json.clone(),
        true,
    );
    assert_eq!(settings_running["status"], "unavailable");
    assert_eq!(settings_running["search_available"], false);
    assert_eq!(
        settings_running["upgrade"]["estimate_source"],
        "active_generation_manifest"
    );
    assert_eq!(settings_running["upgrade"]["processed_bytes"], 2048);
    assert_eq!(
        settings_running["upgrade"]["estimated_remaining_millis"],
        45_000
    );

    // Unsupported pointer/manifest version cannot read manifest totals, but still
    // exposes lexical.upgrade with estimate_source: "unavailable" + live progress.
    let mut unsupported_pointer = pointer;
    unsupported_pointer["version"] = json!(999);
    fs::write(
        index_root.join("active-generation.json"),
        serde_json::to_vec(&unsupported_pointer).unwrap(),
    )
    .unwrap();
    let (unsupported_running, _) = lexical_report(
        temp.path(),
        Some(&unqualified_job),
        &current_policy_hash,
        current_policy_json,
        true,
    );
    assert_eq!(unsupported_running["status"], "unavailable");
    assert_eq!(unsupported_running["search_available"], false);
    assert_eq!(
        unsupported_running["upgrade"]["estimate_source"],
        "unavailable"
    );
    assert!(unsupported_running["upgrade"]
        .get("estimated_total_sources")
        .is_none());
    assert_eq!(unsupported_running["upgrade"]["processed_bytes"], 512);
    assert_eq!(
        unsupported_running["upgrade"]["estimated_remaining_millis"],
        Value::Null
    );
}

#[test]
fn refresh_report_distinguishes_semantic_catch_up_wait_from_admission_and_running() {
    let daemon = json!({
        "running": true,
        "started_at_ms": 1_000,
        "jobs": {
            "semantic_index": {
                "enabled": true,
                "status": "budget_exhausted",
            }
        }
    });
    let active_semantic = json!({
        "status": "budget_exhausted",
        "core_generation_id": "gen-1",
        "source_generation_ready": false,
        "source_work_remaining": true,
        "last_run_at_ms": 1_200,
        "sources_completed": 3,
        "sources_total": 10,
    });

    for state in ["admission_pending", "queued"] {
        let report = refresh_report_with_semantic(
            Some(&json!({"request_state": state, "published_generation": "gen-1"})),
            Some("gen-1"),
            &daemon,
            Some(&active_semantic),
        );
        assert_eq!(report["status"], "pending");
        assert_eq!(report["reason"], "waiting_for_semantic_catch_up");
    }

    // Actively running Core refresh is NOT waiting for semantic catch-up.
    let running = refresh_report_with_semantic(
        Some(&json!({"request_state": "running", "published_generation": "gen-1"})),
        Some("gen-1"),
        &daemon,
        Some(&active_semantic),
    );
    assert_eq!(running["reason"], "core_refresh_pending");

    // Stale semantic receipt from a previous generation or stopped daemon never overrides reason.
    let wrong_gen = refresh_report_with_semantic(
        Some(&json!({"request_state": "admission_pending", "published_generation": "gen-2"})),
        Some("gen-2"),
        &daemon,
        Some(&active_semantic),
    );
    assert_eq!(wrong_gen["reason"], "core_refresh_pending");

    let stale_run = refresh_report_with_semantic(
        Some(&json!({"request_state": "admission_pending", "published_generation": "gen-1"})),
        Some("gen-1"),
        &daemon,
        Some(&json!({
            "status": "budget_exhausted",
            "core_generation_id": "gen-1",
            "source_generation_ready": false,
            "source_work_remaining": true,
            "last_run_at_ms": 500,
        })),
    );
    assert_eq!(stale_run["reason"], "core_refresh_pending");

    let stopped = refresh_report_with_semantic(
        Some(&json!({"request_state": "admission_pending", "published_generation": "gen-1"})),
        Some("gen-1"),
        &json!({"running": false, "jobs": {"semantic_index": {"enabled": true}}}),
        Some(&active_semantic),
    );
    assert_eq!(stopped["reason"], "core_refresh_pending");

    // Explicit Core refresh reasons (retry_backoff, daemon_deadline) must not
    // be overwritten with waiting_for_semantic_catch_up.
    for explicit_reason in ["retry_backoff", "daemon_deadline"] {
        let report = refresh_report_with_semantic(
            Some(&json!({
                "request_state": "queued",
                "published_generation": "gen-1",
                "reason": explicit_reason,
            })),
            Some("gen-1"),
            &daemon,
            Some(&active_semantic),
        );
        assert_eq!(
            report["reason"], "core_refresh_pending",
            "explicit job reason {explicit_reason} must not be misclassified as waiting_for_semantic_catch_up"
        );
    }
}
