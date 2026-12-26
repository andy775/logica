#![allow(clippy::cast_possible_truncation, clippy::cast_precision_loss, clippy::cast_sign_loss)]
//! What the computer's processor spends on taking a packed stream in, without the analyser
//! (`docs/development/benchmarks.md`, "The processor time of the intake"). Run with
//! `cargo bench -p logica-fnirsi-dla --bench intake_cpu` on macOS or Linux; on Windows it builds and
//! measures nothing.
//!
//! For each stream mode of the DLA-32 Plus and four signals it makes the packed stream with the
//! packer's reference and measures what is below. The signals are `quiet`; `moderate`, 8 million
//! changes a second of one line; `dense`, 9 to 70 million of them; and `steps`, the test board's
//! loop pattern, where all lines take a new level 8 million times a second.
//!
//! - `unpack`: the framer and decoder alone on one thread, as fast as they go;
//! - `chain`: the driver's stages on their threads into a sink that counts, given the stream at
//!   the pace the analyser has, in reads as they come (4,096 bytes on macOS). The time is the
//!   processor time of all threads, so a wake of a waiting thread is in it, less that of the
//!   pace alone;
//! - `store`: the same into a capture store in memory.
//!
//! What it is not: the reads of the link themselves (the operating system's USB and `nusb`), and
//! the engine around the store (`crates/engine/benches/intake.rs`).
//!
//! `LOGICA_BENCH_SECONDS` (default 1) is the signal's length, `LOGICA_BENCH_RUNS` (7) the runs of
//! each, `LOGICA_BENCH_ONLY` a part of the names to take (`8ch`, `dense`), `LOGICA_BENCH_PIECE`
//! the bytes of a read (4,096), `LOGICA_BENCH_EVERY_US` how long the reading thread sleeps when no
//! read is due (20), `LOGICA_BENCH_STAGES` a subset of `unpack,chain,store`.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use logica_core::capture::{ChannelInfo, Note};
use logica_core::lacap::StoreTarget;
use logica_core::store::Level;
use logica_device::{Block, BlockSink, DeviceError, StoreSink};
use logica_fnirsi_dla::capture::{Feeder, stages};
use logica_fnirsi_dla_protocol::packed::{
    Framer, Item, Sequencer, StartRule, Width, WordEncoder, block_to_bytes,
};

/// A stream mode: `rate` samples of `width` a second, each of `times` sample times.
struct Mode {
    name: &'static str,
    width: Width,
    channels: u32,
    rate: f64,
    times: u32,
    /// Value changes a second of the dense signal.
    dense: f64,
}

const MODES: [Mode; 6] = [
    Mode { name: "1ch 1 GS/s", width: Width::W4, channels: 1, rate: 250e6, times: 4, dense: 40e6 },
    Mode { name: "2ch 1 GS/s", width: Width::W4, channels: 2, rate: 500e6, times: 2, dense: 40e6 },
    Mode { name: "4ch 500 MS/s", width: Width::W4, channels: 4, rate: 500e6, times: 1, dense: 40e6 },
    Mode { name: "8ch 250 MS/s", width: Width::W8, channels: 8, rate: 250e6, times: 1, dense: 70e6 },
    Mode { name: "16ch 125 MS/s", width: Width::W16, channels: 16, rate: 125e6, times: 1, dense: 18e6 },
    Mode { name: "32ch 50 MS/s", width: Width::W32, channels: 32, rate: 50e6, times: 1, dense: 9e6 },
];
const SIGNALS: [&str; 4] = ["quiet", "moderate", "dense", "steps"];

fn number(key: &str, default: f64) -> f64 {
    std::env::var(key).ok().and_then(|text| text.parse().ok()).unwrap_or(default)
}

fn next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let z = (*state ^ (*state >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB) >> 7
}

/// A signal, a sample time at a time.
trait Signal {
    /// The lines at sample time `at`, asked for in order.
    fn at(&mut self, at: u64) -> u32;
}

/// One line changes each time, now and then more, `mean` sample times apart on average.
struct Uneven {
    lines: u32,
    mean: f64,
    state: u64,
    value: u32,
    left: u64,
}

impl Signal for Uneven {
    fn at(&mut self, _: u64) -> u32 {
        if self.left > 0 {
            self.left -= 1;
            return self.value;
        }
        let random = next(&mut self.state);
        self.value ^= 1 << (random as u32 % self.lines);
        if random & 0x700 == 0 {
            self.value ^= (random >> 16) as u32 & (u32::MAX >> (32 - self.lines));
        }
        // from 0 to 2 times the mean, and at least one sample time
        self.left = (((random >> 40) & 0xFFF) as f64 / 2048.0 * (self.mean - 1.0) + 0.5) as u64;
        self.value
    }
}

/// The test board's loop pattern (`bench/weact-h743/weact_h743/pattern.h`): 8 million steps a
/// second, at each of which every line takes a new random level, within 10 ns of each other.
struct Steps {
    lines: u32,
    /// Sample times in a nanosecond.
    rate: f64,
    step: u64,
    from: u32,
    to: u32,
    changes_at: [u64; 32],
}

impl Signal for Steps {
    fn at(&mut self, at: u64) -> u32 {
        const NS: f64 = 125.0;
        let step = (at as f64 / self.rate / NS) as u64;
        if step != self.step {
            self.step = step;
            let mut state = step % 1024;
            self.from = self.to;
            self.to = next(&mut state) as u32 & (u32::MAX >> (32 - self.lines));
            for (line, changes_at) in self.changes_at.iter_mut().enumerate() {
                // 9 ns between the lines, which gives the rates on the link that the test board gave,
                // and 1 ns from step to step
                let late = (line * 7 % 13) as f64 * 0.75 + (next(&mut state) & 0xFF) as f64 / 256.0;
                *changes_at = ((step as f64 * NS + late) * self.rate).ceil() as u64;
            }
        }
        (0..self.lines).fold(0, |all, line| {
            all | (if at >= self.changes_at[line as usize] { self.to } else { self.from }) & 1 << line
        })
    }
}

/// `seconds` of a signal as the packer sends it. Also how often the value changed.
fn stream(mode: &Mode, signal: &str, seconds: f64) -> (Vec<u8>, u64) {
    let mut out = Vec::new();
    // the bits of a sample time, which a folded sample has 2 or 4 of
    let bits = mode.width.bits() / mode.times;
    let per_word = 32 / bits;
    let a_second = mode.rate * f64::from(mode.times);
    let uneven = |changes: f64| -> Box<dyn Signal> {
        Box::new(Uneven { lines: bits, mean: (a_second / changes).max(1.0), state: 7, value: 0, left: 9 })
    };
    let mut signal = match signal {
        "quiet" => uneven(10e3),
        "moderate" => uneven(8e6),
        "dense" => uneven(mode.dense),
        _ => Box::new(Steps {
            lines: bits,
            rate: a_second / 1e9,
            step: 0,
            from: 0,
            to: 0,
            changes_at: [0; 32],
        }),
    };
    // a block goes out after 1.3 ms at the latest
    let mut encoder = WordEncoder::new(mode.width, (1.3e-3 * a_second) as u64 / u64::from(per_word));
    let (mut value, mut changed, mut at) = (0, 0, 0);
    for clock in 0..(seconds * a_second) as u64 / u64::from(per_word) {
        let mut word = 0;
        for place in 0..per_word {
            let sample = signal.at(at);
            changed += u64::from(sample != value);
            word |= sample << (bits * place);
            (value, at) = (sample, at + 1);
        }
        encoder.push(word, clock, &mut |block| out.extend_from_slice(&block_to_bytes(block)));
    }
    encoder.finish(&mut |block| out.extend_from_slice(&block_to_bytes(block)));
    (out, changed)
}

#[derive(Default)]
struct Counting {
    edges: u64,
    levels: u64,
}

impl BlockSink for Counting {
    fn begin(&mut self, _: &[ChannelInfo], _: &[Level], _: f64) -> Result<(), DeviceError> {
        Ok(())
    }
    fn block(&mut self, block: Block<'_>) -> Result<(), DeviceError> {
        match block {
            Block::Transitions { edges, .. } => self.edges += edges.len() as u64,
            Block::Bits { count, .. } => self.levels += count,
            Block::Advance { .. } | Block::Packed { .. } => {}
        }
        Ok(())
    }
    fn note(&mut self, _: Note) {}
}

/// Whose processor time.
#[derive(Clone, Copy)]
enum Whose {
    Process,
    Thread,
}

#[cfg(unix)]
fn spent(whose: Whose) -> f64 {
    use rustix::time::{ClockId, clock_gettime};
    let time = clock_gettime(match whose {
        Whose::Process => ClockId::ProcessCPUTime,
        Whose::Thread => ClockId::ThreadCPUTime,
    });
    time.tv_sec as f64 + time.tv_nsec as f64 / 1e9
}

/// Not read here (`main` says so and measures nothing).
#[cfg(not(unix))]
fn spent(whose: Whose) -> f64 {
    match whose {
        Whose::Process | Whose::Thread => f64::NAN,
    }
}

/// The median of `runs` and how far they reach, as text.
fn spread(mut runs: Vec<f64>) -> (f64, String) {
    runs.sort_by(f64::total_cmp);
    let median = runs[runs.len() / 2];
    (median, format!("{median:.3} ({:.3} to {:.3})", runs[0], runs[runs.len() - 1]))
}

fn unpack(mode: &Mode, bytes: &[u8]) -> f64 {
    let mut framer = Framer::with_checksum(crc32fast::hash);
    let mut sequencer = Sequencer::with_start(mode.width, StartRule::FromZero);
    let mut found = 0u64;
    let from = spent(Whose::Thread);
    for piece in bytes.chunks(64 << 10) {
        framer.push(piece, &mut |frame| {
            sequencer.frame(&frame, &mut |item| found += u64::from(matches!(item, Item::Block(_)))).unwrap();
        });
    }
    let took = spent(Whose::Thread) - from;
    assert_eq!(found, bytes.len() as u64 / 1024);
    took
}

/// Gives `take` the stream in reads, at the pace it comes from the analyser.
fn at_its_pace(bytes: &[u8], seconds: f64, take: &mut dyn FnMut(&[u8])) {
    let piece = number("LOGICA_BENCH_PIECE", 4096.0) as usize;
    let nap = Duration::from_secs_f64(number("LOGICA_BENCH_EVERY_US", 20.0) / 1e6);
    let started = Instant::now();
    let mut given = 0;
    while given < bytes.len() {
        let due = (started.elapsed().as_secs_f64() / seconds * bytes.len() as f64) as usize;
        if given + piece > due && due < bytes.len() {
            std::thread::sleep(nap);
            continue;
        }
        let end = (given + piece).min(bytes.len());
        take(&bytes[given..end]);
        given = end;
    }
}

/// The processor time of the pace alone, which is the bench's and not the driver's.
fn pace(bytes: &[u8], seconds: f64) -> f64 {
    let from = spent(Whose::Process);
    at_its_pace(bytes, seconds, &mut |piece| {
        std::hint::black_box(piece);
    });
    spent(Whose::Process) - from
}

/// The processor time of all threads.
fn chain(mode: &Mode, bytes: &[u8], seconds: f64, sink: &mut dyn BlockSink) -> f64 {
    let infos = |index| ChannelInfo {
        index,
        name: format!("CH{index}"),
        colour: None,
        enabled: true,
        threshold_volts: None,
    };
    let channels = 0..mode.channels;
    let feeder = Feeder::new(channels.clone().collect(), channels.map(infos).collect(), 1e9, u64::MAX >> 12)
        .folded(mode.times);
    let from = spent(Whose::Process);
    let ((), outcome) = stages::run(mode.width, StartRule::FromZero, feeder, sink, |feed| {
        at_its_pace(bytes, seconds, &mut |piece| assert!(feed.push(piece)));
    });
    let took = spent(Whose::Process) - from;
    assert!(outcome.error.is_none());
    assert!(outcome.feeder.samples() as f64 >= (seconds * mode.rate - 8.0) * f64::from(mode.times));
    if std::env::var_os("LOGICA_BENCH_FLOW").is_some() {
        println!("{}", outcome.flow);
    }
    took
}

fn load() -> String {
    std::process::Command::new("uptime").output().map_or(String::new(), |out| {
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.rsplit("load").next().unwrap_or_default().trim().to_string()
    })
}

fn main() {
    if cfg!(not(unix)) {
        println!("This benchmark reads the processor time with clocks that only macOS and Linux have.");
        return;
    }
    let seconds = number("LOGICA_BENCH_SECONDS", 1.0);
    let runs = number("LOGICA_BENCH_RUNS", 7.0).max(1.0) as usize;
    let only = std::env::var("LOGICA_BENCH_ONLY").unwrap_or_default();
    let stages = std::env::var("LOGICA_BENCH_STAGES").unwrap_or_else(|_| "unpack,chain,store".into());
    println!("load {}; {seconds} s of signal, {runs} runs: median (least to most)", load());
    let mut heads = vec!["Mode, signal", "MB/s", "M changes/s"];
    for (stage, head) in [
        ("unpack", &["Unpacker, CPU s", "ns/byte", "ns/change"][..]),
        ("chain", &["Chain, CPU s", "ns/byte"]),
        ("store", &["Chain and store, CPU s", "ns/byte"]),
    ] {
        if stages.contains(stage) {
            heads.extend(head);
        }
    }
    println!("| {} |\n|{}", heads.join(" | "), "---|".repeat(heads.len()));
    for mode in &MODES {
        for signal in SIGNALS {
            let name = format!("{} {signal}", mode.name);
            if !name.contains(&only) {
                continue;
            }
            let (bytes, changed) = stream(mode, signal, seconds);
            let mut row = format!(
                "| {name} | {:.0} | {:.1} |",
                bytes.len() as f64 / seconds / 1e6,
                changed as f64 / seconds / 1e6
            );
            let per = |time: f64, of: f64| time * 1e9 / of;
            if stages.contains("unpack") {
                let (median, text) = spread((0..runs).map(|_| unpack(mode, &bytes)).collect());
                let _ = write!(
                    row,
                    " {text} | {:.3} | {:.1} |",
                    per(median, bytes.len() as f64),
                    per(median, changed as f64)
                );
            }
            for (stage, keeps) in [("chain", false), ("store", true)] {
                if !stages.contains(stage) {
                    continue;
                }
                let ran = (0..runs).map(|_| {
                    let took = if keeps {
                        chain(mode, &bytes, seconds, &mut StoreSink::new(StoreTarget::memory()))
                    } else {
                        chain(mode, &bytes, seconds, &mut Counting::default())
                    };
                    took - pace(&bytes, seconds)
                });
                let (median, text) = spread(ran.collect());
                let _ = write!(row, " {text} | {:.3} |", per(median, bytes.len() as f64));
            }
            println!("{row}");
        }
    }
    println!("load {}", load());
}
