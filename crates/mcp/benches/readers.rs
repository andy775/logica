//! Whether the intake keeps up while the window reads a running capture (issue #396,
//! `docs/development/benchmarks.md`, "Readers beside a capture"). No device is needed: a driver
//! brings a busy signal on 8 channels at 250 MS/s (250 MB/s) as an analyser with 512 MB of its own
//! memory does over a link of 308 MB/s, and drops what does not fit. Beside it run the reads of the
//! window: the live view, one after the other, and the minimap over the whole capture every half
//! second; first by one client, then by 36 at once, as many as a window that did not wait for its
//! answers had under way. It ends with a failure if a sample was dropped.
//!
//! `cargo bench -p logica-mcp --bench readers -- [seconds] [columns] [clients]` (20, 1500, and 1
//! and then 36). It writes as much as it captures to the temporary folder, 5 GB in 20 s, and
//! deletes it.
//!
//! `-- hold [seconds]` holds everything up for that long (60) during a capture, as a command that
//! takes so long does; `-- decoder [seconds]` captures for that long (30) with a live decoder that is
//! slower than the bus. Neither may drop a sample, and the capture ends whole.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use logica_core::Level;
use logica_core::capture::ChannelInfo;
use logica_device::{
    Block, BlockSink, Capabilities, CaptureConfig, CaptureMode, Device, DeviceError, DeviceInfo, RateLimit,
    RunOutcome, StopSignal, VirtualDriver,
};
use logica_engine::{Actor, Engine, EngineConfig, Event};
use logica_mcp::Shared;

const DEVICE: &str = "paced/0";
const CHANNELS: usize = 8;
const RATE_HZ: u64 = 250_000_000;
const RATE: f64 = RATE_HZ as f64;
/// About a millisecond, 32,000 bytes a channel.
const BLOCK: u64 = 256_000;
const BLOCK_BYTES: f64 = (BLOCK / 8) as f64 * CHANNELS as f64;
/// Bytes a second the link brings when the analyser has some waiting, and what the analyser holds.
const LINK: f64 = 308e6;
const HOLDS: f64 = 512e6;

#[derive(Default)]
struct Seen {
    dropped: u64,
    first_drop: Option<f64>,
    longest_wait: Duration,
    most_behind: f64,
}

struct Paced {
    info: DeviceInfo,
    capabilities: Capabilities,
    samples: u64,
    seen: Arc<Mutex<Seen>>,
}

impl Device for Paced {
    fn gone(&mut self) -> bool {
        false
    }

    fn info(&self) -> &DeviceInfo {
        &self.info
    }
    fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }
    fn configure(&mut self, config: &CaptureConfig) -> Result<(), DeviceError> {
        self.samples = config.samples;
        Ok(())
    }
    fn run(&mut self, sink: &mut dyn BlockSink, stop: &StopSignal) -> Result<RunOutcome, DeviceError> {
        let channels: Vec<ChannelInfo> = (0u32..8)
            .map(|index| ChannelInfo {
                index,
                name: format!("CH{index}"),
                colour: None,
                enabled: true,
                threshold_volts: None,
            })
            .collect();
        sink.begin(&channels, &[Level::Low; CHANNELS], RATE)?;
        let busy: Vec<Vec<u64>> = (1u64..=8).map(noise).collect();
        let lost = vec![0u64; busy[0].len()];
        let began = Instant::now();
        let mut ready = began;
        let mut at = 0;
        while at < self.samples && !stop.is_stopped() {
            // a block has to be sampled, and then to come over the link
            let sampled = began + Duration::from_secs_f64((at + BLOCK) as f64 / RATE);
            ready = sampled.max(ready + Duration::from_secs_f64(BLOCK_BYTES / LINK));
            std::thread::sleep(ready.saturating_duration_since(Instant::now()));
            let behind = began.elapsed().as_secs_f64() - at as f64 / RATE;
            let dropped = behind * BLOCK_BYTES / (BLOCK as f64 / RATE) > HOLDS;
            let asked = Instant::now();
            for (slot, words) in busy.iter().enumerate() {
                let words = if dropped { &lost } else { words };
                sink.block(Block::Bits { slot, start: at, words, count: BLOCK })?;
            }
            // what the engine did not take, the link could not bring in that time
            if asked.elapsed() > Duration::from_millis(1) {
                ready = Instant::now();
            }
            let mut seen = self.seen.lock().unwrap();
            seen.longest_wait = seen.longest_wait.max(asked.elapsed());
            seen.most_behind = seen.most_behind.max(behind);
            if dropped {
                seen.dropped += BLOCK;
                seen.first_drop.get_or_insert(at as f64 / RATE);
                ready = sampled;
            }
            at += BLOCK;
        }
        sink.block(Block::Advance { end: at })?;
        Ok(RunOutcome { samples: at, stopped: false })
    }
    fn close(&mut self) {}
}

/// A block of one channel that changes about every other sample.
fn noise(channel: u64) -> Vec<u64> {
    let mut x = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(channel);
    (0..BLOCK / 64)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        })
        .collect()
}

struct Driver(Arc<Mutex<Seen>>);

impl VirtualDriver for Driver {
    fn id(&self) -> &str {
        "paced"
    }
    fn name(&self) -> &str {
        "Paced"
    }
    fn enumerate(&self) -> Vec<DeviceInfo> {
        let mut info = logica_synthetic::SyntheticDriver.enumerate().remove(0);
        info.id = DEVICE.into();
        vec![info]
    }
    fn open(&self, _: &str) -> Result<Box<dyn Device>, DeviceError> {
        let capabilities = Capabilities {
            channels: (0..8).collect(),
            rates_hz: vec![RATE],
            limits: vec![RateLimit {
                max_channels: 8,
                max_rate_hz: RATE,
                modes: Vec::new(),
                max_samples: None,
            }],
            max_samples: None,
            modes: vec![CaptureMode::Stream],
            ..Capabilities::none()
        };
        let info = self.enumerate().remove(0);
        Ok(Box::new(Paced { info, capabilities, samples: 0, seen: self.0.clone() }))
    }
}

fn main() {
    let mut words = std::env::args().skip(1).filter(|a| a != "--bench");
    if let Some(what) = words.next().filter(|w| w == "hold" || w == "decoder") {
        let seconds = words.next().and_then(|s| s.parse().ok());
        return if what == "hold" { hold(seconds.unwrap_or(60)) } else { decoder(seconds.unwrap_or(30)) };
    }
    let mut numbers = std::env::args().skip(1).filter_map(|a| a.parse::<u64>().ok());
    let (seconds, columns) = (numbers.next().unwrap_or(20), numbers.next().unwrap_or(1_500));
    let dropped: u64 = match numbers.next() {
        Some(clients) => capture(seconds, columns, clients),
        None => capture(seconds, columns, 1) + capture(seconds, columns, 36),
    };
    assert_eq!(dropped, 0, "the reads cost samples");
}

/// A capture during which nothing else gets the engine for `seconds`.
fn hold(seconds: u64) {
    let took = beside(seconds + 6, |shared, _| {
        let engine = shared.engine();
        std::thread::sleep(Duration::from_secs(seconds));
        drop(engine);
    });
    println!("everything held up for {:.1} s", took.as_secs_f64());
}

/// A capture with a decoder that has far more to do than there is time.
fn decoder(seconds: u64) {
    let took = beside(seconds, |shared, capture| {
        let uart = json!({ "capture": capture, "protocol": "uart", "roles": { "data": 0 }, "settings": { "baud": 100_000_000 } });
        shared.run(&Actor::User, "decoder.add", uart).unwrap_or_else(|e| panic!("{}", e.message));
    });
    println!("adding the decoder took {:.1} s", took.as_secs_f64());
}

/// Does `work` two seconds into a capture of `seconds`, and checks that the capture ends whole.
fn beside(seconds: u64, work: impl FnOnce(&Shared, &str)) -> Duration {
    let folder = std::env::temp_dir().join(format!("logica-readers-{}", std::process::id()));
    let seen = Arc::new(Mutex::new(Seen::default()));
    let mut engine = Engine::new(EngineConfig { data_dir: Some(folder.clone()), ..EngineConfig::default() });
    engine.add_driver(Box::new(Driver(seen.clone())));
    let shared = Shared::new(engine, false);
    let run = |command: &str, input: Value| {
        shared.run(&Actor::User, command, input).unwrap_or_else(|e| panic!("{command}: {}", e.message))
    };
    let samples = seconds * RATE_HZ / BLOCK * BLOCK;
    let config = json!({ "channels": [0, 1, 2, 3, 4, 5, 6, 7], "sampleRateHz": RATE, "samples": samples, "mode": "stream" });
    run("device.connect", json!({ "device": DEVICE }));
    run("device.configure", json!({ "device": DEVICE, "config": config }));
    let started = run("capture.start", json!({ "device": DEVICE, "wait": false }));
    let capture = started["id"].as_str().expect("a capture has an id");
    let began = Instant::now();
    std::thread::sleep(Duration::from_secs(2));
    let asked = Instant::now();
    work(&shared, capture);
    let took = asked.elapsed();
    while shared.engine().is_capturing() {
        std::thread::sleep(Duration::from_millis(50));
    }
    let ended = began.elapsed().as_secs_f64();
    let session = run("session.get", json!({}));
    let c = &session["captures"][0];
    let seen = seen.lock().unwrap();
    println!(
        "{seconds} s of a busy signal on 8 channels at 250 MS/s: {} after {ended:.1} s with {} of {samples} samples",
        c["state"], c["sampleCount"]
    );
    println!(
        "  the device waited {:.0} ms at most and was {:.2} s behind the signal at most; dropped {:.1} %",
        seen.longest_wait.as_secs_f64() * 1e3,
        seen.most_behind,
        seen.dropped as f64 / samples as f64 * 100.0
    );
    println!("  decoders: {}", c["decoders"].to_string().chars().take(600).collect::<String>());
    let whole = c["state"] == "complete" && c["sampleCount"] == samples && seen.dropped == 0;
    drop(shared);
    std::thread::sleep(Duration::from_millis(200));
    let _ = std::fs::remove_dir_all(&folder);
    assert!(whole, "samples were lost");
    took
}

/// One capture with its readers; the samples dropped.
fn capture(seconds: u64, columns: u64, clients: u64) -> u64 {
    let folder = std::env::temp_dir().join(format!("logica-readers-{}", std::process::id()));
    let seen = Arc::new(Mutex::new(Seen::default()));
    let mut engine = Engine::new(EngineConfig { data_dir: Some(folder.clone()), ..EngineConfig::default() });
    engine.add_driver(Box::new(Driver(seen.clone())));
    let shared = Shared::new(engine, false);
    let run = |command: &str, input: Value| {
        shared.run(&Actor::User, command, input).unwrap_or_else(|e| panic!("{command}: {}", e.message))
    };
    let samples = seconds * RATE_HZ;
    let config = json!({ "channels": [0, 1, 2, 3, 4, 5, 6, 7], "sampleRateHz": RATE, "samples": samples, "mode": "stream" });
    run("device.connect", json!({ "device": DEVICE }));
    run("device.configure", json!({ "device": DEVICE, "config": config }));
    let mut events = shared.events();
    let started = run("capture.start", json!({ "device": DEVICE, "wait": false }));
    let capture = started["id"].as_str().expect("a capture has an id");

    let (count, done) = (AtomicU64::new(0), AtomicBool::new(false));
    let read = |from: u64, to: u64| {
        let asked = Instant::now();
        run("waveform.get", json!({ "capture": capture, "from": from, "to": to, "buckets": columns }));
        (asked, asked.elapsed())
    };
    let (live, minimap) = std::thread::scope(|scope| {
        let live = scope.spawn(|| {
            let (mut times, mut last) = (Vec::new(), 0);
            while !done.load(Relaxed) {
                let now = count.load(Relaxed);
                if now == last {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                last = now;
                times.push(read(now.saturating_sub(RATE_HZ / 2), now));
            }
            times
        });
        let overview = || {
            let mut times = Vec::new();
            while !done.load(Relaxed) {
                if count.load(Relaxed) > 0 {
                    times.push(read(0, count.load(Relaxed)));
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            times
        };
        let minimaps: Vec<_> = (0..clients).map(|_| scope.spawn(overview)).collect();
        loop {
            match events.blocking_recv() {
                Ok(Event::CaptureProgress { samples, .. }) => count.store(samples, Relaxed),
                Ok(Event::CaptureDone { .. }) => break,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                _ => {}
            }
        }
        done.store(true, Relaxed);
        (live.join().unwrap(), minimaps.into_iter().flat_map(|m| m.join().unwrap()).collect::<Vec<_>>())
    });

    println!(
        "{seconds} s of a busy signal on 8 channels at 250 MS/s, {columns} columns, {clients} minimaps at once"
    );
    for (what, mut times) in [("live view", live), ("minimap", minimap)] {
        times.sort();
        let (early, late) = times.split_at(times.len() / 2);
        for (when, part) in [("first half", early), ("second half", late)] {
            let mut ms: Vec<f64> = part.iter().map(|(_, took)| took.as_secs_f64() * 1e3).collect();
            ms.sort_by(f64::total_cmp);
            let (median, most) =
                (ms.get(ms.len() / 2).copied().unwrap_or(0.0), ms.last().copied().unwrap_or(0.0));
            println!("  {what}, {when}: {} reads, median {median:.1} ms, longest {most:.1} ms", ms.len());
        }
    }
    let seen = seen.lock().unwrap();
    println!(
        "  the device waited {:.0} ms at most and was {:.2} s behind the signal at most",
        seen.longest_wait.as_secs_f64() * 1e3,
        seen.most_behind
    );
    println!(
        "  dropped {:.1} %, first after {:?} s",
        seen.dropped as f64 / samples as f64 * 100.0,
        seen.first_drop
    );
    drop(shared);
    std::thread::sleep(Duration::from_millis(200));
    let _ = std::fs::remove_dir_all(&folder);
    seen.dropped
}
