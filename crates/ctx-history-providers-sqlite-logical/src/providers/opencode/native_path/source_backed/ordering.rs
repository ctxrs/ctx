use std::{collections::HashMap, path::Path};

use rusqlite::{
    params_from_iter,
    types::{Value, ValueRef},
    Connection, StatementStatus,
};

use super::projection::SessionPartPayload;
use super::{
    checked_add, decode_source_event_row, OpenCodeSourceBackedError, OpenCodeSourceBackedResult,
    SourceEventRow,
};
use crate::{
    provider::providers::opencode::{
        native_path::{
            query::{
                source_backed_fallback_events_by_rowids_sql, source_backed_fallback_sort_key_sql,
            },
            schema::OpenCodeNativeSchema,
        },
        OpenCodeSqliteDialect,
    },
    provider::sqlite::SqliteLengthPreflightGuard,
    provider_sources::{SqliteSourceAccessError, SqliteSourceColumnBound},
    CaptureError, MAX_PROVIDER_SQLITE_VALUE_BYTES,
};

pub(super) const OPENCODE_FALLBACK_SCRATCH_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub(super) const OPENCODE_HYDRATION_BATCH_ROWS: usize = 64;
pub(super) const OPENCODE_HYDRATION_BATCH_BYTES: u64 = 8 * 1024 * 1024;
// Message-part hydration can retain one independently bounded message value
// and one part value. A singleton may exceed the rollover target, but never
// this finite two-value product envelope.
pub(super) const OPENCODE_HYDRATION_SINGLETON_MAX_BYTES: u64 =
    2 * MAX_PROVIDER_SQLITE_VALUE_BYTES as u64;
const OPENCODE_SORT_KEY_BATCH_ROWS: usize = 64;
const OPENCODE_SORT_KEY_BATCH_BYTES: usize = 1024 * 1024;
const OPENCODE_SORT_KEY_SINGLETON_MAX_BYTES: usize = 32 * 1024;
const OPENCODE_SORT_KEY_COLUMNS: usize = 7;
const OPENCODE_PRIVATE_ORDER_SCHEMA: &str = "create table opencode_session_order (
         source_rowid integer primary key,
         session_identity text not null
     );
     create index opencode_session_order_idx on opencode_session_order (
         session_identity collate binary,
         source_rowid
     );
     create table opencode_fallback_order (
         source_rowid integer primary key,
         session_identity text not null,
         message_time integer not null,
         message_identity text not null,
         part_time integer not null,
         part_identity text not null,
         payload_bytes integer not null
     );
     create index opencode_fallback_order_idx on opencode_fallback_order (
         session_identity collate binary,
         message_time,
         message_identity collate binary,
         part_time,
         part_identity collate binary,
         source_rowid
     );
     begin immediate";
const OPENCODE_SESSION_ORDER_SCAN: &str = "select session_identity
       from opencode_session_order indexed by opencode_session_order_idx
      order by session_identity collate binary, source_rowid";
const OPENCODE_FALLBACK_ORDER_SCAN: &str = "select source_rowid, payload_bytes
       from opencode_fallback_order indexed by opencode_fallback_order_idx
      order by session_identity collate binary,
               message_time,
               message_identity collate binary,
               part_time,
               part_identity collate binary,
               source_rowid";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct FallbackSortStats {
    pub(super) rows: u64,
    pub(super) scratch_bytes: u64,
    pub(super) data_statements: u64,
    pub(super) sort_key_batches: u64,
    pub(super) hydration_batches: u64,
    pub(super) max_sort_key_batch_rows: u64,
    pub(super) max_hydration_batch_rows: u64,
    pub(super) max_hydration_batch_bytes: u64,
}

#[derive(Clone, Copy)]
struct HydrationRequest {
    source_rowid: i64,
}

pub(super) fn initialize_ordering_scratch(scratch: &Connection) -> OpenCodeSourceBackedResult<()> {
    scratch
        .execute_batch(OPENCODE_PRIVATE_ORDER_SCHEMA)
        .map_err(|source| {
            private_scratch_error("creating the private OpenCode ordering indexes", source)
        })?;
    if query_plan_uses_temp_sort(scratch, OPENCODE_SESSION_ORDER_SCAN).map_err(|source| {
        private_scratch_error(
            "verifying the private OpenCode session ordering index",
            source,
        )
    })? || query_plan_uses_temp_sort(scratch, OPENCODE_FALLBACK_ORDER_SCAN).map_err(
        |source| {
            private_scratch_error(
                "verifying the private OpenCode event ordering index",
                source,
            )
        },
    )? {
        return Err(CaptureError::SystemInvariant(
            "OpenCode private ordering indexes would use SQLite temporary sorting",
        )
        .into());
    }
    Ok(())
}

pub(super) fn stream_ordered_session_identities(
    source: &Connection,
    scratch: &Connection,
    session_table: &str,
    visit: &mut dyn FnMut(&str) -> OpenCodeSourceBackedResult<()>,
) -> OpenCodeSourceBackedResult<()> {
    let key_scan = format!("select rowid, id from {session_table}");
    if query_plan_uses_temp_sort(source, &key_scan)? {
        return Err(CaptureError::SystemInvariant(
            "OpenCode session key discovery would use SQLite temporary storage",
        )
        .into());
    }
    let mut statement = source.prepare(&key_scan)?;
    let mut rows = statement.query([])?;
    let mut pending = Vec::<Vec<Value>>::with_capacity(OPENCODE_SORT_KEY_BATCH_ROWS);
    while let Some(row) = rows.next()? {
        let source_rowid = row.get::<_, i64>(0)?;
        let identity = match row.get_ref(1)? {
            ValueRef::Text(value)
                if value.len() <= super::SOURCE_BACKED_MAX_NATIVE_IDENTITY_BYTES
                    && std::str::from_utf8(value).is_ok_and(|value| !value.trim().is_empty()) =>
            {
                String::from_utf8(value.to_vec()).map_err(|_| {
                    CaptureError::InvalidPayload(
                        "OpenCode NativePath session identity/order rows are unsafe".to_owned(),
                    )
                })?
            }
            _ => {
                return Err(CaptureError::InvalidPayload(
                    "OpenCode NativePath session identity/order rows are unsafe".to_owned(),
                )
                .into())
            }
        };
        pending.push(vec![Value::Integer(source_rowid), Value::Text(identity)]);
        if pending.len() == OPENCODE_SORT_KEY_BATCH_ROWS {
            insert_value_batch(
                scratch,
                "opencode_session_order",
                2,
                &pending,
                "writing the private OpenCode session ordering index",
            )?;
            pending.clear();
        }
    }
    if !pending.is_empty() {
        insert_value_batch(
            scratch,
            "opencode_session_order",
            2,
            &pending,
            "writing the private OpenCode session ordering index",
        )?;
    }
    drop(rows);
    require_no_ambient_temp(
        &statement,
        "OpenCode session key discovery unexpectedly used SQLite temporary storage",
    )?;

    let mut ordered = scratch
        .prepare(OPENCODE_SESSION_ORDER_SCAN)
        .map_err(|source| {
            private_scratch_error(
                "reading the private OpenCode session ordering index",
                source,
            )
        })?;
    let mut rows = ordered.query([]).map_err(|source| {
        private_scratch_error("opening the private OpenCode session order stream", source)
    })?;
    while let Some(row) = rows.next().map_err(|source| {
        private_scratch_error(
            "streaming the private OpenCode session ordering index",
            source,
        )
    })? {
        let identity = row.get::<_, String>(0).map_err(|source| {
            private_scratch_error(
                "decoding the private OpenCode session ordering index",
                source,
            )
        })?;
        visit(&identity)?;
    }
    drop(rows);
    require_no_ambient_temp(
        &ordered,
        "OpenCode private session ordering index unexpectedly used SQLite temporary storage",
    )
}

pub(super) fn stream_fallback_ordered_events(
    source: &Connection,
    scratch: &Connection,
    scratch_path: &Path,
    schema: &OpenCodeNativeSchema,
    dialect: &OpenCodeSqliteDialect,
    consume_event: &mut dyn FnMut(SourceEventRow) -> OpenCodeSourceBackedResult<()>,
) -> OpenCodeSourceBackedResult<FallbackSortStats> {
    let sort_key_sql = source_backed_fallback_sort_key_sql(schema);
    if query_plan_uses_temp_sort(source, &sort_key_sql)? {
        return Err(CaptureError::SystemInvariant(
            "OpenCode fallback key discovery would use SQLite temporary sorting",
        )
        .into());
    }
    let maximum_hydration_sql =
        source_backed_fallback_events_by_rowids_sql(schema, OPENCODE_HYDRATION_BATCH_ROWS);
    if query_plan_with_nulls_uses_temp_sort(
        source,
        &maximum_hydration_sql,
        OPENCODE_HYDRATION_BATCH_ROWS,
    )? {
        return Err(CaptureError::SystemInvariant(
            "OpenCode batched payload hydration would use SQLite temporary sorting",
        )
        .into());
    }

    let mut stats = FallbackSortStats {
        data_statements: 1,
        ..FallbackSortStats::default()
    };
    let mut inserted_rows = 0_u64;
    let mut sort_keys = source.prepare(&sort_key_sql)?;
    let mut sort_key_rows = sort_keys.query([])?;
    let mut pending_keys = Vec::<Vec<Value>>::with_capacity(OPENCODE_SORT_KEY_BATCH_ROWS);
    let mut pending_key_bytes = 0_usize;
    while let Some(row) = sort_key_rows.next()? {
        let values = (0..OPENCODE_SORT_KEY_COLUMNS)
            .map(|column| row.get::<_, Value>(column))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let row_bytes = values.iter().map(value_memory_bytes).sum::<usize>();
        if row_bytes > OPENCODE_SORT_KEY_SINGLETON_MAX_BYTES {
            return Err(CaptureError::InvalidPayload(
                "OpenCode ordering key exceeds its finite singleton memory bound".to_owned(),
            )
            .into());
        }
        if !pending_keys.is_empty()
            && (pending_keys.len() == OPENCODE_SORT_KEY_BATCH_ROWS
                || pending_key_bytes.saturating_add(row_bytes) > OPENCODE_SORT_KEY_BATCH_BYTES)
        {
            insert_sort_key_batch(scratch, &pending_keys)?;
            inserted_rows = checked_add(
                inserted_rows,
                u64::try_from(pending_keys.len())
                    .map_err(|_| OpenCodeSourceBackedError::CountOverflow)?,
            )?;
            record_sort_key_batch(&mut stats, pending_keys.len())?;
            pending_keys.clear();
            pending_key_bytes = 0;
        }
        pending_key_bytes = pending_key_bytes.saturating_add(row_bytes);
        pending_keys.push(values);
    }
    if !pending_keys.is_empty() {
        insert_sort_key_batch(scratch, &pending_keys)?;
        inserted_rows = checked_add(
            inserted_rows,
            u64::try_from(pending_keys.len())
                .map_err(|_| OpenCodeSourceBackedError::CountOverflow)?,
        )?;
        record_sort_key_batch(&mut stats, pending_keys.len())?;
    }
    drop(sort_key_rows);
    require_no_ambient_temp(
        &sort_keys,
        "OpenCode fallback key discovery unexpectedly used SQLite temporary storage",
    )?;

    stats.scratch_bytes = measure_scratch_database(scratch, scratch_path)?;
    stats.data_statements = checked_add(stats.data_statements, 1)?;
    let mut ordered = scratch
        .prepare(OPENCODE_FALLBACK_ORDER_SCAN)
        .map_err(|source| {
            private_scratch_error("reading the private OpenCode ordering index", source)
        })?;
    let mut ordered_rows = ordered.query([]).map_err(|source| {
        private_scratch_error("opening the private OpenCode ordered row stream", source)
    })?;
    let mut pending = Vec::with_capacity(OPENCODE_HYDRATION_BATCH_ROWS);
    let mut pending_bytes = 0_u64;
    while let Some(row) = ordered_rows.next().map_err(|source| {
        private_scratch_error("streaming the private OpenCode ordering index", source)
    })? {
        let source_rowid = row.get::<_, i64>(0).map_err(|source| {
            private_scratch_error("decoding the private OpenCode ordering index", source)
        })?;
        let payload_bytes = row.get::<_, i64>(1).map_err(|source| {
            private_scratch_error("decoding the private OpenCode payload bound", source)
        })?;
        let payload_bytes = u64::try_from(payload_bytes).map_err(|_| {
            CaptureError::SystemInvariant("OpenCode ordering payload bound became negative")
        })?;
        if payload_bytes > hydration_singleton_max_bytes(schema) {
            return Err(CaptureError::InvalidPayload(
                "OpenCode source row exceeds the finite hydration singleton bound".to_owned(),
            )
            .into());
        }
        if !pending.is_empty()
            && (pending.len() == OPENCODE_HYDRATION_BATCH_ROWS
                || pending_bytes.saturating_add(payload_bytes) > OPENCODE_HYDRATION_BATCH_BYTES)
        {
            hydrate_requested_events(source, schema, dialect, &pending, consume_event)?;
            record_hydration_batch(&mut stats, pending.len(), pending_bytes)?;
            pending.clear();
            pending_bytes = 0;
        }
        pending.push(HydrationRequest { source_rowid });
        pending_bytes = pending_bytes.saturating_add(payload_bytes);
    }
    if !pending.is_empty() {
        hydrate_requested_events(source, schema, dialect, &pending, consume_event)?;
        record_hydration_batch(&mut stats, pending.len(), pending_bytes)?;
    }
    drop(ordered_rows);
    require_no_ambient_temp(
        &ordered,
        "OpenCode private ordering index unexpectedly used SQLite temporary storage",
    )?;
    if stats.rows != inserted_rows {
        return Err(CaptureError::SystemInvariant(
            "OpenCode private ordering index did not preserve every source row",
        )
        .into());
    }
    Ok(stats)
}

fn insert_sort_key_batch(
    scratch: &Connection,
    rows: &[Vec<Value>],
) -> OpenCodeSourceBackedResult<()> {
    insert_value_batch(
        scratch,
        "opencode_fallback_order",
        OPENCODE_SORT_KEY_COLUMNS,
        rows,
        "writing the private OpenCode ordering index",
    )
}

fn insert_value_batch(
    scratch: &Connection,
    table: &str,
    columns: usize,
    rows: &[Vec<Value>],
    operation: &'static str,
) -> OpenCodeSourceBackedResult<()> {
    let mut parameter = 1_usize;
    let tuples = rows
        .iter()
        .map(|row| {
            debug_assert_eq!(row.len(), columns);
            let tuple = (0..columns)
                .map(|_| {
                    let placeholder = format!("?{parameter}");
                    parameter += 1;
                    placeholder
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("({tuple})")
        })
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("insert into {table} values {tuples}");
    // Full batches repeat this SQL. Reuse its bytecode within this private
    // connection's bounded statement cache; no provider data survives the scan.
    scratch
        .prepare_cached(&sql)
        .and_then(|mut statement| statement.execute(params_from_iter(rows.iter().flatten())))
        .map(|_| ())
        .map_err(|source| private_scratch_error(operation, source))
}

fn hydrate_requested_events(
    source: &Connection,
    schema: &OpenCodeNativeSchema,
    dialect: &OpenCodeSqliteDialect,
    requests: &[HydrationRequest],
    consume_event: &mut dyn FnMut(SourceEventRow) -> OpenCodeSourceBackedResult<()>,
) -> OpenCodeSourceBackedResult<()> {
    // The query masks every oversized payload and bounds every variable-width
    // key before it crosses into Rust. Temporarily lift SQLite's row limit so
    // two independently accepted 16 MiB values can share one result row.
    let _length_guard = SqliteLengthPreflightGuard::new(source)?;
    let sql = source_backed_fallback_events_by_rowids_sql(schema, requests.len());
    let mut session_parts = hydrate_session_parts(source, schema, requests)?;
    let mut point = source.prepare_cached(&sql)?;
    let mut source_rows = point.query(params_from_iter(
        requests.iter().map(|request| request.source_rowid),
    ))?;
    let mut events = HashMap::with_capacity(requests.len());
    while let Some(source_row) = source_rows.next()? {
        let source_rowid = source_row.get::<_, i64>(11)?;
        let message_id = source_row.get::<_, String>(1)?;
        let mut parts = session_parts.remove(&message_id);
        let event =
            decode_source_event_row(source_row, schema, dialect, None, parts.as_deref_mut())?;
        if events.insert(source_rowid, event).is_some() {
            return Err(CaptureError::SystemInvariant(
                "OpenCode batched payload hydration duplicated a source row",
            )
            .into());
        }
    }
    drop(source_rows);
    require_no_ambient_temp(
        &point,
        "OpenCode batched payload hydration unexpectedly used SQLite temporary storage",
    )?;
    for request in requests {
        let event = events.remove(&request.source_rowid).ok_or_else(|| {
            CaptureError::SystemInvariant(
                "OpenCode fallback source row disappeared from its pinned snapshot",
            )
        })?;
        consume_event(event)?;
    }
    if !events.is_empty() {
        return Err(CaptureError::SystemInvariant(
            "OpenCode batched payload hydration returned an unrequested source row",
        )
        .into());
    }
    Ok(())
}

fn hydrate_session_parts(
    source: &Connection,
    schema: &OpenCodeNativeSchema,
    requests: &[HydrationRequest],
) -> OpenCodeSourceBackedResult<HashMap<String, Box<SessionPartPayload>>> {
    if !schema.has_session_part
        || !matches!(
            schema.family,
            super::super::model::OpenCodeNativeSchemaFamily::SessionMessageSeq
                | super::super::model::OpenCodeNativeSchemaFamily::SessionMessageSynthesizedSeq
        )
    {
        return Ok(HashMap::new());
    }
    let placeholders = (1..=requests.len())
        .map(|parameter| format!("?{parameter}"))
        .collect::<Vec<_>>()
        .join(", ");
    let message_sql =
        format!("select id, session_id from session_message where rowid in ({placeholders})");
    let mut message_statement = source.prepare_cached(&message_sql)?;
    let mut message_rows = message_statement.query(params_from_iter(
        requests.iter().map(|request| request.source_rowid),
    ))?;
    let mut message_ids = Vec::with_capacity(requests.len());
    let mut message_sessions = HashMap::with_capacity(requests.len());
    while let Some(row) = message_rows.next()? {
        let id = row.get::<_, String>(0)?;
        let session_id = row.get::<_, String>(1)?;
        message_sessions.insert(id.clone(), session_id);
        message_ids.push(id);
    }
    drop(message_rows);
    if message_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let message_placeholders = (1..=message_ids.len())
        .map(|parameter| format!("?{parameter}"))
        .collect::<Vec<_>>()
        .join(", ");
    let raw_bytes_expression = if schema.bounded_payloads {
        format!(
            "coalesce({}, octet_length(data))",
            SqliteSourceColumnBound::BYTES_COLUMN
        )
    } else {
        "octet_length(data)".to_owned()
    };
    let bytes_expression = format!(
        "case when typeof(data) in ('text', 'blob') then coalesce({raw_bytes_expression}, 0) else 0 end"
    );
    let bounded_data = format!(
        "case when typeof(data) in ('text', 'blob') and {bytes_expression} > {MAX_PROVIDER_SQLITE_VALUE_BYTES} then null else data end"
    );
    let max_identity_bytes = super::SOURCE_BACKED_MAX_NATIVE_IDENTITY_BYTES;
    let parts_sql = format!(
        "select message_id,
                case when typeof(ordinal) = 'integer' then ordinal else null end,
                case when typeof(session_id) = 'text' and octet_length(session_id) <= {max_identity_bytes}
                     then session_id else null end,
                typeof(data),
                {bounded_data},
                {bytes_expression}
           from session_part
          where message_id collate binary in ({message_placeholders})
          order by message_id collate binary, ordinal collate binary"
    );
    if query_plan_with_nulls_uses_temp_sort(source, &parts_sql, message_ids.len())? {
        return Err(CaptureError::SystemInvariant(
            "OpenCode session_part hydration unexpectedly used SQLite temporary sorting",
        )
        .into());
    }
    let mut parts_statement = source.prepare_cached(&parts_sql)?;
    let mut rows = parts_statement.query(params_from_iter(message_ids.iter()))?;
    let mut parts = HashMap::<String, Box<SessionPartPayload>>::new();
    let mut previous = None::<(String, i64)>;
    while let Some(row) = rows.next()? {
        let message_id = row.get::<_, String>(0)?;
        let original_bytes = u64::try_from(row.get::<_, i64>(5)?).map_err(|_| {
            CaptureError::InvalidPayload(
                "OpenCode NativePath session_part byte count is negative".to_owned(),
            )
        })?;
        let session_matches = match (row.get_ref(2)?, message_sessions.get(&message_id)) {
            (ValueRef::Text(actual), Some(expected)) => actual == expected.as_bytes(),
            _ => false,
        };
        let ordinal = match row.get_ref(1)? {
            ValueRef::Integer(ordinal) => Some(ordinal),
            _ => None,
        };
        let entry = parts.entry(message_id.clone()).or_default();
        entry.original_bytes = entry
            .original_bytes
            .checked_add(original_bytes)
            .ok_or(OpenCodeSourceBackedError::CountOverflow)?;
        if !session_matches {
            entry.disposition |= super::SESSION_PART_SESSION_MISMATCH;
        }
        match ordinal {
            Some(ordinal) => {
                if previous.as_ref().is_some_and(|(id, previous_ordinal)| {
                    id == &message_id && *previous_ordinal == ordinal
                }) {
                    entry.disposition |= super::SESSION_PART_MALFORMED_JSON;
                } else {
                    previous = Some((message_id, ordinal));
                }
            }
            None => {
                entry.disposition |= super::SESSION_PART_UNSUPPORTED_STORAGE;
            }
        }
        if row.get_ref(3)? != ValueRef::Text(b"text") {
            entry.disposition |= super::SESSION_PART_UNSUPPORTED_STORAGE;
            entry.content.clear();
            continue;
        }
        entry.hydrated_bytes = entry.hydrated_bytes.saturating_add(original_bytes);
        if original_bytes > MAX_PROVIDER_SQLITE_VALUE_BYTES as u64
            || entry.hydrated_bytes > MAX_PROVIDER_SQLITE_VALUE_BYTES as u64
        {
            entry.disposition |= super::SESSION_PART_OVERSIZED_TEXT;
            entry.content.clear();
            continue;
        }
        if entry.disposition != 0 {
            entry.content.clear();
            continue;
        }
        let value = match row.get_ref(4)? {
            ValueRef::Text(value) => value,
            _ => {
                entry.disposition |= super::SESSION_PART_UNSUPPORTED_STORAGE;
                entry.content.clear();
                continue;
            }
        };
        match std::str::from_utf8(value) {
            Ok(value) if super::super::json::json_has_duplicate_keys(value) => {
                entry.disposition |= super::SESSION_PART_MALFORMED_JSON;
                entry.content.clear();
            }
            Ok(value) => match serde_json::from_str::<serde_json::Value>(value) {
                Ok(value) => entry.content.push(value),
                Err(_) => {
                    entry.disposition |= super::SESSION_PART_MALFORMED_JSON;
                    entry.content.clear();
                }
            },
            Err(_) => {
                entry.disposition |= super::SESSION_PART_MALFORMED_JSON;
                entry.content.clear();
            }
        }
    }
    drop(rows);
    require_no_ambient_temp(
        &parts_statement,
        "OpenCode session_part hydration unexpectedly used SQLite temporary storage",
    )?;
    Ok(parts)
}

fn record_sort_key_batch(
    stats: &mut FallbackSortStats,
    rows: usize,
) -> OpenCodeSourceBackedResult<()> {
    let rows = u64::try_from(rows).map_err(|_| OpenCodeSourceBackedError::CountOverflow)?;
    stats.sort_key_batches = checked_add(stats.sort_key_batches, 1)?;
    stats.data_statements = checked_add(stats.data_statements, 1)?;
    stats.max_sort_key_batch_rows = stats.max_sort_key_batch_rows.max(rows);
    Ok(())
}

fn record_hydration_batch(
    stats: &mut FallbackSortStats,
    rows: usize,
    bytes: u64,
) -> OpenCodeSourceBackedResult<()> {
    let rows = u64::try_from(rows).map_err(|_| OpenCodeSourceBackedError::CountOverflow)?;
    stats.rows = checked_add(stats.rows, rows)?;
    stats.hydration_batches = checked_add(stats.hydration_batches, 1)?;
    stats.data_statements = checked_add(stats.data_statements, 1)?;
    stats.max_hydration_batch_rows = stats.max_hydration_batch_rows.max(rows);
    stats.max_hydration_batch_bytes = stats.max_hydration_batch_bytes.max(bytes);
    Ok(())
}

fn measure_scratch_database(
    scratch: &Connection,
    scratch_path: &Path,
) -> OpenCodeSourceBackedResult<u64> {
    let page_count: i64 = scratch
        .pragma_query_value(None, "page_count", |row| row.get(0))
        .map_err(|source| {
            private_scratch_error("measuring the private OpenCode ordering index", source)
        })?;
    let page_size: i64 = scratch
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .map_err(|source| {
            private_scratch_error("measuring the private OpenCode ordering pages", source)
        })?;
    let logical_scratch_bytes = u64::try_from(page_count)
        .ok()
        .and_then(|pages| {
            u64::try_from(page_size)
                .ok()
                .and_then(|size| pages.checked_mul(size))
        })
        .ok_or(OpenCodeSourceBackedError::CountOverflow)?;
    let scratch_bytes = std::fs::metadata(scratch_path)
        .map_err(|source| SqliteSourceAccessError::Io {
            operation: "measuring the private OpenCode ordering database",
            path: scratch_path.to_path_buf(),
            source,
        })?
        .len();
    if scratch_bytes > logical_scratch_bytes {
        return Err(CaptureError::SystemInvariant(
            "OpenCode private ordering database exceeded its SQLite page allocation",
        )
        .into());
    }
    Ok(scratch_bytes)
}

fn query_plan_uses_temp_sort(connection: &Connection, sql: &str) -> rusqlite::Result<bool> {
    let explain = format!("EXPLAIN QUERY PLAN {sql}");
    let mut statement = connection.prepare(&explain)?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let detail = row.get::<_, String>(3)?;
        if detail.contains("USE TEMP B-TREE") || detail.contains("AUTOMATIC") {
            return Ok(true);
        }
    }
    Ok(false)
}

fn query_plan_with_nulls_uses_temp_sort(
    connection: &Connection,
    sql: &str,
    parameters: usize,
) -> rusqlite::Result<bool> {
    let explain = format!("EXPLAIN QUERY PLAN {sql}");
    let mut statement = connection.prepare(&explain)?;
    let mut rows = statement.query(params_from_iter(std::iter::repeat_n(
        rusqlite::types::Null,
        parameters,
    )))?;
    while let Some(row) = rows.next()? {
        let detail = row.get::<_, String>(3)?;
        if detail.contains("USE TEMP B-TREE") || detail.contains("AUTOMATIC") {
            return Ok(true);
        }
    }
    Ok(false)
}

fn require_no_ambient_temp(
    statement: &rusqlite::Statement<'_>,
    detail: &'static str,
) -> OpenCodeSourceBackedResult<()> {
    if statement.get_status(StatementStatus::Sort) != 0
        || statement.get_status(StatementStatus::AutoIndex) != 0
    {
        return Err(CaptureError::SystemInvariant(detail).into());
    }
    Ok(())
}

fn hydration_singleton_max_bytes(schema: &OpenCodeNativeSchema) -> u64 {
    use crate::provider::providers::opencode::native_path::model::OpenCodeNativeSchemaFamily;
    if schema.family == OpenCodeNativeSchemaFamily::MessagePart
        || (schema.has_session_part
            && matches!(
                schema.family,
                OpenCodeNativeSchemaFamily::SessionMessageSeq
                    | OpenCodeNativeSchemaFamily::SessionMessageSynthesizedSeq
            ))
    {
        OPENCODE_HYDRATION_SINGLETON_MAX_BYTES
    } else {
        MAX_PROVIDER_SQLITE_VALUE_BYTES as u64
    }
}

fn value_memory_bytes(value: &Value) -> usize {
    match value {
        Value::Text(value) => value.len(),
        Value::Blob(value) => value.len(),
        Value::Null | Value::Integer(_) | Value::Real(_) => std::mem::size_of::<Value>(),
    }
}

fn private_scratch_error(
    operation: &'static str,
    source: rusqlite::Error,
) -> OpenCodeSourceBackedError {
    SqliteSourceAccessError::private_scratch_sqlite(operation, source).into()
}
