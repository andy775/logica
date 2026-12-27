//! Busy blocks go to the engine as the bits of each channel, many samples a step (`Feeder::block`).
//! They must give what the same stream gives as edges, one run at a time (`Feeder::edges_only`),
//! sample for sample: through a sink that keeps edges, and through the capture store itself.

// sample indices in these tests are far below any integer's limit
#![allow(clippy::cast_possible_truncation)]

use super::*;
use logica_core::io::MemFile;
use logica_core::lacap::StoreTarget;
use logica_core::store::CaptureStore;
use logica_device::StoreSink;
use logica_fnirsi_dla_protocol::packed::stream_pattern;

const WIDTHS: [Width; 4] = [Width::W4, Width::W8, Width::W16, Width::W32];

/// A seeded generator, as the fuzz tests have.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
}

/// Samples whose runs are short for a while, then long, so that blocks fall on both sides of
/// the run length where bits give way to edges, and runs end exactly at block ends.
fn varied(rng: &mut Rng, length: usize, mask: u32) -> Vec<u32> {
    let mut out = Vec::with_capacity(length);
    let mut value = 0u32;
    while out.len() < length {
        let (longest, stretch) = match rng.next() % 4 {
            0 => (3, 5_000),
            1 => (70, 3_000),
            2 => (6_000, 12_000),
            _ => (1, 2_500),
        };
        let stop = out.len() + stretch;
        while out.len() < stop.min(length) {
            value = (value ^ (rng.next() as u32 | 1)) & mask;
            let run = 1 + rng.next() as usize % longest;
            out.extend(std::iter::repeat_n(value, run.min(length - out.len())));
        }
    }
    out
}

fn bytes_of_samples(width: Width, samples: &[u32]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = Encoder::new(width);
    for &sample in samples {
        encoder.push(sample, &mut |block| bytes.extend(block_to_bytes(block)));
    }
    encoder.finish(&mut |block| bytes.extend(block_to_bytes(block)));
    bytes
}

fn through(
    width: Width,
    lines: &[u32],
    wanted: Sample,
    bytes: &[u8],
    pieces: usize,
    edges_only: bool,
) -> (Recorder, Intake) {
    let mut feeder = Feeder::new(lines.to_vec(), lines.iter().map(|&l| info(l)).collect(), 1e6, wanted);
    if edges_only {
        feeder = feeder.edges_only();
    }
    let mut intake = Intake::new(width, StartRule::FromZero, feeder);
    let mut sink = Recorder::default();
    for part in bytes.chunks(pieces) {
        if intake.feeder.done() {
            break;
        }
        intake.push(part, &mut sink).unwrap();
    }
    (sink, intake)
}

fn the_same(width: Width, lines: &[u32], wanted: Sample, bytes: &[u8], pieces: usize, what: &str) {
    let (words, a) = through(width, lines, wanted, bytes, pieces, false);
    let (edges, b) = through(width, lines, wanted, bytes, pieces, true);
    assert_eq!(words.initial, edges.initial, "{what}: initial levels");
    assert_eq!(words.edges, edges.edges, "{what}: edges");
    assert_eq!(words.end, edges.end, "{what}: end");
    assert_eq!(a.feeder.samples(), b.feeder.samples(), "{what}: samples");
    assert_eq!(a.feeder.loss_note(), b.feeder.loss_note(), "{what}: loss note");
    assert_eq!(a.feeder.drop_note(), b.feeder.drop_note(), "{what}: drop note");
}

#[test]
fn bits_and_edges_give_the_same_levels_for_runs_of_every_length_and_every_set_of_lines() {
    let all: Vec<u32> = (0..32).collect();
    let sets: [(Width, &[u32]); 10] = [
        (Width::W4, &[0, 1, 2, 3]),
        (Width::W4, &[1, 3]),
        (Width::W8, &[0, 1, 2, 3, 4, 5, 6, 7]),
        (Width::W8, &[0, 2, 7]),
        (Width::W8, &[5]),
        (Width::W16, &all[..16]),
        (Width::W16, &[3, 15]),
        (Width::W16, &[0, 7]),
        (Width::W32, &all),
        (Width::W32, &[31, 0, 9, 16]),
    ];
    for (width, lines) in sets {
        let mask = width.mask();
        for seed in 1..=4 {
            let samples = varied(&mut Rng(seed), 60_000, mask);
            let bytes = bytes_of_samples(width, &samples);
            for pieces in [1_000, 1_024, 5_000, 1 << 20] {
                the_same(
                    width,
                    lines,
                    60_000,
                    &bytes,
                    pieces,
                    &format!("{width:?} {lines:?} seed {seed} pieces {pieces}"),
                );
            }
        }
    }
}

#[test]
fn the_levels_are_what_the_samples_were_at_every_sample() {
    // the truth, not the edge path: each line's level at every sample against the input
    for width in WIDTHS {
        let samples: Vec<u32> = (0..9_000u64).map(|i| stream_pattern(i) & width.mask()).collect();
        let lines: Vec<u32> = (0..width.bits()).collect();
        let bytes = bytes_of_samples(width, &samples);
        let (sink, _) = through(width, &lines, 9_000, &bytes, 700, false);
        assert_eq!(sink.end, 9_000);
        for (slot, &line) in lines.iter().enumerate() {
            let mut level = sink.initial[slot] == Level::High;
            let mut edges = sink.edges[slot].iter().peekable();
            for (at, &sample) in samples.iter().enumerate() {
                if edges.peek() == Some(&&(at as u64)) {
                    level = !level;
                    edges.next();
                }
                assert_eq!(level, sample >> line & 1 == 1, "{width:?} line {line} at sample {at}");
            }
        }
    }
}

#[test]
fn a_capture_that_asks_for_fewer_samples_stops_inside_a_run_and_inside_the_buffer() {
    // the buffer holds 16,384 samples, a block 1,000 to 2,000: ends before, at and past each
    for width in WIDTHS {
        let samples: Vec<u32> = (0..40_000u64).map(|i| ((i / 3) as u32) & width.mask()).collect();
        let bytes = bytes_of_samples(width, &samples);
        let lines: Vec<u32> = (0..width.bits()).collect();
        for wanted in
            [1, 2, 3, 63, 64, 65, 999, 1_000, 1_001, 2_000, 2_001, 16_383, 16_384, 16_385, 32_768, 39_999]
        {
            the_same(width, &lines, wanted, &bytes, 3_000, &format!("{width:?} wanted {wanted}"));
        }
    }
}

#[test]
fn lost_and_damaged_blocks_leave_the_same_levels_as_edges_do() {
    for width in WIDTHS {
        let lines: Vec<u32> = (0..width.bits()).collect();
        let samples = varied(&mut Rng(9), 80_000, width.mask());
        let bytes = bytes_of_samples(width, &samples);
        for seed in 1..=8 {
            let damaged = super::stages::damaged(&bytes, seed);
            for pieces in [333, 1_024, 90_000] {
                the_same(width, &lines, 80_000, &damaged, pieces, &format!("{width:?} seed {seed} {pieces}"));
            }
        }
    }
}

#[test]
fn a_run_that_ends_a_block_and_one_that_spans_the_blocks_edges_are_the_same_too() {
    // every possible alignment of the sample at which the value changes against the block
    for width in WIDTHS {
        let lines: Vec<u32> = (0..width.bits()).collect();
        let per_block = width.plain_samples() as u64;
        for shift in [0, 1, 2, per_block / 2, per_block - 1, per_block, per_block + 1] {
            let samples: Vec<u32> =
                (0..per_block * 4).map(|i| (((i + shift) / 7) as u32) & width.mask()).collect();
            let bytes = bytes_of_samples(width, &samples);
            the_same(width, &lines, samples.len() as u64, &bytes, 1_024, &format!("{width:?} shift {shift}"));
        }
    }
}

#[test]
fn only_channels_that_change_in_a_stretch_are_sent_as_bits() {
    // line 2 never changes: no bits for it, yet its level is held to the end (an advance)
    struct Counts {
        bits: Vec<u64>,
        edges: usize,
        end: Sample,
    }
    impl BlockSink for Counts {
        fn begin(&mut self, _: &[ChannelInfo], initial: &[Level], _: f64) -> Result<(), DeviceError> {
            self.bits = vec![0; initial.len()];
            Ok(())
        }
        fn block(&mut self, block: Block<'_>) -> Result<(), DeviceError> {
            match block {
                Block::Bits { slot, count, .. } => self.bits[slot] += count,
                Block::Transitions { edges, .. } => self.edges += edges.len(),
                Block::Advance { end } => self.end = end,
                Block::Packed { .. } => unreachable!(),
            }
            Ok(())
        }
        fn note(&mut self, _: Note) {}
    }
    for width in WIDTHS {
        let samples: Vec<u32> = (0..8_000u64).map(|i| (i % 2) as u32 | 0b100).collect();
        let bytes = bytes_of_samples(width, &samples);
        let lines = if width == Width::W32 { vec![0, 2, 31] } else { vec![0, 2] };
        let feeder = Feeder::new(lines.clone(), lines.iter().map(|&l| info(l)).collect(), 1e6, 8_000);
        let mut intake = Intake::new(width, StartRule::FromZero, feeder);
        let mut sink = Counts { bits: Vec::new(), edges: 0, end: 0 };
        intake.push(&bytes, &mut sink).unwrap();
        // the first block waits for the capture's start, which only it can say, and goes as edges
        let first = width.plain_samples();
        assert_eq!(sink.bits[0], (8_000 - first) as u64, "{width:?}: the line that toggles goes as bits");
        assert!(sink.bits[1..].iter().all(|&bits| bits == 0), "{width:?}: a held level costs nothing");
        assert_eq!((sink.edges, sink.end), (first - 1, 8_000));
    }
}

#[test]
fn quiet_signals_keep_going_as_edges() {
    struct EdgesOnly;
    impl BlockSink for EdgesOnly {
        fn begin(&mut self, _: &[ChannelInfo], _: &[Level], _: f64) -> Result<(), DeviceError> {
            Ok(())
        }
        fn block(&mut self, block: Block<'_>) -> Result<(), DeviceError> {
            assert!(!matches!(block, Block::Bits { .. }), "no bits here");
            Ok(())
        }
        fn note(&mut self, _: Note) {}
    }
    // channels that stand still for long stretches: runs, so edges
    for width in WIDTHS {
        let samples: Vec<u32> = (0..300_000u64).map(|i| u32::from(i / 5_000 % 2 == 1)).collect();
        let bytes = bytes_of_samples(width, &samples);
        let lines: Vec<u32> = (0..width.bits()).collect();
        let feeder = Feeder::new(lines.clone(), lines.iter().map(|&l| info(l)).collect(), 1e6, 300_000);
        Intake::new(width, StartRule::FromZero, feeder).push(&bytes, &mut EdgesOnly).unwrap();
    }
}

#[test]
fn drops_and_samples_from_before_a_trigger_leave_the_same_levels_as_edges_do() {
    for width in WIDTHS {
        let lines: Vec<u32> = (0..width.bits()).collect();
        for seed in 1..=6 {
            let mut rng = Rng(seed);
            let mut bytes = Vec::new();
            let mut encoder = Encoder::new(width);
            let mut put = |block: &_| bytes.extend(block_to_bytes(block));
            for part in varied(&mut rng, 60_000, width.mask()).chunks(7_001) {
                for &sample in part {
                    encoder.push(sample, &mut put);
                }
                encoder.drop_samples(1 + rng.next() % 3_000, &mut put);
            }
            encoder.finish(&mut put);
            for skip in [0, 1, 777, 20_000] {
                let run = |edges_only: bool| {
                    let infos = lines.iter().map(|&line| info(line)).collect();
                    let mut feeder = Feeder::new(lines.clone(), infos, 1e6, 41_003).skipping(skip);
                    feeder = feeder.awaiting_start();
                    if edges_only {
                        feeder = feeder.edges_only();
                    }
                    let mut intake = Intake::new(width, StartRule::FromZero, feeder);
                    let mut sink = Recorder::default();
                    intake.push(&bytes, &mut sink).unwrap();
                    let notes = (intake.feeder.drop_note(), intake.feeder.loss_note(), intake.feeder.dropped);
                    (sink.initial, sink.edges, sink.end, notes)
                };
                let (bits, edges) = (run(false), run(true));
                assert!(bits.3.2 > 0, "the capture has drops");
                assert_eq!(bits, edges, "{width:?} seed {seed} skip {skip}");
            }
        }
    }
}

/// A capture that crosses the store's chunk boundary (2^24 samples) through the real store:
/// the same levels from bits as from edges.
#[test]
fn the_capture_store_holds_the_same_edges_from_bits_as_from_edges_across_a_chunk() {
    let boundary = logica_core::store::CHUNK_SAMPLES;
    let wanted = boundary + 70_000;
    for width in WIDTHS {
        // a counter every third sample, with a long quiet stretch around the boundary
        let at = |i: u64| -> u32 {
            if (boundary - 20_000..boundary + 3_000).contains(&i) {
                0b101
            } else {
                ((i / 3) as u32) & width.mask()
            }
        };
        let mut bytes = Vec::new();
        let mut encoder = Encoder::new(width);
        for i in 0..wanted {
            encoder.push(at(i), &mut |block| bytes.extend(block_to_bytes(block)));
        }
        encoder.finish(&mut |block| bytes.extend(block_to_bytes(block)));
        let lines: Vec<u32> = (0..width.bits()).collect();
        let store_of = |edges_only: bool| {
            let mut feeder =
                Feeder::new(lines.clone(), lines.iter().map(|&l| info(l)).collect(), 1e6, wanted);
            if edges_only {
                feeder = feeder.edges_only();
            }
            let mut intake = Intake::new(width, StartRule::FromZero, feeder);
            let mut sink = StoreSink::new(StoreTarget::memory());
            for part in bytes.chunks(350 * 1_024) {
                intake.push(part, &mut sink).unwrap();
            }
            let outcome = RunOutcome { samples: wanted, stopped: false };
            let source = logica_core::capture::Source {
                kind: logica_core::capture::SourceKind::Device,
                detail: "t".into(),
            };
            sink.finish(&outcome, source, "test").unwrap().0
        };
        let (words, edges) = (store_of(false), store_of(true));
        assert_eq!(words.sample_count(), wanted);
        for slot in 0..lines.len() {
            let mut from = 0;
            while from < wanted {
                let to = (from + (1 << 20)).min(wanted);
                assert_eq!(
                    words.edges_in(slot, from, to).unwrap(),
                    edges.edges_in(slot, from, to).unwrap(),
                    "{width:?} slot {slot} samples {from} to {to}"
                );
                from = to;
            }
            assert_eq!(words.level_at(slot, 0).unwrap(), edges.level_at(slot, 0).unwrap());
        }
    }
}

/// The capture store as a ring capture fills it: after every piece the oldest chunks go.
struct Ring {
    store: Option<CaptureStore>,
    slots: usize,
    keep: Sample,
    bits: u64,
    edges: u64,
}

impl BlockSink for Ring {
    fn begin(&mut self, _: &[ChannelInfo], initial: &[Level], _: f64) -> Result<(), DeviceError> {
        self.slots = initial.len();
        self.store = Some(CaptureStore::new(initial, Arc::new(MemFile::new()), 16, 1 << 24));
        Ok(())
    }
    fn block(&mut self, block: Block<'_>) -> Result<(), DeviceError> {
        let store = self.store.as_mut().unwrap();
        match block {
            Block::Bits { slot, start, words, count } => {
                self.bits += 1;
                store.push_bits(slot, start, words, count).unwrap();
            }
            Block::Transitions { slot, edges } => {
                self.edges += 1;
                store.push_edges(slot, edges).unwrap();
            }
            Block::Advance { end } => {
                (0..self.slots).for_each(|slot| store.extend(slot, end).unwrap());
                store.drop_before(end.saturating_sub(self.keep));
            }
            Block::Packed { .. } => unreachable!("the DLA's intake sends none"),
        }
        Ok(())
    }
    fn note(&mut self, _: Note) {}
    fn trigger(&mut self, _: Sample) {}
}

#[test]
fn a_ring_capture_made_of_bits_loses_its_oldest_part_and_nothing_else() {
    // the store drops whole chunks of 2^24 samples; a busy stretch lies across every chunk's end, so that
    // bits are cut there, and samples the design dropped take the test quickly from one to the next
    const CHUNK: Sample = 1 << 24;
    const CHUNKS: Sample = 7;
    const AROUND: Sample = 20_000;
    for width in [Width::W16, Width::W32] {
        let mut rng = Rng(u64::from(width.bits()));
        let (mut encoder, mut blocks) = (Encoder::new(width), Vec::new());
        let mut ring = Ring { store: None, slots: 0, keep: 2 * CHUNK, bits: 0, edges: 0 };
        let lines: Vec<u32> = (0..width.bits()).collect();
        let infos = lines.iter().map(|&line| info(line)).collect();
        let mut intake =
            Intake::new(width, StartRule::FromZero, Feeder::new(lines.clone(), infos, 1e6, 1 << 40));
        // every change of the signal: the sample and the value from it on
        let (mut truth, mut at) = (Vec::<(Sample, u32)>::new(), 0);
        for chunk in 0..=CHUNKS {
            let from = (chunk * CHUNK).saturating_sub(AROUND);
            encoder.drop_samples(from - at, &mut |b| blocks.push(*b));
            at = from;
            let length = 2 * AROUND as usize + rng.next() as usize % 64;
            let mut samples = varied(&mut rng, length, width.mask());
            let middle = (chunk * CHUNK - from) as usize;
            for sample in &mut samples[middle.saturating_sub(3_000)..middle + 3_000] {
                *sample = rng.next() as u32 & width.mask();
            }
            for value in samples {
                if truth.last().is_none_or(|&(_, last)| last != value) {
                    truth.push((at, value));
                }
                encoder.push(value, &mut |b| blocks.push(*b));
                at += 1;
            }
            for piece in blocks.chunks(5) {
                intake.push(&piece.iter().flat_map(block_to_bytes).collect::<Vec<_>>(), &mut ring).unwrap();
            }
            blocks.clear();
        }
        let store = ring.store.as_ref().unwrap();
        let (first, end) = (store.first_sample(), store.sample_count());
        assert!(ring.bits > 1_000 && ring.edges > 0, "{width:?}: {} bits, {} edges", ring.bits, ring.edges);
        assert_eq!(first, (CHUNKS - 2) * CHUNK, "{width:?}: the oldest chunks went");
        assert!(end > CHUNKS * CHUNK, "{width:?}: {end}");
        let mut in_the_oldest = 0;
        for (slot, line) in lines.iter().enumerate() {
            let high = |value: u32| value >> line & 1 != 0;
            let before = truth.iter().take_while(|&&(at, _)| at <= first).last().unwrap().1;
            assert_eq!(
                store.level_at(slot, first).unwrap() == Level::High,
                high(before),
                "{width:?}, {line}"
            );
            let edges: Vec<Sample> = truth
                .windows(2)
                .filter(|pair| high(pair[0].1) != high(pair[1].1) && (first..end).contains(&pair[1].0))
                .map(|pair| pair[1].0)
                .collect();
            in_the_oldest += edges.iter().filter(|&&at| at < first + AROUND).count();
            assert!(store.edges_in(slot, first, end).unwrap() == edges, "{width:?}, line {line}");
            assert!(store.level_at(slot, first - 1).is_err(), "{width:?}, line {line}: what went is refused");
        }
        assert!(in_the_oldest > 1_000, "{width:?}: {in_the_oldest} edges in the oldest chunk kept");
    }
}
