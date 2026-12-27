//! What an overview reads back from the working file: with buckets that line up with the levels of
//! detail (`docs/architecture.md`, "Level of detail") those only, never the chunks' samples. The
//! window asks for the whole of a running capture twice a second, and what that reads grows with
//! its length (issue #396).

#![allow(clippy::cast_possible_truncation)]

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use logica_core::Level;
use logica_core::io::{MemFile, RandomAccess};
use logica_core::store::{CHUNK_SAMPLES, COARSE_SHIFT, CaptureStore, FINE_SHIFT};

/// A memory file that counts the bytes read.
#[derive(Default)]
struct Counting {
    inner: MemFile,
    read: AtomicU64,
}

impl RandomAccess for Counting {
    fn size(&self) -> io::Result<u64> {
        self.inner.size()
    }
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.read.fetch_add(buf.len() as u64, Ordering::Relaxed);
        self.inner.read_exact_at(offset, buf)
    }
    fn write_all_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.inner.write_all_at(offset, data)
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
    fn sync(&self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn an_overview_in_line_with_the_levels_of_detail_reads_no_samples_back() {
    const CHUNKS: u64 = 6;
    let file = Arc::new(Counting::default());
    // the cache holds less than one chunk's samples, as with a capture far longer than it
    let mut store = CaptureStore::new(&[Level::Low], file.clone(), 16, 1 << 20);
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let words: Vec<u64> = (0..CHUNK_SAMPLES / 64)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        })
        .collect();
    for k in 0..CHUNKS {
        store.push_bits(0, k * CHUNK_SAMPLES, &words, CHUNK_SAMPLES).unwrap();
    }
    store.advance_to(CHUNKS * CHUNK_SAMPLES).unwrap();
    let end = store.sample_count();
    let only_levels = |bucket: u64, a_chunk: u64| {
        let before = file.read.load(Ordering::Relaxed);
        let _ = store.lod(0, 0, bucket, end.div_ceil(bucket) as usize).unwrap();
        let bytes = file.read.load(Ordering::Relaxed) - before;
        assert!(bytes <= CHUNKS * a_chunk, "buckets of {bucket}: {bytes} bytes read back");
    };
    // 544 bytes and the blob around them; the fine level is 136 KiB, a chunk's samples 2 MiB
    only_levels(5 << COARSE_SHIFT, 1 << 10);
    only_levels(5 << FINE_SHIFT, 200 << 10);
    // and what they say is what the samples say
    for bucket in [5 << COARSE_SHIFT, 500 << FINE_SHIFT] {
        let lod = store.lod(0, 0, bucket, end.div_ceil(bucket) as usize).unwrap();
        for (from, b) in (0..end).step_by(bucket as usize).zip(&lod).step_by(97) {
            assert_eq!(b.start_level, store.cursor(0).unwrap().level_at(from).unwrap(), "at {from}");
            let edges = store.edges_in(0, from, from + bucket).unwrap().len() as u64;
            assert_eq!(b.transitions, edges, "from {from}");
        }
    }
}
