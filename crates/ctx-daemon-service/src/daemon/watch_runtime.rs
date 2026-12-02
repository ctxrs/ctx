use std::{path::Path, sync::Arc};

use super::source_route_ledger_now_ms;
use crate::{
    daemon_wakeup::{
        write_degraded_wakeup_receipt, DaemonFileWatcher, DaemonWakeup, DaemonWatchCatalog,
        SourceWatchBatch,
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
    // Tracks whether watch/catalog reconciliation wrote a degraded receipt that
    // must not be overwritten with `"active"` until reconciliation recovers.
    degraded: bool,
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
            degraded: false,
            config,
        }
    }

    pub(super) fn is_degraded(&self) -> bool {
        self.degraded
            || self
                .file_watcher
                .as_ref()
                .is_some_and(DaemonFileWatcher::is_degraded)
    }

    fn record_degraded_receipt(&mut self, data_root: &Path, error: &anyhow::Error) {
        self.degraded = true;
        let _ = write_degraded_wakeup_receipt(data_root, error);
    }

    pub(super) fn stop_watcher(&mut self) {
        self.file_watcher.take();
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
            self.watcher_policy_active = false;
            self.stop_watcher();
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
        let published_matches = match pin_published_generation(data_root) {
            Ok(Some(published)) => match published.verified_index().try_manifest() {
                Ok(manifest) => manifest.provider_root_config_digest() == desired_digest,
                Err(error) => {
                    let error: anyhow::Error = error.into();
                    self.record_degraded_receipt(data_root, &error);
                    false
                }
            },
            Ok(None) => false,
            Err(error) => {
                self.record_degraded_receipt(data_root, &error);
                false
            }
        };
        if published_matches {
            self.provider_root_refresh_pending = false;
        } else {
            match source_refresh.enqueue_provider_root_refresh(data_root, now_ms) {
                Ok(true) => {
                    // Submission consumes this configuration demand. A failed
                    // replacement may retain the old digest; only a new config
                    // demand or eligible route work may retry that cohort.
                    self.provider_root_refresh_pending = false;
                }
                Ok(false) => {}
                Err(error) => {
                    self.record_degraded_receipt(data_root, &error);
                }
            }
        }
    }

    fn schedule_pending_missing_routes(
        &mut self,
        data_root: &Path,
        refresh: &CoreRefreshEngine,
    ) -> bool {
        let watermark = self
            .file_watcher
            .as_ref()
            .map(DaemonFileWatcher::startup_watermark)
            .unwrap_or_else(|| EventWatermark::new(0, 0));
        let now_ms = source_route_ledger_now_ms();
        let result = refresh.schedule_pending_missing_route_rechecks(data_root, watermark, now_ms);
        if let Err(error) = result {
            self.record_degraded_receipt(data_root, &error);
            return true;
        }
        false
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
            }
            _ => {}
        }
        if self
            .file_watcher
            .as_ref()
            .is_some_and(DaemonFileWatcher::worker_failed)
        {
            self.file_watcher.take();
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
        let mut pass_degraded_error: Option<anyhow::Error> = None;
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
                                            manifest.provider_root_config_digest() != current
                                        }
                                        Err(error) => {
                                            let error: anyhow::Error = error.into();
                                            self.record_degraded_receipt(data_root, &error);
                                            pass_degraded_error = Some(error);
                                            true
                                        }
                                    }
                                }
                                Ok(None) => false,
                                Err(error) => {
                                    self.record_degraded_receipt(data_root, &error);
                                    pass_degraded_error = Some(error);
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
                    }
                    catalog_published = true;
                }
                Err(error) => {
                    self.record_degraded_receipt(data_root, &error);
                    pass_degraded_error = Some(error);
                }
            }
        }

        let mut watcher_recreated = false;
        if self.file_watcher.is_none()
            && trigger.ensures_watcher()
            && (!recovering_uncertainty || catalog_published)
        {
            match start_watcher(data_root, Arc::clone(&self.wakeup), self.catalog.clone()) {
                Ok(watcher) => {
                    self.file_watcher = Some(watcher);
                    watcher_recreated = true;
                }
                Err(error) => {
                    // Keep catalog recovery pending: while no watcher exists,
                    // a later safety pass must refresh both authorities before
                    // recreating the native backend.
                    self.catalog_refresh_pending = true;
                    self.record_degraded_receipt(data_root, &error);
                    pass_degraded_error = Some(error);
                }
            }
        }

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
                match receipt {
                    Ok(()) => {
                        roots_registered = true;
                        if let Some(error) = pass_degraded_error.as_ref() {
                            let _ = write_degraded_wakeup_receipt(data_root, error);
                        }
                    }
                    Err(error) => {
                        self.record_degraded_receipt(data_root, &error);
                        pass_degraded_error = Some(error);
                    }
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
                        Ok(true) => self.catalog_refresh_pending = false,
                        Ok(false) => {}
                        Err(error) => {
                            self.record_degraded_receipt(data_root, &error);
                            pass_degraded_error = Some(error);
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
                    if self.schedule_pending_missing_routes(data_root, source_refresh) {
                        pass_degraded_error =
                            Some(anyhow::anyhow!("pending missing route scheduling failed"));
                    }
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
                if self.schedule_pending_missing_routes(data_root, source_refresh) {
                    pass_degraded_error =
                        Some(anyhow::anyhow!("pending missing route scheduling failed"));
                }
                pending_missing_schedules = pending_missing_schedules.saturating_add(1);
            }
        }
        if pass_degraded_error.is_none()
            && !self.catalog_refresh_pending
            && self
                .file_watcher
                .as_ref()
                .is_none_or(|watcher| !watcher.is_degraded())
            && (self.file_watcher.is_some() || !self.watcher_policy_active)
        {
            self.degraded = false;
        }
        self.enqueue_pending_provider_root_refresh(
            data_root,
            source_refresh,
            source_route_ledger_now_ms(),
        );
        pending_missing_schedules
    }
}
