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

fn retain_manifest_segments(
    active_segments: &mut HashMap<CachedSegmentKey, PinnedScanSegment>,
    manifest: &Manifest,
) {
    if manifest.active_events == 0 || manifest.segments.is_empty() {
        active_segments.clear();
        return;
    }
    let referenced = manifest
        .segments
        .iter()
        .map(|descriptor| {
            (
                descriptor.generation,
                descriptor.vectors.payload_sha256.as_str(),
                descriptor.metadata.payload_sha256.as_str(),
            )
        })
        .collect::<HashSet<_>>();
    active_segments.retain(|(generation, vectors_sha, metadata_sha, _), _| {
        referenced.contains(&(*generation, vectors_sha.as_str(), metadata_sha.as_str()))
    });
}

fn verify_catalog_pages_metadata(root: &Path, manifest: &Manifest) -> FlatResult<()> {
    let segments_dir = segments_directory(root);
    for page in &manifest.catalog_pages {
        let path = segments_dir.join(page.file_name());
        let metadata = symlink_metadata_file(&path)?;
        if metadata.len() != page.file_bytes() {
            return Err(FlatStoreError::Corrupt(format!(
                "catalog page {} has {} bytes, manifest requires {}",
                page.file_name(),
                metadata.len(),
                page.file_bytes()
            )));
        }
    }
    Ok(())
}

fn verify_artifact_metadata(segments_dir: &Path, artifact: &ArtifactDescriptor) -> FlatResult<()> {
    let path = segments_dir.join(&artifact.file);
    let metadata = symlink_metadata_file(&path)?;
    if metadata.len() != artifact.file_bytes {
        return Err(FlatStoreError::Corrupt(format!(
            "{} has {} bytes, manifest requires {}",
            artifact.file,
            metadata.len(),
            artifact.file_bytes
        )));
    }
    Ok(())
}

fn verify_segment_artifacts_metadata(
    root: &Path,
    manifest: &Manifest,
    active_vector_generations: Option<&HashSet<u64>>,
) -> FlatResult<()> {
    if manifest.active_events == 0 {
        return Ok(());
    }
    let segments_dir = segments_directory(root);
    let mut artifacts = Vec::new();
    for segment in &manifest.segments {
        if segment.mutation_count > 0
            && segment.generation
                >= source_snapshot_generation(manifest, &segment.source_identity_digest)
        {
            artifacts.push(&segment.mutations);
        }
        if segment.vector_count > 0
            && active_vector_generations.is_none_or(|active| active.contains(&segment.generation))
        {
            artifacts.push(&segment.vectors);
            artifacts.push(&segment.metadata);
        }
    }
    let workers = parallel_segment_workers(artifacts.len(), 512);
    if workers <= 1 {
        for artifact in artifacts {
            verify_artifact_metadata(&segments_dir, artifact)?;
        }
        return Ok(());
    }
    let chunk_size = artifacts.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let handles = artifacts
            .chunks(chunk_size)
            .map(|chunk| {
                let segments_dir = segments_dir.as_path();
                scope.spawn(move || {
                    for artifact in chunk {
                        verify_artifact_metadata(segments_dir, artifact)?;
                    }
                    Ok(())
                })
            })
            .collect::<Vec<_>>();
        let mut first_error = None;
        for handle in handles {
            let result = handle.join().map_err(|_| {
                FlatStoreError::Corrupt("flat artifact metadata verifier panicked".to_owned())
            })?;
            if let Err(error) = result {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        if let Some(error) = first_error {
            Err(error)
        } else {
            Ok(())
        }
    })
}

fn cached_active_vector_generations(
    root: &Path,
    selected: &SelectedManifest,
) -> Option<HashSet<u64>> {
    let canonical = cache_root_key(root);
    let contract = &selected.envelope.manifest.model;
    let cache = FLAT_STORE_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = cache.iter().find(|entry| {
        entry_matches_root(entry, root, &canonical)
            && entry.contract == *contract
            && entry.selected.envelope.manifest.generation == selected.envelope.manifest.generation
            && entry.selected.generation_hash == selected.generation_hash
    })?;
    let pinned = entry.pinned.as_ref()?;
    if pinned.generation() != selected.envelope.manifest.generation
        || pinned.generation_hash() != selected.generation_hash
    {
        return None;
    }
    Some(
        entry
            .active_segments
            .keys()
            .map(|(generation, _, _, _)| *generation)
            .collect(),
    )
}

#[cfg(test)]
pub(super) fn cached_active_segment_count(root: &Path) -> usize {
    let canonical = cache_root_key(root);
    let cache = FLAT_STORE_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache
        .iter()
        .filter(|entry| entry_matches_root(entry, root, &canonical))
        .map(|entry| entry.active_segments.len())
        .sum()
}

pub(super) fn invalidate_pinned_for_write(root: &Path, retained_manifest: Option<&Manifest>) {
    #[cfg(windows)]
    {
        let _ = retained_manifest;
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
                match retained_manifest {
                    Some(manifest) => {
                        retain_manifest_segments(&mut entry.active_segments, manifest)
                    }
                    None => entry.active_segments.clear(),
                }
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

    let (cache_hit, prior_pages) = {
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
                (Some(selected), None)
            } else {
                (None, Some(entry.catalog_pages.clone()))
            }
        } else {
            (None, None)
        }
    };
    if let Some(selected) = cache_hit {
        if let Err(error) = verify_catalog_pages_metadata(root, &selected.envelope.manifest) {
            evict_store_cache(root);
            return Err(error);
        }
        return Ok(Some(selected));
    }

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
    let mut prior_segments = if let Some(pos) = cache.iter().position(|entry| {
        entry_matches_root(entry, root, &canonical) && entry.contract == *expected_contract
    }) {
        cache.remove(pos).active_segments
    } else {
        HashMap::new()
    };
    retain_manifest_segments(&mut prior_segments, &selected.envelope.manifest);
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
                    verify_catalog_pages_metadata(&self.root, &selected.envelope.manifest)?;
                    verify_segment_artifacts_metadata(
                        &self.root,
                        &selected.envelope.manifest,
                        None,
                    )?;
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
        let active_vector_generations = cached_active_vector_generations(&self.root, &selected);
        if let Err(error) = verify_segment_artifacts_metadata(
            &self.root,
            &selected.envelope.manifest,
            active_vector_generations.as_ref(),
        ) {
            self.clear_pinned()?;
            evict_store_cache(&self.root);
            return Err(error);
        }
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
        self.clear_pinned_for_manifest(None)
    }

    pub(super) fn clear_pinned_for_manifest(
        &self,
        retained_manifest: Option<&Manifest>,
    ) -> FlatResult<()> {
        invalidate_pinned_for_write(&self.root, retained_manifest);
        let mut guard = self.pinned.lock().map_err(|_| {
            FlatStoreError::Corrupt("flat pinned generation cache lock is poisoned".to_owned())
        })?;
        *guard = None;
        Ok(())
    }
}
