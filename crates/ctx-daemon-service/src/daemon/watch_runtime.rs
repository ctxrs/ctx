use std::{path::Path, sync::Arc};

use super::source_route_ledger_now_ms;
use crate::{
    daemon_wakeup::{
        daemon_wakeup_report, write_watcherless_wakeup_receipt, DaemonFileWatcher, DaemonWakeup,
        DaemonWatchCatalog, SourceWatchBatch, WakeupReceiptOwner,
    },
    source_backed_refresh_coordinator::{
        pin_published_generation, source_backed_watch_catalog, CoreRefreshEngine,
    },
};
use anyhow::Result;
use ctx_history_capture::SourceBackedWatchCatalog;
use ctx_history_refresh::EventWatermark;

#[derive(Clone, Copy, Debug)]
pub(super) enum WatchCatalogReconcileTrigger {
    Startup,
    /// Build the catalog and route authority for scheduled mode without
    /// creating a native filesystem watcher.
    ScheduledStartup,
    ScheduledSafetyTimeout,
    RuntimeActivation,
    SafetyTimeout,
    CatalogControl(EventWatermark),
    WatcherRecovery,
    Filesystem,
}

impl WatchCatalogReconcileTrigger {
    fn requests_catalog_refresh(self) -> bool {
        matches!(
            self,
            Self::Startup | Self::ScheduledStartup | Self::CatalogControl(_)
        )
    }

    fn attempts_pending_catalog(self) -> bool {
        matches!(
            self,
            Self::Startup
                | Self::ScheduledStartup
                | Self::ScheduledSafetyTimeout
                | Self::SafetyTimeout
                | Self::CatalogControl(_)
        )
    }

    fn ensures_watcher(self) -> bool {
        matches!(
            self,
            Self::Startup | Self::SafetyTimeout | Self::CatalogControl(_)
        )
    }

    fn reconciles_roots(self) -> bool {
        matches!(
            self,
            Self::SafetyTimeout
                | Self::CatalogControl(_)
                | Self::WatcherRecovery
                | Self::Filesystem
        )
    }

    fn schedules_watcherless_routes(self) -> bool {
        matches!(
            self,
            Self::Startup
                | Self::SafetyTimeout
                | Self::CatalogControl(_)
                | Self::WatcherRecovery
                | Self::Filesystem
        )
    }

    fn schedules_pending_missing_routes(self) -> bool {
        !matches!(self, Self::ScheduledStartup | Self::ScheduledSafetyTimeout)
    }

    fn watermark(self) -> Option<EventWatermark> {
        match self {
            Self::CatalogControl(watermark) => Some(watermark),
            _ => None,
        }
    }
}

#[derive(Default)]
struct DegradedWatchErrors {
    catalog: Option<String>,
    watcher_start: Option<String>,
    provider_root: Option<String>,
    missing_routes: Option<String>,
}

impl DegradedWatchErrors {
    fn summary(&self) -> Option<&str> {
        self.catalog
            .as_deref()
            .or(self.watcher_start.as_deref())
            .or(self.provider_root.as_deref())
            .or(self.missing_routes.as_deref())
    }

    fn is_degraded(&self) -> bool {
        self.summary().is_some()
    }
}

/// Owns the daemon's one watch-catalog snapshot and its native projection.
///
/// Catalog publication and coordinator route-authority initialization share
/// one reconciliation path so they cannot drift during startup or recovery.
pub(super) struct DaemonWatchRuntime {
    wakeup: Arc<DaemonWakeup>,
    pub(super) catalog: DaemonWatchCatalog,
    pub(super) file_watcher: Option<DaemonFileWatcher>,
    catalog_refresh_pending: bool,
    // A configuration change awaiting submission, including changes arriving
    // while an older refresh still owns the queue.
    provider_root_refresh_pending: bool,
    // Tracks whether the current daemon configuration expects a native watcher
    // (`auto` mode) so live transitions from `scheduled` activate it once while
    // a failed watcher in `auto` retries only on the safety cadence.
    watcher_policy_active: bool,
    // Tracks unresolved watch/catalog/manifest degradation causes individually
    // so clearing one condition cannot mask another or revert `"degraded"` to
    // `"active"` before recovery completes.
    degraded_errors: DegradedWatchErrors,
    watcher_externally_degraded: bool,
    watcherless_degraded_receipt: bool,
    // Captured once per daemon lifetime so watcherless receipts preserve the
    // daemon's owner epoch instead of relabeling old counters.
    daemon_owner: Option<Option<WakeupReceiptOwner>>,
    config: &'static dyn crate::DaemonConfigPort,
}

impl DaemonWatchRuntime {
    pub(super) fn new(
        wakeup: Arc<DaemonWakeup>,
        config: &'static dyn crate::DaemonConfigPort,
    ) -> Self {
        Self {
            wakeup,
            catalog: DaemonWatchCatalog::default(),
            file_watcher: None,
            catalog_refresh_pending: false,
            provider_root_refresh_pending: false,
            watcher_policy_active: false,
            degraded_errors: DegradedWatchErrors::default(),
            watcher_externally_degraded: false,
            watcherless_degraded_receipt: false,
            daemon_owner: None,
            config,
        }
    }

    pub(super) fn is_degraded(&self) -> bool {
        self.degraded_errors.is_degraded()
            || self
                .file_watcher
                .as_ref()
                .is_some_and(DaemonFileWatcher::is_degraded)
    }

    fn capture_daemon_owner(&mut self, data_root: &Path) -> Option<&WakeupReceiptOwner> {
        self.daemon_owner
            .get_or_insert_with(|| WakeupReceiptOwner::read(data_root))
            .as_ref()
    }

    fn sync_watcher_external_error(&mut self) {
        let external_error = self.degraded_errors.summary().map(str::to_owned);
        if let Some(watcher) = self.file_watcher.as_mut() {
            watcher.set_external_degraded_error(external_error);
        }
    }

    fn sync_receipt(&mut self, data_root: &Path) {
        let external_error = self.degraded_errors.summary().map(str::to_owned);
        let was_externally_degraded = self.watcher_externally_degraded;
        if let Some(watcher) = self.file_watcher.as_mut() {
            watcher.set_external_degraded_error(external_error.clone());
            self.watcher_externally_degraded = external_error.is_some();
            self.watcherless_degraded_receipt = false;
            if external_error.is_some() {
                let _ = watcher.write_receipt("degraded");
            } else if was_externally_degraded {
                let _ = watcher.write_receipt("active");
            }
            return;
        }
        self.watcher_externally_degraded = false;
        let catalog_routes = self
            .catalog
            .snapshot()
            .map_or(0, |catalog| catalog.route_ids().len());
        let wakeup = Arc::clone(&self.wakeup);
        if let Some(error) = external_error {
            self.watcherless_degraded_receipt = true;
            let owner = self.capture_daemon_owner(data_root);
            let _ = write_watcherless_wakeup_receipt(
                data_root,
                owner,
                &wakeup,
                catalog_routes,
                "degraded",
                "blocking_safety_reconciliation",
                Some(&error),
            );
        } else if !self.watcher_policy_active
            && (self.watcherless_degraded_receipt
                || daemon_wakeup_report(data_root)["status"] == "degraded")
        {
            self.watcherless_degraded_receipt = false;
            let owner = self.capture_daemon_owner(data_root);
            let _ = write_watcherless_wakeup_receipt(
                data_root,
                owner,
                &wakeup,
                catalog_routes,
                "scheduled",
                "scheduled",
                None,
            );
        }
    }

    pub(super) fn stop_watcher(&mut self) {
        self.sync_watcher_external_error();
        self.file_watcher.take();
        self.watcher_externally_degraded = false;
    }

    pub(super) fn sync_watcher_policy(
        &mut self,
        data_root: &Path,
        source_refresh: Option<&CoreRefreshEngine>,
        watcher_required: bool,
    ) {
        let config = self.config;
        self.sync_watcher_policy_with(
            data_root,
            source_refresh,
            watcher_required,
            |data_root| source_backed_watch_catalog(data_root, config),
            DaemonFileWatcher::start,
        );
    }

    pub(super) fn sync_watcher_policy_with<C, W>(
        &mut self,
        data_root: &Path,
        source_refresh: Option<&CoreRefreshEngine>,
        watcher_required: bool,
        construct_catalog: C,
        start_watcher: W,
    ) where
        C: FnMut(&Path) -> Result<SourceBackedWatchCatalog>,
        W: FnMut(&Path, Arc<DaemonWakeup>, DaemonWatchCatalog) -> Result<DaemonFileWatcher>,
    {
        if !watcher_required {
            let had_watcher_policy = self.watcher_policy_active
                || self.file_watcher.is_some()
                || self.degraded_errors.watcher_start.is_some()
                || self.degraded_errors.missing_routes.is_some();
            self.watcher_policy_active = false;
            self.degraded_errors.watcher_start = None;
            self.degraded_errors.missing_routes = None;
            self.stop_watcher();
            if had_watcher_policy {
                self.sync_receipt(data_root);
            }
            return;
        }
        if !self.watcher_policy_active {
            self.watcher_policy_active = true;
            if self.file_watcher.is_none() {
                self.reconcile_catalog_and_route_authority_with(
                    data_root,
                    source_refresh,
                    WatchCatalogReconcileTrigger::Startup,
                    false,
                    construct_catalog,
                    start_watcher,
                );
            }
        }
    }

    #[cfg(test)]
    pub(super) fn provider_root_refresh_pending_for_test(&self) -> bool {
        self.provider_root_refresh_pending
    }

    #[cfg(test)]
    pub(super) fn set_missing_routes_degraded_for_test(&mut self, data_root: &Path, error: String) {
        self.degraded_errors.missing_routes = Some(error);
        self.sync_receipt(data_root);
    }

    pub(super) fn enqueue_pending_provider_root_refresh(
        &mut self,
        data_root: &Path,
        source_refresh: Option<&CoreRefreshEngine>,
        now_ms: u64,
    ) {
        let Some(source_refresh) = source_refresh else {
            return;
        };
        if source_refresh.has_pending_request()
            || (!self.provider_root_refresh_pending
                && source_refresh.next_dirty_route_due_in_ms(now_ms) != Some(0))
        {
            return;
        }
        let Some(desired_digest) = self
            .catalog
            .snapshot()
            .and_then(|catalog| catalog.provider_root_config_digest().map(str::to_owned))
        else {
            return;
        };
        let mut manifest_error = None;
        let published_matches = match pin_published_generation(data_root) {
            Ok(Some(published)) => match published.verified_index().try_manifest() {
                Ok(manifest) => manifest.provider_root_config_digest() == desired_digest,
                Err(error) => {
                    let error: anyhow::Error = error.into();
                    manifest_error = Some(format!("{error:#}"));
                    false
                }
            },
            Ok(None) => false,
            Err(error) => {
                manifest_error = Some(format!("{error:#}"));
                false
            }
        };
        if published_matches {
            self.provider_root_refresh_pending = false;
            if self.degraded_errors.provider_root.take().is_some() {
                self.sync_receipt(data_root);
            }
        } else if let Some(error) = manifest_error {
            self.degraded_errors.provider_root = Some(error);
            self.sync_receipt(data_root);
            let _ = source_refresh.enqueue_provider_root_refresh(data_root, now_ms);
        } else {
            match source_refresh.enqueue_provider_root_refresh(data_root, now_ms) {
                Ok(true) => {
                    // Submission consumes this configuration demand. A failed
                    // replacement may retain the old digest; only a new config
                    // demand or eligible route work may retry that cohort.
                    self.provider_root_refresh_pending = false;
                    if self.degraded_errors.provider_root.take().is_some() {
                        self.sync_receipt(data_root);
                    }
                }
                Ok(false) => {
                    if self.degraded_errors.provider_root.take().is_some() {
                        self.sync_receipt(data_root);
                    }
                }
                Err(error) => {
                    self.degraded_errors.provider_root = Some(format!("{error:#}"));
                    self.sync_receipt(data_root);
                }
            }
        }
    }

    fn schedule_pending_missing_routes(&mut self, data_root: &Path, refresh: &CoreRefreshEngine) {
        let watermark = self
            .file_watcher
            .as_ref()
            .map(DaemonFileWatcher::startup_watermark)
            .unwrap_or_else(|| EventWatermark::new(0, 0));
        let now_ms = source_route_ledger_now_ms();
        match refresh.schedule_pending_missing_route_rechecks(data_root, watermark, now_ms) {
            Ok(_) => {
                self.degraded_errors.missing_routes = None;
            }
            Err(error) => {
                self.degraded_errors.missing_routes = Some(format!("{error:#}"));
            }
        }
    }

    pub(super) fn reconcile_catalog_and_route_authority(
        &mut self,
        data_root: &Path,
        source_refresh: Option<&CoreRefreshEngine>,
        trigger: WatchCatalogReconcileTrigger,
        force_rearm: bool,
    ) {
        let config = self.config;
        self.reconcile_catalog_and_route_authority_with(
            data_root,
            source_refresh,
            trigger,
            force_rearm,
            |data_root| source_backed_watch_catalog(data_root, config),
            DaemonFileWatcher::start,
        );
    }

    pub(super) fn reconcile_catalog_and_route_authority_with<C, W>(
        &mut self,
        data_root: &Path,
        source_refresh: Option<&CoreRefreshEngine>,
        trigger: WatchCatalogReconcileTrigger,
        force_rearm: bool,
        mut construct_catalog: C,
        mut start_watcher: W,
    ) -> usize
    where
        C: FnMut(&Path) -> Result<SourceBackedWatchCatalog>,
        W: FnMut(&Path, Arc<DaemonWakeup>, DaemonWatchCatalog) -> Result<DaemonFileWatcher>,
    {
        match trigger {
            WatchCatalogReconcileTrigger::Startup => self.watcher_policy_active = true,
            WatchCatalogReconcileTrigger::ScheduledStartup
            | WatchCatalogReconcileTrigger::ScheduledSafetyTimeout => {
                self.watcher_policy_active = false;
                self.degraded_errors.watcher_start = None;
                self.degraded_errors.missing_routes = None;
            }
            _ => {}
        }
        if self
            .file_watcher
            .as_ref()
            .is_some_and(DaemonFileWatcher::worker_failed)
        {
            self.stop_watcher();
            self.catalog_refresh_pending = true;
        }
        let recovery_boundary =
            source_refresh.and_then(|refresh| refresh.watch_uncertainty_watermark());
        let recovering_uncertainty = recovery_boundary.is_some();
        let force_rearm = force_rearm || recovering_uncertainty;
        if recovering_uncertainty {
            self.catalog_refresh_pending = true;
        }
        if trigger.requests_catalog_refresh() {
            self.catalog_refresh_pending = true;
        }
        if self.file_watcher.is_none() && trigger.ensures_watcher() {
            // A missing watcher could also have missed a control/catalog
            // change. Attempt fresh catalog construction before recreating
            // the native projection, and retain this bit if either fails.
            self.catalog_refresh_pending = true;
        }

        let mut catalog_published = false;
        if self.catalog_refresh_pending && trigger.attempts_pending_catalog() {
            match construct_catalog(data_root) {
                Ok(catalog) => {
                    let previous_digest = self.catalog.snapshot().and_then(|catalog| {
                        catalog.provider_root_config_digest().map(str::to_owned)
                    });
                    let current_digest = catalog.provider_root_config_digest().map(str::to_owned);
                    let provider_root_config_changed =
                        match (previous_digest.as_deref(), current_digest.as_deref()) {
                            (Some(previous), Some(current)) => previous != current,
                            (None, Some(current)) => match pin_published_generation(data_root) {
                                Ok(Some(published)) => {
                                    match published.verified_index().try_manifest() {
                                        Ok(manifest) => {
                                            self.degraded_errors.provider_root = None;
                                            manifest.provider_root_config_digest() != current
                                        }
                                        Err(error) => {
                                            let error: anyhow::Error = error.into();
                                            self.degraded_errors.provider_root =
                                                Some(format!("{error:#}"));
                                            true
                                        }
                                    }
                                }
                                Ok(None) => {
                                    self.degraded_errors.provider_root = None;
                                    false
                                }
                                Err(error) => {
                                    self.degraded_errors.provider_root = Some(format!("{error:#}"));
                                    true
                                }
                            },
                            _ => false,
                        };
                    if provider_root_config_changed {
                        // Root aliases and source_groups are generation metadata, not
                        // live watch-catalog state. Exact route maintenance
                        // deliberately preserves the pinned generation's
                        // aliases, so a config topology change must cross one
                        // full-refresh publication boundary.
                        self.provider_root_refresh_pending = true;
                    }
                    self.catalog.publish(catalog);
                    if !recovering_uncertainty {
                        self.catalog_refresh_pending = false;
                        self.degraded_errors.catalog = None;
                    }
                    catalog_published = true;
                }
                Err(error) => {
                    self.degraded_errors.catalog = Some(format!("{error:#}"));
                }
            }
        }

        let mut watcher_recreated = false;
        if self.file_watcher.is_none()
            && trigger.ensures_watcher()
            && (!recovering_uncertainty || catalog_published)
        {
            match start_watcher(data_root, Arc::clone(&self.wakeup), self.catalog.clone()) {
                Ok(mut watcher) => {
                    self.degraded_errors.watcher_start = None;
                    watcher.set_external_degraded_error(
                        self.degraded_errors.summary().map(str::to_owned),
                    );
                    self.file_watcher = Some(watcher);
                    watcher_recreated = true;
                }
                Err(error) => {
                    // Keep catalog recovery pending: while no watcher exists,
                    // a later safety pass must refresh both authorities before
                    // recreating the native backend.
                    self.catalog_refresh_pending = true;
                    self.degraded_errors.watcher_start = Some(format!("{error:#}"));
                }
            }
        }

        self.sync_watcher_external_error();
        let mut affected = SourceWatchBatch::default();
        let mut roots_registered = watcher_recreated;
        if !watcher_recreated
            && (catalog_published || trigger.reconciles_roots())
            && (!recovering_uncertainty || catalog_published)
        {
            let reconcile_result = self
                .file_watcher
                .as_mut()
                .map(|watcher| watcher.reconcile_roots(force_rearm));
            if let Some((batch, receipt)) = reconcile_result {
                affected = batch;
                if receipt.is_ok() {
                    roots_registered = true;
                }
            }
        }

        let watcher_unavailable = self.file_watcher.is_none();
        let coordinator_needs_authority =
            source_refresh.is_some_and(|refresh| !refresh.watch_routes_initialized());
        let must_poll_without_watcher = watcher_unavailable && trigger.reconciles_roots();
        let recovery_ready = !recovering_uncertainty || (catalog_published && roots_registered);
        let must_initialize_authority = recovery_ready
            && (catalog_published
                || watcher_recreated
                || coordinator_needs_authority
                || must_poll_without_watcher);
        let mut pending_missing_schedules = 0_usize;
        if must_initialize_authority {
            if let (Some(catalog), Some(source_refresh)) = (self.catalog.snapshot(), source_refresh)
            {
                let watermark = self
                    .file_watcher
                    .as_ref()
                    .map(DaemonFileWatcher::startup_watermark)
                    .unwrap_or_else(|| EventWatermark::new(0, 0));
                if watcher_unavailable {
                    source_refresh.install_watch_catalog(catalog.clone());
                    if trigger.schedules_watcherless_routes() {
                        // Without a watcher no provider-neutral observation can
                        // close the event race. Poll every exact catalog route
                        // through the ordinary fail-closed refresh path on each
                        // safety pass until watcher recovery succeeds. Scheduled
                        // mode intentionally omits the watcher and delegates all
                        // refresh cadence to `ScheduledImport`.
                        source_refresh.schedule_startup_route_reconciliation(
                            catalog.route_ids().cloned(),
                            watermark,
                            source_route_ledger_now_ms(),
                        );
                    }
                } else if recovering_uncertainty && catalog_published && roots_registered {
                    let covered_through = recovery_boundary.expect("uncertainty boundary");
                    match source_refresh.complete_watch_uncertainty_recovery(
                        data_root,
                        catalog,
                        covered_through,
                        source_route_ledger_now_ms(),
                    ) {
                        Ok(true) => {
                            self.catalog_refresh_pending = false;
                            self.degraded_errors.catalog = None;
                        }
                        Ok(false) => {}
                        Err(error) => {
                            self.degraded_errors.catalog = Some(format!("{error:#}"));
                        }
                    }
                } else if coordinator_needs_authority || watcher_recreated {
                    source_refresh.install_watch_catalog(catalog.clone());
                    // Startup and watcher replacement are exhaustive safety
                    // boundaries. Live watcher events may trust append-only
                    // growth, but these boundaries must authenticate existing
                    // history so an offline old-prefix rewrite cannot be
                    // carried forward as an append.
                    source_refresh.schedule_startup_route_reconciliation(
                        catalog.route_ids().cloned(),
                        watermark,
                        source_route_ledger_now_ms(),
                    );
                } else {
                    source_refresh.install_watch_catalog(catalog);
                }
                if trigger.schedules_pending_missing_routes() {
                    self.schedule_pending_missing_routes(data_root, source_refresh);
                    pending_missing_schedules = pending_missing_schedules.saturating_add(1);
                }
            }
        }
        if !coordinator_needs_authority {
            if let Some(source_refresh) = source_refresh {
                if !recovering_uncertainty {
                    if let (Some(catalog), Some(watermark)) =
                        (self.catalog.snapshot(), trigger.watermark())
                    {
                        source_refresh.record_watch_routes_requiring_exhaustive_reconciliation(
                            catalog.route_ids().cloned().map(|route| (route, watermark)),
                            source_route_ledger_now_ms(),
                        );
                    }
                }
                source_refresh.record_watch_routes_requiring_exhaustive_reconciliation(
                    affected.routes,
                    source_route_ledger_now_ms(),
                );
            }
        }
        if matches!(trigger, WatchCatalogReconcileTrigger::SafetyTimeout)
            && pending_missing_schedules == 0
        {
            if let Some(source_refresh) = source_refresh {
                self.schedule_pending_missing_routes(data_root, source_refresh);
                pending_missing_schedules = pending_missing_schedules.saturating_add(1);
            }
        }
        self.enqueue_pending_provider_root_refresh(
            data_root,
            source_refresh,
            source_route_ledger_now_ms(),
        );
        self.sync_receipt(data_root);
        pending_missing_schedules
    }
}
