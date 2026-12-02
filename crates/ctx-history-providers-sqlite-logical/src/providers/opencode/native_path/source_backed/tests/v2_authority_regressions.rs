use super::*;
use ctx_history_capture_runtime::SourceBackedRecordRejectionClass;
use ctx_history_core::{
    derive_event_id, EventIdentityInput, NativeItemKey, ScannedSourceCounts, SourceObservation,
};

fn create_v2_schema_with_empty_v1(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        r#"create table session (
             id text primary key,
             time_created integer not null,
             time_updated integer not null
         );
         create table message (
             id text primary key,
             session_id text not null,
             time_created integer not null,
             time_updated integer not null,
             data text not null
         );
         create table part (
             id text primary key,
             message_id text not null,
             session_id text not null,
             time_created integer not null,
             time_updated integer not null,
             data text not null
         );
         create table session_v2 (
             id text primary key,
             parent_id text,
             directory text,
             agent text,
             time_created integer not null,
             time_updated integer not null
         );
         create table session_message (
             id text primary key,
             session_id text not null,
             type text not null,
             seq integer not null,
             time_created integer not null,
             time_updated integer not null,
             data text not null
         );
         create table session_part (
             message_id text not null,
             session_id text not null,
             ordinal integer not null,
             type text not null,
             call_id text,
             time_created integer not null,
             time_updated integer not null,
             data text not null,
             primary key (message_id, ordinal)
         );"#,
    )
    .unwrap();
    conn
}

fn make_certified_source(
    family: OpenCodeNativeSchemaFamily,
    retained_records: u64,
    parser_revision: &str,
) -> CertifiedSource {
    let dialect = &crate::provider::providers::opencode::OPENCODE_SQLITE_DIALECT;
    let source = source_key_scoped(dialect, family, SourceAnchorScope::Unqualified).unwrap();
    let observation = SourceObservation::new(source, "sqlite-logical-snapshot", vec![1]).unwrap();
    let counts = ScannedSourceCounts {
        complete_records: retained_records,
        retained_records,
        indexed_documents: retained_records,
        rejected_records: 0,
        ignored_records: 0,
        certified_bytes: retained_records * 64,
    };
    CertifiedSource::certify(
        observation.clone(),
        observation,
        parser_revision,
        [7_u8; 32],
        counts,
    )
    .unwrap()
}

fn scan_with_base(
    database: &Path,
    base_sources: &[CertifiedSource],
) -> (
    OpenCodeLogicalObservation,
    OpenCodeSourceBackedScan,
    Vec<CoreRecord>,
    Vec<SourceBackedRecordRejectionDraft>,
) {
    let dialect = &crate::provider::providers::opencode::OPENCODE_SQLITE_DIALECT;
    let data = tempfile::tempdir().unwrap();
    let authorized = open_root_authorized_snapshot_retained(data.path(), database).unwrap();
    let observation = observe_logical_source_with_progress_scoped(
        &authorized.sqlite_snapshot,
        dialect,
        SourceAnchorScope::Unqualified,
        base_sources,
        &mut |_| Ok(()),
    )
    .unwrap();
    let mut records = Vec::new();
    let mut rejections = Vec::new();
    let scan = scan_pinned_source(
        database,
        dialect,
        &observation,
        authorized.sqlite_snapshot,
        &mut |output| {
            match output {
                OpenCodeScanOutput::Document(record) => records.push(record),
                OpenCodeScanOutput::Rejection(rejection) => rejections.push(rejection),
                _ => {}
            }
            Ok(())
        },
    )
    .unwrap();
    (observation, scan, records, rejections)
}

fn scan_full_and_bounded(
    database: &Path,
) -> (
    OpenCodeSourceBackedScan,
    Vec<CoreRecord>,
    Vec<SourceBackedRecordRejectionDraft>,
) {
    let dialect = &crate::provider::providers::opencode::OPENCODE_SQLITE_DIALECT;
    let data = tempfile::tempdir().unwrap();
    let retained = retain_root_authorized_source(data.path(), database).unwrap();
    let full = retained
        .sqlite_authority
        .open_stable_snapshot(&retained.database_leaf)
        .unwrap();
    let bounded = open_root_authorized_snapshot_retained(data.path(), database)
        .unwrap()
        .sqlite_snapshot;
    let capture = |snapshot: SqliteSourceReadSnapshot| {
        let observation = observe_logical_source(&snapshot, dialect).unwrap();
        let mut records = Vec::new();
        let mut rejections = Vec::new();
        let scan = scan_pinned_source(database, dialect, &observation, snapshot, &mut |output| {
            match output {
                OpenCodeScanOutput::Document(record) => records.push(record),
                OpenCodeScanOutput::Rejection(rejection) => rejections.push(rejection),
                _ => {}
            }
            Ok(())
        })
        .unwrap();
        (scan, records, rejections)
    };
    let (full_scan, full_records, full_rejections) = capture(full);
    let (bounded_scan, bounded_records, bounded_rejections) = capture(bounded);
    assert_eq!(bounded_scan.certificate, full_scan.certificate);
    assert_eq!(bounded_records, full_records);
    assert_eq!(
        bounded_rejections
            .iter()
            .map(|r| (r.line_number, r.class, r.detail.as_str()))
            .collect::<Vec<_>>(),
        full_rejections
            .iter()
            .map(|r| (r.line_number, r.class, r.detail.as_str()))
            .collect::<Vec<_>>()
    );
    (bounded_scan, bounded_records, bounded_rejections)
}

#[test]
fn empty_v1_tables_with_populated_v2_and_no_kv_imports_all_v2_history() {
    let temp = crate::test_support_paths::tempdir().unwrap();
    let database = temp.path().join("embedder-v2.db");
    let conn = create_v2_schema_with_empty_v1(&database);
    conn.execute_batch(
        r#"insert into session_v2 values ('v2-session', null, '/repo', 'build', 100, 200);
           insert into session_message values
             ('v2-user', 'v2-session', 'user', 0, 100, 100,
              '{"text":"v2 without kv marker","time":{"created":100}}'),
             ('v2-assistant', 'v2-session', 'assistant', 1, 200, 200,
              '{"content":[],"time":{"created":200}}');
           insert into session_part values
             ('v2-assistant', 'v2-session', 0, 'text', null, 200, 200,
              '{"type":"text","text":"v2 assistant reply"}');"#,
    )
    .unwrap();
    let schema = OpenCodeNativeSchema::probe(
        &conn,
        &crate::provider::providers::opencode::OPENCODE_SQLITE_DIALECT,
    )
    .unwrap();
    assert_eq!(schema.family, OpenCodeNativeSchemaFamily::SessionMessageSeq);
    assert_eq!(schema.session_table, "session_v2");
    drop(conn);

    let (scan, records, rejections) = scan_full_and_bounded(&database);
    assert!(rejections.is_empty(), "{rejections:?}");
    assert_eq!(scan.certificate.counts().retained_records, 2);
    assert_eq!(
        records
            .iter()
            .map(|record| record.content.meaningful_text())
            .collect::<Vec<_>>(),
        ["v2 without kv marker", "v2 assistant reply"]
    );
}

#[test]
fn empty_v1_tables_with_populated_synthesized_seq_selects_session_v2() {
    let temp = crate::test_support_paths::tempdir().unwrap();
    let database = temp.path().join("synthesized-v2.db");
    let conn = create_v2_schema_with_empty_v1(&database);
    conn.execute_batch(
        r#"alter table session_message drop column seq;
           insert into session_v2 values ('v2-session', null, '/repo', 'build', 100, 100);
           insert into session_message values
             ('v2-user', 'v2-session', 'user', 100, 100,
              '{"text":"synthesized seq v2","time":{"created":100}}');"#,
    )
    .unwrap();
    let schema = OpenCodeNativeSchema::probe(
        &conn,
        &crate::provider::providers::opencode::OPENCODE_SQLITE_DIALECT,
    )
    .unwrap();
    assert_eq!(
        schema.family,
        OpenCodeNativeSchemaFamily::SessionMessageSynthesizedSeq
    );
    assert_eq!(schema.session_table, "session_v2");
    drop(conn);

    let (_, records, rejections) = scan_full_and_bounded(&database);
    assert!(rejections.is_empty(), "{rejections:?}");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].content.meaningful_text(), "synthesized seq v2");
}

#[test]
fn empty_v1_tables_with_populated_session_entry_and_no_kv_selects_session_entry() {
    let temp = crate::test_support_paths::tempdir().unwrap();
    let database = temp.path().join("session-entry-no-kv.db");
    let conn = Connection::open(&database).unwrap();
    create_minimal_session_table(&conn);
    create_message_part_tables(&conn);
    conn.execute_batch(
        r#"create table session_entry (
             id text primary key,
             session_id text not null,
             type text not null,
             time_created integer not null,
             time_updated integer not null,
             data text not null
         );
         insert into session values ('entry-session', 10, 10);
         insert into session_entry values
           ('entry-1', 'entry-session', 'user', 10, 10,
            '{"text":"populated entry without kv","time":{"created":10}}');"#,
    )
    .unwrap();
    let schema = OpenCodeNativeSchema::probe(
        &conn,
        &crate::provider::providers::opencode::OPENCODE_SQLITE_DIALECT,
    )
    .unwrap();
    assert_eq!(schema.family, OpenCodeNativeSchemaFamily::SessionEntry);
    drop(conn);

    let (_, records, rejections) = scan_full_and_bounded(&database);
    assert!(rejections.is_empty(), "{rejections:?}");
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].content.meaningful_text(),
        "populated entry without kv"
    );

    // Non-SessionMessageSeq families must not be overridden by a populated base of another family.
    let unrelated_base = make_certified_source(
        OpenCodeNativeSchemaFamily::MessagePart,
        5,
        "opencode-family-source-backed-v15-canonical-parent-order",
    );
    let (obs, _, _, _) = scan_with_base(&database, &[unrelated_base]);
    assert_eq!(
        obs.source.schema_variant(),
        "opencode-family-session_entry-v1"
    );
}

#[test]
fn zero_row_opencode2_and_118_schemas_pick_stable_authorities_without_kv() {
    let dialect = &crate::provider::providers::opencode::OPENCODE_SQLITE_DIALECT;
    let temp = crate::test_support_paths::tempdir().unwrap();

    // 0-row OpenCode 2.x DB (empty legacy tables + session_v2, no kv)
    let v2_path = temp.path().join("zero-row-v2.db");
    let v2_conn = create_v2_schema_with_empty_v1(&v2_path);
    let before_kv = OpenCodeNativeSchema::probe(&v2_conn, dialect).unwrap();
    assert_eq!(
        before_kv.family,
        OpenCodeNativeSchemaFamily::SessionMessageSeq
    );
    assert_eq!(before_kv.session_table, "session_v2");
    let before_source =
        identity::source_key_for_schema(dialect, &before_kv, SourceAnchorScope::Unqualified)
            .unwrap();
    v2_conn
        .execute_batch(
            r#"create table kv (
                 key text primary key,
                 value text not null,
                 time_created integer not null,
                 time_updated integer not null
             );
             insert into kv values ('migration.v1-v2', '{"phase":"completed"}', 1, 1);"#,
        )
        .unwrap();
    let after_kv = OpenCodeNativeSchema::probe(&v2_conn, dialect).unwrap();
    assert_eq!(
        after_kv.family,
        OpenCodeNativeSchemaFamily::SessionMessageSeq
    );
    assert_eq!(after_kv.session_table, "session_v2");
    let after_source =
        identity::source_key_for_schema(dialect, &after_kv, SourceAnchorScope::Unqualified)
            .unwrap();
    assert!(before_source.exact_descriptor_eq(&after_source));

    // 0-row OpenCode 1.18/1.19 DB (empty message/part/session_message, no session_v2)
    let v1_conn = Connection::open_in_memory().unwrap();
    create_minimal_session_table(&v1_conn);
    create_message_part_tables(&v1_conn);
    create_session_message_table(&v1_conn);
    let v1_schema = OpenCodeNativeSchema::probe(&v1_conn, dialect).unwrap();
    assert_eq!(v1_schema.family, OpenCodeNativeSchemaFamily::MessagePart);
    assert_eq!(v1_schema.session_table, "session");
}

#[test]
fn v250_indexed_migrated_db_preserves_exact_event_ids_with_zero_churn() {
    let dialect = &crate::provider::providers::opencode::OPENCODE_SQLITE_DIALECT;
    let temp = crate::test_support_paths::tempdir().unwrap();
    let database = temp.path().join("v250-migrated.db");
    let conn = write_current_schema(
        &database,
        temp.path(),
        &json!({"type": "text", "text": "legacy v1 text"}),
    );
    conn.execute_batch(
        r#"create table session_v2 (
             id text primary key,
             parent_id text,
             directory text,
             agent text,
             time_created integer not null,
             time_updated integer not null
         );
         insert into session_v2
             select id, parent_id, directory, agent, time_created, time_updated from session;
         create table kv (
             key text primary key,
             value text not null,
             time_created integer not null,
             time_updated integer not null
         );
         insert into kv values ('migration.v1-v2', '{"phase":"completed"}', 1, 1);
         insert into session_message values
           ('v2-msg-1', 'current-session', 'user', 0, 1782259200000, 1782259200000,
            '{"text":"migrated turn","time":{"created":1782259200000}}');"#,
    )
    .unwrap();
    drop(conn);

    // Prior v2.5.0 index already indexed this migrated DB under session_message_seq-v1.
    let v250_base = make_certified_source(
        OpenCodeNativeSchemaFamily::SessionMessageSeq,
        1,
        "opencode-family-source-backed-v15-canonical-parent-order",
    );
    let (observation, _, records, rejections) = scan_with_base(&database, &[v250_base]);
    assert!(rejections.is_empty(), "{rejections:?}");
    assert_eq!(
        observation.source.schema_variant(),
        "opencode-family-session_message_seq-v1"
    );
    assert!(!observation.schema.preserve_legacy_session_identity);
    let [record] = records.as_slice() else {
        panic!("expected one migrated record");
    };
    let expected_source = source_key_scoped(
        dialect,
        OpenCodeNativeSchemaFamily::SessionMessageSeq,
        SourceAnchorScope::Unqualified,
    )
    .unwrap();
    let expected_session = session_id(&expected_source, "current-session").unwrap();
    let native_key = NativeItemKey::native_id(
        "opencode-native-message-id-v1",
        TypedKey::utf8("v2-msg-1").unwrap(),
    )
    .unwrap();
    let expected_event_id = derive_event_id(EventIdentityInput {
        source: &expected_source,
        session_id: expected_session,
        logical_item_kind: LOGICAL_EVENT_KIND,
        native_item_key: &native_key,
        subrecord_selector: None,
    })
    .unwrap();
    assert!(record.source.exact_descriptor_eq(&expected_source));
    assert_eq!(record.session_id, expected_session);
    assert_eq!(record.event_id, expected_event_id);

    // Also verify pre-upgrade message_part-v1 base preserves message_part-v1 session ID
    // and emits opencode-native-message-id-v1 (not -v2) event IDs.
    let v1_base = make_certified_source(
        OpenCodeNativeSchemaFamily::MessagePart,
        1,
        "opencode-family-source-backed-v15-canonical-parent-order",
    );
    let (legacy_obs, _, legacy_records, legacy_rejections) = scan_with_base(&database, &[v1_base]);
    assert!(legacy_rejections.is_empty(), "{legacy_rejections:?}");
    assert_eq!(
        legacy_obs.source.schema_variant(),
        "opencode-family-message_part-v1"
    );
    assert!(legacy_obs.schema.preserve_legacy_session_identity);
    let legacy_source = source_key_scoped(
        dialect,
        OpenCodeNativeSchemaFamily::MessagePart,
        SourceAnchorScope::Unqualified,
    )
    .unwrap();
    let legacy_session = session_id(&legacy_source, "current-session").unwrap();
    let legacy_event_id = derive_event_id(EventIdentityInput {
        source: &legacy_source,
        session_id: legacy_session,
        logical_item_kind: LOGICAL_EVENT_KIND,
        native_item_key: &native_key,
        subrecord_selector: None,
    })
    .unwrap();
    assert_eq!(legacy_records[0].session_id, legacy_session);
    assert_eq!(legacy_records[0].event_id, legacy_event_id);
}

#[test]
fn empty_message_part_base_does_not_pin_fresh_v2_database() {
    let temp = crate::test_support_paths::tempdir().unwrap();
    let database = temp.path().join("fresh-v2-empty-base.db");
    let conn = create_v2_schema_with_empty_v1(&database);
    conn.execute_batch(
        r#"create table kv (
             key text primary key,
             value text not null,
             time_created integer not null,
             time_updated integer not null
         );
         insert into kv values ('migration.v1-v2', '{"phase":"completed"}', 1, 1);
         insert into session_v2 values ('fresh-session', null, '/repo', 'build', 100, 100);
         insert into session_message values
           ('fresh-msg', 'fresh-session', 'user', 0, 100, 100,
            '{"text":"fresh v2 turn","time":{"created":100}}');"#,
    )
    .unwrap();
    drop(conn);

    let empty_base = make_certified_source(
        OpenCodeNativeSchemaFamily::MessagePart,
        0,
        "opencode-family-source-backed-v15-canonical-parent-order",
    );
    let (observation, _, records, rejections) = scan_with_base(&database, &[empty_base]);
    assert!(rejections.is_empty(), "{rejections:?}");
    assert_eq!(
        observation.source.schema_variant(),
        "opencode-family-session_message_seq-v1"
    );
    assert!(!observation.schema.preserve_legacy_session_identity);
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].source.schema_variant(),
        "opencode-family-session_message_seq-v1"
    );
}

#[test]
fn migrated_db_with_populated_message_and_zero_parts_preserves_legacy_identity() {
    let dialect = &crate::provider::providers::opencode::OPENCODE_SQLITE_DIALECT;
    let temp = crate::test_support_paths::tempdir().unwrap();
    let database = temp.path().join("message-only-migrated.db");
    let conn = create_v2_schema_with_empty_v1(&database);
    conn.execute_batch(
        r#"create table kv (
             key text primary key,
             value text not null,
             time_created integer not null,
             time_updated integer not null
         );
         insert into kv values ('migration.v1-v2', '{"phase":"completed"}', 1, 1);
         insert into session values ('ses-1', 10, 10);
         insert into message values ('msg-1', 'ses-1', 10, 10, '{"role":"user"}');
         insert into session_v2 values ('ses-1', null, '/repo', 'build', 10, 10);
         insert into session_message values
           ('msg-1', 'ses-1', 'user', 0, 10, 10, '{"text":"migrated","time":{"created":10}}');"#,
    )
    .unwrap();
    let schema = OpenCodeNativeSchema::probe(&conn, dialect).unwrap();
    assert_eq!(schema.family, OpenCodeNativeSchemaFamily::SessionMessageSeq);
    assert!(schema.preserve_legacy_session_identity);
    let source =
        identity::source_key_for_schema(dialect, &schema, SourceAnchorScope::Unqualified).unwrap();
    assert_eq!(source.schema_variant(), "opencode-family-message_part-v1");
}

#[test]
fn cumulative_oversized_session_parts_reject_record_locally_with_finite_bounds() {
    let temp = crate::test_support_paths::tempdir().unwrap();
    let database = temp.path().join("cumulative-oversized-parts.db");
    let conn = create_v2_schema_with_empty_v1(&database);
    conn.execute_batch(
        r#"insert into session_v2 values ('ses-1', null, '/repo', 'build', 10, 20);
           insert into session_message(rowid, id, session_id, type, seq, time_created, time_updated, data) values
             (10, 'msg-oversized', 'ses-1', 'assistant', 0, 10, 10, '{"content":[],"time":{"created":10}}'),
             (20, 'msg-valid', 'ses-1', 'assistant', 1, 20, 20, '{"content":[],"time":{"created":20}}');"#,
    )
    .unwrap();
    let part_payload = json!({
        "type": "text",
        "text": "a".repeat(6 * 1024 * 1024)
    })
    .to_string();
    assert!(part_payload.len() < MAX_PROVIDER_SQLITE_VALUE_BYTES);
    assert!(3 * part_payload.len() > MAX_PROVIDER_SQLITE_VALUE_BYTES);
    for ordinal in 0..3_i64 {
        conn.execute(
            "insert into session_part values ('msg-oversized', 'ses-1', ?1, 'text', null, 10, 10, ?2)",
            params![ordinal, &part_payload],
        )
        .unwrap();
    }
    conn.execute(
        "insert into session_part values ('msg-valid', 'ses-1', 0, 'text', null, 20, 20, ?1)",
        [json!({"type": "text", "text": "surviving sibling"}).to_string()],
    )
    .unwrap();
    drop(conn);

    let (scan, records, rejections) = scan_full_and_bounded(&database);
    assert!(scan.bounds.max_buffered_payload_bytes <= OPENCODE_HYDRATION_SINGLETON_MAX_BYTES);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].content.meaningful_text(), "surviving sibling");
    assert_eq!(rejections.len(), 1);
    assert_eq!(rejections[0].line_number, 10);
    assert_eq!(
        rejections[0].class,
        SourceBackedRecordRejectionClass::UnsupportedRecord
    );
    assert!(rejections[0].detail.contains("retained-content size limit"));
}

#[test]
fn non_integer_session_part_ordinal_rejects_record_locally_while_siblings_import() {
    let temp = crate::test_support_paths::tempdir().unwrap();
    let database = temp.path().join("non-integer-ordinal.db");
    let conn = Connection::open(&database).unwrap();
    conn.execute_batch(
        r#"create table session_v2 (
             id text primary key,
             parent_id text,
             directory text,
             agent text,
             time_created integer not null,
             time_updated integer not null
         );
         create table session_message (
             id text primary key,
             session_id text not null,
             type text not null,
             seq integer not null,
             time_created integer not null,
             time_updated integer not null,
             data text not null
         );
         create table session_part (
             message_id text not null,
             session_id text not null,
             ordinal integer,
             type text not null,
             call_id text,
             time_created integer not null,
             time_updated integer not null,
             data text not null
         );
         create index session_part_msg_ord_idx on session_part(message_id, ordinal);
         insert into session_v2 values ('ses-1', null, '/repo', 'build', 10, 30);
         insert into session_message(rowid, id, session_id, type, seq, time_created, time_updated, data) values
           (1, 'msg-text-ord', 'ses-1', 'assistant', 0, 10, 10, '{"content":[],"time":{"created":10}}'),
           (2, 'msg-null-ord', 'ses-1', 'assistant', 1, 20, 20, '{"content":[],"time":{"created":20}}'),
           (3, 'msg-valid', 'ses-1', 'assistant', 2, 30, 30, '{"content":[],"time":{"created":30}}');
         insert into session_part values
           ('msg-text-ord', 'ses-1', 'not-an-int', 'text', null, 10, 10, '{"type":"text","text":"bad text ordinal"}'),
           ('msg-null-ord', 'ses-1', null, 'text', null, 20, 20, '{"type":"text","text":"bad null ordinal"}'),
           ('msg-valid', 'ses-1', 0, 'text', null, 30, 30, '{"type":"text","text":"good sibling"}');"#,
    )
    .unwrap();
    drop(conn);

    let (_, records, rejections) = scan_full_and_bounded(&database);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].content.meaningful_text(), "good sibling");
    assert_eq!(rejections.len(), 2);
    assert_eq!(
        rejections
            .iter()
            .map(|r| (r.line_number, r.class))
            .collect::<Vec<_>>(),
        [
            (1, SourceBackedRecordRejectionClass::UnsupportedRecord),
            (2, SourceBackedRecordRejectionClass::UnsupportedRecord),
        ]
    );
}

#[test]
fn nocase_collated_session_part_message_id_uses_binary_index_without_temp_sort() {
    let temp = crate::test_support_paths::tempdir().unwrap();
    let database = temp.path().join("nocase-session-part.db");
    let conn = Connection::open(&database).unwrap();
    conn.execute_batch(
        r#"create table session_v2 (
             id text primary key,
             parent_id text,
             directory text,
             agent text,
             time_created integer not null,
             time_updated integer not null
         );
         create table session_message (
             id text primary key,
             session_id text not null,
             type text not null,
             seq integer not null,
             time_created integer not null,
             time_updated integer not null,
             data text not null
         );
         create table session_part (
             message_id text collate nocase not null,
             session_id text not null,
             ordinal integer collate nocase not null,
             type text not null,
             call_id text,
             time_created integer not null,
             time_updated integer not null,
             data text not null
         );
         create index session_part_binary_idx on session_part(message_id collate binary, ordinal collate binary);
         insert into session_v2 values ('ses-1', null, '/repo', 'build', 10, 10);
         insert into session_message values
           ('Msg-A', 'ses-1', 'assistant', 0, 10, 10, '{"content":[],"time":{"created":10}}');
         insert into session_part values
           ('msg-a', 'ses-1', 0, 'text', null, 10, 10, '{"type":"text","text":"wrong case must not attach"}'),
           ('Msg-A', 'ses-1', 0, 'text', null, 10, 10, '{"type":"text","text":"exact binary match"}');"#,
    )
    .unwrap();
    drop(conn);

    let (_, records, rejections) = scan_full_and_bounded(&database);
    assert!(rejections.is_empty(), "{rejections:?}");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].content.meaningful_text(), "exact binary match");
}

#[test]
fn duplicate_session_part_ordinal_accounting_is_order_independent() {
    let run_with_order = |blob_first: bool| {
        let temp = crate::test_support_paths::tempdir().unwrap();
        let database = temp.path().join("dup-ordinal.db");
        let conn = Connection::open(&database).unwrap();
        conn.execute_batch(
            r#"create table session_v2 (
                 id text primary key,
                 parent_id text,
                 directory text,
                 agent text,
                 time_created integer not null,
                 time_updated integer not null
             );
             create table session_message (
                 id text primary key,
                 session_id text not null,
                 type text not null,
                 seq integer not null,
                 time_created integer not null,
                 time_updated integer not null,
                 data text not null
             );
             create table session_part (
                 message_id text not null,
                 session_id text not null,
                 ordinal integer not null,
                 type text not null,
                 call_id text,
                 time_created integer not null,
                 time_updated integer not null,
                 data text not null
             );
             create index session_part_msg_ord_idx on session_part(message_id, ordinal);
             insert into session_v2 values ('ses-1', null, '/repo', 'build', 10, 10);
             insert into session_message(rowid, id, session_id, type, seq, time_created, time_updated, data) values
               (7, 'msg-dup', 'ses-1', 'assistant', 0, 10, 10, '{"content":[],"time":{"created":10}}');"#,
        )
        .unwrap();
        let text_sql = "insert into session_part values ('msg-dup', 'ses-1', 0, 'text', null, 10, 10, '{\"type\":\"text\",\"text\":\"ok\"}')";
        let blob_sql = "insert into session_part values ('msg-dup', 'ses-1', 0, 'text', null, 10, 10, x'deadbeef')";
        if blob_first {
            conn.execute_batch(&format!("{blob_sql}; {text_sql};"))
                .unwrap();
        } else {
            conn.execute_batch(&format!("{text_sql}; {blob_sql};"))
                .unwrap();
        }
        drop(conn);
        scan_full_and_bounded(&database)
    };

    let (first_scan, first_records, first_rejections) = run_with_order(false);
    let (second_scan, second_records, second_rejections) = run_with_order(true);
    assert!(first_records.is_empty());
    assert!(second_records.is_empty());
    assert_eq!(
        first_scan.certificate.counts(),
        second_scan.certificate.counts()
    );
    assert_eq!(
        first_scan.certificate.content_digest(),
        second_scan.certificate.content_digest()
    );
    assert_eq!(first_rejections.len(), 1);
    assert_eq!(second_rejections.len(), 1);
    assert_eq!(
        first_rejections[0].class,
        SourceBackedRecordRejectionClass::UnsupportedRecord
    );
    assert_eq!(first_rejections[0].class, second_rejections[0].class);
    assert_eq!(first_rejections[0].detail, second_rejections[0].detail);
    assert!(first_rejections[0]
        .detail
        .contains("unsupported SQLite storage class"));
}

#[test]
fn session_part_session_id_mismatch_rejects_record_locally() {
    let temp = crate::test_support_paths::tempdir().unwrap();
    let database = temp.path().join("session-part-mismatch.db");
    let conn = create_v2_schema_with_empty_v1(&database);
    conn.execute_batch(
        r#"insert into session_v2 values
             ('ses-1', null, '/repo', 'build', 10, 20),
             ('ses-2', null, '/repo', 'build', 10, 20);
           insert into session_message(rowid, id, session_id, type, seq, time_created, time_updated, data) values
             (11, 'msg-mismatch', 'ses-1', 'assistant', 0, 10, 10, '{"content":[],"time":{"created":10}}'),
             (12, 'msg-ok', 'ses-1', 'assistant', 1, 20, 20, '{"content":[],"time":{"created":20}}');
           insert into session_part values
             ('msg-mismatch', 'ses-1', 0, 'text', null, 10, 10, '{"type":"text","text":"matching part"}'),
             ('msg-mismatch', 'ses-2', 1, 'text', null, 10, 10, '{"type":"text","text":"wrong session part"}'),
             ('msg-ok', 'ses-1', 0, 'text', null, 20, 20, '{"type":"text","text":"valid assistant reply"}');"#,
    )
    .unwrap();
    drop(conn);

    let (_, records, rejections) = scan_full_and_bounded(&database);
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].content.meaningful_text(),
        "valid assistant reply"
    );
    assert_eq!(rejections.len(), 1);
    assert_eq!(rejections[0].line_number, 11);
    assert_eq!(
        rejections[0].class,
        SourceBackedRecordRejectionClass::MalformedRecord
    );
    assert!(rejections[0]
        .detail
        .contains("inconsistent session relationships"));
}

#[test]
fn non_text_non_blob_session_part_data_counts_zero_bytes_equally_across_snapshots() {
    let temp = crate::test_support_paths::tempdir().unwrap();
    let database = temp.path().join("null-part-data.db");
    let conn = Connection::open(&database).unwrap();
    let message_json = r#"{"content":[],"time":{"created":10}}"#;
    conn.execute_batch(&format!(
        r#"create table session_v2 (
             id text primary key,
             parent_id text,
             directory text,
             agent text,
             time_created integer not null,
             time_updated integer not null
         );
         create table session_message (
             id text primary key,
             session_id text not null,
             type text not null,
             seq integer not null,
             time_created integer not null,
             time_updated integer not null,
             data text not null
         );
         create table session_part (
             message_id text not null,
             session_id text not null,
             ordinal integer not null,
             type text not null,
             call_id text,
             time_created integer not null,
             time_updated integer not null,
             data text,
             primary key (message_id, ordinal)
         );
         insert into session_v2 values ('ses-1', null, '/repo', 'build', 10, 10);
         insert into session_message(rowid, id, session_id, type, seq, time_created, time_updated, data) values
           (1, 'msg-null-part', 'ses-1', 'assistant', 0, 10, 10, '{message_json}');
         insert into session_part values
           ('msg-null-part', 'ses-1', 0, 'text', null, 10, 10, null);"#,
    ))
    .unwrap();
    drop(conn);

    let (scan, records, rejections) = scan_full_and_bounded(&database);
    assert!(records.is_empty());
    assert_eq!(rejections.len(), 1);
    assert_eq!(
        rejections[0].class,
        SourceBackedRecordRejectionClass::UnsupportedRecord
    );
    assert!(rejections[0]
        .detail
        .contains("unsupported SQLite storage class"));
    assert_eq!(
        scan.certificate.counts().certified_bytes,
        message_json.len() as u64
    );
}

#[test]
fn v2_shell_rows_tool_only_assistants_and_stripped_data_uris_project_cleanly() {
    let temp = crate::test_support_paths::tempdir().unwrap();
    let database = temp.path().join("v2-projection-cases.db");
    let conn = create_v2_schema_with_empty_v1(&database);
    let shell_data = json!({
        "shellID": "sh-1",
        "command": "cargo nextest run",
        "status": "completed",
        "output": "all tests passed\n",
        "time": {"created": 100}
    });
    let tool_only_part = json!({
        "type": "tool",
        "id": "call-1",
        "name": "shell",
        "state": {
            "status": "completed",
            "input": {
                "command": "git status --short",
                "path": "src/lib.rs"
            },
            "attachments": [
                {
                    "type": "file",
                    "mime": "image/png",
                    "data": "raw-bytes-must-strip",
                    "url": "DATA:image/png;base64,inline-url-must-strip",
                    "uri": "data:image/png;base64,inline-uri-must-strip"
                },
                {
                    "type": "file",
                    "mime": "image/png",
                    "url": "https://example.com/diagram.png"
                }
            ]
        }
    });
    let read_only_part = json!({
        "type": "tool",
        "id": "call-2",
        "name": "read",
        "state": {
            "status": "completed",
            "input": {"path": "src/lib.rs"}
        }
    });
    let user_files_data = json!({
        "text": "check attachment",
        "files": [
            {
                "mime": "image/png",
                "data": "user-raw-bytes-must-strip",
                "uri": "data:image/png;base64,user-uri-must-strip",
                "url": "https://example.com/user-keep.png"
            }
        ],
        "time": {"created": 300}
    });
    conn.execute_batch(
        r#"insert into session_v2 values ('ses-1', null, '/repo', 'build', 100, 300);"#,
    )
    .unwrap();
    conn.execute(
        "insert into session_message values ('msg-shell', 'ses-1', 'shell', 0, 100, 100, ?1)",
        [shell_data.to_string()],
    )
    .unwrap();
    conn.execute(
        "insert into session_message values ('msg-tool-only', 'ses-1', 'assistant', 1, 200, 200, ?1)",
        [json!({"content": [], "snapshot": {"files": ["src/lib.rs"]}, "time": {"created": 200}}).to_string()],
    )
    .unwrap();
    conn.execute(
        "insert into session_part values ('msg-tool-only', 'ses-1', 0, 'tool', 'call-1', 200, 200, ?1)",
        [tool_only_part.to_string()],
    )
    .unwrap();
    conn.execute(
        "insert into session_part values ('msg-tool-only', 'ses-1', 1, 'tool', 'call-2', 200, 200, ?1)",
        [read_only_part.to_string()],
    )
    .unwrap();
    conn.execute(
        "insert into session_message values ('msg-user-files', 'ses-1', 'user', 2, 300, 300, ?1)",
        [user_files_data.to_string()],
    )
    .unwrap();
    drop(conn);

    let (_, records, rejections) = scan_full_and_bounded(&database);
    assert!(rejections.is_empty(), "{rejections:?}");
    assert_eq!(records.len(), 3);

    // 1. V2 shell row
    let shell = &records[0];
    assert_eq!(shell.event_type, "tool_call");
    assert_eq!(shell.content.meaningful_text(), "shell\ncargo nextest run");
    let shell_facts = &shell.content.activity.as_ref().unwrap().facts;
    assert!(shell_facts
        .iter()
        .any(|f| f.kind == LiteralFactKind::Command && f.value == "cargo nextest run"));

    // 2. Tool-only assistant step: extracts tool command/name, deduplicates src/lib.rs, strips data: URIs
    let assistant = &records[1];
    assert_eq!(assistant.event_type, "message");
    assert_eq!(
        assistant.content.meaningful_text(),
        "shell\ngit status --short\ntool call: read"
    );
    let assistant_json =
        serde_json::to_string(assistant.content.structured_content.as_ref().unwrap()).unwrap();
    assert!(!assistant_json.contains("raw-bytes-must-strip"));
    assert!(!assistant_json.contains("inline-url-must-strip"));
    assert!(!assistant_json.contains("inline-uri-must-strip"));
    assert!(assistant_json.contains("https://example.com/diagram.png"));
    let assistant_facts = &assistant.content.activity.as_ref().unwrap().facts;
    assert_eq!(
        assistant_facts
            .iter()
            .filter(|f| f.kind == LiteralFactKind::File && f.value == "src/lib.rs")
            .count(),
        1
    );
    assert_eq!(
        assistant_facts
            .iter()
            .filter(|f| f.kind == LiteralFactKind::Url)
            .map(|f| f.value.as_str())
            .collect::<Vec<_>>(),
        ["https://example.com/diagram.png"]
    );

    // 3. User message with files[*]: strips data + data: uri, preserves https url
    let user = &records[2];
    let user_json =
        serde_json::to_string(user.content.structured_content.as_ref().unwrap()).unwrap();
    assert!(!user_json.contains("user-raw-bytes-must-strip"));
    assert!(!user_json.contains("user-uri-must-strip"));
    assert!(user_json.contains("https://example.com/user-keep.png"));
    let user_facts = &user.content.activity.as_ref().unwrap().facts;
    assert_eq!(
        user_facts
            .iter()
            .filter(|f| f.kind == LiteralFactKind::Url)
            .map(|f| f.value.as_str())
            .collect::<Vec<_>>(),
        ["https://example.com/user-keep.png"]
    );
}

#[test]
fn session_part_merge_rejects_duplicate_keys_and_non_array_content_in_session_message() {
    let temp = crate::test_support_paths::tempdir().unwrap();
    let database = temp.path().join("merge-malformed-message.db");
    let conn = Connection::open(&database).unwrap();
    conn.execute_batch(
        r#"create table session_v2 (
             id text primary key,
             parent_id text,
             directory text,
             agent text,
             time_created integer not null,
             time_updated integer not null
         );
         create table session_message (
             id text primary key,
             session_id text not null,
             type text not null,
             seq integer not null,
             time_created integer not null,
             time_updated integer not null,
             data text not null
         );
         create table session_part (
             message_id text not null,
             session_id text not null,
             ordinal integer not null,
             type text not null,
             call_id text,
             time_created integer not null,
             time_updated integer not null,
             data text not null,
             primary key (message_id, ordinal)
         );
         insert into session_v2 values ('ses-1', null, '/repo', 'build', 10, 30);
         insert into session_message(rowid, id, session_id, type, seq, time_created, time_updated, data) values
           (1, 'msg-dup-keys', 'ses-1', 'assistant', 0, 10, 10, '{"content":[],"time":{"created":10},"time":{"created":999}}'),
           (2, 'msg-scalar-content', 'ses-1', 'assistant', 1, 20, 20, '{"content":"inline text","time":{"created":20}}'),
           (3, 'msg-valid', 'ses-1', 'assistant', 2, 30, 30, '{"content":[],"time":{"created":30}}');
         insert into session_part values
           ('msg-dup-keys', 'ses-1', 0, 'text', null, 10, 10, '{"type":"text","text":"part for dup keys"}'),
           ('msg-scalar-content', 'ses-1', 0, 'text', null, 20, 20, '{"type":"text","text":"part for scalar content"}'),
           ('msg-valid', 'ses-1', 0, 'text', null, 30, 30, '{"type":"text","text":"valid assistant reply"}');"#,
    )
    .unwrap();
    drop(conn);

    let (_, records, rejections) = scan_full_and_bounded(&database);
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].content.meaningful_text(),
        "valid assistant reply"
    );
    assert_eq!(rejections.len(), 2);
    assert_eq!(
        rejections
            .iter()
            .map(|r| (r.line_number, r.class))
            .collect::<Vec<_>>(),
        [
            (1, SourceBackedRecordRejectionClass::MalformedRecord),
            (2, SourceBackedRecordRejectionClass::MalformedRecord),
        ]
    );
}
