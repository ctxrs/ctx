use std::path::PathBuf;

use ctx_history_source_io::read_metrics::track_source_reads;

use super::*;

struct ClaudeFixture {
    _temp: tempfile::TempDir,
    index: PathBuf,
    transcript: PathBuf,
    session: &'static str,
    registry: SourceBackedProviderRegistry,
}

impl ClaudeFixture {
    fn new(session: &'static str) -> Self {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let projects = temp.path().join("projects");
        let index = temp.path().join("index");
        let transcript = projects.join("project").join(format!("{session}.jsonl"));
        let registry = registry(
            CaptureProvider::Claude,
            "claude_projects_jsonl_tree",
            &projects,
        );
        Self {
            _temp: temp,
            index,
            transcript,
            session,
            registry,
        }
    }

    fn msg(&self, role: &str, id: &str, body: &str) -> Value {
        claude_message(role, id, self.session, body)
    }

    fn append(&self, role: &str, id: &str, body: &str) {
        append_transcript(&self.transcript, &self.msg(role, id, body));
    }

    fn cold_ok(&self) {
        let receipt =
            refresh_source_backed_generation(&self.index, &self.registry, writer_options())
                .unwrap();
        assert!(receipt.failed_routes.is_empty());
    }

    /// Ordinary maintenance refresh (daemon `Refresh`, `ctx import --incremental`),
    /// the only demand that admits append-only trust.
    fn incremental(&self) -> crate::SourceBackedRefreshReceipt {
        let route = self
            .registry
            .routes()
            .next()
            .and_then(|r| r.route_identity.clone())
            .unwrap();
        crate::SourceBackedRefreshExecutor::new(self.registry.clone(), writer_options())
            .refresh_physical_scope_with_detailed_progress_generation_state_reconciliation_and_worksets(
                &self.index,
                crate::SourceBackedRefreshScope::All,
                crate::SourceBackedRefreshScope::All,
                crate::SourceBackedReconciliationDemand::Incremental,
                std::collections::BTreeMap::from([(
                    route,
                    std::collections::BTreeSet::from([self.transcript.clone()]),
                )]),
                |_| Ok(()),
                |_| ctx_history_index::GenerationStateEnvelope::new("ctx.test.empty.v1", Vec::new()),
            )
            .unwrap()
    }

    fn incremental_ok(&self) {
        let r = self.incremental();
        assert!(r.failed_routes.is_empty() && r.logical_source_failures.is_empty());
    }

    fn incremental_reads(&self) -> u64 {
        let reads = track_source_reads(&self.transcript);
        self.incremental_ok();
        reads.bytes()
    }

    fn file_len(&self) -> u64 {
        fs::metadata(&self.transcript).unwrap().len()
    }

    fn certified_bytes(&self) -> u64 {
        certified_prefix_bytes(&self.index, CaptureProvider::Claude)
    }

    fn records(&self) -> Vec<CoreRecord> {
        indexed_records(&self.index, CaptureProvider::Claude, self.session)
    }
}

#[test]
#[cfg(unix)]
fn large_live_claude_transcript_reads_only_new_suffix_on_append() {
    let f = ClaudeFixture::new("large-live-claude-session");
    let padding = "padding ".repeat(256);
    let rows: Vec<_> = (0..4_000)
        .map(|i| {
            f.msg(
                if i % 2 == 0 { "user" } else { "assistant" },
                &format!("prefix-event-{i}"),
                &format!("prefix body {i} {padding}"),
            )
        })
        .collect();
    write_transcript(&f.transcript, &rows);
    let prefix_bytes = f.file_len();
    assert!(prefix_bytes > 8 * 1024 * 1024);
    f.cold_ok();

    for cycle in 0..3 {
        f.append(
            "assistant",
            &format!("live-append-{cycle}"),
            "liveappendmarker",
        );
        let read = f.incremental_reads();
        eprintln!("cycle {cycle}: read {read} bytes of {prefix_bytes}-byte prefix");
        assert!(
            read < 1024 * 1024,
            "append cycle {cycle} reread {read} bytes of a {prefix_bytes}-byte transcript"
        );
        assert_eq!(f.certified_bytes(), f.file_len());
    }
    let verified = VerifiedIndex::open_pinned(&f.index).unwrap();
    assert_eq!(lexical_match_count(&verified, "liveappendmarker"), 3);
}

#[test]
fn direct_claude_append_repeating_certified_identity_replaces_from_the_beginning() {
    let f = ClaudeFixture::new("direct-duplicate-claude-session");
    let kept = format!("kept prefix observation {}", "padding ".repeat(16_384));
    write_transcript(
        &f.transcript,
        &[
            f.msg("user", "lead-event", "lead observation"),
            f.msg("user", "kept-event", &kept),
            f.msg("user", "repeated-event", "stale prefix observation"),
        ],
    );
    f.cold_ok();
    let cold_records = f.records();
    assert_literal_bodies(
        &cold_records,
        &["lead observation", &kept, "stale prefix observation"],
    );

    f.append("assistant", "suffix-event", "new suffix observation");
    assert!(f.incremental_reads() < f.file_len() / 2);
    assert_literal_bodies(
        &f.records(),
        &[
            "lead observation",
            &kept,
            "stale prefix observation",
            "new suffix observation",
        ],
    );

    f.append("user", "repeated-event", "fresh suffix observation");
    f.incremental_ok();
    let replaced = f.records();
    assert_literal_bodies(
        &replaced,
        &[
            "lead observation",
            &kept,
            "new suffix observation",
            "fresh suffix observation",
        ],
    );
    assert_eq!(replaced[0].event_id, cold_records[0].event_id);
    assert_eq!(replaced[3].event_id, cold_records[2].event_id);
    assert_eq!(f.certified_bytes(), f.file_len());

    f.append("assistant", "after-event", "after replacement");
    assert!(f.incremental_reads() < f.file_len() / 2);
    assert_literal_bodies(
        &f.records(),
        &[
            "lead observation",
            &kept,
            "new suffix observation",
            "fresh suffix observation",
            "after replacement",
        ],
    );
}

#[test]
fn direct_claude_append_with_incompatible_repeated_kind_quarantines_the_source() {
    let f = ClaudeFixture::new("direct-incompatible-claude-session");
    write_transcript(
        &f.transcript,
        &[f.msg("user", "retained-event", "retained before failure")],
    );
    f.cold_ok();
    let before = f.records();

    f.append("summary", "retained-event", "must never publish partially");
    let quarantined = f.incremental();
    assert!(quarantined.failed_routes.is_empty());
    let [failure] = quarantined.logical_source_failures.failures() else {
        panic!("one Claude source failure expected");
    };
    assert!(failure.carried_forward);
    assert!(failure
        .detail
        .contains("repeats a stable event identity with incompatible event kinds"));
    assert_eq!(f.records(), before);
}

#[test]
#[cfg(unix)]
fn direct_claude_append_authenticates_partial_tail_and_rescans_on_in_place_rewrite() {
    use std::io::{Seek, SeekFrom};

    let f = ClaudeFixture::new("direct-partial-tail-claude-session");
    let kept = format!("kept prefix observation {}", "padding ".repeat(16_384));
    let lead = f.msg("user", "lead-event", "prefix-before-rewrite");
    write_transcript(
        &f.transcript,
        &[lead.clone(), f.msg("user", "kept-event", &kept)],
    );
    let prefix_len = f.file_len();
    assert!(prefix_len > 128 * 1024);

    let append_bytes = |bytes: &[u8]| {
        OpenOptions::new()
            .append(true)
            .open(&f.transcript)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    };

    let honest = format!(
        "{}\n",
        f.msg("assistant", "honest-tail", "completed honestly")
    );
    let split = honest.len() / 2;
    append_bytes(&honest.as_bytes()[..split]);
    f.cold_ok();
    assert_eq!(f.certified_bytes(), prefix_len);

    append_bytes(&honest.as_bytes()[split..]);
    assert!(f.incremental_reads() < prefix_len / 2);

    let tail_start = f.file_len();
    let orig_tail = f.msg("assistant", "tail-2", "original tail").to_string();
    append_bytes(&orig_tail.as_bytes()[..orig_tail.len() / 2]);
    f.incremental_ok();
    assert_eq!(f.certified_bytes(), tail_start);

    let rewritten = format!(
        "{}\n",
        f.msg("assistant", "tail-2", "rewritten tail past eof")
    );
    let mutated_lead = f
        .msg("user", "lead-event", "prefix-after--rewrite")
        .to_string();
    assert_eq!(mutated_lead.len(), lead.to_string().len());
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&f.transcript)
        .unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(mutated_lead.as_bytes()).unwrap();
    file.seek(SeekFrom::Start(tail_start)).unwrap();
    file.write_all(rewritten.as_bytes()).unwrap();
    file.flush().unwrap();
    drop(file);

    let final_len = f.file_len();
    assert!(f.incremental_reads() >= final_len);
    assert_eq!(f.certified_bytes(), final_len);
    assert_literal_bodies(
        &f.records(),
        &[
            "prefix-after--rewrite",
            &kept,
            "completed honestly",
            "rewritten tail past eof",
        ],
    );
}

#[test]
#[cfg(unix)]
fn stored_v2_claude_checkpoint_triggers_one_replacement_then_resumes_with_v1() {
    use ctx_history_core::{SourceFrontier, TypedKey};

    let f = ClaudeFixture::new("downgraded-v2-claude-session");
    let kept = format!("kept prefix {}", "padding ".repeat(16_384));
    write_transcript(
        &f.transcript,
        &[f.msg("user", "e0", "lead"), f.msg("user", "e1", &kept)],
    );
    f.cold_ok();

    let read_cp = || -> Value {
        let verified = VerifiedIndex::open_pinned(&f.index).unwrap();
        let TypedKey::Utf8(raw) = verified.try_manifest().unwrap().sources[0]
            .frontier()
            .unwrap()
            .checkpoint()
        else {
            panic!("expected UTF-8 family checkpoint");
        };
        serde_json::from_str::<Value>(raw).unwrap()["provider_checkpoint"].clone()
    };
    let v1 = serde_json::to_value(TypedKey::utf8("claude.append-checkpoint.v1").unwrap()).unwrap();
    let v2 = serde_json::to_value(TypedKey::utf8("claude.append-checkpoint.v2").unwrap()).unwrap();
    assert_eq!(read_cp(), v1);

    let records = f.records();
    let verified = VerifiedIndex::open_pinned(&f.index).unwrap();
    let cur = verified.try_manifest().unwrap().sources[0].clone();
    let routes = verified.try_manifest().unwrap().source_routes().to_vec();
    let frontier = cur.frontier().unwrap();
    let TypedKey::Utf8(raw) = frontier.checkpoint() else {
        panic!("expected UTF-8 checkpoint");
    };
    let mut family: Value = serde_json::from_str(raw).unwrap();
    family["provider_checkpoint"] = v2.clone();
    let seeded_frontier = SourceFrontier::new(
        frontier.checkpoint_kind(),
        TypedKey::Utf8(serde_json::to_string(&family).unwrap()),
        frontier.certified_prefix_bytes(),
        *frontier.certified_prefix_digest(),
    )
    .unwrap();
    let seeded_cert = CertifiedSource::certify_with_frontier(
        cur.observation().clone(),
        cur.observation().clone(),
        cur.parser_revision(),
        *cur.content_digest(),
        cur.counts(),
        Some(seeded_frontier),
    )
    .unwrap();
    drop(verified);
    let mut writer = GenerationWriter::open(&f.index, writer_options())
        .unwrap()
        .into_writer()
        .unwrap();
    writer.set_present_source_routes(routes).unwrap();
    writer
        .begin_source(cur.observation().source().clone())
        .unwrap();
    for record in records {
        writer.add_core_record(record).unwrap();
    }
    writer.certify_source(seeded_cert).unwrap();
    writer.commit(|_| true).unwrap();
    assert_eq!(read_cp(), v2);

    // Refresh after append degrades to one full replacement scan and rewrites v1.
    f.append("assistant", "e2", "after downgrade");
    assert!(f.incremental_reads() >= f.file_len());
    assert_eq!(read_cp(), v1);

    // Subsequent append resumes on the fast direct-append path with v1.
    f.append("assistant", "e3", "direct again");
    assert!(f.incremental_reads() < f.file_len() / 2);
    assert_literal_bodies(
        &f.records(),
        &["lead", &kept, "after downgrade", "direct again"],
    );
}

#[path = "claude_queue.rs"]
mod claude_queue;
