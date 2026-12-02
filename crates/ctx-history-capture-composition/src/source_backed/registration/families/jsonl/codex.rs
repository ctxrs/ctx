use super::*;

use crate::provider::codex::nativepath::{
    codex_session_root_rank, CodexExplicitSessionSourceBackedInputV0,
    CodexPromptHistoryJsonlFamilyAdapterV0, CodexPromptHistorySourceBackedInputV0,
    CodexSessionJsonlFamilyAdapterV0,
};
use crate::provider::source_backed::family::CaptureProviderRuntime;

pub(super) fn register_codex_session_tree_route(
    registry: &mut SourceBackedProviderRegistry,
    source: ProviderSource,
    selection: SourceBackedRouteSelection,
) -> SourceBackedCoordinatorResult<()> {
    register_codex_session_tree_routes_with_identity(
        registry,
        vec![source],
        selection,
        None,
        None,
        false,
    )
}

pub(in crate::source_backed) fn register_configured_codex_session_tree_route(
    registry: &mut SourceBackedProviderRegistry,
    source: ProviderSource,
    selection: SourceBackedRouteSelection,
    source_root_lineage: Option<[u8; 32]>,
    route_role: &ProviderRouteRole,
) -> SourceBackedCoordinatorResult<()> {
    register_codex_session_tree_routes_with_identity(
        registry,
        vec![source],
        selection,
        source_root_lineage,
        Some(route_role),
        true,
    )
}

pub(in crate::source_backed) fn register_configured_codex_session_tree_routes(
    registry: &mut SourceBackedProviderRegistry,
    sources: Vec<ProviderSource>,
    selection: SourceBackedRouteSelection,
    source_root_lineage: Option<[u8; 32]>,
    route_role: &ProviderRouteRole,
) -> SourceBackedCoordinatorResult<()> {
    register_codex_session_tree_routes_with_identity(
        registry,
        sources,
        selection,
        source_root_lineage,
        Some(route_role),
        true,
    )
}

pub(in crate::source_backed) fn register_codex_session_tree_routes(
    registry: &mut SourceBackedProviderRegistry,
    sources: Vec<ProviderSource>,
    selection: SourceBackedRouteSelection,
) -> SourceBackedCoordinatorResult<()> {
    register_codex_session_tree_routes_with_identity(
        registry, sources, selection, None, None, false,
    )
}

fn register_codex_session_tree_routes_with_identity(
    registry: &mut SourceBackedProviderRegistry,
    mut sources: Vec<ProviderSource>,
    selection: SourceBackedRouteSelection,
    source_root_lineage: Option<[u8; 32]>,
    route_role: Option<&ProviderRouteRole>,
    provider_root_identity: bool,
) -> SourceBackedCoordinatorResult<()> {
    if sources.is_empty() {
        return Err(invalid_route(
            CaptureProvider::Codex,
            "Codex session-tree authority has no roots",
        ));
    }
    if sources.iter().any(|source| {
        source.provider != CaptureProvider::Codex
            || source.source_format != "codex_session_jsonl_tree"
    }) {
        return Err(invalid_route(
            CaptureProvider::Codex,
            "Codex session-tree authority contains a non-Codex root",
        ));
    }
    sources.sort_by(|left, right| {
        codex_session_root_rank(&left.path)
            .cmp(&codex_session_root_rank(&right.path))
            .then_with(|| left.path.cmp(&right.path))
    });
    sources.dedup_by(|left, right| left.path == right.path);
    let source = sources.first().cloned().ok_or_else(|| {
        invalid_route(CaptureProvider::Codex, "Codex session-tree root is absent")
    })?;
    let roots = sources
        .iter()
        .map(|source| source.path.clone())
        .collect::<Vec<_>>();
    let coordinator = registry
        .codex_generation
        .get_or_insert_with(|| Arc::new(CodexGenerationNormalizationCoordinatorV0::default()))
        .clone();
    let generation = coordinator
        .register_session_tree(roots, source_root_lineage)
        .map_err(|error| invalid_route(CaptureProvider::Codex, error.to_string()))?;
    let participant = generation.participant();
    let adapter = CodexSessionJsonlFamilyAdapterV0::<CaptureProviderRuntime>::new(generation);
    let driver = crate::provider::source_backed::family::jsonl::jsonl_family_driver(
        Arc::new(adapter),
        source.path.clone(),
    );
    let mut route = executable_route(
        source,
        selection,
        SourceBackedSelectorAuthority::DiscoveredWinner,
        driver,
    )?;
    if provider_root_identity {
        let route_role = route_role.ok_or_else(|| {
            invalid_route(
                CaptureProvider::Codex,
                "configured Codex session route has no explicit route role",
            )
        })?;
        route.apply_provider_root_route_identity(source_root_lineage, route_role)?;
    }
    route.registration_sources = sources;
    route.codex_generation_participant = Some(participant);
    registry.register(route);
    Ok(())
}

pub(super) fn register_codex_explicit_session_route(
    registry: &mut SourceBackedProviderRegistry,
    source: ProviderSource,
    selection: SourceBackedRouteSelection,
) -> SourceBackedCoordinatorResult<()> {
    let input = CodexExplicitSessionSourceBackedInputV0::discover(&source.path)
        .map_err(|error| invalid_route(source.provider, error.to_string()))?;
    let route_path = input.path().to_path_buf();
    let coordinator = registry
        .codex_generation
        .get_or_insert_with(|| Arc::new(CodexGenerationNormalizationCoordinatorV0::default()))
        .clone();
    let generation = coordinator
        .register_explicit_session(input.clone())
        .map_err(|error| invalid_route(source.provider, error.to_string()))?;
    let participant = generation.participant();
    let adapter = CodexSessionJsonlFamilyAdapterV0::<CaptureProviderRuntime>::new(generation);
    let driver = crate::provider::source_backed::family::jsonl::jsonl_family_driver(
        Arc::new(adapter),
        route_path,
    );
    let mut route = executable_route(
        source,
        selection,
        SourceBackedSelectorAuthority::ExplicitPath,
        driver,
    )?;
    route.codex_generation_participant = Some(participant);
    registry.register(route);
    Ok(())
}
/// Registers Codex's one default prompt-history catalog route while retaining
/// the opened ordinary-file authority for scanning and revalidation. The
/// selected path never participates in public source identity.
pub fn register_codex_prompt_history_source_backed_route(
    registry: &mut SourceBackedProviderRegistry,
    source: ProviderSource,
    selection: SourceBackedRouteSelection,
) -> SourceBackedCoordinatorResult<()> {
    let catalog_lineage = match selection {
        SourceBackedRouteSelection::Automatic => {
            ctx_history_core::codex_session::CODEX_DEFAULT_PROMPT_LINEAGE
        }
        SourceBackedRouteSelection::ExplicitManual => {
            explicit_source_catalog_lineage(source.provider, "codex_history_jsonl", &source.path)
        }
    };
    let input =
        CodexPromptHistorySourceBackedInputV0::explicit(source.path.clone(), catalog_lineage);
    let adapter = CodexPromptHistoryJsonlFamilyAdapterV0::<CaptureProviderRuntime>::new(input)
        .map_err(|error| invalid_route(source.provider, error.to_string()))?;
    let route_path = adapter.route_path().to_path_buf();
    let driver = crate::provider::source_backed::family::jsonl::jsonl_family_driver(
        Arc::new(adapter),
        route_path,
    );
    registry.register(executable_route(
        source,
        selection,
        SourceBackedSelectorAuthority::DiscoveredWinner,
        driver,
    )?);
    Ok(())
}

pub(in crate::source_backed) fn register_configured_codex_prompt_history_source_backed_route(
    registry: &mut SourceBackedProviderRegistry,
    source: ProviderSource,
    selection: SourceBackedRouteSelection,
    source_root_lineage: Option<[u8; 32]>,
    route_role: &ProviderRouteRole,
) -> SourceBackedCoordinatorResult<()> {
    let catalog_lineage = source_root_lineage
        .unwrap_or(ctx_history_core::codex_session::CODEX_DEFAULT_PROMPT_LINEAGE);
    let input =
        CodexPromptHistorySourceBackedInputV0::explicit(source.path.clone(), catalog_lineage);
    let adapter = CodexPromptHistoryJsonlFamilyAdapterV0::<CaptureProviderRuntime>::new(input)
        .map_err(|error| invalid_route(source.provider, error.to_string()))?;
    let route_path = adapter.route_path().to_path_buf();
    let driver = crate::provider::source_backed::family::jsonl::jsonl_family_driver(
        Arc::new(adapter),
        route_path,
    );
    let mut route = executable_route(
        source,
        selection,
        SourceBackedSelectorAuthority::DiscoveredWinner,
        driver,
    )?;
    route.apply_provider_root_route_identity(source_root_lineage, route_role)?;
    registry.register(route);
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "codex/prompt_history_lifecycle_tests.rs"]
mod prompt_history_lifecycle_tests;
