//! Views on other threads while the writer drops the oldest part, its file forgets what was released
//! and in the end refuses to be written: a view gives the right data or an error, never other data.

#![allow(clippy::cast_possible_truncation)]

mod common;

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use common::*;
use logica_core::io::{MemFile, RandomAccess};
use logica_core::store::CaptureStore;
use logica_core::{Level, Sample};

const CHUNKS: u64 = 14;

/// Released bytes read as garbage, and after `room` bytes a write is half done and fails.
#[derive(Debug)]
struct Harsh {
    file: MemFile,
    room: u64,
}

impl RandomAccess for Harsh {
    fn size(&self) -> io::Result<u64> {
        self.file.size()
    }
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.file.read_exact_at(offset, buf)
    }
    fn write_all_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        if offset + data.len() as u64 > self.room {
            self.file.write_all_at(offset, &data[..data.len() / 2])?;
            return Err(io::Error::other("no space left on device"));
        }
        self.file.write_all_at(offset, data)
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }
    fn sync(&self) -> io::Result<()> {
        self.file.sync()
    }
    fn release(&self, offset: u64, len: u64) {
        self.file.write_all_at(offset, &vec![0xA5; len as usize]).unwrap();
    }
}

fn check(v: &CaptureStore, m: &Model, slot: usize, rng: &mut Rng, lost: &AtomicU64, what: &str) -> u64 {
    let (first, n) = (v.first_sample(), v.sample_count());
    if n == first {
        return 0;
    }
    let a = first + rng.below(n - first);
    let b = (a + 1 + rng.below(C + C / 2)).min(n);
    let edges = v.edges_in(slot, a, b);
    let level = v.level_at(slot, a);
    // read after: what was dropped meanwhile may be gone
    let gone = a < lost.load(Ordering::Acquire);
    match edges {
        Ok(e) => assert!(e == m.edges_in(a, b), "{what}: edges of {slot} in {a}..{b}"),
        Err(e) => assert!(gone, "{what}: {slot} in {a}..{b}: {e}"),
    }
    match level {
        Ok(l) => assert_eq!(l, m.level_at(a), "{what}: level of {slot} at {a}"),
        Err(e) => assert!(gone, "{what}: {slot} at {a}: {e}"),
    }
    1
}

fn run(seed: u64, room: u64) -> (bool, u64) {
    let ms: Vec<Model> = (0..3).map(|k| mixed_model(seed * 10 + k, 0, CHUNKS * C, Level::Low)).collect();
    let levels: Vec<Level> = ms.iter().map(|m| m.initial).collect();
    let mut s = CaptureStore::new(&levels, Arc::new(Harsh { file: MemFile::new(), room }), 16, 3 << 20);
    let newest = Mutex::new(Arc::new(s.reader()));
    let (done, lost, reads) = (AtomicBool::new(false), AtomicU64::new(0), AtomicU64::new(0));
    let end = std::thread::scope(|scope| {
        for t in 0..3 {
            let (ms, newest, done, lost, reads) = (&ms, &newest, &done, &lost, &reads);
            scope.spawn(move || {
                let mut rng = Rng(seed * 100 + t);
                while !done.load(Ordering::Acquire) {
                    let v = newest.lock().unwrap().clone();
                    for _ in 0..4 {
                        let slot = rng.below(3) as usize;
                        reads.fetch_add(
                            check(&v, &ms[slot], slot, &mut rng, lost, "beside"),
                            Ordering::Relaxed,
                        );
                    }
                }
            });
        }
        let step = C / 8;
        let mut end = CHUNKS * C;
        'all: for at in (0..CHUNKS * C).step_by(step as usize) {
            for (slot, m) in ms.iter().enumerate() {
                if s.push_bits(slot, at, &m.bits(at, step), step).is_err() {
                    end = s.sample_count();
                    break 'all;
                }
            }
            if at % C == 0 && at >= 5 * C {
                let from = at - 4 * C;
                lost.store(from, Ordering::Release);
                assert_eq!(s.drop_before(from), from);
            }
            *newest.lock().unwrap() = Arc::new(s.reader());
        }
        // readers go on beside a store that ended, also from views of before
        if end == CHUNKS * C {
            s.finish(end).unwrap()
        }
        *newest.lock().unwrap() = Arc::new(s.reader());
        std::thread::sleep(std::time::Duration::from_millis(150));
        done.store(true, Ordering::Release);
        end
    });
    let failed = s.write_failure().is_some();
    if end != CHUNKS * C {
        s.finish_cut(end).unwrap()
    }
    for (slot, m) in ms.iter().enumerate() {
        let first: Sample = s.first_sample();
        assert!(
            s.edges_in(slot, first, end).unwrap() == m.edges_in(first, end),
            "seed {seed}: kept of {slot}"
        );
    }
    (failed, reads.load(Ordering::Relaxed))
}

#[test]
fn views_beside_a_ring_and_a_failing_file_give_the_right_data_or_an_error() {
    let n = std::env::var("N").ok().and_then(|n| n.parse().ok()).unwrap_or(2);
    for seed in 1..=n {
        let (failed, a) = run(seed, u64::MAX);
        assert!(!failed);
        let (failed, b) = run(seed, (4 + seed % 12) << 20);
        assert!(failed);
        println!("seed {seed}: {a} {b} reads");
    }
}
