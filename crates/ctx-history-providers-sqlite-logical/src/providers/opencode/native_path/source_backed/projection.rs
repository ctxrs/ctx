use super::*;
use ctx_history_core::{
    admit_optional_metadata_text, admit_optional_provider_call_id, admit_provider_declared_fact,
    ActivityInvocation, ActivityJsonCapture, ActivityResult, ActivityTextCapture, AgentScope,
    CoreActivity, LiteralFactKind, ProviderDeclaredFact, ProviderNativeSessionRelationship,
    CORE_ACTIVITY_REVISION,
};

pub(super) fn source_backed_retained_event_kind(
    effective_type: &str,
    role: &str,
    body: &serde_json::Value,
) -> OpenCodeNativeEventKind {
    if matches!(
        effective_type,
        "result"
            | "toolresult"
            | "toolresponse"
            | "commandresult"
            | "output"
            | "tooloutput"
            | "commandoutput"
    ) || effective_type.ends_with("result")
        || role == "tool" && !opencode_has_input(body)
    {
        return OpenCodeNativeEventKind::ToolOutput;
    }
    // A v2 assistant message can contain prose/reasoning alongside tool
    // blocks. Keep the message classification so that prose remains indexed.
    if role == "assistant" && body.get("content").is_some() {
        return OpenCodeNativeEventKind::Message;
    }
    if matches!(
        effective_type,
        "tool" | "tool_call" | "tool-call" | "tool_use" | "tooluse" | "shell"
    ) || json_contains_tool_call(body)
    {
        OpenCodeNativeEventKind::ToolCall
    } else if matches!(effective_type, "reasoning" | "summary") {
        OpenCodeNativeEventKind::Summary
    } else if matches!(role, "user" | "assistant")
        || matches!(effective_type, "user" | "assistant" | "text")
    {
        OpenCodeNativeEventKind::Message
    } else {
        OpenCodeNativeEventKind::Notice
    }
}

fn opencode_has_input(body: &serde_json::Value) -> bool {
    body.pointer("/state/input").is_some()
        || body.get("input").is_some()
        || body.get("arguments").is_some()
        || body.get("command").is_some()
        || body.get("toolCall").is_some()
        || body.get("tool_calls").is_some()
}

fn json_contains_tool_call(body: &serde_json::Value) -> bool {
    body.get("tool_calls").is_some()
        || body.get("toolCall").is_some()
        || body.get("tool_call").is_some()
        || body
            .get("content")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|blocks| {
                blocks.iter().any(|block| {
                    matches!(
                        block.get("type").and_then(serde_json::Value::as_str),
                        Some("tool" | "tool_use" | "toolCall" | "tool_call")
                    )
                })
            })
}

pub(super) fn source_backed_retained_searchable_text(
    kind: OpenCodeNativeEventKind,
    effective_type: &str,
    body: &serde_json::Value,
) -> String {
    if let Some(text) = body.get("text").and_then(serde_json::Value::as_str) {
        return text.to_owned();
    }
    if let Some(text) = body.get("summary").and_then(serde_json::Value::as_str) {
        return text.to_owned();
    }
    if kind == OpenCodeNativeEventKind::ToolCall {
        let tool = body
            .get("tool")
            .or_else(|| body.get("name"))
            .and_then(serde_json::Value::as_str)
            .filter(|tool| !tool.is_empty())
            .unwrap_or(if effective_type == "shell" {
                "shell"
            } else {
                "tool"
            });
        let command = body
            .pointer("/state/input/command")
            .or_else(|| body.pointer("/input/command"))
            .or_else(|| body.get("command"))
            .and_then(serde_json::Value::as_str)
            .filter(|command| !command.is_empty());
        return command.map_or_else(
            || format!("tool call: {tool}"),
            |command| format!("{tool}\n{command}"),
        );
    }
    if let Some(content) = body.get("content") {
        let text = match content {
            serde_json::Value::String(value) => value.clone(),
            serde_json::Value::Array(values) => {
                let text = values
                    .iter()
                    .filter_map(|value| {
                        value
                            .get("text")
                            .and_then(serde_json::Value::as_str)
                            .filter(|text| !text.is_empty())
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.is_empty() {
                    text
                } else {
                    content_tool_searchable_text(values)
                }
            }
            _ => String::new(),
        };
        if !text.is_empty() {
            return text;
        }
    }
    effective_type.to_owned()
}

fn content_tool_searchable_text(values: &[serde_json::Value]) -> String {
    values
        .iter()
        .filter_map(|block| {
            let is_tool = matches!(
                block.get("type").and_then(serde_json::Value::as_str),
                Some("tool" | "tool_use" | "toolCall" | "tool_call")
            );
            if !is_tool {
                return None;
            }
            let tool = block
                .get("name")
                .or_else(|| block.get("tool"))
                .and_then(serde_json::Value::as_str)
                .filter(|tool| !tool.is_empty());
            let command = block
                .pointer("/state/input/command")
                .or_else(|| block.pointer("/input/command"))
                .or_else(|| block.get("command"))
                .and_then(serde_json::Value::as_str)
                .filter(|command| !command.is_empty());
            match (tool, command) {
                (Some(tool), Some(command)) => Some(format!("{tool}\n{command}")),
                (Some(tool), None) => Some(format!("tool call: {tool}")),
                (None, Some(command)) => Some(command.to_owned()),
                (None, None) => None,
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn strip_attachment_bytes(body: &mut serde_json::Value) {
    match body {
        serde_json::Value::Object(object) => {
            if object
                .get("type")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|kind| kind.eq_ignore_ascii_case("file"))
            {
                strip_file_attachment_fields(object);
            }
            if let Some(files) = object
                .get_mut("files")
                .and_then(serde_json::Value::as_array_mut)
            {
                for file in files {
                    if let Some(file) = file.as_object_mut() {
                        strip_file_attachment_fields(file);
                    }
                }
            }
            for value in object.values_mut() {
                strip_attachment_bytes(value);
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                strip_attachment_bytes(value);
            }
        }
        _ => {}
    }
}

fn strip_file_attachment_fields(object: &mut serde_json::Map<String, serde_json::Value>) {
    object.remove("data");
    for key in ["uri", "url"] {
        if object
            .get(key)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|value| {
                value
                    .trim_start()
                    .as_bytes()
                    .get(..5)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"data:"))
            })
        {
            object.remove(key);
        }
    }
}

pub(super) fn decode_source_event_row(
    row: &Row<'_>,
    schema: &OpenCodeNativeSchema,
    dialect: &OpenCodeSqliteDialect,
    hydrated_payload: Option<(SqliteSourceValue, SqliteSourceValue)>,
    session_parts: Option<&mut SessionPartPayload>,
) -> OpenCodeSourceBackedResult<SourceEventRow> {
    match row.get::<_, i64>(13)? {
        0 => {}
        1 => {
            return Err(CaptureError::InvalidPayload(format!(
                "OpenCode NativePath {} contains an unsafe native identity/order key",
                schema.family.event_table()
            ))
            .into())
        }
        2 => {
            return Err(CaptureError::InvalidPayload(
                "OpenCode NativePath part.message_id is not a safe native relationship key"
                    .to_owned(),
            )
            .into())
        }
        3 => {
            return Err(CaptureError::InvalidPayload(format!(
                "OpenCode NativePath {} contains a non-integer native ordering value",
                schema.family.event_table()
            ))
            .into())
        }
        4 => {
            return Err(CaptureError::InvalidPayload(
                "OpenCode NativePath message parent identity/order rows are unsafe".to_owned(),
            )
            .into())
        }
        _ => {
            return Err(CaptureError::SystemInvariant(
                "OpenCode source-backed row returned an unknown native validation code",
            )
            .into())
        }
    }
    let native_identity: String = row.get(0)?;
    let message_identity: String = row.get(1)?;
    let session_identity: String = row.get(2)?;
    let order_tag: i64 = row.get(3)?;
    let order_a: i64 = row.get(4)?;
    let order_b: i64 = row.get(5)?;
    let time_created: i64 = row.get(6)?;
    let time_updated: i64 = row.get(7)?;
    let mut content_bytes = u64::try_from(row.get::<_, i64>(8)?).map_err(|_| {
        CaptureError::InvalidPayload("OpenCode-family content byte count is negative".to_owned())
    })?;
    let column_type: String = row.get(9)?;
    let oversized_text = row.get::<_, i64>(10)?;
    if oversized_text & !KNOWN_OVERSIZED_TEXT != 0 {
        return Err(CaptureError::SystemInvariant(
            "OpenCode source-backed row returned an unknown oversized-text disposition",
        )
        .into());
    }
    let (mut source_data, parent_source_data) = hydrated_payload.unwrap_or((
        SqliteSourceValue::from_ref(row.get_ref(12)?),
        SqliteSourceValue::from_ref(row.get_ref(14)?),
    ));
    let session_part_disposition = if let Some(parts) = session_parts {
        content_bytes = content_bytes
            .checked_add(parts.original_bytes)
            .ok_or(OpenCodeSourceBackedError::CountOverflow)?;
        source_data = parts.merge_into(source_data, column_type.as_str());
        Some(parts.disposition)
    } else {
        None
    };
    let (mut projection, has_explicit_event_time) = project_sqlite_json(
        &source_data,
        &parent_source_data,
        &column_type,
        schema.family,
        dialect,
        oversized_text,
    );
    if let Some(disposition) = session_part_disposition {
        projection = apply_session_part_rejection(projection, disposition, &column_type);
    }
    let mut relationship_code = row.get::<_, i64>(15)?;
    if relationship_code == 0
        && session_part_disposition
            .is_some_and(|disposition| disposition & SESSION_PART_SESSION_MISMATCH != 0)
    {
        relationship_code = 3;
    }
    if !has_explicit_event_time {
        if let Err(error) = provider_required_timestamp_millis(
            time_created,
            dialect.session_message_time_created_field,
        ) {
            projection = OpenCodeJsonProjection::RejectedWithReason(
                OpenCodeNativeRejectionKind::InvalidTimestamp,
                error.to_string(),
            );
        }
    }
    // Relationship failures are the outermost fail-closed classification in
    // the provider contract. Preserve that precedence even when malformed
    // payload or timestamp evidence is present in the same unsafe row.
    projection = apply_relationship_rejection(projection, relationship_code)?;
    Ok(SourceEventRow {
        source_rowid: row.get(11)?,
        native_order: source_backed_decode_order(
            order_tag,
            &session_identity,
            &message_identity,
            &native_identity,
            order_a,
            order_b,
        )?,
        native_identity,
        message_identity,
        session_identity,
        time_created,
        time_updated,
        content_bytes,
        projection,
        source_data,
        parent_source_data,
    })
}

#[derive(Debug, Default)]
pub(super) struct SessionPartPayload {
    pub(super) content: Vec<serde_json::Value>,
    pub(super) original_bytes: u64,
    pub(super) hydrated_bytes: u64,
    pub(super) disposition: i64,
}

impl SessionPartPayload {
    pub(super) fn merge_into(
        &mut self,
        source_data: SqliteSourceValue,
        column_type: &str,
    ) -> SqliteSourceValue {
        if self.disposition != 0 || !column_type.eq_ignore_ascii_case("assistant") {
            return source_data;
        }
        let Some(bytes) = source_data.exact_text() else {
            return source_data;
        };
        let Ok(raw) = std::str::from_utf8(bytes) else {
            return source_data;
        };
        if super::super::json::json_has_duplicate_keys(raw) {
            return source_data;
        }
        let Ok(mut body) = serde_json::from_str::<serde_json::Value>(raw) else {
            return source_data;
        };
        let Some(object) = body.as_object_mut() else {
            return source_data;
        };
        let mut content = match object.remove("content") {
            None | Some(serde_json::Value::Null) => Vec::new(),
            Some(serde_json::Value::Array(values)) => values,
            Some(_) => {
                self.disposition |= SESSION_PART_MALFORMED_JSON;
                return source_data;
            }
        };
        let mut merged = std::mem::take(&mut self.content);
        merged.append(&mut content);
        object.insert("content".to_owned(), serde_json::Value::Array(merged));
        match serde_json::to_vec(&body) {
            Ok(value) => SqliteSourceValue::Text(value),
            Err(_) => source_data,
        }
    }
}

fn apply_session_part_rejection(
    projection: OpenCodeJsonProjection,
    disposition: i64,
    column_type: &str,
) -> OpenCodeJsonProjection {
    if disposition & SESSION_PART_UNSUPPORTED_STORAGE != 0 {
        OpenCodeJsonProjection::Rejected(OpenCodeNativeRejectionKind::UnsupportedStorageClass)
    } else if disposition & SESSION_PART_OVERSIZED_TEXT != 0 {
        OpenCodeJsonProjection::Rejected(OpenCodeNativeRejectionKind::OversizedRetainedContent)
    } else if disposition & SESSION_PART_MALFORMED_JSON != 0 {
        super::super::json::malformed_json_projection(column_type)
    } else {
        projection
    }
}

fn apply_relationship_rejection(
    projection: OpenCodeJsonProjection,
    relationship_code: i64,
) -> OpenCodeSourceBackedResult<OpenCodeJsonProjection> {
    Ok(match relationship_code {
        0 => projection,
        1 => OpenCodeJsonProjection::Rejected(OpenCodeNativeRejectionKind::MissingSession),
        2 => OpenCodeJsonProjection::Rejected(OpenCodeNativeRejectionKind::MissingMessage),
        3 => OpenCodeJsonProjection::Rejected(
            OpenCodeNativeRejectionKind::SessionRelationshipMismatch,
        ),
        _ => {
            return Err(CaptureError::SystemInvariant(
                "OpenCode source-backed row returned an unknown relationship code",
            )
            .into())
        }
    })
}

fn project_sqlite_json(
    source_data: &SqliteSourceValue,
    parent_source_data: &SqliteSourceValue,
    column_type: &str,
    family: OpenCodeNativeSchemaFamily,
    dialect: &OpenCodeSqliteDialect,
    oversized_text: i64,
) -> (OpenCodeJsonProjection, bool) {
    if oversized_text & SOURCE_OVERSIZED_TEXT != 0 {
        return (
            OpenCodeJsonProjection::Rejected(OpenCodeNativeRejectionKind::OversizedRetainedContent),
            false,
        );
    }
    let Some(source_bytes) = source_data.exact_text() else {
        return (
            OpenCodeJsonProjection::Rejected(OpenCodeNativeRejectionKind::UnsupportedStorageClass),
            false,
        );
    };
    if source_bytes.len() > MAX_PROVIDER_SQLITE_VALUE_BYTES {
        return (
            OpenCodeJsonProjection::Rejected(OpenCodeNativeRejectionKind::OversizedRetainedContent),
            false,
        );
    }
    let Ok(source_text) = std::str::from_utf8(source_bytes) else {
        return (
            super::super::json::malformed_json_projection(column_type),
            false,
        );
    };
    let parent_text = if family == OpenCodeNativeSchemaFamily::MessagePart {
        if oversized_text & PARENT_OVERSIZED_TEXT != 0 {
            return (
                OpenCodeJsonProjection::Rejected(
                    OpenCodeNativeRejectionKind::OversizedRetainedContent,
                ),
                false,
            );
        }
        let Some(parent_bytes) = parent_source_data.exact_text() else {
            return (
                OpenCodeJsonProjection::Rejected(
                    OpenCodeNativeRejectionKind::UnsupportedStorageClass,
                ),
                false,
            );
        };
        if parent_bytes.len() > MAX_PROVIDER_SQLITE_VALUE_BYTES {
            return (
                OpenCodeJsonProjection::Rejected(
                    OpenCodeNativeRejectionKind::OversizedRetainedContent,
                ),
                false,
            );
        }
        let Ok(parent_text) = std::str::from_utf8(parent_bytes) else {
            return (
                super::super::json::malformed_json_projection(column_type),
                false,
            );
        };
        Some(parent_text)
    } else {
        None
    };
    let mut has_explicit_event_time = false;
    let projection = super::super::json::project_json(
        source_text,
        column_type,
        parent_text,
        family,
        dialect,
        &mut has_explicit_event_time,
    );
    (projection, has_explicit_event_time)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn core_record(
    source: &SourceKey,
    family: OpenCodeNativeSchemaFamily,
    _source_path: &Path,
    session: &SourceSession,
    event: SourceEventRow,
    retained: OpenCodeRetainedJson,
    next_sequence: &mut u64,
) -> OpenCodeSourceBackedResult<CoreRecord> {
    event
        .source_data
        .exact_text()
        .ok_or(OpenCodeSourceBackedError::MissingExactText)?;
    let normalized_time = retained
        .body
        .pointer("/time/created")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(event.time_created);
    let native_record_identity = source_backed_native_record_identity(
        family,
        &event.message_identity,
        &event.native_identity,
    );
    let identity_semantics = family.identity_semantics();
    let native_item_key = if family == OpenCodeNativeSchemaFamily::MessagePart {
        NativeItemKey::composite(
            identity_semantics,
            vec![
                TypedKey::utf8(event.message_identity.clone())?,
                TypedKey::utf8(event.native_identity.clone())?,
            ],
        )?
    } else {
        NativeItemKey::native_id(identity_semantics, TypedKey::utf8(native_record_identity)?)?
    };
    let event_id = derive_event_id(EventIdentityInput {
        source,
        session_id: session.session_id,
        logical_item_kind: LOGICAL_EVENT_KIND,
        native_item_key: &native_item_key,
        subrecord_selector: None,
    })?;
    let native_event_id = TypedKey::utf8(event.native_identity.clone())?;

    let kind =
        source_backed_retained_event_kind(&retained.effective_type, &retained.role, &retained.body);
    let mut structured_body = retained.body.clone();
    strip_attachment_bytes(&mut structured_body);
    let searchable =
        source_backed_retained_searchable_text(kind, &retained.effective_type, &structured_body);
    let body = if searchable.is_empty() {
        if retained.effective_type == "user" && structured_body.get("files").is_some() {
            String::new()
        } else {
            serde_json::to_string(&structured_body).map_err(|error| {
                CaptureError::InvalidPayload(format!(
                    "OpenCode retained JSON could not be rendered exactly: {error}"
                ))
            })?
        }
    } else {
        searchable
    };
    let event_sequence = *next_sequence;
    let mut record = CoreRecord::new_selected(
        event_id,
        session.session_id,
        source.clone(),
        event_sequence,
        event_kind_label(kind),
        PARSER_REVISION,
        body,
    )?;
    if let Some(parent_session_id) = session.parent_session_id {
        record.parent_session_id = Some(parent_session_id);
        record.session_relationship = Some(ProviderNativeSessionRelationship::Delegated);
        record.agent_scope = Some(AgentScope::Subagent);
    } else {
        record.agent_scope = Some(AgentScope::Primary);
    }
    record.provider_session_id = Some(session.native_identity.clone());
    record.native_event_id = Some(native_event_id);
    record.occurred_at_unix_ms = Some(normalized_time);
    record.role = admit_optional_metadata_text(Some(retained.role.clone()));
    let mut facts = Vec::new();
    if let Some(directory) = session.directory.clone() {
        if let Some(fact) =
            admit_provider_declared_fact(LiteralFactKind::SessionCwd, directory, facts.len())
        {
            facts.push(fact);
        }
    }
    if let Some(branch) = session.branch.clone() {
        if let Some(fact) =
            admit_provider_declared_fact(LiteralFactKind::Branch, branch, facts.len())
        {
            facts.push(fact);
        }
    }
    collect_opencode_facts(&structured_body, &mut facts);
    let (provider_call_id, invocation, result) =
        opencode_activity(kind, &structured_body, normalized_time);
    record.content.structured_content = Some(structured_body);
    let retained_linked_activity = invocation.is_some() || result.is_some();
    if invocation.is_some() || result.is_some() || !facts.is_empty() {
        record.content.activity = Some(CoreActivity {
            revision: CORE_ACTIVITY_REVISION,
            provider_call_id,
            invocation,
            result,
            facts,
        });
    }
    record
        .content
        .omit_provider_declared_facts_if_aggregate_exceeds_limit()?;
    if !matches!(
        kind,
        OpenCodeNativeEventKind::ToolCall | OpenCodeNativeEventKind::ToolOutput
    ) || retained_linked_activity
    {
        record
            .content
            .omit_structured_content_if_aggregate_exceeds_limit()?;
    }
    record.validate_contract()?;
    *next_sequence = checked_add(*next_sequence, 1)?;
    Ok(record)
}

fn collect_opencode_facts(value: &serde_json::Value, facts: &mut Vec<ProviderDeclaredFact>) {
    const MAX_EXPLICIT_FACTS: usize = 64;
    let maximum = facts.len().saturating_add(MAX_EXPLICIT_FACTS);
    fn visit(
        value: &serde_json::Value,
        key: Option<&str>,
        facts: &mut Vec<ProviderDeclaredFact>,
        maximum: usize,
    ) {
        if facts.len() >= maximum {
            return;
        }
        let kind = match key.map(str::to_ascii_lowercase).as_deref() {
            Some("path" | "file" | "file_path" | "filepath") => Some(LiteralFactKind::File),
            Some("cwd" | "workdir" | "working_directory") => Some(LiteralFactKind::ToolWorkdir),
            Some("command" | "cmd") => Some(LiteralFactKind::Command),
            Some("url" | "uri") => Some(LiteralFactKind::Url),
            _ => None,
        };
        if let Some(kind) = kind {
            collect_opencode_fact_values(kind, value, facts, maximum);
        }
        match value {
            serde_json::Value::Object(object) => {
                for (child_key, child) in object {
                    if child_key.eq_ignore_ascii_case("files")
                        && key.is_some_and(|key| key.eq_ignore_ascii_case("snapshot"))
                    {
                        collect_opencode_fact_values(LiteralFactKind::File, child, facts, maximum);
                    }
                    visit(child, Some(child_key), facts, maximum);
                    if facts.len() >= maximum {
                        return;
                    }
                }
            }
            serde_json::Value::Array(values) => {
                for child in values {
                    visit(child, None, facts, maximum);
                    if facts.len() >= maximum {
                        return;
                    }
                }
            }
            _ => {}
        }
    }
    visit(value, None, facts, maximum);
}

fn collect_opencode_fact_values(
    kind: LiteralFactKind,
    value: &serde_json::Value,
    facts: &mut Vec<ProviderDeclaredFact>,
    maximum: usize,
) {
    if facts.len() >= maximum {
        return;
    }
    match value {
        serde_json::Value::String(value) => {
            if kind == LiteralFactKind::Url
                && (value
                    .get(..5)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
                    || value
                        .get(..6)
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("media:")))
            {
                return;
            }
            if !facts
                .iter()
                .any(|existing| existing.kind == kind && existing.value == *value)
            {
                if let Some(fact) = admit_provider_declared_fact(kind, value.clone(), facts.len()) {
                    facts.push(fact);
                }
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                collect_opencode_fact_values(kind, value, facts, maximum);
            }
        }
        _ => {}
    }
}

fn opencode_activity(
    kind: OpenCodeNativeEventKind,
    body: &serde_json::Value,
    occurred_at_unix_ms: i64,
) -> (
    Option<TypedKey>,
    Option<ActivityInvocation>,
    Option<ActivityResult>,
) {
    let provider_call_id = admit_optional_provider_call_id(unique_opencode_string(
        body,
        &[
            "/call_id",
            "/callId",
            "/callID",
            "/tool_call_id",
            "/toolCallId",
            "/state/call_id",
            "/state/callId",
            "/id",
        ],
    ));
    let Some(provider_call_id) = provider_call_id else {
        return (None, None, None);
    };
    if kind == OpenCodeNativeEventKind::ToolCall {
        let tool = admit_optional_metadata_text(unique_opencode_string(
            body,
            &["/tool", "/tool_name", "/toolName", "/name"],
        ));
        let Some(tool) = tool else {
            return (None, None, None);
        };
        let arguments =
            opencode_json_alias_capture(body, &["/state/input", "/input", "/arguments"]);
        return (
            Some(provider_call_id),
            Some(ActivityInvocation {
                protocol: None,
                server: None,
                tool,
                arguments,
                started_at_unix_ms: Some(occurred_at_unix_ms),
            }),
            None,
        );
    }
    if kind != OpenCodeNativeEventKind::ToolOutput {
        return (None, None, None);
    }
    (
        Some(provider_call_id),
        None,
        Some(ActivityResult {
            status: admit_optional_metadata_text(unique_opencode_string(
                body,
                &["/state/status", "/status", "/state/outcome", "/outcome"],
            )),
            completed_at_unix_ms: Some(occurred_at_unix_ms),
            duration_ns: None,
            text: ActivityTextCapture::NormalizedBody,
            structured_content: ActivityJsonCapture::Present {
                value: body.clone(),
            },
        }),
    )
}

fn unique_opencode_string(body: &serde_json::Value, pointers: &[&str]) -> Option<String> {
    let mut selected = None::<&str>;
    for pointer in pointers {
        let Some(value) = body.pointer(pointer).and_then(serde_json::Value::as_str) else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        if selected.is_some_and(|selected| selected != value) {
            return None;
        }
        selected = Some(value);
    }
    selected.map(str::to_owned)
}

fn opencode_json_alias_capture(body: &serde_json::Value, pointers: &[&str]) -> ActivityJsonCapture {
    let mut selected = None::<&serde_json::Value>;
    for pointer in pointers {
        let Some(value) = body.pointer(pointer) else {
            continue;
        };
        if selected.is_some_and(|selected| selected != value) {
            return ActivityJsonCapture::Unavailable;
        }
        selected = Some(value);
    }
    selected
        .cloned()
        .map_or(ActivityJsonCapture::Absent, |value| {
            ActivityJsonCapture::Present { value }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_string_treats_empty_aliases_as_absent() {
        let body = serde_json::json!({"callID": "", "call_id": "call-valid"});
        assert_eq!(
            unique_opencode_string(&body, &["/callID", "/call_id"]),
            Some("call-valid".to_owned())
        );
        assert_eq!(unique_opencode_string(&body, &["/callID"]), None);
    }

    #[test]
    fn fact_admission_uses_value_bounds_and_current_fact_count() {
        let values = serde_json::json!([
            "",
            "first",
            "x".repeat(ctx_history_core::MAX_CORE_CONTENT_BYTES + 1),
            "second"
        ]);
        let mut facts = Vec::new();
        collect_opencode_fact_values(LiteralFactKind::File, &values, &mut facts, usize::MAX);
        assert_eq!(
            facts
                .iter()
                .map(|fact| fact.value.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );

        facts.resize(
            ctx_history_core::MAX_PROVIDER_DECLARED_FACTS,
            ProviderDeclaredFact {
                kind: LiteralFactKind::File,
                value: "retained".to_owned(),
            },
        );
        let count = facts.len();
        collect_opencode_fact_values(
            LiteralFactKind::File,
            &serde_json::json!("withheld"),
            &mut facts,
            count + 1,
        );
        assert_eq!(facts.len(), count);
    }

    #[test]
    fn relationship_rejection_precedes_payload_and_timestamp_rejections() {
        let invalid_timestamp = OpenCodeJsonProjection::RejectedWithReason(
            OpenCodeNativeRejectionKind::InvalidTimestamp,
            "bad timestamp".to_owned(),
        );

        assert!(matches!(
            apply_relationship_rejection(invalid_timestamp.clone(), 1).unwrap(),
            OpenCodeJsonProjection::Rejected(OpenCodeNativeRejectionKind::MissingSession)
        ));
        assert!(matches!(
            apply_relationship_rejection(invalid_timestamp.clone(), 2).unwrap(),
            OpenCodeJsonProjection::Rejected(OpenCodeNativeRejectionKind::MissingMessage)
        ));
        assert!(matches!(
            apply_relationship_rejection(invalid_timestamp, 3).unwrap(),
            OpenCodeJsonProjection::Rejected(
                OpenCodeNativeRejectionKind::SessionRelationshipMismatch
            )
        ));
    }

    #[test]
    fn assistant_tool_turn_keeps_prose_and_nested_facts() {
        let body = serde_json::json!({
            "role": "assistant",
            "content": [
                {"type": "text", "text": "I will inspect the file"},
                {"type": "tool", "tool": "shell", "state": {"input": {
                    "command": "cat src/lib.rs",
                    "workdir": "/repo",
                    "path": "src/lib.rs"
                }}}
            ],
            "snapshot": {"files": ["src/lib.rs"]}
        });
        assert_eq!(
            source_backed_retained_event_kind("assistant", "assistant", &body),
            OpenCodeNativeEventKind::Message
        );
        assert_eq!(
            source_backed_retained_searchable_text(
                OpenCodeNativeEventKind::Message,
                "assistant",
                &body
            ),
            "I will inspect the file"
        );
        let mut facts = Vec::new();
        collect_opencode_facts(&body, &mut facts);
        assert_eq!(
            facts
                .iter()
                .filter(|fact| fact.kind == LiteralFactKind::File && fact.value == "src/lib.rs")
                .count(),
            1
        );
        assert_eq!(
            facts
                .iter()
                .filter(|fact| {
                    fact.kind == LiteralFactKind::Command && fact.value == "cat src/lib.rs"
                })
                .count(),
            1
        );
        assert_eq!(
            facts
                .iter()
                .filter(|fact| {
                    fact.kind == LiteralFactKind::ToolWorkdir && fact.value == "/repo"
                })
                .count(),
            1
        );
    }
}
