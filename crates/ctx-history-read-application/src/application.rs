use std::time::{Duration, Instant};

use anyhow::Result;
use ctx_history_index_query::{CompiledSearchFilter, EventSearchFilters, VerifiedIndex};
use serde_json::Value;

use crate::generation::PinnedGenerationRead;
use crate::presentation::hydrate_ranked_search_collection;
use crate::search::{
    collect_search_hits_observed, search_filters_with_refs, ObservedSearchExecutionError,
};
use crate::{
    normalize_search_request, reference_needs_retained_peer, render_search_json,
    resolve_search_backend, validate_search_request, ActiveSessionExclusion,
    CompactPresentationProjection, CompactRefResolver, GenerationReadError, GenerationReadPort,
    GenerationReadReceipt, GenerationReadRequest, GenerationReadTarget, HistorySemanticPort,
    NormalizedSearchQuery, RetainedPeerRead, SearchCollection, SearchExecutionError,
    SearchExecutionResult, SearchFailurePhase, SearchJsonInput, SearchPolicy, SearchPresentation,
    SearchRenderMetrics, SearchRequest, SearchResultCommands, SearchWorkReceipt,
};

/// Query implementation contract for one caller-supplied, already-verified
/// Core generation. The optional peer is likewise supplied by the caller and
/// is used only to resolve compact selectors retained from the prior generation.
pub struct PinnedHistoryQuery<'index> {
    pub(crate) index: &'index VerifiedIndex,
    pub(crate) references: CompactRefResolver<'index>,
}

impl<'index> PinnedHistoryQuery<'index> {
    pub const fn new(
        index: &'index VerifiedIndex,
        retained_peer: Option<&'index VerifiedIndex>,
    ) -> Self {
        Self {
            index,
            references: CompactRefResolver::new(index, retained_peer),
        }
    }

    pub const fn index(&self) -> &'index VerifiedIndex {
        self.index
    }

    pub(crate) fn search<P: HistorySemanticPort>(
        &self,
        plan: PlannedSearch,
        active_session: Option<&ActiveSessionExclusion>,
        semantic_port: &P,
    ) -> std::result::Result<SearchQueryResult, ObservedSearchExecutionError> {
        let PlannedSearch { request, policy } = plan;
        let filters =
            search_filters_with_refs(&request, self.index, &self.references, active_session)
                .map_err(|error| {
                    ObservedSearchExecutionError::new(
                        error.into(),
                        SearchWorkReceipt::default(),
                        SearchFailurePhase::QueryPreparation,
                    )
                })?;
        let compiled_filter = CompiledSearchFilter::compile(filters.clone()).map_err(|error| {
            ObservedSearchExecutionError::new(
                error.into(),
                SearchWorkReceipt::default(),
                SearchFailurePhase::QueryPreparation,
            )
        })?;
        let ranked_collection = collect_search_hits_observed(
            &request,
            self.index,
            &compiled_filter,
            policy.semantic,
            semantic_port,
        )?;
        let work = ranked_collection.work;
        let (mut collection, mut presentations) = hydrate_ranked_search_collection(
            self.index,
            ranked_collection,
            &NormalizedSearchQuery::from_request(&request),
            &compiled_filter,
        )
        .map_err(|error| {
            ObservedSearchExecutionError::new(
                error.into(),
                work,
                SearchFailurePhase::ResultProjection,
            )
        })?;
        for hit in &mut collection.result_window.hits {
            self.index
                .project_logical_event_session(&mut hit.event)
                .map_err(|error| {
                    ObservedSearchExecutionError::new(
                        error.into(),
                        work,
                        SearchFailurePhase::ResultProjection,
                    )
                })?;
        }
        for presentation in &mut presentations {
            if let Some(passage) = &mut presentation.semantic_passage {
                for citation in &mut passage.citations {
                    self.index
                        .project_logical_event_session(&mut citation.event)
                        .map_err(|error| {
                            ObservedSearchExecutionError::new(
                                error.into(),
                                work,
                                SearchFailurePhase::ResultProjection,
                            )
                        })?;
                }
            }
        }
        Ok(SearchQueryResult {
            request,
            filters,
            collection,
            presentations,
        })
    }

    /// Executes a query for an outer process that does not need the internal
    /// work receipt. The daemon uses this boundary to keep its IPC adapter
    /// independent from CLI observation details.
    pub fn search_for_daemon<P: HistorySemanticPort>(
        &self,
        plan: PlannedSearch,
        active_session: Option<&ActiveSessionExclusion>,
        semantic_port: &P,
    ) -> anyhow::Result<SearchQueryResult> {
        self.search(plan, active_session, semantic_port)
            .map_err(|error| anyhow::anyhow!("{}", error.error))
    }
}

#[derive(Debug, Clone)]
pub struct PlannedSearch {
    request: SearchRequest,
    policy: SearchPolicy,
}

impl PlannedSearch {
    pub fn request(&self) -> &SearchRequest {
        &self.request
    }

    pub const fn policy(&self) -> SearchPolicy {
        self.policy
    }
}

pub fn plan_search(
    mut request: SearchRequest,
    policy: SearchPolicy,
) -> SearchExecutionResult<PlannedSearch> {
    normalize_search_request(&mut request)?;
    validate_search_request(&request)?;
    request.backend = Some(resolve_search_backend(&request, policy)?);
    Ok(PlannedSearch { request, policy })
}

#[derive(Debug)]
pub struct SearchQueryResult {
    pub request: SearchRequest,
    pub filters: EventSearchFilters,
    pub collection: SearchCollection,
    pub presentations: Vec<SearchPresentation>,
}

pub struct SearchApplicationRequest {
    pub plan: PlannedSearch,
    pub generation_target: GenerationReadTarget,
    pub compact_projection: bool,
    pub active_session: Option<ActiveSessionExclusion>,
}

impl SearchApplicationRequest {
    fn retained_peer_read(&self) -> RetainedPeerRead {
        retained_peer_read_for_search(self.plan.request(), self.compact_projection)
    }
}

/// Selects the authority needed by both refresh-time pinning and query execution.
/// Compact output and compact selectors must capture their peer with the target.
pub fn retained_peer_read_for_search(
    request: &SearchRequest,
    compact_projection: bool,
) -> RetainedPeerRead {
    let compact_selector = request
        .session
        .as_deref()
        .is_some_and(reference_needs_retained_peer)
        || request
            .exclude_sessions
            .iter()
            .any(|selector| reference_needs_retained_peer(selector));
    if compact_selector {
        RetainedPeerRead::IfAvailable
    } else if compact_projection {
        RetainedPeerRead::Deferred
    } else {
        RetainedPeerRead::Omit
    }
}

#[derive(Debug)]
pub enum SearchApplicationError<GenerationError> {
    Generation(GenerationReadError<GenerationError>),
    Query(SearchExecutionError),
}

#[derive(Debug)]
pub struct ObservedSearchApplicationError<GenerationError> {
    error: Box<SearchApplicationError<GenerationError>>,
    work: SearchWorkReceipt,
    failure_phase: SearchFailurePhase,
    query_duration: Option<Duration>,
}

impl<GenerationError> ObservedSearchApplicationError<GenerationError> {
    pub const fn work(&self) -> SearchWorkReceipt {
        self.work
    }

    pub const fn failure_phase(&self) -> SearchFailurePhase {
        self.failure_phase
    }

    pub const fn query_duration(&self) -> Option<Duration> {
        self.query_duration
    }

    pub fn into_error(self) -> SearchApplicationError<GenerationError> {
        *self.error
    }
}

pub struct SearchApplicationResult {
    generation: PinnedGenerationRead,
    query: SearchQueryResult,
    query_duration: Duration,
}

impl SearchApplicationResult {
    pub const fn index(&self) -> &VerifiedIndex {
        self.generation.index()
    }

    pub fn receipt(&self) -> GenerationReadReceipt<'_> {
        self.generation.receipt()
    }

    pub const fn query(&self) -> &SearchQueryResult {
        &self.query
    }

    pub const fn query_duration(&self) -> Duration {
        self.query_duration
    }

    pub fn render_read_model(&self, input: SearchApplicationReadModelInput<'_>) -> Result<Value> {
        render_search_json(SearchJsonInput {
            provenance: self.generation.archive_provenance(),
            request: &self.query.request,
            index: self.generation.index(),
            collection: &self.query.collection,
            filters: &self.query.filters,
            presentations: &self.query.presentations,
            commands: input.commands,
            freshness_mode: input.freshness_mode,
            generated_at: input.generated_at,
            semantic_fallback_code: input.semantic_fallback_code,
            semantic_fallback_detail: input.semantic_fallback_detail,
            metrics: input.metrics,
        })
    }

    pub fn project_read_model(&mut self, value: &Value) -> Result<Value> {
        self.generation.materialize_deferred_peer()?;
        CompactPresentationProjection::new(self.generation.index(), self.generation.retained_peer())
            .project(value)
    }

    /// Projects compact references after the query has completed, releasing
    /// the active searcher before opening a deferred retained peer.
    pub fn project_read_model_after_query(self, value: &Value) -> Result<Value> {
        if self.generation.is_deferred_without_peer() {
            let current = crate::compact_presentation::prepare_deferred_current(
                self.generation.index(),
                value,
            )?;
            drop(self.query);
            let retained_peer = self.generation.into_deferred_peer_for_projection()?;
            return crate::compact_presentation::project_deferred(
                value,
                current,
                retained_peer.as_ref(),
            );
        }
        let mut this = self;
        this.project_read_model(value)
    }

    pub fn into_parts(self) -> (SearchQueryResult, VerifiedIndex) {
        (self.query, self.generation.into_index())
    }
}

pub struct SearchApplicationReadModelInput<'input> {
    pub commands: &'input [SearchResultCommands],
    pub freshness_mode: &'input str,
    pub generated_at: &'input str,
    pub semantic_fallback_code: Option<&'input str>,
    pub semantic_fallback_detail: Option<&'input str>,
    pub metrics: SearchRenderMetrics<'input>,
}

pub fn execute_search_observed<Generation, Semantic>(
    request: SearchApplicationRequest,
    generation_port: &mut Generation,
    semantic_port: &Semantic,
) -> std::result::Result<SearchApplicationResult, ObservedSearchApplicationError<Generation::Error>>
where
    Generation: GenerationReadPort,
    Semantic: HistorySemanticPort,
{
    let retained_peer = request.retained_peer_read();
    let SearchApplicationRequest {
        plan,
        generation_target,
        active_session,
        ..
    } = request;
    let generation = PinnedGenerationRead::open(
        generation_port,
        GenerationReadRequest {
            target: generation_target,
            retained_peer,
        },
    )
    .map_err(|error| ObservedSearchApplicationError {
        error: Box::new(SearchApplicationError::Generation(error)),
        work: SearchWorkReceipt::default(),
        failure_phase: SearchFailurePhase::GenerationOpen,
        query_duration: None,
    })?;
    let query_started = Instant::now();
    let query = PinnedHistoryQuery::new(generation.index(), generation.retained_peer())
        .search(plan, active_session.as_ref(), semantic_port)
        .map_err(|failure| ObservedSearchApplicationError {
            error: Box::new(SearchApplicationError::Query(*failure.error)),
            work: failure.work,
            failure_phase: failure.failure_phase,
            query_duration: Some(query_started.elapsed()),
        })?;
    let query_duration = query_started.elapsed();
    Ok(SearchApplicationResult {
        generation,
        query,
        query_duration,
    })
}
