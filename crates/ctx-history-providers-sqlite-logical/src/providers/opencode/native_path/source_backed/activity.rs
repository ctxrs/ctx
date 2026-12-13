use super::*;
use ctx_history_core::{
    admit_optional_metadata_text, admit_optional_provider_call_id, ActivityInvocation,
    ActivityJsonCapture, ActivityResult, ActivityTextCapture,
};

const MAX_EXACT_OUTCOME_OUTPUT_BYTES: usize = 1024 * 1024;
const EXPLICIT_CALL_ID_POINTERS: [&str; 7] = [
    "/call_id",
    "/callId",
    "/callID",
    "/tool_call_id",
    "/toolCallId",
    "/state/call_id",
    "/state/callId",
];
const TERMINAL_OUTPUT_POINTERS: [&str; 2] = ["/state/output", "/state/metadata/output"];
const RESULT_OUTPUT_POINTERS: [&str; 3] = ["/state/output", "/state/metadata/output", "/output"];

pub(super) fn opencode_activity(
    kind: OpenCodeNativeEventKind,
    body: &serde_json::Value,
    occurred_at_unix_ms: i64,
) -> (
    Option<TypedKey>,
    Option<ActivityInvocation>,
    Option<ActivityResult>,
) {
    let Ok(outer_explicit) = opencode_explicit_call_id(body) else {
        return (None, None, None);
    };
    if kind == OpenCodeNativeEventKind::Message {
        return opencode_embedded_activity(body, outer_explicit, occurred_at_unix_ms)
            .unwrap_or((None, None, None));
    }
    let provider_call_id = match outer_explicit {
        Some(call_id) => Some(call_id),
        None if kind == OpenCodeNativeEventKind::ToolCall => {
            opencode_id_fallback(body).ok().flatten()
        }
        None => None,
    };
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
        let invocation = ActivityInvocation {
            protocol: None,
            server: None,
            tool,
            arguments: opencode_json_alias_capture(body, &["/state/input", "/input", "/arguments"]),
            started_at_unix_ms: Some(occurred_at_unix_ms),
        };
        let result = match opencode_terminal_result(body, occurred_at_unix_ms) {
            Ok(result) => result,
            Err(()) => return (None, None, None),
        };
        return (Some(provider_call_id), Some(invocation), result);
    }
    if kind != OpenCodeNativeEventKind::ToolOutput {
        return (None, None, None);
    }
    let Ok(output) = opencode_output_alias(body, &RESULT_OUTPUT_POINTERS) else {
        return (None, None, None);
    };
    let text = output
        .and_then(serde_json::Value::as_str)
        .map_or(ActivityTextCapture::Absent, bounded_text_capture);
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
            text,
            structured_content: bounded_json_capture(body.clone()),
        }),
    )
}

pub(super) fn fit_opencode_content_within_limit(
    kind: OpenCodeNativeEventKind,
    retained_linked_activity: bool,
    content: &mut ctx_history_core::CoreContent,
) -> Result<(), ctx_history_core::CoreRecordError> {
    let can_omit_structured = !matches!(
        kind,
        OpenCodeNativeEventKind::ToolCall | OpenCodeNativeEventKind::ToolOutput
    ) || retained_linked_activity;
    if can_omit_structured
        && content.encoded_content_bytes()? > ctx_history_core::MAX_CORE_CONTENT_BYTES
    {
        content.structured_content = None;
    }
    while content.encoded_content_bytes()? > ctx_history_core::MAX_CORE_CONTENT_BYTES {
        if !omit_one_present_activity_capture(content) {
            break;
        }
    }
    if can_omit_structured {
        content.omit_structured_content_if_aggregate_exceeds_limit()?;
    }
    if kind == OpenCodeNativeEventKind::Message
        && content.encoded_content_bytes()? > ctx_history_core::MAX_CORE_CONTENT_BYTES
    {
        content.activity = None;
        content.structured_content = None;
    }
    Ok(())
}

fn omit_one_present_activity_capture(content: &mut ctx_history_core::CoreContent) -> bool {
    let Some(activity) = content.activity.as_mut() else {
        return false;
    };
    if let Some(result) = activity.result.as_mut() {
        if let ActivityJsonCapture::Present { value } = &result.structured_content {
            let observed_encoded_bytes = serde_json::to_vec(value)
                .ok()
                .and_then(|encoded| u64::try_from(encoded.len()).ok());
            result.structured_content = ActivityJsonCapture::Omitted {
                reason: "size_limit".to_owned(),
                observed_encoded_bytes,
            };
            return true;
        }
        if let ActivityTextCapture::Present { value } = &result.text {
            result.text = ActivityTextCapture::Omitted {
                reason: "size_limit".to_owned(),
                observed_bytes: u64::try_from(value.len()).ok(),
            };
            return true;
        }
    }
    if let Some(invocation) = activity.invocation.as_mut() {
        if let ActivityJsonCapture::Present { value } = &invocation.arguments {
            let observed_encoded_bytes = serde_json::to_vec(value)
                .ok()
                .and_then(|encoded| u64::try_from(encoded.len()).ok());
            invocation.arguments = ActivityJsonCapture::Omitted {
                reason: "size_limit".to_owned(),
                observed_encoded_bytes,
            };
            return true;
        }
    }
    false
}

/// OpenCode v2 stores tool calls and their terminal results as parts nested in
/// one assistant `session_message`. Preserve that exact pair as one Core
/// activity so repository evidence can join the command to its receipt.
fn opencode_embedded_activity(
    body: &serde_json::Value,
    outer_call_id: Option<TypedKey>,
    occurred_at_unix_ms: i64,
) -> Option<(
    Option<TypedKey>,
    Option<ActivityInvocation>,
    Option<ActivityResult>,
)> {
    let blocks = body.get("content")?.as_array()?;
    let invocation_blocks = blocks
        .iter()
        .filter(|block| is_invocation_block(block))
        .collect::<Vec<_>>();
    let result_blocks = blocks
        .iter()
        .filter(|block| is_result_block(block))
        .collect::<Vec<_>>();
    if invocation_blocks.len() > 1 || result_blocks.len() > 1 {
        return None;
    }
    let invocation_block = invocation_blocks.first().copied();
    let result_block = result_blocks.first().copied();
    if invocation_block.is_none() && result_block.is_none() {
        return None;
    }

    let call_id = match (invocation_block, result_block) {
        (Some(invocation), Some(result)) => {
            let invocation_id = opencode_block_call_id(invocation, false).ok()??;
            let result_id = opencode_block_call_id(result, false).ok()??;
            if invocation_id != result_id
                || outer_call_id
                    .as_ref()
                    .is_some_and(|id| id != &invocation_id)
            {
                return None;
            }
            invocation_id
        }
        (Some(invocation), None) => {
            let call_id = opencode_block_call_id(invocation, true).ok()??;
            if outer_call_id.as_ref().is_some_and(|id| id != &call_id) {
                return None;
            }
            call_id
        }
        (None, Some(result)) => {
            let call_id = opencode_block_call_id(result, false).ok()??;
            if outer_call_id.as_ref().is_some_and(|id| id != &call_id) {
                return None;
            }
            call_id
        }
        (None, None) => return None,
    };

    let invocation = match invocation_block {
        Some(block) => {
            let tool = admit_optional_metadata_text(unique_opencode_string(
                block,
                &["/tool", "/tool_name", "/toolName", "/name"],
            ))?;
            Some(ActivityInvocation {
                protocol: None,
                server: None,
                tool,
                arguments: opencode_json_alias_capture(
                    block,
                    &["/state/input", "/input", "/arguments"],
                ),
                started_at_unix_ms: Some(occurred_at_unix_ms),
            })
        }
        None => None,
    };
    let result = match (invocation_block, result_block) {
        (Some(inv_block), Some(res_block)) => {
            if opencode_terminal_result(inv_block, occurred_at_unix_ms)
                .ok()?
                .is_some()
            {
                return None;
            }
            Some(opencode_result_from_block(res_block, occurred_at_unix_ms)?)
        }
        (Some(inv_block), None) => opencode_terminal_result(inv_block, occurred_at_unix_ms).ok()?,
        (None, Some(res_block)) => {
            Some(opencode_result_from_block(res_block, occurred_at_unix_ms)?)
        }
        (None, None) => None,
    };
    if invocation.is_none() && result.is_none() {
        return None;
    }
    Some((Some(call_id), invocation, result))
}

fn is_invocation_block(block: &serde_json::Value) -> bool {
    matches!(
        block.get("type").and_then(serde_json::Value::as_str),
        Some("tool" | "tool_use" | "toolCall" | "tool_call")
    )
}

fn is_result_block(block: &serde_json::Value) -> bool {
    block
        .get("type")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|kind| kind.eq_ignore_ascii_case("tool_result"))
}

fn opencode_explicit_call_id(body: &serde_json::Value) -> Result<Option<TypedKey>, ()> {
    opencode_call_id_from_pointers(body, &EXPLICIT_CALL_ID_POINTERS)
}

fn opencode_id_fallback(body: &serde_json::Value) -> Result<Option<TypedKey>, ()> {
    opencode_call_id_from_pointers(body, &["/id"])
}

fn opencode_block_call_id(
    block: &serde_json::Value,
    allow_id_fallback: bool,
) -> Result<Option<TypedKey>, ()> {
    match opencode_explicit_call_id(block)? {
        Some(call_id) => Ok(Some(call_id)),
        None if allow_id_fallback => opencode_id_fallback(block),
        None => Ok(None),
    }
}

fn opencode_call_id_from_pointers(
    body: &serde_json::Value,
    pointers: &[&str],
) -> Result<Option<TypedKey>, ()> {
    let mut selected = None::<&str>;
    for pointer in pointers {
        let Some(raw) = body.pointer(pointer) else {
            continue;
        };
        if raw.is_null() {
            continue;
        }
        let Some(value) = raw.as_str() else {
            return Err(());
        };
        if value.is_empty() {
            continue;
        }
        if selected.is_some_and(|existing| existing != value) {
            return Err(());
        }
        selected = Some(value);
    }
    match selected {
        None => Ok(None),
        Some(value) => admit_optional_provider_call_id(Some(value.to_owned()))
            .map(Some)
            .ok_or(()),
    }
}

fn opencode_output_alias<'a>(
    body: &'a serde_json::Value,
    pointers: &[&str],
) -> Result<Option<&'a serde_json::Value>, ()> {
    let mut selected = None::<&'a serde_json::Value>;
    for pointer in pointers {
        let Some(value) = body.pointer(pointer) else {
            continue;
        };
        if selected.is_some_and(|existing| existing != value) {
            return Err(());
        }
        selected = Some(value);
    }
    Ok(selected)
}

fn opencode_terminal_result(
    body: &serde_json::Value,
    occurred_at_unix_ms: i64,
) -> Result<Option<ActivityResult>, ()> {
    if body.get("state").is_none() {
        return Ok(None);
    }
    let output = opencode_output_alias(body, &TERMINAL_OUTPUT_POINTERS)?;
    let status = unique_opencode_string(
        body,
        &["/state/status", "/state/outcome", "/status", "/outcome"],
    );
    if output.is_none() && status.is_none() {
        return Ok(None);
    }
    let structured_content = output.map_or(ActivityJsonCapture::Absent, |value| {
        bounded_json_capture(serde_json::json!({"output": value}))
    });
    let text = output
        .and_then(serde_json::Value::as_str)
        .map_or(ActivityTextCapture::Absent, bounded_text_capture);
    Ok(Some(ActivityResult {
        status: admit_optional_metadata_text(status),
        completed_at_unix_ms: Some(occurred_at_unix_ms),
        duration_ns: None,
        text,
        structured_content,
    }))
}

fn opencode_result_from_block(
    block: &serde_json::Value,
    occurred_at_unix_ms: i64,
) -> Option<ActivityResult> {
    let output = opencode_output_alias(block, &RESULT_OUTPUT_POINTERS).ok()?;
    let text = output
        .and_then(serde_json::Value::as_str)
        .map_or(ActivityTextCapture::Absent, bounded_text_capture);
    Some(ActivityResult {
        status: admit_optional_metadata_text(unique_opencode_string(
            block,
            &["/state/status", "/status", "/state/outcome", "/outcome"],
        )),
        completed_at_unix_ms: Some(occurred_at_unix_ms),
        duration_ns: None,
        text,
        structured_content: bounded_json_capture(block.clone()),
    })
}

fn bounded_text_capture(value: &str) -> ActivityTextCapture {
    if value.len() <= MAX_EXACT_OUTCOME_OUTPUT_BYTES {
        ActivityTextCapture::Present {
            value: value.to_owned(),
        }
    } else {
        ActivityTextCapture::Omitted {
            reason: "exceeds exact outcome output bound".to_owned(),
            observed_bytes: u64::try_from(value.len()).ok(),
        }
    }
}

fn bounded_json_capture(value: serde_json::Value) -> ActivityJsonCapture {
    let observed_encoded_bytes = serde_json::to_vec(&value).map_or(0, |encoded| encoded.len());
    if observed_encoded_bytes <= MAX_EXACT_OUTCOME_OUTPUT_BYTES {
        ActivityJsonCapture::Present { value }
    } else {
        ActivityJsonCapture::Omitted {
            reason: "exceeds exact outcome output bound".to_owned(),
            observed_encoded_bytes: Some(observed_encoded_bytes as u64),
        }
    }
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
    selected.map_or(ActivityJsonCapture::Absent, |value| {
        bounded_json_capture(value.clone())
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
    fn embedded_conflicting_call_ids_fail_closed_even_with_an_outer_id() {
        let body = serde_json::json!({
            "id": "outer-call",
            "content": [
                {"type": "tool", "id": "invocation-call", "tool": "bash", "input": {"cmd": "pwd"}},
                {"type": "tool_result", "id": "result-call", "output": "ok"}
            ]
        });
        assert_eq!(
            opencode_activity(OpenCodeNativeEventKind::Message, &body, 1),
            (None, None, None)
        );
    }

    #[test]
    fn tool_part_prefers_explicit_call_id_over_part_id_and_extracts_terminal_output() {
        let body = serde_json::json!({
            "content": [{
                "type": "tool",
                "id": "prt-1",
                "callID": "commit-call",
                "tool": "bash",
                "state": {
                    "input": {"command": "git status"},
                    "output": "ok",
                    "metadata": {"output": "ok"},
                    "status": "completed"
                }
            }]
        });
        let (call_id, invocation, result) =
            opencode_activity(OpenCodeNativeEventKind::Message, &body, 1);
        assert_eq!(
            call_id,
            Some(TypedKey::utf8("commit-call").expect("call id"))
        );
        assert_eq!(invocation.expect("invocation").tool, "bash");
        assert!(matches!(
            result.expect("terminal result").text,
            ActivityTextCapture::Present { ref value } if value == "ok"
        ));
    }

    #[test]
    fn multiple_tool_or_result_blocks_fail_closed() {
        for content in [
            serde_json::json!([
                {"type":"tool", "callID":"a", "tool":"bash", "input":{}},
                {"type":"tool", "callID":"b", "tool":"bash", "input":{}}
            ]),
            serde_json::json!([
                {"type":"tool_result", "callID":"a", "output":"a"},
                {"type":"tool_result", "callID":"a", "output":"b"}
            ]),
        ] {
            let body = serde_json::json!({"content": content});
            assert_eq!(
                opencode_activity(OpenCodeNativeEventKind::Message, &body, 1),
                (None, None, None)
            );
        }
    }

    #[test]
    fn split_blocks_cannot_link_through_outer_message_id() {
        let body = serde_json::json!({
            "id": "outer-message-id",
            "content": [
                {"type":"tool", "tool":"bash", "input":{}},
                {"type":"tool_result", "output":"ok"}
            ]
        });
        assert_eq!(
            opencode_activity(OpenCodeNativeEventKind::Message, &body, 1),
            (None, None, None)
        );
    }

    #[test]
    fn conflicting_terminal_output_aliases_fail_closed() {
        let body = serde_json::json!({
            "content": [{
                "type":"tool", "callID":"call", "tool":"bash",
                "state": {
                    "input": {},
                    "output": "first",
                    "metadata": {"output": "second"}
                }
            }]
        });
        assert_eq!(
            opencode_activity(OpenCodeNativeEventKind::Message, &body, 1),
            (None, None, None)
        );
    }

    #[test]
    fn oversized_terminal_output_uses_omitted_text_capture() {
        let huge = "x".repeat(MAX_EXACT_OUTCOME_OUTPUT_BYTES + 17);
        let body = serde_json::json!({
            "content": [{
                "type": "tool",
                "callID": "call-huge",
                "tool": "bash",
                "state": {
                    "input": {"command": "echo hi"},
                    "output": huge,
                    "status": "completed"
                }
            }]
        });
        let (_, _, result) = opencode_activity(OpenCodeNativeEventKind::Message, &body, 1);
        let result = result.expect("terminal result");
        assert!(matches!(
            result.text,
            ActivityTextCapture::Omitted {
                observed_bytes: Some(bytes),
                ..
            } if bytes == (MAX_EXACT_OUTCOME_OUTPUT_BYTES + 17) as u64
        ));
        assert!(matches!(
            result.structured_content,
            ActivityJsonCapture::Omitted { .. }
        ));
    }

    #[test]
    fn conflicting_or_inadmissible_explicit_call_ids_fail_closed_without_fallback() {
        let embedded_conflict = serde_json::json!({
            "content": [{
                "type": "tool", "id": "prt-1", "call_id": "a", "callID": "b", "tool": "bash"
            }]
        });
        assert_eq!(
            opencode_activity(OpenCodeNativeEventKind::Message, &embedded_conflict, 1),
            (None, None, None)
        );

        let tool_call_conflict = serde_json::json!({
            "id": "prt-1", "call_id": "a", "callID": "b", "tool": "bash"
        });
        assert_eq!(
            opencode_activity(OpenCodeNativeEventKind::ToolCall, &tool_call_conflict, 1),
            (None, None, None)
        );

        let oversized_call_id = "c".repeat(64 * 1024 + 1);
        assert!(admit_optional_provider_call_id(Some(oversized_call_id.clone())).is_none());
        let tool_call_inadmissible = serde_json::json!({
            "id": "prt-1", "callID": oversized_call_id, "tool": "bash"
        });
        assert_eq!(
            opencode_activity(
                OpenCodeNativeEventKind::ToolCall,
                &tool_call_inadmissible,
                1
            ),
            (None, None, None)
        );

        let tool_call_non_string = serde_json::json!({
            "id": "prt-1", "callID": 42, "tool": "bash"
        });
        assert_eq!(
            opencode_activity(OpenCodeNativeEventKind::ToolCall, &tool_call_non_string, 1),
            (None, None, None)
        );

        let outer_message_conflict = serde_json::json!({
            "call_id": "a",
            "callID": "b",
            "content": [{"type": "tool", "callID": "a", "tool": "bash"}]
        });
        assert_eq!(
            opencode_activity(OpenCodeNativeEventKind::Message, &outer_message_conflict, 1),
            (None, None, None)
        );
    }

    #[test]
    fn embedded_missing_tool_dual_result_and_conflicting_result_aliases_fail_closed() {
        let missing_tool_only = serde_json::json!({
            "content": [{"type": "tool", "callID": "call-1", "input": {}}]
        });
        assert_eq!(
            opencode_activity(OpenCodeNativeEventKind::Message, &missing_tool_only, 1),
            (None, None, None)
        );

        let missing_tool_with_result = serde_json::json!({
            "content": [
                {"type": "tool", "callID": "call-1", "input": {}},
                {"type": "tool_result", "callID": "call-1", "output": "ok"}
            ]
        });
        assert_eq!(
            opencode_activity(
                OpenCodeNativeEventKind::Message,
                &missing_tool_with_result,
                1
            ),
            (None, None, None)
        );

        let dual_result = serde_json::json!({
            "content": [
                {
                    "type": "tool",
                    "callID": "call-1",
                    "tool": "bash",
                    "state": {"input": {}, "output": "ok", "status": "completed"}
                },
                {"type": "tool_result", "callID": "call-1", "output": "ok"}
            ]
        });
        assert_eq!(
            opencode_activity(OpenCodeNativeEventKind::Message, &dual_result, 1),
            (None, None, None)
        );

        let conflicting_tool_output = serde_json::json!({
            "callID": "call-1",
            "output": "top",
            "state": {"output": "nested"}
        });
        assert_eq!(
            opencode_activity(
                OpenCodeNativeEventKind::ToolOutput,
                &conflicting_tool_output,
                1
            ),
            (None, None, None)
        );

        let conflicting_result_block = serde_json::json!({
            "content": [{
                "type": "tool_result",
                "callID": "call-1",
                "output": "top",
                "state": {"output": "nested"}
            }]
        });
        assert_eq!(
            opencode_activity(
                OpenCodeNativeEventKind::Message,
                &conflicting_result_block,
                1
            ),
            (None, None, None)
        );
    }

    #[test]
    fn near_limit_message_with_tool_output_fits_core_content_limit() {
        let prose = "p".repeat(15_800 * 1024);
        let output = "o".repeat(400 * 1024);
        let structured_body = serde_json::json!({
            "content": [
                {"type": "text", "text": prose},
                {
                    "type": "tool",
                    "callID": "call-fit",
                    "tool": "bash",
                    "state": {
                        "input": {"command": "git status"},
                        "output": output,
                        "status": "completed"
                    }
                }
            ]
        });
        let (provider_call_id, invocation, result) =
            opencode_activity(OpenCodeNativeEventKind::Message, &structured_body, 1);
        let mut content = ctx_history_core::CoreContent {
            policy_revision: ctx_history_core::CORE_CONTENT_POLICY_REVISION,
            policy_status: ctx_history_core::CoreContentPolicyStatus::Selected,
            normalized_body: Some(prose),
            structured_content: Some(structured_body),
            discovery_exclusion: None,
            activity: Some(ctx_history_core::CoreActivity {
                revision: ctx_history_core::CORE_ACTIVITY_REVISION,
                provider_call_id,
                invocation,
                result,
                facts: Vec::new(),
            }),
        };
        fit_opencode_content_within_limit(OpenCodeNativeEventKind::Message, true, &mut content)
            .expect("fit near-limit message");
        assert!(
            content.encoded_content_bytes().expect("bytes")
                <= ctx_history_core::MAX_CORE_CONTENT_BYTES
        );
        assert!(content.structured_content.is_none());
        let activity = content.activity.as_ref().expect("activity retained");
        assert!(matches!(
            activity.result.as_ref().expect("result").structured_content,
            ActivityJsonCapture::Omitted { .. }
        ));

        let full_prose = "q".repeat(ctx_history_core::MAX_CORE_CONTENT_BYTES - 64);
        let tiny_body = serde_json::json!({
            "content": [{
                "type": "tool",
                "callID": "call-tiny",
                "tool": "bash",
                "state": {"input": {"command": "pwd"}, "output": "ok", "status": "completed"}
            }]
        });
        let (call_id, inv, res) =
            opencode_activity(OpenCodeNativeEventKind::Message, &tiny_body, 1);
        let mut near_cap = ctx_history_core::CoreContent {
            policy_revision: ctx_history_core::CORE_CONTENT_POLICY_REVISION,
            policy_status: ctx_history_core::CoreContentPolicyStatus::Selected,
            normalized_body: Some(full_prose),
            structured_content: Some(tiny_body),
            discovery_exclusion: None,
            activity: Some(ctx_history_core::CoreActivity {
                revision: ctx_history_core::CORE_ACTIVITY_REVISION,
                provider_call_id: call_id,
                invocation: inv,
                result: res,
                facts: Vec::new(),
            }),
        };
        fit_opencode_content_within_limit(OpenCodeNativeEventKind::Message, true, &mut near_cap)
            .expect("fit cap-adjacent message");
        assert!(
            near_cap.encoded_content_bytes().expect("bytes")
                <= ctx_history_core::MAX_CORE_CONTENT_BYTES
        );
        assert!(near_cap.activity.is_none());
    }
}
