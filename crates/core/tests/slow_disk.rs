//! A disk that is slow, stops answering or fails while others use the store (issue #396): whoever
//! waits for it is held up, nobody else is, and no answer changes.

#![allow(clippy::cast_possible_truncation)]

mod common;

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use common::*;
use logica_core::Level;
use logica_core::io::{MemFile, RandomAccess};
use logica_core::store::CaptureStore;

/// Long enough for any answer on a busy machine; only a test that fails waits for it.
const SOON: Duration = Duration::from_secs(20);

#[derive(Default)]
struct State {
    stop_reads: bool,
    stop_writes: bool,
    /// Calls that wait for the disk.
    waiting: usize,
}

/// A disk that can stop answering, take its time, and fail from write number `fails_at` on.
struct Disk {
    inner: MemFile,
    state: Mutex<State>,
    changed: Condvar,
    each: Duration,
    writes: AtomicU64,
    fails_at: AtomicU64,
}

impl Disk {
    fn new(each: Duration) -> Arc<Disk> {
        Arc::new(Disk {
            inner: MemFile::new(),
            state: Mutex::default(),
            changed: Condvar::new(),
            each,
            writes: AtomicU64::new(0),
            fails_at: AtomicU64::new(u64::MAX),
        })
    }

    fn stop(&self, reads: bool, writes: bool) {
        let mut s = self.state.lock().unwrap();
        (s.stop_reads, s.stop_writes) = (reads, writes);
        self.changed.notify_all();
    }

    /// Waits until `n` calls wait for the disk.
    fn wait_for(&self, n: usize) {
        let s = self.state.lock().unwrap();
        let (s, _) = self.changed.wait_timeout_while(s, SOON, |s| s.waiting < n).unwrap();
        assert!(s.waiting >= n, "nobody uses the disk");
    }

    fn pass(&self, stopped: impl Fn(&State) -> bool) {
        std::thread::sleep(self.each);
        let mut s = self.state.lock().unwrap();
        s.waiting += 1;
        self.changed.notify_all();
        s = self.changed.wait_while(s, |s| stopped(s)).unwrap();
        s.waiting -= 1;
    }
}

impl RandomAccess for Disk {
    fn size(&self) -> io::Result<u64> {
        self.inner.size()
    }
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.pass(|s| s.stop_reads);
        self.inner.read_exact_at(offset, buf)
    }
    fn write_all_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.pass(|s| s.stop_writes);
        if self.writes.fetch_add(1, Ordering::Relaxed) >= self.fails_at.load(Ordering::Relaxed) {
            return Err(io::Error::other("The disk is gone."));
        }
        self.inner.write_all_at(offset, data)
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
    fn sync(&self) -> io::Result<()> {
        Ok(())
    }
}

fn store(models: &[Model], count: u64, disk: &Arc<Disk>, cache: usize) -> CaptureStore {
    let levels: Vec<Level> = models.iter().map(|m| m.initial).collect();
    let mut s = CaptureStore::new(&levels, disk.clone(), 16, cache);
    for (slot, m) in models.iter().enumerate() {
        s.push_edges(slot, &m.edges_in(0, count)).unwrap();
    }
    s.finish(count).unwrap();
    s
}

/// Does `work` on a thread of its own; the receiver gets its answer.
fn aside<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Receiver<T> {
    let (tx, rx) = channel();
    std::thread::spawn(move || tx.send(work()));
    rx
}

/// The edges of chunk `k`, read on a thread of its own.
fn read(s: &Arc<CaptureStore>, k: u64) -> Receiver<Vec<u64>> {
    let s = s.clone();
    aside(move || s.edges_in(0, k * C, (k + 1) * C).unwrap())
}

#[test]
fn a_reader_that_waits_for_the_disk_holds_up_nobody_else() {
    let m = mixed_model(21, 0, 4 * C, Level::Low);
    let chunk = |k: u64| m.edges_in(k * C, (k + 1) * C);
    let disk = Disk::new(Duration::ZERO);
    let s = Arc::new(store(std::slice::from_ref(&m), 4 * C, &disk, 0));
    // only the chunk read last is in the cache
    assert_eq!(read(&s, 3).recv_timeout(SOON).unwrap(), chunk(3));
    disk.stop(true, false);
    let waits = [read(&s, 0), read(&s, 0)];
    disk.wait_for(2);
    assert_eq!(read(&s, 3).recv_timeout(SOON).expect("held up by the other reader"), chunk(3));
    disk.stop(false, false);
    for w in waits {
        assert_eq!(w.recv_timeout(SOON).unwrap(), chunk(0));
    }
}

#[test]
fn a_chunk_on_its_way_to_the_disk_can_be_read() {
    let m = mixed_model(22, 0, 3 * C, Level::High);
    let disk = Disk::new(Duration::ZERO);
    let s = Arc::new(store(std::slice::from_ref(&m), 3 * C, &disk, 1 << 30));
    assert_eq!(disk.writes.load(Ordering::Relaxed), 0);
    disk.stop(false, true);
    let writer = aside({
        let s = s.clone();
        move || s.set_cache_budget(0).is_ok()
    });
    disk.wait_for(1);
    assert!(s.cache_stats().used > 0, "what is not written yet counts as held");
    for k in 0..3 {
        let got = read(&s, k).recv_timeout(SOON).expect("held up by the writer");
        assert_eq!(got, m.edges_in(k * C, (k + 1) * C));
    }
    disk.stop(false, false);
    assert!(writer.recv_timeout(SOON).unwrap());
    assert_eq!(s.cache_stats().used, 0);
    assert_eq!(s.edges_in(0, 0, 3 * C).unwrap(), m.edges_in(0, 3 * C), "and from the disk");
}

#[test]
fn readers_at_once_get_every_chunk_right_from_a_slow_disk() {
    let count = 6 * C;
    let ms = [mixed_model(23, 0, count, Level::Low), mixed_model(24, 0, count, Level::High)];
    let disk = Disk::new(Duration::from_millis(1));
    // the capture ends with chunks that only the readers push out, and the disk may fail then
    for fails_at in [u64::MAX, 0, 3] {
        disk.fails_at.store(u64::MAX, Ordering::Relaxed);
        let s = store(&ms, count, &disk, 3 << 20);
        disk.writes.store(0, Ordering::Relaxed);
        disk.fails_at.store(fails_at, Ordering::Relaxed);
        std::thread::scope(|scope| {
            for t in 0..4u64 {
                let (s, ms) = (&s, &ms);
                scope.spawn(move || {
                    let mut rng = Rng(t + 1);
                    for _ in 0..40 {
                        let (slot, k) = (rng.below(2) as usize, rng.below(6));
                        let got = s.edges_in(slot, k * C, (k + 1) * C).unwrap();
                        assert_eq!(got, ms[slot].edges_in(k * C, (k + 1) * C), "slot {slot} chunk {k}");
                    }
                });
            }
        });
        assert_eq!(s.write_failure().is_some(), fails_at != u64::MAX);
    }
}

#[test]
fn a_disk_that_fails_at_any_write_loses_nothing_that_was_taken_in() {
    let count = 5 * C;
    let ms = [mixed_model(25, 0, count, Level::Low), mixed_model(26, 0, count, Level::High)];
    let mut fails_at = 0;
    loop {
        let disk = Disk::new(Duration::ZERO);
        disk.fails_at.store(fails_at, Ordering::Relaxed);
        let mut s = CaptureStore::new(&[Level::Low, Level::High], disk, 16, 1 << 20);
        'data: for k in 0..5 {
            for (slot, m) in ms.iter().enumerate() {
                if s.push_bits(slot, k * C, &m.bits(k * C, C), C).is_err() {
                    break 'data;
                }
                // a reader pushes chunks out between the writer's
                let old = k / 2;
                assert_eq!(
                    s.edges_in(0, old * C, old * C + 5000).unwrap(),
                    ms[0].edges_in(old * C, old * C + 5000)
                );
            }
        }
        let end = s.sample_count();
        s.finish_cut(end).unwrap();
        for (slot, m) in ms.iter().enumerate() {
            assert_eq!(
                s.edges_in(slot, 0, end).unwrap(),
                m.edges_in(0, end),
                "fails at {fails_at}, slot {slot}"
            );
        }
        if s.write_failure().is_none() && s.flush().is_ok() {
            assert!(fails_at > 5 && end == count, "the disk was used: {fails_at}");
            break;
        }
        fails_at += 1;
    }
}
