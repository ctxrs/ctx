use super::*;

pub(super) type CachedSegmentKey = (u64, String, String, [u8; 32]);

#[derive(Debug, Clone, Copy)]
pub(crate) struct FlatEventChunkRange {
    pub(crate) segment_index: usize,
    pub(crate) chunk_start: usize,
    pub(crate) chunk_len: usize,
}

#[derive(Clone)]
pub struct PinnedFlatGeneration {
    inner: Arc<PinnedGenerationInner>,
}

struct PinnedGenerationInner {
    generation: u64,
    generation_hash: String,
    contract: FlatModelContract,
    scan_segments: Vec<PinnedScanSegment>,
    non_empty_segments: Vec<usize>,
    event_locations: HashMap<Uuid, FlatEventChunkRange>,
    #[cfg(test)]
    active_events: Arc<Vec<FlatActiveEvent>>,
    stats: FlatActiveStats,
}

impl PinnedFlatGeneration {
    pub fn generation(&self) -> u64 {
        self.inner.generation
    }

    pub fn generation_hash(&self) -> &str {
        &self.inner.generation_hash
    }

    pub(crate) fn model_contract(&self) -> &FlatModelContract {
        &self.inner.contract
    }

    pub(crate) fn scan_segments(&self) -> &[PinnedScanSegment] {
        &self.inner.scan_segments
    }

    pub(crate) fn non_empty_scan_segments(
        &self,
    ) -> impl Iterator<Item = (usize, &PinnedScanSegment)> {
        self.inner
            .non_empty_segments
            .iter()
            .map(|&index| (index, &self.inner.scan_segments[index]))
    }

    pub(crate) fn event_chunk_range(&self, event_id: Uuid) -> Option<FlatEventChunkRange> {
        self.inner.event_locations.get(&event_id).copied()
    }

    #[cfg(test)]
    pub(crate) fn active_events(&self) -> &[FlatActiveEvent] {
        &self.inner.active_events
    }

    pub(crate) fn stats(&self) -> &FlatActiveStats {
        &self.inner.stats
    }

    pub fn active_event_count(&self) -> usize {
        self.inner.stats.active_events
    }

    pub fn active_chunk_count(&self) -> usize {
        self.inner.stats.active_chunks
    }

    pub fn active_vector_bytes(&self) -> u64 {
        self.inner.stats.active_vector_bytes
    }
}

#[derive(Clone)]
pub(crate) struct PinnedScanSegment {
    inner: Arc<PinnedScanSegmentInner>,
}

struct PinnedScanSegmentInner {
    dimensions: usize,
    stride_bytes: usize,
    vectors: Option<Mmap>,
    scoring_chunks: Vec<FlatScoringChunk>,
}

#[derive(Debug, Clone, Copy)]
struct FlatScoringChunk {
    ordinal: usize,
    event_id: Uuid,
    seq: u64,
    source_text_hash: FlatSourceHash,
    chunk_index: u32,
    start_char: u32,
    end_char: u32,
}

impl PinnedScanSegment {
    fn empty(dimensions: usize) -> Self {
        Self {
            inner: Arc::new(PinnedScanSegmentInner {
                dimensions,
                stride_bytes: 0,
                vectors: None,
                scoring_chunks: Vec::new(),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn active_chunk_count(&self) -> usize {
        self.inner.scoring_chunks.len()
    }

    #[cfg(test)]
    pub(crate) fn chunks(&self) -> FlatScanChunkIter<'_> {
        FlatScanChunkIter {
            segment: self,
            chunks: self.inner.scoring_chunks.iter(),
        }
    }

    /// Iterate the fixed-width active metadata needed by exact scoring.
    ///
    /// Generation pinning builds this compact projection while validating
    /// metadata, so steady queries neither decode full metadata records nor
    /// test the active bitmap for every stored ordinal.
    pub(crate) fn scoring_chunks(&self) -> FlatScoringChunkIter<'_> {
        FlatScoringChunkIter {
            segment: self,
            chunks: self.inner.scoring_chunks.iter(),
        }
    }

    pub(crate) fn scoring_chunks_slice(
        &self,
        start: usize,
        len: usize,
    ) -> FlatScoringChunkIter<'_> {
        FlatScoringChunkIter {
            segment: self,
            chunks: self.inner.scoring_chunks[start..start + len].iter(),
        }
    }

    pub(crate) fn chunk_at(&self, ordinal: usize) -> Option<FlatScanChunkRef<'_>> {
        let index = self
            .inner
            .scoring_chunks
            .binary_search_by_key(&ordinal, |chunk| chunk.ordinal)
            .ok()?;
        Some(self.chunk_ref(&self.inner.scoring_chunks[index]))
    }

    fn vector(&self, ordinal: usize) -> &[f32] {
        let vectors = self
            .inner
            .vectors
            .as_ref()
            .expect("active scoring chunk must reference a mapped vector segment");
        let start = HEADER_BYTES + ordinal * self.inner.stride_bytes;
        let pointer = vectors[start..].as_ptr().cast::<f32>();
        // The format fixes the payload at a page-aligned offset and every row
        // at a 64-byte stride. Opening rejects non-little-endian targets and
        // validates the complete mapped byte range before this slice is built.
        unsafe { std::slice::from_raw_parts(pointer, self.inner.dimensions) }
    }

    fn chunk_ref(&self, chunk: &FlatScoringChunk) -> FlatScanChunkRef<'_> {
        FlatScanChunkRef {
            event_id: chunk.event_id,
            seq: chunk.seq,
            source_text_hash: chunk.source_text_hash,
            chunk_index: chunk.chunk_index,
            start_char: chunk.start_char,
            end_char: chunk.end_char,
            vector: self.vector(chunk.ordinal),
        }
    }
}

pub(crate) struct FlatScoringChunkIter<'a> {
    segment: &'a PinnedScanSegment,
    chunks: std::slice::Iter<'a, FlatScoringChunk>,
}

impl<'a> Iterator for FlatScoringChunkIter<'a> {
    type Item = FlatScoringChunkRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let chunk = self.chunks.next()?;
        Some(FlatScoringChunkRef {
            ordinal: chunk.ordinal,
            event_id: chunk.event_id,
            chunk_index: chunk.chunk_index,
            vector: self.segment.vector(chunk.ordinal),
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.chunks.size_hint()
    }
}

impl ExactSizeIterator for FlatScoringChunkIter<'_> {}

pub(crate) struct FlatScoringChunkRef<'a> {
    pub(crate) ordinal: usize,
    pub(crate) event_id: Uuid,
    pub(crate) chunk_index: u32,
    pub(crate) vector: &'a [f32],
}

#[cfg(test)]
pub(crate) struct FlatScanChunkIter<'a> {
    segment: &'a PinnedScanSegment,
    chunks: std::slice::Iter<'a, FlatScoringChunk>,
}

#[cfg(test)]
impl<'a> Iterator for FlatScanChunkIter<'a> {
    type Item = FlatScanChunkRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        self.chunks
            .next()
            .map(|chunk| self.segment.chunk_ref(chunk))
    }
}

pub(crate) struct FlatScanChunkRef<'a> {
    pub(crate) event_id: Uuid,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) seq: u64,
    pub(crate) source_text_hash: FlatSourceHash,
    pub(crate) chunk_index: u32,
    pub(crate) start_char: u32,
    pub(crate) end_char: u32,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) vector: &'a [f32],
}

pub(super) fn load_pinned_generation_with_cache(
    root: &Path,
    selected: &SelectedManifest,
    prior_segments: &HashMap<CachedSegmentKey, PinnedScanSegment>,
) -> FlatResult<(
    PinnedFlatGeneration,
    HashMap<CachedSegmentKey, PinnedScanSegment>,
)> {
    let manifest = &selected.envelope.manifest;
    let dimensions = usize_from_u32(manifest.model.dimensions, "dimensions")?;
    let (active_events, _) = load_active_events(root, &manifest.model, manifest, None)?;

    let mut stored_chunks = 0_u64;
    let mut stored_vector_bytes = 0_u64;
    for descriptor in &manifest.segments {
        stored_chunks = stored_chunks
            .checked_add(descriptor.vector_count)
            .ok_or_else(|| FlatStoreError::Corrupt("stored chunk count overflow".to_owned()))?;
        stored_vector_bytes = stored_vector_bytes
            .checked_add(
                descriptor
                    .vector_count
                    .checked_mul(u64::from(manifest.model.dimensions))
                    .and_then(|value| value.checked_mul(4))
                    .ok_or_else(|| {
                        FlatStoreError::Corrupt("stored vector byte count overflow".to_owned())
                    })?,
            )
            .ok_or_else(|| FlatStoreError::Corrupt("stored vector bytes overflow".to_owned()))?;
    }

    let mut events_by_generation = HashMap::<u64, Vec<&FlatActiveEvent>>::new();
    for event in active_events.iter() {
        events_by_generation
            .entry(event.vector_generation)
            .or_default()
            .push(event);
    }
    for events in events_by_generation.values_mut() {
        events.sort_by_key(|event| (event.first_vector_ordinal, event.event_id));
        let mut previous_end = 0_u64;
        for event in events.iter() {
            if event.first_vector_ordinal < previous_end {
                return Err(FlatStoreError::Corrupt(format!(
                    "active event {} overlaps another active event's vector range",
                    event.event_id
                )));
            }
            previous_end = event
                .first_vector_ordinal
                .checked_add(u64::from(event.chunk_count))
                .ok_or_else(|| FlatStoreError::Corrupt("event vector range overflow".to_owned()))?;
        }
    }

    let mut scan_segments = Vec::with_capacity(manifest.segments.len());
    let mut new_active_segments = HashMap::with_capacity(events_by_generation.len());
    let mut uncached_jobs = Vec::new();
    for (segment_index, descriptor) in manifest.segments.iter().enumerate() {
        let Some(segment_events) = events_by_generation.get(&descriptor.generation) else {
            scan_segments.push(PinnedScanSegment::empty(dimensions));
            continue;
        };
        let fingerprint = active_segment_events_fingerprint(segment_events);
        let key: CachedSegmentKey = (
            descriptor.generation,
            descriptor.vectors.payload_sha256.clone(),
            descriptor.metadata.payload_sha256.clone(),
            fingerprint,
        );
        if let Some(cached) = prior_segments.get(&key) {
            scan_segments.push(cached.clone());
            new_active_segments.insert(key, cached.clone());
        } else {
            scan_segments.push(PinnedScanSegment::empty(dimensions));
            uncached_jobs.push((segment_index, key, descriptor, segment_events.as_slice()));
        }
    }

    let loaded_uncached =
        load_uncached_active_segments(root, &manifest.model, dimensions, &uncached_jobs)?;
    for ((segment_index, key, _, _), segment) in uncached_jobs.into_iter().zip(loaded_uncached) {
        new_active_segments.insert(key, segment.clone());
        scan_segments[segment_index] = segment;
    }

    let mut non_empty_segments = Vec::with_capacity(new_active_segments.len());
    let mut event_locations = HashMap::with_capacity(active_events.len());
    let mut active_chunks = 0_usize;
    for (segment_index, segment) in scan_segments.iter().enumerate() {
        let chunks = &segment.inner.scoring_chunks;
        if chunks.is_empty() {
            continue;
        }
        non_empty_segments.push(segment_index);
        active_chunks = active_chunks
            .checked_add(chunks.len())
            .ok_or_else(|| FlatStoreError::Corrupt("active chunk count overflow".to_owned()))?;
        let mut cursor = 0_usize;
        while cursor < chunks.len() {
            let event_id = chunks[cursor].event_id;
            let start = cursor;
            cursor += 1;
            while cursor < chunks.len() && chunks[cursor].event_id == event_id {
                cursor += 1;
            }
            if event_locations
                .insert(
                    event_id,
                    FlatEventChunkRange {
                        segment_index,
                        chunk_start: start,
                        chunk_len: cursor - start,
                    },
                )
                .is_some()
            {
                return Err(FlatStoreError::Corrupt(format!(
                    "active event {event_id} appears across multiple scoring ranges"
                )));
            }
        }
    }

    let active_vector_bytes = u64::try_from(active_chunks)
        .ok()
        .and_then(|count| count.checked_mul(u64::from(manifest.model.dimensions)))
        .and_then(|count| count.checked_mul(4))
        .ok_or_else(|| FlatStoreError::Corrupt("active vector byte count overflow".to_owned()))?;
    if u64::try_from(active_events.len()).ok() != Some(manifest.active_events)
        || u64::try_from(active_chunks).ok() != Some(manifest.active_chunks)
        || event_locations.len() != active_events.len()
    {
        return Err(FlatStoreError::Corrupt(
            "manifest active counts disagree with flat event authority".to_owned(),
        ));
    }
    let stats = FlatActiveStats {
        generation: manifest.generation,
        generation_hash: Some(selected.generation_hash.clone()),
        segment_count: manifest.segments.len(),
        active_events: active_events.len(),
        active_chunks,
        active_vector_bytes,
        stored_chunks,
        stored_vector_bytes,
        deleted_events: 0,
    };
    let pinned = PinnedFlatGeneration {
        inner: Arc::new(PinnedGenerationInner {
            generation: manifest.generation,
            generation_hash: selected.generation_hash.clone(),
            contract: manifest.model.clone(),
            scan_segments,
            non_empty_segments,
            event_locations,
            #[cfg(test)]
            active_events,
            stats,
        }),
    };
    Ok((pinned, new_active_segments))
}

fn active_segment_events_fingerprint(events: &[&FlatActiveEvent]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for event in events {
        hasher.update(event.event_id.as_bytes());
        hasher.update(event.seq.to_le_bytes());
        hasher.update(event.first_vector_ordinal.to_le_bytes());
        hasher.update(event.chunk_count.to_le_bytes());
        hasher.update(event.source_text_hash.as_bytes());
    }
    hasher.finalize().into()
}

fn load_uncached_active_segments(
    root: &Path,
    contract: &FlatModelContract,
    dimensions: usize,
    jobs: &[(
        usize,
        CachedSegmentKey,
        &SegmentDescriptor,
        &[&FlatActiveEvent],
    )],
) -> FlatResult<Vec<PinnedScanSegment>> {
    let workers = parallel_segment_workers(jobs.len(), 16);
    if workers <= 1 {
        return jobs
            .iter()
            .map(|(_, _, descriptor, events)| {
                load_active_scan_segment(root, contract, dimensions, descriptor, events)
            })
            .collect();
    }
    let chunk_size = jobs.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let handles = jobs
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|(_, _, descriptor, events)| {
                            load_active_scan_segment(root, contract, dimensions, descriptor, events)
                        })
                        .collect::<FlatResult<Vec<_>>>()
                })
            })
            .collect::<Vec<_>>();
        let mut combined = Vec::with_capacity(jobs.len());
        for handle in handles {
            let part = handle.join().map_err(|_| {
                FlatStoreError::Corrupt("flat active segment loader panicked".to_owned())
            })??;
            combined.extend(part);
        }
        Ok(combined)
    })
}

fn load_active_scan_segment(
    root: &Path,
    contract: &FlatModelContract,
    dimensions: usize,
    descriptor: &SegmentDescriptor,
    events: &[&FlatActiveEvent],
) -> FlatResult<PinnedScanSegment> {
    let vectors = map_artifact(
        root,
        descriptor,
        &descriptor.vectors,
        ArtifactRole::Vectors,
        contract,
    )?;
    let metadata = map_artifact(
        root,
        descriptor,
        &descriptor.metadata,
        ArtifactRole::Metadata,
        contract,
    )?;
    let vector_header = decode_header(&vectors)?;
    let stride_bytes = usize_from_u32(vector_header.record_bytes, "vector stride")?;
    let vector_bytes = dimensions
        .checked_mul(4)
        .ok_or_else(|| FlatStoreError::Corrupt("vector byte length overflow".to_owned()))?;
    let vector_count = usize_from_u64(descriptor.vector_count, "vector count")?;
    let total_chunks = events.iter().try_fold(0_usize, |total, event| {
        total
            .checked_add(usize_from_u32(event.chunk_count, "chunk count")?)
            .ok_or_else(|| FlatStoreError::Corrupt("active chunk count overflow".to_owned()))
    })?;
    let mut scoring_chunks = Vec::with_capacity(total_chunks);
    for event in events {
        let mut previous_chunk_index = None::<u32>;
        for offset in 0..u64::from(event.chunk_count) {
            let ordinal_u64 = event
                .first_vector_ordinal
                .checked_add(offset)
                .ok_or_else(|| FlatStoreError::Corrupt("event vector range overflow".to_owned()))?;
            let ordinal = usize_from_u64(ordinal_u64, "vector ordinal")?;
            if ordinal >= vector_count {
                return Err(FlatStoreError::Corrupt(format!(
                    "active event {} vector ordinal exceeds segment vector count",
                    event.event_id
                )));
            }
            validate_vector_row(&vectors, ordinal, vector_bytes, stride_bytes)?;
            let meta_start = HEADER_BYTES + ordinal * METADATA_RECORD_BYTES;
            let meta_record = metadata
                .get(meta_start..meta_start + METADATA_RECORD_BYTES)
                .ok_or_else(|| {
                    FlatStoreError::Corrupt("metadata payload is shorter than declared".to_owned())
                })?;
            let chunk_meta = decode_metadata_record_checked(meta_record)?;
            if chunk_meta.start_char > chunk_meta.end_char {
                return Err(FlatStoreError::Corrupt(format!(
                    "segment generation {} has an inverted character range",
                    descriptor.generation
                )));
            }
            if chunk_meta.event_id != event.event_id
                || chunk_meta.source_text_hash != event.source_text_hash
            {
                return Err(FlatStoreError::Corrupt(format!(
                    "active event {} source hash disagrees with vector metadata",
                    event.event_id
                )));
            }
            if previous_chunk_index.is_some_and(|prev| prev >= chunk_meta.chunk_index) {
                return Err(FlatStoreError::Corrupt(format!(
                    "segment generation {} repeats or reorders an event chunk",
                    descriptor.generation
                )));
            }
            previous_chunk_index = Some(chunk_meta.chunk_index);
            scoring_chunks.push(FlatScoringChunk {
                ordinal,
                event_id: chunk_meta.event_id,
                seq: event.seq,
                source_text_hash: event.source_text_hash,
                chunk_index: chunk_meta.chunk_index,
                start_char: chunk_meta.start_char,
                end_char: chunk_meta.end_char,
            });
        }
    }
    drop(metadata);
    Ok(PinnedScanSegment {
        inner: Arc::new(PinnedScanSegmentInner {
            dimensions,
            stride_bytes,
            vectors: Some(vectors),
            scoring_chunks,
        }),
    })
}
