//! Capture exports only sources whose committed content changed, and an
//! unreachable server never turns every tick into a full re-export.

use super::*;

fn exported() -> Vec<BTreeSet<String>> {
    capture::EXPORTED.with(|e| std::mem::take(&mut *e.borrow_mut()))
}

fn token(record: &CoreRecord) -> String {
    capture::hex(&record.source.identity().digest())
}

fn two_source_policy(a: &CoreRecord, b: &CoreRecord) -> SharingPolicy {
    let mut policy = policy(token(a));
    let mut second = policy.sources[0].clone();
    second.source_id = Some(token(b));
    policy.sources.push(second);
    policy
}

struct Fixture {
    _temp: tempfile::TempDir,
    data: std::path::PathBuf,
    store: SharingStore,
    collector: Collector,
    remote: Arc<Mutex<recovery::RemoteState>>,
    _server: Mock,
}

fn fixture(records: &[CoreRecord]) -> Fixture {
    let temp = tempdir().unwrap();
    let data = temp.path().join("data");
    commit_sources(&data, records, 1);
    let (server, remote) = recovery::accepting_remote();
    let store = SharingStore::new(data.join("sharing/team"));
    connect(&store, server.endpoint());
    let a = records
        .iter()
        .find(|r| r.source != records[records.len() - 1].source);
    let policy = match a {
        Some(a) => two_source_policy(a, &records[records.len() - 1]),
        None => policy(token(&records[0])),
    };
    store.set_policy(policy).unwrap();
    let collector = Collector::new(data.clone(), store.root().to_owned());
    exported();
    Fixture {
        _temp: temp,
        data,
        store,
        collector,
        remote,
        _server: server,
    }
}

fn drain(collector: &Collector) {
    for _ in 0..64 {
        match collector.tick() {
            TickOutcome::Progress => continue,
            TickOutcome::Idle => return,
            other => panic!("unexpected tick outcome {other:?}"),
        }
    }
    panic!("collector did not become idle");
}

#[test]
fn unchanged_sources_are_not_exported_again_when_another_source_changes() {
    let a1 = synthetic_record_in("source-a", "a-session", "a first");
    let b1 = synthetic_record_in("source-b", "b-session", "b first");
    let f = fixture(&[a1.clone(), b1.clone()]);
    drain(&f.collector);
    assert_eq!(
        exported(),
        vec![BTreeSet::from([token(&a1), token(&b1)])],
        "first capture exports every selected source once"
    );
    assert_eq!(f.store.status().unwrap().stored_sessions, 2);

    // Only source B changes in the next committed generation.
    let b2 = synthetic_record_in("source-b", "b-session", "b second");
    commit_sources(&f.data, &[b2], 2);
    drain(&f.collector);
    assert_eq!(exported(), vec![BTreeSet::from([token(&b1)])]);
    assert_eq!(f.store.status().unwrap().stored_sessions, 2);
    assert_eq!(f.store.status().unwrap().pending, 0);

    // A generation that changes nothing selected exports nothing.
    let c = synthetic_record_in("source-c", "c-session", "unselected");
    commit_sources(&f.data, &[c], 3);
    assert_eq!(f.collector.tick(), TickOutcome::Idle);
    assert!(exported().is_empty());
    let selection = f.store.status().unwrap().selection.unwrap();
    assert_eq!(selection.counts[&SelectionDecision::Selected], 2);
}

#[test]
fn unreachable_server_with_a_blocked_successor_does_not_re_export_every_tick() {
    let a1 = synthetic_record_in("source-a", "a-session", "a first");
    let b1 = synthetic_record_in("source-b", "b-session", "b first");
    let f = fixture(&[a1.clone(), b1.clone()]);
    f.remote.lock().unwrap().failure = Some(503);
    // Capture queues both, then the first upload attempt fails.
    assert_eq!(f.collector.tick(), TickOutcome::Progress);
    assert_eq!(exported().len(), 1);
    assert_eq!(f.collector.tick(), TickOutcome::Failed(Error::Unavailable));
    for path in f.store.pending_paths().unwrap() {
        let mut pending = recovery::read_pending(&path);
        pending.retry_at = u64::MAX; // Deterministic backoff.
        pending.save(&path).unwrap();
    }

    // A new revision of A is blocked behind A's unresolved first revision.
    let a2 = synthetic_record_in("source-a", "a-session", "a second");
    commit_sources(&f.data, &[a2], 2);
    assert_eq!(f.collector.tick(), TickOutcome::Idle);
    assert_eq!(exported(), vec![BTreeSet::from([token(&a1)])]);
    let stamp: serde_json::Value =
        private_file::read(&f.store.root().join("capture.json")).unwrap();
    assert_eq!(stamp["complete"], false);

    // Before the fix every tick re-exported every selected source here.
    for _ in 0..10 {
        assert_eq!(f.collector.tick(), TickOutcome::Idle);
    }
    assert!(exported().is_empty(), "blocked capture must not re-export");
    assert!(
        fs::read_dir(f.store.root()).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".capture-")),
        "no scratch export left behind"
    );

    // The server recovers: A's first revision is accepted, which unblocks A
    // only, and its successor is captured and published.
    f.remote.lock().unwrap().failure = None;
    for path in f.store.pending_paths().unwrap() {
        let mut pending = recovery::read_pending(&path);
        pending.retry_at = 0;
        pending.save(&path).unwrap();
    }
    drain(&f.collector);
    assert_eq!(exported(), vec![BTreeSet::from([token(&a1)])]);
    let status = f.store.status().unwrap();
    assert_eq!(status.pending, 0);
    assert_eq!(status.stored_sessions, 2);
    let receipts = &f.remote.lock().unwrap().receipts;
    let a_revisions: Vec<_> = receipts
        .values()
        .filter(|r| r.operation.expected_revision.is_some())
        .collect();
    assert_eq!(a_revisions.len(), 1, "A's successor revision was published");
}

#[test]
fn stamps_without_source_state_force_one_full_capture() {
    let a1 = synthetic_record_in("source-a", "a-session", "a first");
    let b1 = synthetic_record_in("source-b", "b-session", "b first");
    let f = fixture(&[a1.clone(), b1.clone()]);
    drain(&f.collector);
    exported();
    // A stamp written by an older client has no per-source state.
    let path = f.store.root().join("capture.json");
    let mut stamp: serde_json::Value = private_file::read(&path).unwrap();
    stamp.as_object_mut().unwrap().remove("sources");
    stamp["generation"] = "older".into();
    private_file::write(&path, &stamp).unwrap();
    assert_eq!(f.collector.tick(), TickOutcome::Idle);
    assert_eq!(exported(), vec![BTreeSet::from([token(&a1), token(&b1)])]);
    assert_eq!(f.store.status().unwrap().pending, 0);
    // And then nothing more for the same generation.
    assert_eq!(f.collector.tick(), TickOutcome::Idle);
    assert!(exported().is_empty());
}

#[test]
fn policy_change_recaptures_every_source() {
    let a1 = synthetic_record_in("source-a", "a-session", "a first");
    let b1 = synthetic_record_in("source-b", "b-session", "b first");
    let f = fixture(&[a1.clone(), b1.clone()]);
    drain(&f.collector);
    exported();
    let mut policy = f.store.settings().unwrap().unwrap().policy.unwrap();
    policy.revision += 1;
    f.store.set_policy(policy).unwrap();
    assert_eq!(f.collector.tick(), TickOutcome::Idle);
    assert_eq!(exported(), vec![BTreeSet::from([token(&a1), token(&b1)])]);
}

/// Deterministic xorshift so failures reproduce from the printed seed.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const SOURCES: [&str; 3] = ["source-a", "source-b", "source-c"];
const SESSIONS: [&str; 2] = ["s0", "s1"];

fn run_history(
    seed: u64,
    full: bool,
) -> (BTreeMap<String, String>, usize, BTreeMap<String, String>) {
    crate::collector::FORCE_FULL_CAPTURE.with(|f| f.set(full));
    let mut rng = Rng(seed);
    // Local truth: text of every (source, session) in the latest generation.
    let mut texts: BTreeMap<(usize, usize), String> = BTreeMap::new();
    for s in 0..SOURCES.len() {
        for k in 0..SESSIONS.len() {
            texts.insert((s, k), format!("{s}-{k}-v0"));
        }
    }
    let records = |texts: &BTreeMap<(usize, usize), String>, only: &[usize]| {
        texts
            .iter()
            .filter(|((s, _), _)| only.contains(s))
            .map(|((s, k), t)| synthetic_record_in(SOURCES[*s], SESSIONS[*k], t))
            .collect::<Vec<_>>()
    };
    let temp = tempdir().unwrap();
    let data = temp.path().join("data");
    commit_sources(&data, &records(&texts, &[0, 1, 2]), 1);
    let (server, remote) = recovery::accepting_remote();
    let store = SharingStore::new(data.join("sharing/team"));
    connect(&store, server.endpoint());
    let tokens: Vec<String> = SOURCES
        .iter()
        .map(|s| token(&synthetic_record_in(s, "s0", "x")))
        .collect();
    let mut policy = policy(tokens[0].clone());
    for t in &tokens[1..] {
        let mut more = policy.sources[0].clone();
        more.source_id = Some(t.clone());
        policy.sources.push(more);
    }
    store.set_policy(policy).unwrap();
    let collector = Collector::new(data.clone(), store.root().to_owned());
    exported();
    let mut exports = 0;
    let mut generation = 1u8;
    let pump = |n: usize, exports: &mut usize| {
        for _ in 0..n {
            for path in store.pending_paths().unwrap() {
                let mut pending = recovery::read_pending(&path);
                pending.retry_at = 0;
                pending.save(&path).unwrap();
            }
            let _ = collector.tick();
            *exports += exported().iter().map(BTreeSet::len).sum::<usize>();
        }
    };
    for _ in 0..8 {
        match rng.below(4) {
            0 => remote.lock().unwrap().failure = Some(503),
            1 => remote.lock().unwrap().failure = None,
            _ => {
                // Change 1..=2 sessions in 1..=2 sources, then commit only
                // the changed sources (the others are carried from base).
                let mut changed = BTreeSet::new();
                for _ in 0..=rng.below(2) {
                    let (s, k) = (rng.below(3) as usize, rng.below(2) as usize);
                    generation += 1;
                    texts.insert((s, k), format!("{s}-{k}-v{generation}"));
                    changed.insert(s);
                }
                let changed: Vec<usize> = changed.into_iter().collect();
                commit_sources(&data, &records(&texts, &changed), generation);
            }
        }
        pump(1 + rng.below(6) as usize, &mut exports);
    }
    // Recovery: the server comes back and everything drains.
    remote.lock().unwrap().failure = None;
    pump(80, &mut exports);
    assert_eq!(
        store.status().unwrap().pending,
        0,
        "seed {seed} full={full}: drained"
    );
    let mut published = BTreeMap::new();
    for receipt in remote.lock().unwrap().receipts.values() {
        let entry = published
            .entry(receipt.operation.publication.clone())
            .or_insert((0, String::new()));
        if receipt.sequence > entry.0 {
            *entry = (receipt.sequence, receipt.operation.revision.clone());
        }
    }
    let published = published.into_iter().map(|(p, (_, r))| (p, r)).collect();
    // Expected: the exact bytes of each session in the latest generation.
    let index = capture::open_index(&data).unwrap();
    let preview = temp.path().join("expected");
    let mut expected = BTreeMap::new();
    let settings = store.settings().unwrap().unwrap().policy.unwrap();
    capture::export_index_control(
        &index,
        &preview,
        settings.archive_identity.clone(),
        &settings.sources,
        None,
        &mut |member, scope| {
            expected.insert(scope.session_id.clone(), member.sha256.clone());
            Ok(())
        },
        &std::sync::atomic::AtomicBool::new(false),
    )
    .unwrap();
    exported();
    crate::collector::FORCE_FULL_CAPTURE.with(|f| f.set(false));
    (published, exports, expected)
}

#[test]
fn randomized_histories_publish_exactly_what_full_capture_publishes() {
    let seeds: u64 = std::env::var("CTX_SHARING_DIFF_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let (mut full_exports, mut incremental_exports) = (0, 0);
    for seed in 1..=seeds {
        let seed = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let (reference, full, expected) = run_history(seed, true);
        let (incremental, inc, _) = run_history(seed, false);
        assert_eq!(incremental, reference, "seed {seed}: same publications");
        let mut latest: Vec<_> = incremental.values().cloned().collect();
        let mut want: Vec<_> = expected.values().cloned().collect();
        latest.sort();
        want.sort();
        assert_eq!(
            latest, want,
            "seed {seed}: every session at its latest bytes"
        );
        assert!(
            inc <= full,
            "seed {seed}: incremental exported {inc} > full {full}"
        );
        full_exports += full;
        incremental_exports += inc;
    }
    eprintln!("source exports: full={full_exports} incremental={incremental_exports}");
    assert!(incremental_exports < full_exports);
}
