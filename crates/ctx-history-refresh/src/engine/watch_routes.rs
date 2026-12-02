use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MissingMemberReconciliation {
    Never,
    PathRoutesOnly,
    Always,
}

impl CoreRefreshEngine {
    pub fn initialize_watch_route_authority(
        &self,
        routes: impl IntoIterator<Item = SourceRouteIdentity>,
    ) {
        let routes = routes.into_iter().collect::<BTreeSet<_>>();
        let mut state = self.lock_state();
        state.dirty_routes.retain_exact_routes(&routes);
        state
            .hermes_routes_requiring_exhaustive_recovery
            .retain(|route| routes.contains(route));
        state
            .routes_requiring_exhaustive_reconciliation
            .retain(|route| routes.contains(route));
        state
            .route_event_watermarks
            .retain(|route, _| routes.contains(route));
        state
            .route_worksets
            .retain(|route, _| routes.contains(route));
        state
            .automatic_retry_checkpoints
            .retain(|route, _| routes.contains(route));
        state.known_route_ids = routes;
        state.watch_routes_initialized = true;
    }

    /// Atomically installs the watcher snapshot used to authorize exact
    /// member work. Replacing a snapshot never carries member paths from the
    /// preceding registration authority into the new catalog.
    pub fn install_watch_catalog(&self, catalog: SourceBackedWatchCatalog) {
        let routes = catalog.route_ids().cloned().collect::<BTreeSet<_>>();
        let mut state = self.lock_state();
        let newly_uncertain = state.watch_uncertain_through.map(|watermark| {
            (
                routes
                    .difference(&state.known_route_ids)
                    .cloned()
                    .collect::<Vec<_>>(),
                watermark,
            )
        });
        state.dirty_routes.retain_exact_routes(&routes);
        state
            .hermes_routes_requiring_exhaustive_recovery
            .retain(|route| routes.contains(route));
        state
            .routes_requiring_exhaustive_reconciliation
            .retain(|route| routes.contains(route));
        state
            .route_event_watermarks
            .retain(|route, _| routes.contains(route));
        state.route_worksets.clear();
        state
            .automatic_retry_checkpoints
            .retain(|route, _| routes.contains(route));
        state.known_route_ids = routes;
        state.watch_catalog = Some(catalog);
        state.watch_catalog_revision = state.watch_catalog_revision.saturating_add(1);
        state.watch_routes_initialized = true;
        if let Some((new_routes, watermark)) = newly_uncertain {
            state
                .routes_requiring_exhaustive_reconciliation
                .extend(new_routes.iter().cloned());
            for route in &new_routes {
                state
                    .route_event_watermarks
                    .insert(route.clone(), watermark);
            }
            state.dirty_routes.seed_exact_routes(
                new_routes,
                watermark,
                source_route_ledger_now_ms(),
            );
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn reconcile_watch_routes(
        &self,
        routes: impl IntoIterator<Item = SourceRouteIdentity>,
        watermark: EventWatermark,
        observed_at_ms: u64,
    ) {
        let routes = routes.into_iter().collect::<BTreeSet<_>>();
        self.initialize_watch_route_authority(routes.iter().cloned());
        self.schedule_route_reconciliation(routes, watermark, observed_at_ms, false);
    }

    pub fn schedule_startup_route_reconciliation(
        &self,
        routes: impl IntoIterator<Item = SourceRouteIdentity>,
        watermark: EventWatermark,
        observed_at_ms: u64,
    ) {
        self.schedule_route_reconciliation(routes, watermark, observed_at_ms, true);
    }

    fn schedule_route_reconciliation(
        &self,
        routes: impl IntoIterator<Item = SourceRouteIdentity>,
        watermark: EventWatermark,
        observed_at_ms: u64,
        requires_exhaustive_reconciliation: bool,
    ) {
        let mut state = self.lock_state();
        let routes = routes
            .into_iter()
            .filter(|route| state.known_route_ids.contains(route))
            .collect::<Vec<_>>();
        if requires_exhaustive_reconciliation {
            state
                .routes_requiring_exhaustive_reconciliation
                .extend(routes.iter().cloned());
        }
        for route in &routes {
            state
                .route_event_watermarks
                .entry(route.clone())
                .and_modify(|current| *current = (*current).max(watermark))
                .or_insert(watermark);
        }
        state
            .dirty_routes
            .seed_exact_routes(routes, watermark, observed_at_ms);
    }

    /// Performs the bounded provider-neutral startup preflight. The watcher is
    /// already active when this runs. Only a generation-bound exact
    /// `Unchanged` observation stays clean; every other route enters the
    /// normal fail-closed refresh path.
    pub fn schedule_startup_route_observation(
        &self,
        catalog: &SourceBackedWatchCatalog,
        watermark: EventWatermark,
        observed_at_ms: u64,
    ) {
        self.schedule_startup_route_observation_with_budget(
            catalog,
            watermark,
            observed_at_ms,
            SOURCE_REFRESH_STARTUP_OBSERVATION_BUDGET,
        );
    }

    fn schedule_startup_route_observation_with_budget(
        &self,
        catalog: &SourceBackedWatchCatalog,
        watermark: EventWatermark,
        observed_at_ms: u64,
        budget: StdDuration,
    ) {
        let authority = self.pinned_core_publication();
        let reusable_authority = authority.as_deref().filter(|authority| {
            authority.verified_index_ref().lexical_schema_version()
                == ctx_history_index::LEXICAL_SCHEMA_VERSION
        });
        let generation_state = reusable_authority.and_then(|authority| {
            SourceBackedGenerationState::decode_from_verified_index(authority.verified_index_ref())
                .ok()
        });
        let missing_routes = reusable_authority
            .and_then(|authority| authority.verified_index_ref().try_manifest().ok())
            .map(|manifest| {
                manifest
                    .source_routes()
                    .iter()
                    .filter(|snapshot| snapshot.missing_state().is_some())
                    .map(|snapshot| snapshot.route_identity().clone())
                    .collect::<BTreeSet<_>>()
            })
            .unwrap_or_default();
        let mut dirty = startup_routes_requiring_refresh(
            catalog,
            generation_state
                .as_ref()
                .map(SourceBackedGenerationState::route_observations),
            &missing_routes,
            budget,
        );
        let route_controls = generation_state
            .as_ref()
            .map(SourceBackedGenerationState::route_controls)
            .cloned()
            .unwrap_or_default();
        let controlled_routes = catalog
            .route_ids()
            .filter(|route| catalog.route_control_expectation(route).is_some())
            .cloned()
            .collect::<BTreeSet<_>>();
        let hermes_control_recovery = hermes_routes_requiring_control_recovery(
            catalog,
            &route_controls,
            i64::try_from(observed_at_ms).unwrap_or(i64::MAX),
        );
        dirty.extend(hermes_control_recovery.iter().cloned());
        dirty.sort();
        dirty.dedup();
        let mut state = self.lock_state();
        state
            .hermes_routes_requiring_exhaustive_recovery
            .retain(|route| !controlled_routes.contains(route));
        state
            .hermes_routes_requiring_exhaustive_recovery
            .extend(hermes_control_recovery.iter().cloned());
        let dirty = dirty
            .into_iter()
            .filter(|route| state.known_route_ids.contains(route))
            .collect::<Vec<_>>();
        for route in &dirty {
            state
                .route_event_watermarks
                .entry(route.clone())
                .and_modify(|current| *current = (*current).max(watermark))
                .or_insert(watermark);
        }
        state
            .dirty_routes
            .seed_exact_routes(dirty, watermark, observed_at_ms);
    }

    pub fn record_watch_routes(
        &self,
        routes: impl IntoIterator<Item = (SourceRouteIdentity, EventWatermark)>,
        observed_at_ms: u64,
    ) {
        self.record_watch_routes_with_members_mode(
            routes,
            BTreeMap::new(),
            observed_at_ms,
            MissingMemberReconciliation::Never,
        );
    }

    pub fn record_watch_routes_with_members(
        &self,
        routes: impl IntoIterator<Item = (SourceRouteIdentity, EventWatermark)>,
        members: BTreeMap<SourceRouteIdentity, BTreeSet<PathBuf>>,
        observed_at_ms: u64,
    ) {
        self.record_watch_routes_with_members_mode(
            routes,
            members,
            observed_at_ms,
            MissingMemberReconciliation::PathRoutesOnly,
        );
    }

    pub fn record_watch_routes_requiring_exhaustive_reconciliation(
        &self,
        routes: impl IntoIterator<Item = (SourceRouteIdentity, EventWatermark)>,
        observed_at_ms: u64,
    ) {
        self.record_watch_routes_with_members_mode(
            routes,
            BTreeMap::new(),
            observed_at_ms,
            MissingMemberReconciliation::Always,
        );
    }

    fn record_watch_routes_with_members_mode(
        &self,
        routes: impl IntoIterator<Item = (SourceRouteIdentity, EventWatermark)>,
        mut members: BTreeMap<SourceRouteIdentity, BTreeSet<PathBuf>>,
        observed_at_ms: u64,
        missing_member_reconciliation: MissingMemberReconciliation,
    ) {
        let mut state = self.lock_state();
        for (route, watermark) in routes {
            if state.known_route_ids.contains(&route) {
                let recorded =
                    state
                        .dirty_routes
                        .record_event(route.clone(), watermark, observed_at_ms);
                if recorded {
                    let workset = members
                        .remove(&route)
                        .map(SourceBackedRefreshWorkset::members)
                        .unwrap_or_default();
                    state
                        .route_worksets
                        .entry(route.clone())
                        .and_modify(|current| current.merge(workset.clone()))
                        .or_insert(workset);
                    let missing_member_forces_exhaustive = match missing_member_reconciliation {
                        MissingMemberReconciliation::Never => false,
                        MissingMemberReconciliation::Always => true,
                        MissingMemberReconciliation::PathRoutesOnly => {
                            state.watch_catalog.as_ref().is_none_or(|catalog| {
                                catalog.route_watch_target_kind(&route)
                                    != Some(SourceBackedWatchTargetKind::SqliteDatabase)
                            })
                        }
                    };
                    if missing_member_forces_exhaustive
                        && state.route_worksets.get(&route).is_some_and(|workset| {
                            matches!(workset, SourceBackedRefreshWorkset::Exhaustive)
                        })
                    {
                        state
                            .routes_requiring_exhaustive_reconciliation
                            .insert(route.clone());
                    }
                    state
                        .route_event_watermarks
                        .insert(route.clone(), watermark);
                }
            }
        }
    }

    pub fn watch_routes_initialized(&self) -> bool {
        self.lock_state().watch_routes_initialized
    }

    pub fn next_dirty_route_due_in_ms(&self, now_ms: u64) -> Option<u64> {
        self.lock_state().dirty_routes.next_due_in_ms(now_ms)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn next_dirty_route_due_at_ms_for_test(&self) -> Option<u64> {
        self.lock_state().dirty_routes.next_due_at_ms()
    }

    pub fn has_scheduled_route_work(&self) -> bool {
        self.lock_state().dirty_routes.next_due_at_ms().is_some()
    }

    /// True when at least one route has an active automatic retry pending
    /// (confirming internal failure or retryable/resource dirty-route backoff),
    /// excluding permanently paused/blocked routes.
    pub fn has_pending_failed_route_retries(&self) -> bool {
        let state = self.lock_state();
        state.dirty_routes.has_pending_retry_failures()
            || state
                .automatic_retry_checkpoints
                .values()
                .any(|checkpoint| !checkpoint.is_paused())
    }

    /// Advances only the retry deadline, preserving the state admission and
    /// failure finalization must carry across consecutive physical attempts.
    #[cfg(any(test, feature = "test-support"))]
    pub fn elapse_route_retry_backoff_for_test(&self, route: &SourceRouteIdentity) -> Option<u64> {
        self.lock_state()
            .dirty_routes
            .elapse_retry_backoff_for_test(route, source_route_ledger_now_ms())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_route_coalesce_cooldown_for_test(
        &self,
        route: SourceRouteIdentity,
        completed_at_ms: u64,
        refresh_duration_ms: u64,
    ) {
        self.lock_state()
            .dirty_routes
            .set_coalesce_cooldown_for_test(route, completed_at_ms, refresh_duration_ms);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn clear_route_coalesce_cooldown_for_test(&self, route: &SourceRouteIdentity) {
        self.lock_state()
            .dirty_routes
            .clear_coalesce_cooldown_for_test(route);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn scheduled_route_ids_for_test(&self) -> BTreeSet<SourceRouteIdentity> {
        self.lock_state().dirty_routes.route_ids()
    }

    #[cfg(test)]
    pub fn active_reconciliation_demand_for_test(
        &self,
    ) -> Option<SourceBackedReconciliationDemand> {
        let state = self.lock_state();
        state
            .active_request_id
            .as_deref()
            .and_then(|request_id| find_attempt(&state, request_id))
            .map(|attempt| attempt.reconciliation_demand)
    }

    #[cfg(test)]
    pub fn set_route_event_watermark_for_test(
        &self,
        route: SourceRouteIdentity,
        watermark: EventWatermark,
    ) {
        self.lock_state()
            .route_event_watermarks
            .insert(route, watermark);
    }

    #[cfg(test)]
    pub fn route_event_watermark_for_test(
        &self,
        route: &SourceRouteIdentity,
    ) -> Option<EventWatermark> {
        self.lock_state().route_event_watermarks.get(route).copied()
    }

    /// Projects only durable retained-route missing grace back into the exact
    /// watcher ledger. Healthy routes never enter this safety path.
    pub fn schedule_pending_missing_route_rechecks(
        &self,
        data_root: &Path,
        watcher_watermark: EventWatermark,
        observed_at_ms: u64,
    ) -> Result<usize> {
        let Some(index) = open_published_generation(data_root, self.journal.as_ref())? else {
            return Ok(0);
        };
        let generation_id = index.generation_id().to_owned();
        let pending = index
            .try_manifest()?
            .source_routes()
            .iter()
            .filter(|route| route.missing_state().is_some())
            .map(|route| route.route_identity().clone())
            .collect::<Vec<_>>();

        let mut state = self.lock_state();
        if !state.watch_routes_initialized {
            return Ok(0);
        }
        if state
            .current_published_generation
            .as_deref()
            .is_some_and(|current| current != generation_id.as_str())
        {
            // Publication advanced after this safety read. The next safety
            // pass will inspect its exact active manifest.
            return Ok(0);
        }
        let pending = pending
            .into_iter()
            .filter(|route| state.known_route_ids.contains(route))
            .collect::<Vec<_>>();
        let watermark = state.dirty_routes.seed_watermark().max(watcher_watermark);
        Ok(state
            .dirty_routes
            .seed_clean_exact_routes(pending, watermark, observed_at_ms))
    }

    /// Inspects only persisted Core Hermes control receipts and queues exact
    /// route reconciliation when their one-hour deadline is due.
    pub fn enqueue_overdue_hermes_exact_reconciliation(
        &self,
        data_root: &Path,
        catalog: &SourceBackedWatchCatalog,
        now_ms: u64,
    ) -> Result<bool> {
        let Some(index) = open_published_generation(data_root, self.journal.as_ref())? else {
            return Ok(false);
        };
        let index_root = source_backed_index_root(data_root);
        if ctx_history_index::active_generation_requires_rebuild(&index_root, &index)? {
            // Do not emit a Hermes-only Exact publish against a predecessor
            // that cannot carry non-Hermes routes; let the full rebuild run.
            return Ok(false);
        }
        let routes = overdue_hermes_exact_routes(
            &index,
            i64::try_from(now_ms).unwrap_or(i64::MAX),
            |route| catalog.route_control_expectation(route).copied(),
        )?;
        if routes.is_empty() {
            return Ok(false);
        }
        let routes = {
            let mut state = self.lock_state();
            let routes = routes
                .into_iter()
                .filter(|route| state.known_route_ids.contains(route))
                .collect::<BTreeSet<_>>();
            if routes.is_empty() {
                return Ok(false);
            }
            let watermark = state.dirty_routes.seed_watermark();
            state
                .dirty_routes
                .seed_exact_routes(routes.iter().cloned(), watermark, now_ms);
            routes
        };
        let response = match self.enqueue_intent(
            Some(index.generation_id().to_owned()),
            SourceRefreshRuntimeMetadata::periodic(),
            RefreshIntent::AutomaticMaintenance,
            SourceBackedRefreshScope::Exact(routes),
            None,
            None,
        ) {
            Ok(response) => response,
            Err(error)
                if error
                    .downcast_ref::<SourceBackedRefreshQueueFull>()
                    .is_some() =>
            {
                return Ok(false)
            }
            Err(error) => return Err(error),
        };
        let request_id = response
            .get("request_id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("overdue Hermes exact refresh has no request ID"))?;
        self.persist_job_status(data_root, request_id)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ctx_history_capture_model::{
        ProviderCatalogSupport, ProviderImportSupport, ProviderSource, ProviderSourceKind,
    };

    fn provider_source(
        provider: CaptureProvider,
        path: PathBuf,
        source_format: &'static str,
    ) -> ProviderSource {
        ProviderSource {
            provider,
            exists: true,
            path,
            source_format,
            source_kind: ProviderSourceKind::NativeHistory,
            import_support: ProviderImportSupport::Native,
            catalog_support: ProviderCatalogSupport::None,
            status: ProviderSourceStatus::Available,
            unsupported_reason: None,
            route_provenance: Default::default(),
        }
    }

    fn build_catalog(data_root: &Path, sources: Vec<ProviderSource>) -> SourceBackedWatchCatalog {
        let build = build_automatic_source_backed_registry_from_report(
            &DiscoveryContext::from_process(data_root),
            data_root,
            DiscoveryReport {
                sources,
                issues: Vec::new(),
            },
        );
        assert!(build.issues.is_empty(), "{:?}", build.issues);
        build.registry.watch_catalog()
    }

    #[test]
    fn sqlite_watch_events_keep_incremental_demand_while_path_routes_and_explicit_rearm_force_exhaustive(
    ) {
        let temp = tempfile::tempdir().unwrap();
        let data_root = temp.path().join("data-root");
        let hermes_db = temp.path().join("hermes/state.db");
        let codex_history = temp.path().join("codex/history.jsonl");
        fs::create_dir_all(hermes_db.parent().unwrap()).unwrap();
        fs::create_dir_all(codex_history.parent().unwrap()).unwrap();
        fs::write(&hermes_db, b"sqlite placeholder").unwrap();
        fs::write(&codex_history, b"{}\n").unwrap();

        let catalog = build_catalog(
            &data_root,
            vec![
                provider_source(
                    CaptureProvider::Hermes,
                    hermes_db.clone(),
                    "hermes_state_sqlite",
                ),
                provider_source(
                    CaptureProvider::Codex,
                    codex_history.clone(),
                    "codex_history_jsonl",
                ),
            ],
        );
        let hermes_route = catalog
            .route_ids_for_provider(CaptureProvider::Hermes)
            .into_iter()
            .next()
            .expect("Hermes SQLite route");
        let codex_route = catalog
            .route_ids_for_provider(CaptureProvider::Codex)
            .into_iter()
            .next()
            .expect("Codex path route");
        assert_eq!(
            catalog.route_watch_target_kind(&hermes_route),
            Some(SourceBackedWatchTargetKind::SqliteDatabase)
        );
        assert_eq!(
            catalog.route_watch_target_kind(&codex_route),
            Some(SourceBackedWatchTargetKind::Path)
        );
        let mut wal_path = hermes_db.as_os_str().to_os_string();
        wal_path.push("-wal");
        assert!(catalog
            .exact_member_for_event(&hermes_route, Path::new(&wal_path))
            .is_none());

        // Ordinary .db/-wal watch events on a SqliteDatabase route have no
        // member path and must keep incremental reconciliation demand.
        let engine = test_refresh_engine();
        engine.install_watch_catalog(catalog.clone());
        let observed_at_ms = source_route_ledger_now_ms().saturating_sub(1_000);
        engine.record_watch_routes_with_members(
            [(hermes_route.clone(), EventWatermark::new(1, 1))],
            BTreeMap::new(),
            observed_at_ms,
        );
        assert!(engine
            .enqueue_next_dirty_route(&data_root, source_route_ledger_now_ms())
            .unwrap());
        assert_eq!(
            engine.active_reconciliation_demand_for_test(),
            Some(SourceBackedReconciliationDemand::Incremental)
        );

        // Missing member on a Path route still forces Exhaustive reconciliation.
        let path_engine = test_refresh_engine();
        path_engine.install_watch_catalog(catalog.clone());
        path_engine.record_watch_routes_with_members(
            [(codex_route, EventWatermark::new(1, 2))],
            BTreeMap::new(),
            observed_at_ms,
        );
        assert!(path_engine
            .enqueue_next_dirty_route(&data_root, source_route_ledger_now_ms())
            .unwrap());
        assert_eq!(
            path_engine.active_reconciliation_demand_for_test(),
            Some(SourceBackedReconciliationDemand::Exhaustive)
        );

        // Explicit exhaustive watch reconciliation (e.g. rearm/recovery) still
        // forces Exhaustive even on a SqliteDatabase route.
        let rearm_engine = test_refresh_engine();
        rearm_engine.install_watch_catalog(catalog);
        rearm_engine.record_watch_routes_requiring_exhaustive_reconciliation(
            [(hermes_route, EventWatermark::new(1, 3))],
            observed_at_ms,
        );
        assert!(rearm_engine
            .enqueue_next_dirty_route(&data_root, source_route_ledger_now_ms())
            .unwrap());
        assert_eq!(
            rearm_engine.active_reconciliation_demand_for_test(),
            Some(SourceBackedReconciliationDemand::Exhaustive)
        );
    }
}
