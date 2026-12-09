#![allow(clippy::unwrap_used, clippy::expect_used, non_snake_case)]
//! Story 6.1.2: a stalled or idle worker cannot strand an event (the 50 ms flush), and a stalled sink does not
//! reorder a parent behind its children by more than the flush bound.

mod stream_common;

use dunnage_scan::index::{CollectRequest, DirEvent, StreamRequest, NO_PARENT};
use dunnage_scan::walker::WalkerBackend;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use stream_common::{FakeFs, ROOT};

// The walker flushes batches older than 50 ms on a 25 ms tick, so about 75 ms nominal. macOS runners were seen at
// 113-195 ms; a stranded event takes the 2 s the lister blocks, so 250 ms still separates the two.
const BOUND: Duration = Duration::from_millis(250);

fn request(roots: &[PathBuf], threads: usize) -> StreamRequest<'_> {
    StreamRequest::new(
        CollectRequest {
            roots,
            cross_fs: false,
            deadline: None,
            threads,
        },
        Arc::new(AtomicBool::new(false)),
    )
}

#[test]
fn parent_event_should_reach_the_sink_within_250ms_When_its_worker_blocks_2s_in_the_lister() {
    // One scheduling stall on a loaded shared runner can add 100 ms to a single sample; the bound must hold
    // in at least one of three, while a stranded event (2 s) fails all three.
    let mut late = Vec::new();
    for _ in 0..3 {
        late.push(parent_event_lateness());
        if late.last().is_some_and(|l| *l < BOUND) {
            return;
        }
    }
    panic!("the parent event waited {late:?} while its worker was stalled");
}

fn parent_event_lateness() -> Duration {
    let mut fake = FakeFs::new(2, 1);
    fake.delay = Box::new(|n| {
        if n == 1 {
            Duration::from_secs(2)
        } else {
            Duration::ZERO
        }
    });
    let created = Arc::new(Mutex::new(None::<Instant>));
    let c2 = Arc::clone(&created);
    fake.on_finish = Box::new(move |id, _| {
        if id == 0 {
            *c2.lock().unwrap() = Some(Instant::now());
        }
    });
    let arrived = Mutex::new(None::<Instant>);
    let sink = |events: Vec<DirEvent>| {
        if events.iter().any(|e| e.id() == 0) {
            arrived.lock().unwrap().get_or_insert_with(Instant::now);
        }
    };
    let roots = vec![PathBuf::from(ROOT)];
    WalkerBackend::default()
        .stream(&request(&roots, 2), &sink, &fake)
        .unwrap();
    let created = created.lock().unwrap().unwrap();
    let arrived_at = arrived.lock().unwrap().unwrap();
    arrived_at.duration_since(created)
}

#[test]
fn every_parent_event_should_precede_its_first_child_or_arrive_within_250ms_When_1000000_children_and_a_stalled_sink(
) {
    const KIDS: u64 = 1_000_000;
    let mut fake = FakeFs::new(KIDS + 1, KIDS);
    let created: Arc<Vec<AtomicU64>> = Arc::new((0..=KIDS).map(|_| AtomicU64::new(0)).collect());
    let epoch = Instant::now();
    let c2 = Arc::clone(&created);
    fake.on_finish = Box::new(move |id, _| {
        c2[id as usize].store(epoch.elapsed().as_nanos() as u64 + 1, Ordering::Relaxed);
    });
    let arrival: Vec<AtomicU64> = (0..=KIDS).map(|_| AtomicU64::new(0)).collect();
    let parents: Vec<AtomicU64> = (0..=KIDS).map(|_| AtomicU64::new(NO_PARENT)).collect();
    let sink = |events: Vec<DirEvent>| {
        std::thread::sleep(Duration::from_millis(10));
        let now = epoch.elapsed().as_nanos() as u64 + 1;
        for e in &events {
            arrival[e.id() as usize].store(now, Ordering::Relaxed);
            parents[e.id() as usize].store(e.parent(), Ordering::Relaxed);
        }
    };
    let roots = vec![PathBuf::from(ROOT)];
    WalkerBackend::default()
        .stream(&request(&roots, 8), &sink, &fake)
        .unwrap();
    let load = |v: &Vec<AtomicU64>, i: usize| v[i].load(Ordering::Relaxed);
    assert!(
        (0..=KIDS as usize).all(|i| load(&arrival, i) != 0),
        "every id has an arrival"
    );
    let first_child = (1..=KIDS as usize)
        .map(|i| load(&arrival, i))
        .min()
        .unwrap();
    let root_arrival = load(&arrival, 0);
    let root_wait = root_arrival.saturating_sub(load(&created, 0));
    assert!(
        root_arrival <= first_child || root_wait <= u64::try_from(BOUND.as_nanos()).unwrap(),
        "the parent arrived {root_wait} ns after it was created and after its first child"
    );
    assert!(
        (1..=KIDS as usize).all(|i| load(&parents, i) == 0),
        "every child names the root"
    );
}
