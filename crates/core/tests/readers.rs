//! Reading a capture beside the writer (ADR 0024): a view shows the store as it was when it was
//! taken, whatever the writer, the cache and other readers do meanwhile. After the writer dropped
//! or cut back what a view still has, reading that may fail, but never gives other data.

#![allow(clippy::cast_possible_truncation)]

mod common;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use logica_core::io::MemFile;
use logica_core::store::CaptureStore;
use logica_core::{Level, Sample};

const CHUNKS: u64 = 12;

/// A busy line, a sparse one, and one that is quiet for long.
fn models(seed: u64) -> Vec<Model> {
    let n = CHUNKS * C;
    let mut rng = Rng(seed);
    let mut sparse = Vec::new();
    random_edges(&mut rng, 0, n, C / 50, &mut sparse);
    vec![
        mixed_model(seed, 0, n, Level::Low),
        Model { initial: Level::High, edges: sparse },
        Model { initial: Level::Low, edges: vec![7, 5 * C + 1, 9 * C] },
    ]
}

/// Checks a stretch of `v` against the model. `lost`: samples before this one may be gone.
fn check(v: &CaptureStore, ms: &[Model], rng: &mut Rng, lost: Sample, what: &str) {
    let (first, n) = (v.first_sample(), v.sample_count());
    if n == first {
        return;
    }
    let slot = rng.below(ms.len() as u64) as usize;
    let a = first + rng.below(n - first);
    let b = (a + 1 + rng.below(C + C / 2)).min(n);
    let gone = a < lost;
    match v.edges_in(slot, a, b) {
        Ok(e) => assert!(e == ms[slot].edges_in(a, b), "{what}: edges of {slot} in {a}..{b}"),
        Err(e) => assert!(gone, "{what}: {e}"),
    }
    match v.level_at(slot, a) {
        Ok(l) => assert_eq!(l, ms[slot].level_at(a), "{what}: level of {slot} at {a}"),
        Err(e) => assert!(gone, "{what}: {e}"),
    }
    match v.transitions_in(slot, a, b) {
        Ok(t) => assert_eq!(t, ms[slot].transitions_in(a, b), "{what}: transitions of {slot} in {a}..{b}"),
        Err(e) => assert!(gone, "{what}: {e}"),
    }
}

/// Writer, readers, eviction, drops and the end in a random order, step by step: a seed that fails
/// fails again. `LOGICA_READERS_SEED` runs one seed.
#[test]
fn views_keep_their_answers_in_any_order_of_events() {
    let one = std::env::var("LOGICA_READERS_SEED").ok().and_then(|s| s.parse().ok());
    for seed in one.map_or(1..7, |s: u64| s..s + 1) {
        let ms = models(seed);
        let mut rng = Rng(seed);
        let levels: Vec<Level> = ms.iter().map(|m| m.initial).collect();
        let mut s = CaptureStore::new(&levels, Arc::new(MemFile::new()), 16, 3 << 20);
        let mut views: Vec<CaptureStore> = Vec::new();
        let (mut lost, mut at) = (0, 0);
        while at < CHUNKS * C {
            let n = (1 + rng.below(C / 3)).min(CHUNKS * C - at);
            for (slot, m) in ms.iter().enumerate() {
                if rng.below(2) == 0 {
                    s.push_bits(slot, at, &m.bits(at, n), n).unwrap();
                } else {
                    s.push_edges(slot, &m.edges_in(at, at + n)).unwrap();
                    s.extend(slot, at + n).unwrap();
                }
                if rng.below(4) == 0 {
                    // with the channels at different lengths
                    views.push(s.reader());
                }
            }
            at += n;
            if rng.below(12) == 0 {
                lost = s.drop_before(at.saturating_sub(4 * C));
            }
            if views.len() > 8 {
                views.swap_remove(rng.below(8) as usize);
            }
            for v in &mut views {
                check(v, &ms, &mut rng, lost, &format!("seed {seed} at {at}"));
                if rng.below(20) == 0 {
                    v.drop_before(v.sample_count() / 2);
                }
            }
            check(&s, &ms, &mut rng, 0, &format!("seed {seed}, the writer at {at}"));
        }
        // one channel runs ahead and is cut back, as when a device fails
        let end = at - 1 - rng.below(2 * C);
        views.push(s.reader());
        s.finish_cut(end).unwrap();
        for v in &views {
            for _ in 0..10 {
                check(v, &ms, &mut rng, Sample::MAX, &format!("seed {seed}, cut to {end}"));
                check(&s, &ms, &mut rng, 0, &format!("seed {seed}, cut to {end}"));
            }
        }
        assert_eq!(s.sample_count(), end);
        assert!(s.write_failure().is_none() && s.cache_stats().evictions > 0);
    }
}

#[test]
fn readers_on_other_threads_see_a_growing_capture_right() {
    let ms = models(40);
    let levels: Vec<Level> = ms.iter().map(|m| m.initial).collect();
    let mut s = CaptureStore::new(&levels, Arc::new(MemFile::new()), 16, 3 << 20);
    let newest = Mutex::new(Arc::new(s.reader()));
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for t in 0..3 {
            let (ms, newest, done) = (&ms, &newest, &done);
            scope.spawn(move || {
                let mut rng = Rng(t + 1);
                while !done.load(Ordering::Acquire) {
                    let v = newest.lock().unwrap().clone();
                    check(&v, ms, &mut rng, 0, "beside the writer");
                }
            });
        }
        let step = C / 16;
        for at in (0..CHUNKS * C).step_by(step as usize) {
            for (slot, m) in ms.iter().enumerate() {
                s.push_bits(slot, at, &m.bits(at, step), step).unwrap();
            }
            *newest.lock().unwrap() = Arc::new(s.reader());
        }
        done.store(true, Ordering::Release);
    });
    assert!(s.write_failure().is_none() && s.cache_stats().evictions > 0);
    s.finish(CHUNKS * C).unwrap();
    assert_eq!(s.edges_in(0, 0, CHUNKS * C).unwrap(), ms[0].edges);
}

/// Small deliveries, as a device makes them, while four readers use the cache without a pause. The
/// longest one is allowed far more than it takes, so that a busy computer passes; a writer that is
/// shut out by the readers does not.
#[test]
fn readers_without_a_pause_do_not_shut_out_the_writer() {
    let ms = models(41);
    let levels: Vec<Level> = ms.iter().map(|m| m.initial).collect();
    let mut s = CaptureStore::new(&levels, Arc::new(MemFile::new()), 16, 1 << 30);
    let deliver = |s: &mut CaptureStore, from: Sample, to: Sample, step: u64| {
        let mut longest = Duration::ZERO;
        for at in (from..to).step_by(step as usize) {
            let blocks: Vec<_> = ms.iter().map(|m| m.bits(at, step)).collect();
            let since = Instant::now();
            for (slot, words) in blocks.iter().enumerate() {
                s.push_bits(slot, at, words, step).unwrap();
            }
            longest = longest.max(since.elapsed());
        }
        longest
    };
    deliver(&mut s, 0, C, C);
    let done = AtomicBool::new(false);
    let reads = AtomicU64::new(0);
    let longest = std::thread::scope(|scope| {
        for _ in 0..4 {
            let (v, done, reads) = (s.reader(), &done, &reads);
            scope.spawn(move || {
                while !done.load(Ordering::Acquire) {
                    v.lod(0, 0, C / 1000, 1000).unwrap();
                    reads.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        while reads.load(Ordering::Relaxed) == 0 {
            std::thread::yield_now();
        }
        // into the next chunk but one, so chunks are completed too
        let longest = deliver(&mut s, C, 2 * C + C / 8, 1 << 14);
        done.store(true, Ordering::Release);
        longest
    });
    assert!(longest < Duration::from_secs(1), "a delivery took {longest:?}");
    let end = 2 * C + C / 8;
    s.finish(end).unwrap();
    for (slot, m) in ms.iter().enumerate() {
        assert_eq!(s.edges_in(slot, 0, end).unwrap(), m.edges_in(0, end));
    }
}

#[test]
fn a_view_takes_no_data_and_cannot_be_ended_or_saved() {
    let mut s = CaptureStore::new(&[Level::Low], Arc::new(MemFile::new()), 16, 1 << 20);
    s.push_edges(0, &[5, C + 1]).unwrap();
    let mut v = s.reader();
    assert!(v.push_edges(0, &[C + 9]).is_err());
    assert!(v.push_bits(0, C + 2, &[1], 1).is_err());
    assert!(v.advance_to(2 * C).is_err() && v.extend(0, 2 * C).is_err());
    assert!(v.finish(2 * C).is_err() && v.finish_cut(C).is_err() && v.flush().is_err());
    s.push_edges(0, &[C + 9]).unwrap();
    assert_eq!(v.edges_in(0, 0, C + 2).unwrap(), [5, C + 1]);
    assert_eq!((v.sample_count(), s.sample_count()), (C + 2, C + 10));
}
