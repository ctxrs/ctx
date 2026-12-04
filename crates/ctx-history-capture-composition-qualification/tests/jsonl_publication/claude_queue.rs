use super::*;

fn queue(operation: &str, body: Option<&str>) -> Value {
    let mut row = json!({
        "type": "queue-operation",
        "operation": operation,
        "timestamp": "2026-01-01T10:00:00Z",
    });
    if let Some(body) = body {
        row["content"] = json!(body);
    }
    row
}

#[test]
fn claude_queue_reconciles_delivery_without_losing_repeated_submissions() {
    let f = ClaudeFixture::new("example-queue-session");
    let mut machine = queue("enqueue", Some("internal marker"));
    machine["role"] = json!("assistant");
    let mut batch = f.msg("user", "batch", "");
    batch["message"]["content"] = json!([
        {"type": "text", "text": "first batch prompt"},
        {"type": "text", "text": "second batch prompt"},
    ]);
    write_transcript(
        &f.transcript,
        &[
            queue("enqueue", Some("repeat prompt")),
            queue("dequeue", None),
            f.msg("user", "delivered", "repeat prompt"),
            queue("enqueue", Some("repeat prompt")),
            queue("dequeue", None),
            f.msg("assistant", "answer", "example answer"),
            f.msg("user", "submitted-again", "repeat prompt"),
            queue("enqueue", Some("first batch prompt")),
            queue("enqueue", Some("second batch prompt")),
            queue("dequeue", None),
            queue("dequeue", None),
            batch,
            queue("enqueue", Some("canceled prompt")),
            queue("remove", Some("canceled prompt")),
            queue(
                "enqueue",
                Some("<task-notification>internal task</task-notification>"),
            ),
            queue("dequeue", None),
            machine,
            queue("dequeue", None),
            queue("other", Some("unknown operation")),
            f.msg("system", "normal-system", "existing system notice"),
            queue("enqueue", Some("interrupted prompt")),
            queue("enqueue", Some("interrupted prompt")),
        ],
    );
    f.cold_ok();

    let records = f.records();
    assert_literal_bodies(
        &records,
        &[
            "repeat prompt",
            "repeat prompt",
            "example answer",
            "repeat prompt",
            "first batch prompt\nsecond batch prompt",
            "canceled prompt",
            "existing system notice",
            "interrupted prompt",
            "interrupted prompt",
        ],
    );
    assert_eq!(records[0].event_type, "message");
    assert_eq!(records[3].event_type, "message");
    for index in [1, 5, 7, 8] {
        let row = &records[index];
        assert_eq!(row.event_type, "notice");
        assert_eq!(row.role, None);
        assert_eq!(row.occurred_at_unix_ms, Some(1_767_261_600_000));
        let entry = &row.content.structured_content.as_ref().unwrap()["entry"];
        assert_eq!(entry["operation"], "enqueue");
        assert_eq!(entry["cancellation_observed"], index == 5);
    }
    assert_ne!(records[7].event_id, records[8].event_id);
}

#[test]
fn claude_queue_replaces_a_late_delivery_and_replays_with_stable_identity() {
    let f = ClaudeFixture::new("example-late-delivery");
    // The admission probe independently reads the first physical record.
    let kept = format!("example prefix {}", "padding ".repeat(65_536));
    write_transcript(
        &f.transcript,
        &[
            f.msg("user", "lead", "example first prompt"),
            f.msg("assistant", "padded", &kept),
            queue("enqueue", Some("late delivery marker")),
            queue("dequeue", None),
        ],
    );
    f.cold_ok();
    let pending = f.records();
    assert_literal_bodies(
        &pending,
        &["example first prompt", &kept, "late delivery marker"],
    );
    assert_eq!(pending[2].event_type, "notice");

    f.append("user", "delivered-late", "late delivery marker");
    f.incremental_ok();
    let delivered = f.records();
    assert_literal_bodies(
        &delivered,
        &["example first prompt", &kept, "late delivery marker"],
    );
    assert_eq!(&delivered[..2], &pending[..2]);
    assert_eq!(delivered[2].event_type, "message");
    assert_ne!(delivered[2].event_id, pending[2].event_id);

    f.append("assistant", "after-late-delivery", "example continuation");
    let bytes = f.incremental_reads();
    assert!(
        bytes < f.file_len() / 2,
        "read {bytes} bytes of a {}-byte file",
        f.file_len()
    );
    let incremental = f.records();
    f.incremental_ok();
    assert_eq!(f.records(), incremental);

    let replay_index = f.index.with_file_name("replay");
    let replay =
        refresh_source_backed_generation(&replay_index, &f.registry, writer_options()).unwrap();
    assert!(replay.failed_routes.is_empty());
    assert_eq!(
        indexed_records(&replay_index, CaptureProvider::Claude, f.session),
        incremental
    );
}

#[test]
fn claude_queue_preserves_explicit_human_literal_control_tags() {
    let f = ClaudeFixture::new("example-literal-queue");
    let literal = "<system-reminder>example literal text</system-reminder>";
    let with_origin = |mut entry: Value, kind: &str, is_meta: bool| {
        entry["origin"] = json!({"kind": kind});
        entry["isMeta"] = json!(is_meta);
        entry
    };
    let human_enqueue = || with_origin(queue("enqueue", Some(literal)), "human", false);
    write_transcript(
        &f.transcript,
        &[
            f.msg("user", "first", "example first prompt"),
            queue("enqueue", Some(literal)),
            queue("dequeue", None),
            with_origin(
                queue("enqueue", Some("example machine text")),
                "agent",
                false,
            ),
            queue("dequeue", None),
            with_origin(
                queue("enqueue", Some("example unknown text")),
                "unknown",
                false,
            ),
            queue("dequeue", None),
            with_origin(queue("enqueue", Some(literal)), "human", true),
            queue("dequeue", None),
            human_enqueue(),
            queue("dequeue", None),
        ],
    );
    f.cold_ok();
    let pending = f.records();
    assert_literal_bodies(&pending, &["example first prompt", literal]);
    assert_eq!(pending[1].event_type, "notice");

    append_transcript(
        &f.transcript,
        &with_origin(f.msg("user", "delivered", literal), "human", false),
    );
    append_transcript(&f.transcript, &human_enqueue());
    append_transcript(&f.transcript, &human_enqueue());
    f.incremental_ok();

    let records = f.records();
    assert_literal_bodies(
        &records,
        &["example first prompt", literal, literal, literal],
    );
    assert_eq!(records[1].event_type, "message");
    assert_ne!(records[1].event_id, pending[1].event_id);
    assert_eq!(records[2].event_type, "notice");
    assert_eq!(records[3].event_type, "notice");
    assert_ne!(records[2].event_id, records[3].event_id);
    f.incremental_ok();
    assert_eq!(f.records(), records);

    let replay_index = f.index.with_file_name("replay");
    let receipt =
        refresh_source_backed_generation(&replay_index, &f.registry, writer_options()).unwrap();
    assert!(receipt.failed_routes.is_empty());
    assert_eq!(
        indexed_records(&replay_index, CaptureProvider::Claude, f.session),
        records
    );
}

#[test]
fn claude_queue_matches_identical_deliveries_fifo_and_retains_excess() {
    let delivered = ClaudeFixture::new("example-identical-deliveries");
    write_transcript(
        &delivered.transcript,
        &[
            queue("enqueue", Some("same prompt")),
            queue("enqueue", Some("same prompt")),
            queue("dequeue", None),
            queue("dequeue", None),
            delivered.msg("user", "first-delivery", "same prompt"),
            delivered.msg("user", "second-delivery", "same prompt"),
        ],
    );
    delivered.cold_ok();
    let records = delivered.records();
    assert_literal_bodies(&records, &["same prompt", "same prompt"]);
    assert!(records.iter().all(|record| record.event_type == "message"));

    let one_delivery = ClaudeFixture::new("example-identical-excess");
    write_transcript(
        &one_delivery.transcript,
        &[
            queue("enqueue", Some("same prompt")),
            queue("enqueue", Some("same prompt")),
            queue("dequeue", None),
            queue("dequeue", None),
            one_delivery.msg("user", "only-delivery", "same prompt"),
        ],
    );
    one_delivery.cold_ok();
    let records = one_delivery.records();
    assert_literal_bodies(&records, &["same prompt", "same prompt"]);
    assert_eq!(records[0].event_type, "notice");
    assert_eq!(records[1].event_type, "message");
}
