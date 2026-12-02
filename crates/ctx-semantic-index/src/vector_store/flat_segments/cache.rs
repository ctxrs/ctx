use std::sync::LazyLock;

use super::pinned::{CachedSegmentKey, PinnedScanSegment};
use super::*;

const MAX_CACHED_STORES: usize = 4;
const RECEIPT_SET_DOMAIN: &[u8] = b"ctx-semantic-source-receipt-set-v1\0";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FlatSourceReceiptsSummary {
    pub(crate) receipt_count: u64,
    pub(crate) receipts_hash: String,
    pub(crate) semantic_documents: u64,
    pub(crate) projected_documents: u64,
    pub(crate) filtered_documents: u64,
}

struct CachedStoreEntry {
    raw_root: PathBuf,
    canonical_root: PathBuf,
    contract: FlatModelContract,
    manifest_path: PathBuf,
    manifest_root_bytes: Vec<u8>,
    selected: Arc<SelectedManifest>,
    catalog_pages: HashMap<(u8, String), Arc<CatalogPage>>,
    receipts_summary: Option<Option<FlatSourceReceiptsSummary>>,
    pinned: Option<PinnedFlatGeneration>,
    active_segments: HashMap<CachedSegmentKey, PinnedScanSegment>,
}

static FLAT_STORE_CACHE: LazyLock<Mutex<Vec<CachedStoreEntry>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

fn cache_root_key(root: &Path) -> PathBuf {
    fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

fn entry_matches_root(entry: &CachedStoreEntry, raw: &Path, canonical: &Path) -> bool {
    entry.canonical_root == canonical || entry.raw_root == raw
}

pub(super) fn evict_store_cache(root: &Path) {
    let canonical = cache_root_key(root);
    let mut cache = FLAT_STORE_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.retain(|entry| !entry_matches_root(entry, root, &canonical));
}

pub(super) fn invalidate_pinned_for_write(root: &Path) {
    #[cfg(windows)]
    {
        evict_store_cache(root);
    }
    #[cfg(not(windows))]
    {
        let canonical = cache_root_key(root);
        let mut cache = FLAT_STORE_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for entry in cache.iter_mut() {
            if entry_matches_root(entry, root, &canonical) {
                entry.pinned = None;
            }
        }
    }
}

pub(super) fn select_manifest_cached(
    root: &Path,
    expected_contract: &FlatModelContract,
) -> FlatResult<Option<Arc<SelectedManifest>>> {
    let Some((filename_generation, filename_digest, path)) = find_highest_manifest_candidate(root)?
    else {
        evict_store_cache(root);
        return Ok(None);
    };
    let root_bytes = read_bounded_metadata(&path, MAX_MANIFEST_BYTES)?;
    let canonical = cache_root_key(root);

    let prior_pages = {
        let mut cache = FLAT_STORE_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = cache.iter().position(|entry| {
            entry_matches_root(entry, root, &canonical) && entry.contract == *expected_contract
        }) {
            let entry = &cache[pos];
            if entry.manifest_path == path
                && entry.manifest_root_bytes == root_bytes
                && entry.selected.envelope.manifest.generation == filename_generation
                && entry.selected.generation_hash == filename_digest
            {
                let selected = Arc::clone(&entry.selected);
                let item = cache.remove(pos);
                cache.push(item);
                return Ok(Some(selected));
            }
            Some(entry.catalog_pages.clone())
        } else {
            None
        }
    };

    let mut envelope: ManifestEnvelope = serde_json::from_slice(&root_bytes)
        .map_err(|error| FlatStoreError::Corrupt(format!("invalid manifest JSON: {error}")))?;
    let loaded_pages = if envelope.manifest.schema_version == MANIFEST_SCHEMA_VERSION {
        let manifest_root = path
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| FlatStoreError::Corrupt("manifest has no store root".to_owned()))?;
        load_catalog_pages_with_cache(manifest_root, &mut envelope, prior_pages.as_ref())?
    } else {
        HashMap::new()
    };
    validate_manifest(&envelope, filename_generation, &filename_digest)?;
    if &envelope.manifest.model != expected_contract {
        return Err(FlatStoreError::Incompatible(
            "manifest model/tokenizer/pooling/dimension/normalization contract changed".to_owned(),
        ));
    }

    let selected = Arc::new(SelectedManifest {
        envelope,
        generation_hash: filename_digest,
        path: path.clone(),
    });
    let mut cache = FLAT_STORE_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let prior_segments = if let Some(pos) = cache.iter().position(|entry| {
        entry_matches_root(entry, root, &canonical) && entry.contract == *expected_contract
    }) {
        cache.remove(pos).active_segments
    } else {
        HashMap::new()
    };
    if cache.len() >= MAX_CACHED_STORES {
        cache.remove(0);
    }
    cache.push(CachedStoreEntry {
        raw_root: root.to_path_buf(),
        canonical_root: canonical,
        contract: expected_contract.clone(),
        manifest_path: path,
        manifest_root_bytes: root_bytes,
        selected: Arc::clone(&selected),
        catalog_pages: loaded_pages,
        receipts_summary: None,
        pinned: None,
        active_segments: prior_segments,
    });
    Ok(Some(selected))
}

fn summarize_manifest_receipts(
    manifest: &Manifest,
) -> FlatResult<Option<FlatSourceReceiptsSummary>> {
    let states = manifest_source_states(manifest);
    let mut digest = Sha256::new();
    digest.update(RECEIPT_SET_DOMAIN);
    let mut projected_documents = 0_u64;
    let mut semantic_documents = 0_u64;
    let mut filtered_documents = 0_u64;
    let mut receipt_count = 0_u64;
    for state in &states {
        let Some(receipt) = state.receipt.as_ref() else {
            return Ok(None);
        };
        digest.update(serde_json::to_vec(receipt)?);
        digest.update([0]);
        receipt_count = receipt_count.checked_add(1).ok_or_else(|| {
            FlatStoreError::Corrupt("semantic source receipt count overflowed".to_owned())
        })?;
        projected_documents = projected_documents
            .checked_add(receipt.owned_event_count)
            .ok_or_else(|| {
                FlatStoreError::Corrupt("semantic source receipt count overflowed".to_owned())
            })?;
        semantic_documents = semantic_documents
            .checked_add(receipt.semantic_eligible_documents)
            .ok_or_else(|| {
                FlatStoreError::Corrupt("semantic source candidate count overflowed".to_owned())
            })?;
        filtered_documents = filtered_documents
            .checked_add(receipt.filtered_event_count)
            .ok_or_else(|| {
                FlatStoreError::Corrupt("semantic filtered receipt count overflowed".to_owned())
            })?;
    }
    Ok(Some(FlatSourceReceiptsSummary {
        receipt_count,
        receipts_hash: encode_hex(&digest.finalize()),
        semantic_documents,
        projected_documents,
        filtered_documents,
    }))
}

fn cached_receipts_summary(
    root: &Path,
    selected: &SelectedManifest,
) -> FlatResult<Option<FlatSourceReceiptsSummary>> {
    let canonical = cache_root_key(root);
    let contract = &selected.envelope.manifest.model;
    {
        let cache = FLAT_STORE_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = cache.iter().find(|entry| {
            entry_matches_root(entry, root, &canonical)
                && entry.contract == *contract
                && entry.selected.envelope.manifest.generation
                    == selected.envelope.manifest.generation
                && entry.selected.generation_hash == selected.generation_hash
        }) {
            if let Some(summary) = &entry.receipts_summary {
                return Ok(summary.clone());
            }
        }
    }
    let summary = summarize_manifest_receipts(&selected.envelope.manifest)?;
    let mut cache = FLAT_STORE_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = cache.iter_mut().find(|entry| {
        entry_matches_root(entry, root, &canonical)
            && entry.contract == *contract
            && entry.selected.envelope.manifest.generation == selected.envelope.manifest.generation
            && entry.selected.generation_hash == selected.generation_hash
    }) {
        entry.receipts_summary = Some(summary.clone());
    }
    Ok(summary)
}

pub(super) fn load_pinned_cached(
    root: &Path,
    selected: &SelectedManifest,
) -> FlatResult<(PinnedFlatGeneration, bool)> {
    let canonical = cache_root_key(root);
    let contract = &selected.envelope.manifest.model;
    let prior_segments = {
        let mut cache = FLAT_STORE_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = cache.iter().position(|entry| {
            entry_matches_root(entry, root, &canonical) && entry.contract == *contract
        }) {
            if let Some(pinned) = cache[pos].pinned.as_ref().filter(|pinned| {
                pinned.generation() == selected.envelope.manifest.generation
                    && pinned.generation_hash() == selected.generation_hash
            }) {
                let pinned = pinned.clone();
                let item = cache.remove(pos);
                cache.push(item);
                return Ok((pinned, true));
            }
            cache[pos].active_segments.clone()
        } else {
            HashMap::new()
        }
    };

    let (pinned, new_active_segments) =
        pinned::load_pinned_generation_with_cache(root, selected, &prior_segments)?;

    let mut cache = FLAT_STORE_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(pos) = cache.iter().position(|entry| {
        entry_matches_root(entry, root, &canonical) && entry.contract == *contract
    }) {
        let entry = &mut cache[pos];
        if entry.selected.envelope.manifest.generation == selected.envelope.manifest.generation
            && entry.selected.generation_hash == selected.generation_hash
        {
            entry.pinned = Some(pinned.clone());
            entry.active_segments = new_active_segments;
        }
    }
    Ok((pinned, false))
}

pub(crate) struct FlatSourceProjectionSnapshot {
    pub(crate) receipts_summary: Option<FlatSourceReceiptsSummary>,
    pub(crate) stats: FlatActiveStats,
    selected: Arc<SelectedManifest>,
}

impl FlatSegmentStore {
    pub(crate) fn source_projection_snapshot(
        &self,
    ) -> FlatResult<Option<FlatSourceProjectionSnapshot>> {
        let generation = self.source_generation.lock().map_err(|_| {
            FlatStoreError::Corrupt("flat source generation lock is poisoned".to_owned())
        })?;
        if let Some(generation) = generation.as_ref() {
            return generation
                .selected
                .as_ref()
                .map(|selected| {
                    let selected = Arc::new(selected.clone());
                    let receipts_summary =
                        summarize_manifest_receipts(&selected.envelope.manifest)?;
                    Ok(FlatSourceProjectionSnapshot {
                        receipts_summary,
                        stats: manifest_stats(&selected),
                        selected,
                    })
                })
                .transpose();
        }
        drop(generation);
        let _guard = self.lock_shared()?;
        let Some(selected) = select_manifest_cached(&self.root, &self.contract)? else {
            self.clear_pinned()?;
            return Ok(None);
        };
        let receipts_summary = cached_receipts_summary(&self.root, &selected)?;
        Ok(Some(FlatSourceProjectionSnapshot {
            receipts_summary,
            stats: manifest_stats(&selected),
            selected,
        }))
    }

    pub(crate) fn pin_snapshot(
        &self,
        snapshot: &FlatSourceProjectionSnapshot,
    ) -> FlatResult<PinnedFlatGeneration> {
        let generation = self.source_generation.lock().map_err(|_| {
            FlatStoreError::Corrupt("flat source generation lock is poisoned".to_owned())
        })?;
        if generation.is_some() {
            return self.load_pinned(&snapshot.selected);
        }
        drop(generation);
        let _guard = self.lock_shared()?;
        self.load_pinned(&snapshot.selected)
    }

    pub(super) fn load_pinned(
        &self,
        selected: &SelectedManifest,
    ) -> FlatResult<PinnedFlatGeneration> {
        {
            let guard = self.pinned.lock().map_err(|_| {
                FlatStoreError::Corrupt("flat pinned generation cache lock is poisoned".to_owned())
            })?;
            if let Some(pinned) = guard.as_ref().filter(|pinned| {
                pinned.generation() == selected.envelope.manifest.generation
                    && pinned.generation_hash() == selected.generation_hash
            }) {
                return Ok(pinned.clone());
            }
        }
        let (pinned, cache_hit) = load_pinned_cached(&self.root, selected)?;
        #[cfg(test)]
        if !cache_hit {
            self.active_generation_load_count
                .fetch_add(1, Ordering::Relaxed);
        }
        let _ = cache_hit;
        let mut guard = self.pinned.lock().map_err(|_| {
            FlatStoreError::Corrupt("flat pinned generation cache lock is poisoned".to_owned())
        })?;
        *guard = Some(pinned.clone());
        Ok(pinned)
    }

    pub(super) fn clear_pinned(&self) -> FlatResult<()> {
        invalidate_pinned_for_write(&self.root);
        let mut guard = self.pinned.lock().map_err(|_| {
            FlatStoreError::Corrupt("flat pinned generation cache lock is poisoned".to_owned())
        })?;
        *guard = None;
        Ok(())
    }
}
