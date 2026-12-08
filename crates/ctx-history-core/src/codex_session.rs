use crate::projection::ProjectionContractResult;
use crate::{
    derive_native_session_id, SourceAnchor, SourceAnchorScope, SourceKey, StableEntityId, TypedKey,
};

pub const CODEX_ROLLOUT_FORMAT: &str = "codex_session_jsonl";
pub const CODEX_PROMPT_HISTORY_FORMAT: &str = "codex_history_jsonl";
pub const CODEX_ROLLOUT_SCHEMA: &str = "codex-nativepath-jsonl-v0";
pub const CODEX_ROLLOUT_ANCHOR: &str = "codex.session";
pub const CODEX_REVERT_ROLLOUT_ANCHOR: &str = "codex.rollout";

// SHA-256("ctx.codex.prompt-history.default-catalog-lineage.v0").
pub const CODEX_DEFAULT_PROMPT_LINEAGE: [u8; 32] = [
    0x2d, 0x2e, 0xb3, 0x41, 0xde, 0xe9, 0x7a, 0xd3, 0x15, 0xec, 0xfa, 0xb3, 0x33, 0x20, 0x7c, 0x44,
    0x53, 0x18, 0xb9, 0x32, 0x1c, 0xc1, 0x6b, 0xf2, 0x2c, 0xdb, 0x09, 0x68, 0xe0, 0xf1, 0xf5, 0x0a,
];

pub fn codex_rollout_source(
    scope: SourceAnchorScope,
    native_session_id: &str,
) -> ProjectionContractResult<SourceKey> {
    SourceKey::derive_provider_native_scoped(
        "codex",
        CODEX_ROLLOUT_FORMAT,
        CODEX_ROLLOUT_SCHEMA,
        1,
        CODEX_ROLLOUT_ANCHOR,
        TypedKey::utf8(native_session_id)?,
        scope,
    )
}

pub fn codex_rollout_session_id(
    source: &SourceKey,
    native_session_id: &str,
) -> ProjectionContractResult<StableEntityId> {
    derive_native_session_id(
        source,
        "codex-session",
        CODEX_ROLLOUT_ANCHOR,
        TypedKey::utf8(native_session_id)?,
    )
}

/// Returns the native thread's canonical session ID for either Codex format.
/// Physical records still authenticate against their own source and session.
pub fn codex_logical_session_id(
    source: &SourceKey,
    native_session_id: &str,
) -> ProjectionContractResult<Option<StableEntityId>> {
    if source.provider() != "codex" {
        return Ok(None);
    }
    let scope = match (source.source_format(), source.anchor()) {
        (CODEX_PROMPT_HISTORY_FORMAT, SourceAnchor::CatalogLineage(lineage)) => {
            if lineage == &CODEX_DEFAULT_PROMPT_LINEAGE {
                SourceAnchorScope::Unqualified
            } else {
                SourceAnchorScope::Lineage(*lineage)
            }
        }
        (CODEX_ROLLOUT_FORMAT, SourceAnchor::ProviderNative { namespace, key }) => {
            let Some(scope) = rollout_scope(namespace, key, native_session_id) else {
                return Ok(None);
            };
            scope
        }
        _ => return Ok(None),
    };
    let canonical_source = codex_rollout_source(scope, native_session_id)?;
    codex_rollout_session_id(&canonical_source, native_session_id).map(Some)
}

fn rollout_scope(
    namespace: &str,
    key: &TypedKey,
    native_session_id: &str,
) -> Option<SourceAnchorScope> {
    let (scope, key) = match key {
        TypedKey::Composite(parts) => match parts.as_slice() {
            [TypedKey::Bytes(lineage), local_key] => (
                SourceAnchorScope::Lineage(lineage.as_slice().try_into().ok()?),
                local_key,
            ),
            _ => (SourceAnchorScope::Unqualified, key),
        },
        _ => (SourceAnchorScope::Unqualified, key),
    };
    let native_id = match (namespace, key) {
        (CODEX_ROLLOUT_ANCHOR, TypedKey::Utf8(native_id)) => native_id,
        (CODEX_REVERT_ROLLOUT_ANCHOR, TypedKey::Composite(parts)) => match parts.as_slice() {
            [TypedKey::Utf8(native_id), TypedKey::Utf8(_)] => native_id,
            _ => return None,
        },
        _ => return None,
    };
    (native_id == native_session_id).then_some(scope)
}
