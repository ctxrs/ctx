use std::collections::{BTreeMap, BTreeSet};

use rusqlite::Connection;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::{CaptureError, Result, MAX_PROVIDER_SQLITE_VALUE_BYTES};

use super::model::OpenCodeNativeSchemaFamily;
use crate::provider::providers::opencode::OpenCodeSqliteDialect;

pub(super) const PAYLOAD_TABLES: &[&str] = &[
    "session_message",
    "session_entry",
    "session_part",
    "message",
    "part",
];
const CANDIDATE_FAMILY_TABLES: &[&str] = &["session_message", "session_entry", "message", "part"];

const MAX_NATIVE_IDENTITY_BYTES: i64 = 4 * 1024;
const JSON_HINT_BYTES: usize = 256;
const CONVERSATION_ROLES: &str =
    "'user','assistant','system','developer','tool','toolresult','bashexecution'";
const CONVERSATION_TYPES: &str =
    "'user','assistant','system','developer','message','text','reasoning','summary','patch',\
     'stepstart','stepfinish','snapshot','toolcall','tooluse','tool','shell','synthetic',\
     'compaction','skill'";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OpenCodeNativeSchema {
    pub(super) bounded_payloads: bool,
    pub(super) family: OpenCodeNativeSchemaFamily,
    pub(super) capability_digest: String,
    pub(super) user_version: i64,
    pub(super) schema_version: i64,
    pub(super) session_table: &'static str,
    pub(super) session_columns: BTreeSet<String>,
    pub(super) has_session_part: bool,
    pub(super) event_has_type: bool,
    pub(super) preserve_legacy_session_identity: bool,
    pub(super) message_part_indexed_streaming: bool,
    pub(super) event_validation_traversals: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ColumnCapability {
    name: String,
    declared_type: String,
    not_null: bool,
    primary_key_ordinal: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CurrentTableRows {
    Empty,
    MetadataOnly,
    ConversationBearing,
}

impl OpenCodeNativeSchema {
    #[cfg(test)]
    pub(super) fn probe(conn: &Connection, dialect: &OpenCodeSqliteDialect) -> Result<Self> {
        Self::probe_with_bound(conn, dialect, false)
    }

    pub(super) fn payload_bytes_sql(&self, alias: &str) -> String {
        if self.bounded_payloads {
            format!(
                "{alias}.{}",
                crate::provider_sources::SqliteSourceColumnBound::BYTES_COLUMN
            )
        } else {
            format!("octet_length({alias}.data)")
        }
    }

    pub(super) fn probe_with_bound(
        conn: &Connection,
        dialect: &OpenCodeSqliteDialect,
        bounded_payloads: bool,
    ) -> Result<Self> {
        let tables = sqlite_tables(conn)?;
        if !tables.contains("session") && !tables.contains("session_v2") {
            return Err(CaptureError::InvalidPayload(format!(
                "{} NativePath requires a session table",
                dialect.display_name
            )));
        }
        let session_message = if tables.contains("session_message") {
            let columns = table_capabilities(conn, "session_message")?;
            require_message_columns(&columns, "session_message")?;
            let has_type = columns.contains_key("type");
            let family = if columns.contains_key("seq") {
                require_integer_column(&columns, "session_message", "seq")?;
                OpenCodeNativeSchemaFamily::SessionMessageSeq
            } else {
                OpenCodeNativeSchemaFamily::SessionMessageSynthesizedSeq
            };
            Some((
                family,
                has_type,
                current_table_rows(conn, "session_message", has_type)?,
            ))
        } else {
            None
        };
        let session_entry = if tables.contains("session_entry") {
            let columns = table_capabilities(conn, "session_entry")?;
            require_message_columns(&columns, "session_entry")?;
            let has_type = columns.contains_key("type");
            Some((
                OpenCodeNativeSchemaFamily::SessionEntry,
                has_type,
                current_table_rows(conn, "session_entry", has_type)?,
            ))
        } else {
            None
        };
        let message = if tables.contains("message") {
            let messages = table_capabilities(conn, "message")?;
            require_message_columns(&messages, "message")?;
            Some((
                messages.contains_key("type"),
                table_has_rows(conn, "message")?,
            ))
        } else {
            None
        };
        let part = if tables.contains("part") {
            let parts = table_capabilities(conn, "part")?;
            require_identity_column(&parts, "part", "id")?;
            require_text_column(&parts, "part", "message_id")?;
            require_text_column(&parts, "part", "session_id")?;
            require_integer_column(&parts, "part", "time_created")?;
            require_integer_column(&parts, "part", "time_updated")?;
            require_text_column(&parts, "part", "data")?;
            Some((parts.contains_key("type"), table_has_rows(conn, "part")?))
        } else {
            None
        };
        let has_session_part = if tables.contains("session_part") {
            let parts = table_capabilities(conn, "session_part")?;
            require_text_column(&parts, "session_part", "message_id")?;
            require_text_column(&parts, "session_part", "session_id")?;
            require_integer_column(&parts, "session_part", "ordinal")?;
            require_text_column(&parts, "session_part", "type")?;
            require_integer_column(&parts, "session_part", "time_created")?;
            require_integer_column(&parts, "session_part", "time_updated")?;
            require_text_column(&parts, "session_part", "data")?;
            if !index_has_column_prefix(conn, "session_part", &["message_id", "ordinal"])? {
                return Err(CaptureError::InvalidPayload(
                    "OpenCode NativePath session_part requires a (message_id, ordinal) index"
                        .to_owned(),
                ));
            }
            true
        } else {
            false
        };
        let message_part_join = if message.is_some() && part.is_some() {
            conn.query_row(
                "select exists(
                     select 1 from message m
                     join part p on m.id = p.message_id
                     limit 1
                 )",
                [],
                |row| row.get::<_, i64>(0),
            )? != 0
        } else {
            false
        };

        let migration_completed = migration_v1_v2_completed(conn, &tables)?;
        let has_session_v2 = tables.contains("session_v2");
        let (family, event_has_type) = select_schema_family(
            dialect,
            migration_completed,
            has_session_v2,
            session_message,
            session_entry,
            message,
            part,
            message_part_join,
        )?;

        let session_table = if has_session_v2
            && (!tables.contains("session")
                || matches!(
                    family,
                    OpenCodeNativeSchemaFamily::SessionMessageSeq
                        | OpenCodeNativeSchemaFamily::SessionMessageSynthesizedSeq
                )) {
            "session_v2"
        } else {
            "session"
        };
        let session = table_capabilities(conn, session_table)?;
        require_identity_column(&session, session_table, "id")?;
        require_integer_column(&session, session_table, "time_created")?;
        require_integer_column(&session, session_table, "time_updated")?;

        let indexed_message_part_candidate = family == OpenCodeNativeSchemaFamily::MessagePart
            && index_has_column_prefix(conn, "message", &["session_id", "time_created", "id"])?
            && index_has_column_prefix(conn, "part", &["message_id", "id"])?;
        let mut event_validation_traversals = 0;
        let message_part_indexed_streaming = if indexed_message_part_candidate {
            event_validation_traversals += 1;
            !message_part_has_unsafe_relationships(conn)?
        } else {
            false
        };
        let event_validation_traversals = if message_part_indexed_streaming {
            validate_message_parent_rows(conn)?;
            event_validation_traversals + 1
        } else {
            validate_native_ordering_rows(conn, family)?;
            event_validation_traversals + native_validation_traversals(family)
        };
        let user_version = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let schema_version = conn.pragma_query_value(None, "schema_version", |row| row.get(0))?;
        let capability_digest = capability_digest(conn, user_version, family, bounded_payloads)?;
        Ok(Self {
            bounded_payloads,
            family,
            capability_digest,
            user_version,
            schema_version,
            session_table,
            session_columns: session.keys().cloned().collect(),
            has_session_part,
            event_has_type,
            preserve_legacy_session_identity: migration_completed
                && part.is_some()
                && (message.is_some_and(|(_, populated)| populated)
                    || part.is_some_and(|(_, populated)| populated)),
            message_part_indexed_streaming,
            event_validation_traversals,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn select_schema_family(
    dialect: &OpenCodeSqliteDialect,
    migration_completed: bool,
    has_session_v2: bool,
    session_message: Option<(OpenCodeNativeSchemaFamily, bool, CurrentTableRows)>,
    session_entry: Option<(OpenCodeNativeSchemaFamily, bool, CurrentTableRows)>,
    message: Option<(bool, bool)>,
    part: Option<(bool, bool)>,
    message_part_join: bool,
) -> Result<(OpenCodeNativeSchemaFamily, bool)> {
    // OpenCode leaves the v1 tables in place after upgrading. When v1 still has
    // data, it remains the authority until its durable completion marker is
    // written. In-progress, failed, malformed, and absent markers therefore
    // continue to read populated v1 tables.
    if !migration_completed {
        if message_part_join || part.is_some_and(|(_, populated)| populated) {
            return Ok((
                OpenCodeNativeSchemaFamily::MessagePart,
                part.is_some_and(|(has_type, _)| has_type),
            ));
        }
        if let Some((has_type, true)) = message {
            return Ok((OpenCodeNativeSchemaFamily::LegacyMessage, has_type));
        }
    }
    if migration_completed {
        if let Some((family, has_type, _)) = session_message {
            return Ok((family, has_type));
        }
    }
    let mut populated = Vec::new();
    if let Some((family, has_type, CurrentTableRows::ConversationBearing)) = session_message {
        populated.push((family, has_type));
    }
    if let Some((family, has_type, CurrentTableRows::ConversationBearing)) = session_entry {
        populated.push((family, has_type));
    }
    if message_part_join || part.is_some_and(|(_, populated)| populated) {
        populated.push((
            OpenCodeNativeSchemaFamily::MessagePart,
            part.is_some_and(|(has_type, _)| has_type),
        ));
    } else if let Some((has_type, true)) = message {
        populated.push((OpenCodeNativeSchemaFamily::LegacyMessage, has_type));
    }

    match populated.as_slice() {
        [selected] => return Ok(*selected),
        [] => {}
        _ => {
            let families = populated
                .iter()
                .map(|(family, _)| family.label())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(CaptureError::InvalidPayload(format!(
                "{} NativePath found ambiguous populated message schema families: {families}",
                dialect.display_name
            )));
        }
    }

    // An entirely empty database still has one stable schema identity. Table
    // presence is used only after proving that every supported representation
    // is empty, so an empty migration table can never hide populated history.
    if let Some((family, has_type, _)) =
        session_message.filter(|_| has_session_v2 || (part.is_none() && message.is_none()))
    {
        Ok((family, has_type))
    } else if !has_session_v2 && message.is_some() && part.is_some() {
        Ok((
            OpenCodeNativeSchemaFamily::MessagePart,
            part.is_some_and(|(has_type, _)| has_type),
        ))
    } else if let Some((family, has_type, _)) = session_message {
        Ok((family, has_type))
    } else if let Some((family, has_type, _)) = session_entry {
        Ok((family, has_type))
    } else if message.is_some() && part.is_some() {
        Ok((
            OpenCodeNativeSchemaFamily::MessagePart,
            part.is_some_and(|(has_type, _)| has_type),
        ))
    } else if let Some((has_type, _)) = message {
        Ok((OpenCodeNativeSchemaFamily::LegacyMessage, has_type))
    } else {
        Err(CaptureError::InvalidPayload(format!(
            "{} NativePath found no explicitly supported message schema family",
            dialect.display_name
        )))
    }
}

fn migration_v1_v2_completed(conn: &Connection, tables: &BTreeSet<String>) -> Result<bool> {
    // OpenCode's pre-split migration renames `session` to `session_v2` before
    // the durable migration marker is written. Its completion rule is
    // `!hasLegacySessions || phase == "completed"`, so an absent legacy
    // session table is itself authoritative.
    if !tables.contains("session") && tables.contains("session_v2") {
        return Ok(true);
    }
    if !tables.contains("kv") {
        return Ok(false);
    }
    let columns = table_capabilities(conn, "kv")?;
    if !columns.contains_key("key") || !columns.contains_key("value") {
        return Ok(false);
    }
    Ok(conn.query_row(
        "select exists(
             select 1 from kv
             where key = 'migration.v1-v2'
               and typeof(value) = 'text'
               and json_valid(value)
               and json_extract(value, '$.phase') = 'completed'
         )",
        [],
        |row| row.get::<_, bool>(0),
    )?)
}

fn sqlite_tables(conn: &Connection) -> Result<BTreeSet<String>> {
    let mut statement = conn.prepare(
        "select name from sqlite_schema
         where type = 'table' and name not like 'sqlite_%'
         order by name",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    rows.collect::<std::result::Result<BTreeSet<_>, _>>()
        .map_err(CaptureError::from)
}

fn table_has_rows(conn: &Connection, table: &str) -> Result<bool> {
    let sql = format!("select exists(select 1 from {table} limit 1)");
    Ok(conn.query_row(&sql, [], |row| row.get::<_, i64>(0))? != 0)
}

fn current_table_rows(
    conn: &Connection,
    table: &str,
    has_type_column: bool,
) -> Result<CurrentTableRows> {
    let column_type_marker = if has_type_column {
        format!(
            "case when typeof(type) = 'text'
                        and octet_length(type) <= {JSON_HINT_BYTES}
                  then {} in ({CONVERSATION_TYPES})
                  else 0 end",
            normalized_token_sql("type")
        )
    } else {
        "0".to_owned()
    };
    let role = normalized_token_sql("json_extract(data, '$.role')");
    let data_type = normalized_token_sql("json_extract(data, '$.type')");
    let sql = format!(
        "select case
             when not exists(select 1 from {table} limit 1) then 0
             when exists(
                 select 1 from {table}
                 where ({column_type_marker})
                    or case
                           when typeof(data) = 'text'
                                and octet_length(data) <= {MAX_PROVIDER_SQLITE_VALUE_BYTES}
                           then case
                                    when json_valid(data) then
                                        ({role} in ({CONVERSATION_ROLES})
                                         or {data_type} in ({CONVERSATION_TYPES}))
                                    else 0
                                end
                           else 0
                       end
                 limit 1
             ) then 2
             else 1
         end"
    );
    match conn.query_row(&sql, [], |row| row.get::<_, i64>(0))? {
        0 => Ok(CurrentTableRows::Empty),
        1 => Ok(CurrentTableRows::MetadataOnly),
        2 => Ok(CurrentTableRows::ConversationBearing),
        _ => Err(CaptureError::SystemInvariant(
            "OpenCode current-table conversation probe returned an invalid state",
        )),
    }
}

fn normalized_token_sql(value: &str) -> String {
    format!(
        "lower(replace(replace(replace(trim(cast({value} as text)), '_', ''), '-', ''), ' ', ''))"
    )
}

fn table_capabilities(
    conn: &Connection,
    table: &str,
) -> Result<BTreeMap<String, ColumnCapability>> {
    let sql = format!("pragma table_info(\"{}\")", table.replace('"', "\"\""));
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map([], |row| {
        Ok(ColumnCapability {
            name: row.get(1)?,
            declared_type: row.get::<_, String>(2)?.trim().to_ascii_uppercase(),
            not_null: row.get::<_, i64>(3)? != 0,
            primary_key_ordinal: row.get(5)?,
        })
    })?;
    let mut columns = BTreeMap::new();
    for row in rows {
        let capability = row?;
        columns.insert(capability.name.clone(), capability);
    }
    Ok(columns)
}

fn index_has_column_prefix(conn: &Connection, table: &str, expected: &[&str]) -> Result<bool> {
    let sql = format!("pragma index_list(\"{}\")", table.replace('"', "\"\""));
    let mut statement = conn.prepare(&sql)?;
    let indexes = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(1)?, row.get::<_, i64>(4)? != 0))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (index, partial) in indexes {
        if partial {
            continue;
        }
        let sql = format!("pragma index_xinfo(\"{}\")", index.replace('"', "\"\""));
        let mut statement = conn.prepare(&sql)?;
        let columns = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)? != 0,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, i64>(5)? != 0,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let key_columns = columns
            .iter()
            .filter(|(_, _, _, key)| *key)
            .collect::<Vec<_>>();
        if key_columns.len() >= expected.len()
            && key_columns.iter().zip(expected).all(
                |((column, descending, collation, _), expected)| {
                    column.as_deref() == Some(*expected)
                        && !descending
                        && collation
                            .as_deref()
                            .is_some_and(|collation| collation.eq_ignore_ascii_case("BINARY"))
                },
            )
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn require_message_columns(
    columns: &BTreeMap<String, ColumnCapability>,
    table: &str,
) -> Result<()> {
    require_identity_column(columns, table, "id")?;
    require_text_column(columns, table, "session_id")?;
    require_integer_column(columns, table, "time_created")?;
    require_integer_column(columns, table, "time_updated")?;
    require_text_column(columns, table, "data")
}

fn require_identity_column(
    columns: &BTreeMap<String, ColumnCapability>,
    table: &str,
    column: &str,
) -> Result<()> {
    let capability = require_text_column_value(columns, table, column)?;
    if capability.primary_key_ordinal != 1
        || columns
            .values()
            .filter(|column| column.primary_key_ordinal > 0)
            .count()
            != 1
    {
        return Err(CaptureError::InvalidPayload(format!(
            "OpenCode NativePath {table}.{column} must remain the single-column primary identity"
        )));
    }
    Ok(())
}

fn require_text_column(
    columns: &BTreeMap<String, ColumnCapability>,
    table: &str,
    column: &str,
) -> Result<()> {
    require_text_column_value(columns, table, column).map(|_| ())
}

fn require_text_column_value<'a>(
    columns: &'a BTreeMap<String, ColumnCapability>,
    table: &str,
    column: &str,
) -> Result<&'a ColumnCapability> {
    let capability = columns.get(column).ok_or_else(|| {
        CaptureError::InvalidPayload(format!(
            "OpenCode NativePath {table} is missing required column {column}"
        ))
    })?;
    if capability.declared_type != "TEXT" {
        return Err(CaptureError::InvalidPayload(format!(
            "OpenCode NativePath {table}.{column} changed identity/content type from TEXT"
        )));
    }
    Ok(capability)
}

fn require_integer_column(
    columns: &BTreeMap<String, ColumnCapability>,
    table: &str,
    column: &str,
) -> Result<()> {
    let capability = columns.get(column).ok_or_else(|| {
        CaptureError::InvalidPayload(format!(
            "OpenCode NativePath {table} is missing required ordering column {column}"
        ))
    })?;
    if capability.declared_type != "INTEGER" {
        return Err(CaptureError::InvalidPayload(format!(
            "OpenCode NativePath {table}.{column} changed ordering type from INTEGER"
        )));
    }
    Ok(())
}

fn validate_native_ordering_rows(
    conn: &Connection,
    family: OpenCodeNativeSchemaFamily,
) -> Result<()> {
    let table = family.event_table();
    let identity_invalid = format!(
        "select exists(
             select 1 from {table}
             where typeof(id) <> 'text' or trim(id) = ''
                or octet_length(id) > {MAX_NATIVE_IDENTITY_BYTES}
                or typeof(session_id) <> 'text' or trim(session_id) = ''
                or octet_length(session_id) > {MAX_NATIVE_IDENTITY_BYTES}
         )"
    );
    if conn.query_row(&identity_invalid, [], |row| row.get::<_, i64>(0))? != 0 {
        return Err(CaptureError::InvalidPayload(format!(
            "OpenCode NativePath {table} contains an unsafe native identity/order key"
        )));
    }
    if family == OpenCodeNativeSchemaFamily::MessagePart {
        let relationship_key_invalid: i64 = conn.query_row(
            &format!(
                "select exists(
                     select 1 from part
                     where typeof(message_id) <> 'text' or trim(message_id) = ''
                        or octet_length(message_id) > {MAX_NATIVE_IDENTITY_BYTES}
                 )"
            ),
            [],
            |row| row.get(0),
        )?;
        if relationship_key_invalid != 0 {
            return Err(CaptureError::InvalidPayload(
                "OpenCode NativePath part.message_id is not a safe native relationship key"
                    .to_owned(),
            ));
        }
        validate_message_parent_rows(conn)?;
    }
    let ordering_invalid = match family {
        OpenCodeNativeSchemaFamily::SessionMessageSeq => format!(
            "select exists(
                 select 1 from {table}
                 where typeof(seq) <> 'integer' or seq < 0
                    or typeof(time_created) <> 'integer'
                    or typeof(time_updated) <> 'integer'
             )"
        ),
        OpenCodeNativeSchemaFamily::SessionMessageSynthesizedSeq
        | OpenCodeNativeSchemaFamily::SessionEntry
        | OpenCodeNativeSchemaFamily::LegacyMessage
        | OpenCodeNativeSchemaFamily::MessagePart => format!(
            "select exists(
                 select 1 from {table}
                 where typeof(time_created) <> 'integer'
                    or typeof(time_updated) <> 'integer'
             )"
        ),
    };
    if conn.query_row(&ordering_invalid, [], |row| row.get::<_, i64>(0))? != 0 {
        return Err(CaptureError::InvalidPayload(format!(
            "OpenCode NativePath {table} contains a non-integer native ordering value"
        )));
    }
    Ok(())
}

fn validate_message_parent_rows(conn: &Connection) -> Result<()> {
    let parent_order_invalid: i64 = conn.query_row(
        &format!(
            "select exists(
                 select 1 from message
                 where typeof(id) <> 'text' or trim(id) = ''
                    or octet_length(id) > {MAX_NATIVE_IDENTITY_BYTES}
                    or typeof(session_id) <> 'text' or trim(session_id) = ''
                    or octet_length(session_id) > {MAX_NATIVE_IDENTITY_BYTES}
                    or typeof(time_created) <> 'integer'
                    or typeof(time_updated) <> 'integer'
             )"
        ),
        [],
        |row| row.get(0),
    )?;
    if parent_order_invalid != 0 {
        return Err(CaptureError::InvalidPayload(
            "OpenCode NativePath message parent identity/order rows are unsafe".to_owned(),
        ));
    }
    Ok(())
}

fn message_part_has_unsafe_relationships(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "select exists(
             select 1 from part p
             left join message m on m.id = p.message_id
             where m.id is null
                or cast(m.session_id as text) <> cast(p.session_id as text)
             limit 1
         )",
        [],
        |row| row.get::<_, i64>(0),
    )? != 0)
}

fn native_validation_traversals(family: OpenCodeNativeSchemaFamily) -> u64 {
    match family {
        OpenCodeNativeSchemaFamily::SessionMessageSeq => 2,
        OpenCodeNativeSchemaFamily::MessagePart => 4,
        OpenCodeNativeSchemaFamily::SessionMessageSynthesizedSeq
        | OpenCodeNativeSchemaFamily::SessionEntry
        | OpenCodeNativeSchemaFamily::LegacyMessage => 2,
    }
}

fn capability_digest(
    conn: &Connection,
    user_version: i64,
    selected_family: OpenCodeNativeSchemaFamily,
    bounded_payloads: bool,
) -> Result<String> {
    let table_names = sqlite_tables(conn)?;
    let mut tables = BTreeMap::new();
    for table in &table_names {
        let sql = format!("pragma table_info(\"{}\")", table.replace('"', "\"\""));
        let mut statement = conn.prepare(&sql)?;
        let mut columns = statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if bounded_payloads && PAYLOAD_TABLES.contains(&table.as_str()) {
            columns.retain(|column| {
                column != crate::provider_sources::SqliteSourceColumnBound::BYTES_COLUMN
            });
        }
        tables.insert(table.clone(), columns);
    }
    let candidate_families = CANDIDATE_FAMILY_TABLES
        .iter()
        .copied()
        .filter(|table| table_names.contains(*table))
        .collect::<Vec<_>>();
    let mut populated = BTreeMap::new();
    for table in &candidate_families {
        populated.insert(*table, table_has_rows(conn, table)?);
    }
    let message_part_join = if table_names.contains("message") && table_names.contains("part") {
        conn.query_row(
            "select exists(
                 select 1 from message m
                 join part p on m.id = p.message_id
                 limit 1
             )",
            [],
            |row| row.get::<_, i64>(0),
        )? != 0
    } else {
        false
    };
    let capabilities = json!({
        "candidate_families": candidate_families,
        "message_part_join": message_part_join,
        "populated": populated,
        "selected_family": selected_family.label(),
        "session_message_seq": tables
            .get("session_message")
            .is_some_and(|columns| columns.iter().any(|column| column == "seq")),
        "tables": tables,
        "user_version": user_version,
    });
    let canonical = serde_json::to_vec(&capabilities).map_err(|error| {
        CaptureError::InvalidPayload(format!(
            "OpenCode capability digest serialization failed: {error}"
        ))
    })?;
    let mut hasher = Sha256::new();
    hasher.update(canonical);
    hasher.update(b"\n");
    Ok(hex_digest(hasher.finalize().into()))
}

pub(super) fn hex_digest(digest: [u8; 32]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use rusqlite::{params, Connection};
    use serde_json::json;

    use super::*;
    use crate::provider::providers::opencode::OPENCODE_SQLITE_DIALECT;

    #[derive(Clone, Copy)]
    enum CurrentTable {
        SessionMessage,
        SessionEntry,
    }

    impl CurrentTable {
        fn name(self) -> &'static str {
            match self {
                Self::SessionMessage => "session_message",
                Self::SessionEntry => "session_entry",
            }
        }

        fn create(self, conn: &Connection) {
            let schema = match self {
                Self::SessionMessage => {
                    "create table session_message (
                         id text primary key,
                         session_id text not null,
                         type text not null,
                         seq integer not null,
                         time_created integer not null,
                         time_updated integer not null,
                         data text not null
                     );"
                }
                Self::SessionEntry => {
                    "create table session_entry (
                         id text primary key,
                         session_id text not null,
                         type text not null,
                         time_created integer not null,
                         time_updated integer not null,
                         data text not null
                     );"
                }
            };
            conn.execute_batch(schema).unwrap();
        }

        fn insert(self, conn: &Connection, index: i64, entry_type: &str, data: &str) {
            match self {
                Self::SessionMessage => {
                    conn.execute(
                        "insert into session_message
                         (id, session_id, type, seq, time_created, time_updated, data)
                         values (?1, 'session-1', ?2, ?3, ?4, ?4, ?5)",
                        params![
                            format!("current-{index}"),
                            entry_type,
                            index + 1,
                            index,
                            data
                        ],
                    )
                    .unwrap();
                }
                Self::SessionEntry => {
                    conn.execute(
                        "insert into session_entry
                         (id, session_id, type, time_created, time_updated, data)
                         values (?1, 'session-1', ?2, ?3, ?3, ?4)",
                        params![format!("current-{index}"), entry_type, index, data],
                    )
                    .unwrap();
                }
            }
        }
    }

    fn mixed_schema(current: CurrentTable) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "create table session (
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
             insert into session values ('session-1', 1, 1);",
        )
        .unwrap();
        current.create(&conn);
        conn.execute(
            "insert into message values ('message-1', 'session-1', 2, 2, ?1)",
            [json!({"role": "user", "time": {"created": 2}}).to_string()],
        )
        .unwrap();
        conn.execute(
            "insert into part values ('part-1', 'message-1', 'session-1', 3, 3, ?1)",
            [json!({"type": "text", "text": "durable conversation"}).to_string()],
        )
        .unwrap();
        conn
    }

    #[test]
    fn metadata_only_current_rows_do_not_hide_message_part_history() {
        for current in [CurrentTable::SessionMessage, CurrentTable::SessionEntry] {
            let conn = mixed_schema(current);
            for index in 0..29 {
                let (entry_type, data) = if index % 2 == 0 {
                    (
                        "agent-switched",
                        json!({"agent": "build", "time": {"created": index}}),
                    )
                } else {
                    (
                        "model-switched",
                        json!({
                            "model": {"id": "gpt-5", "providerID": "openai"},
                            "time": {"created": index}
                        }),
                    )
                };
                current.insert(&conn, index, entry_type, &data.to_string());
            }

            let current_rows: i64 = conn
                .query_row(
                    &format!("select count(*) from {}", current.name()),
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(current_rows, 29);
            let schema = OpenCodeNativeSchema::probe(&conn, &OPENCODE_SQLITE_DIALECT).unwrap();
            assert_eq!(schema.family, OpenCodeNativeSchemaFamily::MessagePart);
        }
    }

    #[test]
    fn incomplete_migration_keeps_v1_as_authority() {
        let session_message = mixed_schema(CurrentTable::SessionMessage);
        CurrentTable::SessionMessage.insert(
            &session_message,
            0,
            "assistant",
            &json!({"agent": "build", "model": {"id": "gpt-5"}, "time": {"created": 0}})
                .to_string(),
        );
        let schema =
            OpenCodeNativeSchema::probe(&session_message, &OPENCODE_SQLITE_DIALECT).unwrap();
        assert_eq!(schema.family, OpenCodeNativeSchemaFamily::MessagePart);

        let session_entry = mixed_schema(CurrentTable::SessionEntry);
        CurrentTable::SessionEntry.insert(
            &session_entry,
            0,
            "label",
            &json!({"role": "user", "time": {"created": 0}}).to_string(),
        );
        let schema = OpenCodeNativeSchema::probe(&session_entry, &OPENCODE_SQLITE_DIALECT).unwrap();
        assert_eq!(schema.family, OpenCodeNativeSchemaFamily::MessagePart);
    }

    #[test]
    fn populated_message_part_wins_over_empty_current_table() {
        let conn = mixed_schema(CurrentTable::SessionMessage);
        let schema = OpenCodeNativeSchema::probe(&conn, &OPENCODE_SQLITE_DIALECT).unwrap();
        assert_eq!(schema.family, OpenCodeNativeSchemaFamily::MessagePart);
    }

    #[test]
    fn completed_migration_makes_v2_the_sole_authority() {
        let conn = mixed_schema(CurrentTable::SessionMessage);
        conn.execute_batch(
            "create table kv (key text primary key, value text not null,
                              time_created integer not null, time_updated integer not null);
             insert into kv values ('migration.v1-v2', '{\"phase\":\"completed\"}', 1, 1);",
        )
        .unwrap();
        CurrentTable::SessionMessage.insert(
            &conn,
            0,
            "assistant",
            &json!({"agent": "build", "time": {"created": 0}}).to_string(),
        );
        let schema = OpenCodeNativeSchema::probe(&conn, &OPENCODE_SQLITE_DIALECT).unwrap();
        assert_eq!(schema.family, OpenCodeNativeSchemaFamily::SessionMessageSeq);
        assert_eq!(schema.session_table, "session");
    }
}
