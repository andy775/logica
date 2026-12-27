//! How a capture ends after the engine was busy for long: the device fails, its driver panics, the
//! capture is stopped or closed, or it kept only its newest part. The device goes on meanwhile, and
//! the capture has every sample that arrived (ADR 0024, issue #396).

#![allow(clippy::cast_possible_truncation)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use logica_core::Level;
use logica_core::capture::ChannelInfo;
use logica_device::{
    Block, BlockSink, Capabilities, CaptureConfig, CaptureMode, Device, DeviceError, DeviceInfo, RateLimit,
    RunOutcome, StopSignal, VirtualDriver,
};
use logica_engine::live::QUEUE_BYTES;
use logica_engine::{Actor, Engine, EngineConfig, Invocation};

/// Only a test that fails waits this long.
const SOON: Duration = Duration::from_secs(60);
const RATE: f64 = 100e6;
/// Samples a block, 1 MiB of bits.
const BLOCK: u64 = 1 << 23;

/// What happens to the device at block `LONG`.
#[derive(Clone, Copy, PartialEq)]
enum Ends {
    /// Nothing: it goes on.
    No,
    /// It is unplugged after channel 0 of the block arrived.
    Unplugged,
    /// Its driver panics there.
    Panic,
}

/// What a device did.
#[derive(Default)]
struct Seen {
    blocks: AtomicU64,
    done: AtomicBool,
}

/// One busy channel and a UART line, as fast as they are taken.
struct Fast {
    info: DeviceInfo,
    capabilities: Capabilities,
    samples: u64,
    seen: Arc<Seen>,
    ends: Ends,
}

/// 1 MiB of a signal that changes about every other sample; each block is turned by its number.
fn noise() -> Vec<u64> {
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let word = |_| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    (0..BLOCK / 64).map(word).collect()
}

fn block(noise: &[u64], n: u64) -> Vec<u64> {
    noise.iter().map(|w| w.rotate_left((n % 64) as u32) ^ n).collect()
}

/// The edges of the UART line in block `n`: a byte 0x55 at 1 MBd every 20 us.
fn uart(n: u64) -> Vec<u64> {
    let (from, to) = (n * BLOCK, (n + 1) * BLOCK);
    let edges =
        (from / 2_000..=to / 2_000).flat_map(|b| (0..10u64).map(move |bit| b * 2_000 + 100 + bit * 100));
    edges.filter(|e| (from..to).contains(e)).collect()
}

impl Device for Fast {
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
        struct Done(Arc<Seen>);
        impl Drop for Done {
            fn drop(&mut self) {
                self.0.done.store(true, Ordering::Release);
            }
        }
        let _done = Done(self.seen.clone());
        let channel = |index: u32| ChannelInfo {
            index,
            name: format!("CH{index}"),
            colour: None,
            enabled: true,
            threshold_volts: None,
        };
        sink.begin(&[channel(0), channel(1)], &[Level::Low, Level::High], RATE)?;
        let noise = noise();
        let mut n = 0;
        while n * BLOCK < self.samples && !stop.is_stopped() {
            sink.block(Block::Bits { slot: 0, start: n * BLOCK, words: &block(&noise, n), count: BLOCK })?;
            match self.ends {
                Ends::Unplugged if n == LONG => return Err(DeviceError::new("The device was unplugged.")),
                Ends::Panic if n == LONG => panic!("a driver bug, on purpose"),
                _ => {}
            }
            sink.block(Block::Transitions { slot: 1, edges: &uart(n) })?;
            n += 1;
            sink.block(Block::Advance { end: n * BLOCK })?;
            self.seen.blocks.store(n, Ordering::Release);
        }
        Ok(RunOutcome { samples: n * BLOCK, stopped: stop.is_stopped() })
    }
    fn close(&mut self) {}
}

struct Driver(String, Arc<Seen>, Ends);

impl VirtualDriver for Driver {
    fn id(&self) -> &str {
        &self.0
    }
    fn name(&self) -> &str {
        "Fast"
    }
    fn enumerate(&self) -> Vec<DeviceInfo> {
        let mut info = logica_synthetic::SyntheticDriver.enumerate().remove(0);
        (info.id, info.driver) = (self.0.clone(), self.0.clone());
        vec![info]
    }
    fn open(&self, _: &str) -> Result<Box<dyn Device>, DeviceError> {
        let limit = RateLimit { max_channels: 2, max_rate_hz: RATE, modes: Vec::new(), max_samples: None };
        let capabilities = Capabilities {
            channels: vec![0, 1],
            rates_hz: vec![RATE],
            limits: vec![limit],
            max_samples: None,
            modes: vec![CaptureMode::Stream],
            ..Capabilities::none()
        };
        let info = self.enumerate().remove(0);
        Ok(Box::new(Fast { info, capabilities, samples: 0, seen: self.1.clone(), ends: self.2 }))
    }
}

fn run(e: &mut Engine, command: &str, input: Value) -> Value {
    e.execute(&Actor::User, &Invocation { command: command.into(), input })
        .unwrap_or_else(|x| panic!("{command}: {}", x.message))
}

/// Starts a capture that goes on until something ends it; returns its id and what its device does.
fn start(e: &mut Engine, ends: Ends, keep: Option<Value>) -> (String, Arc<Seen>) {
    let seen = Arc::new(Seen::default());
    e.add_driver(Box::new(Driver(DEVICE.into(), seen.clone(), ends)));
    run(e, "device.list", json!({}));
    run(e, "device.connect", json!({ "device": DEVICE }));
    let config = json!({ "channels": [0, 1], "sampleRateHz": RATE, "samples": ENDLESS, "mode": "stream" });
    run(e, "device.configure", json!({ "device": DEVICE, "config": config }));
    let mut input = json!({ "device": DEVICE, "wait": false });
    if let Some(keep) = keep {
        input["keep"] = keep;
    }
    (run(e, "capture.start", input)["id"].as_str().unwrap().to_string(), seen)
}

fn until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let began = Instant::now();
    while !done() {
        if began.elapsed() > limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

fn poll_to_the_end(e: &mut Engine) {
    let ended = until(SOON, || {
        e.poll();
        !e.is_capturing()
    });
    assert!(ended, "the capture does not end");
}

fn state(e: &mut Engine, capture: &str) -> Value {
    let s = run(e, "session.get", json!({}));
    s["captures"].as_array().unwrap().iter().find(|c| c["id"] == capture).unwrap().clone()
}

/// Checks every sample of both channels from the first one kept on, through the saved file.
/// Returns the first.
fn has_everything(e: &mut Engine, capture: &str, blocks: u64) -> u64 {
    static FILES: AtomicU64 = AtomicU64::new(0);
    let n = FILES.fetch_add(1, Ordering::Relaxed);
    let name = format!("logica-intake-ends-{}-{n}.lacap", std::process::id());
    let file = std::env::temp_dir().join(name);
    run(e, "file.save", json!({ "capture": capture, "path": file }));
    let backing = Arc::new(logica_formats::fs::StdFile::open(&file).unwrap());
    let store = logica_core::lacap::open(backing, 64 << 20).unwrap().store;
    assert_eq!(store.sample_count(), blocks * BLOCK);
    let first = store.first_sample();
    assert!(first.is_multiple_of(BLOCK), "{first}");
    let noise = noise();
    let mut level = if first == 0 { 0 } else { block(&noise, first / BLOCK - 1).last().unwrap() >> 63 };
    for n in first / BLOCK..blocks {
        let (from, to) = (n * BLOCK, (n + 1) * BLOCK);
        let mut edges = Vec::new();
        for (k, w) in block(&noise, n).into_iter().enumerate() {
            let mut changes = w ^ (w << 1 | level);
            level = w >> 63;
            while changes != 0 {
                edges.push(from + k as u64 * 64 + u64::from(changes.trailing_zeros()));
                changes &= changes - 1;
            }
        }
        // a level at sample 0 is the one the capture begins with, not a change
        edges.retain(|&e| e > first);
        let mut found = store.edges_in(0, from, to).unwrap();
        found.retain(|&e| e > first);
        assert!(found == edges, "channel 0, block {n}, the first {first}");
        assert!(store.edges_in(1, from, to).unwrap() == uart(n), "channel 1, block {n}");
    }
    let _ = std::fs::remove_file(&file);
    first
}

const DEVICE: &str = "ends/a";
/// Twice what the queue between device and engine holds.
const LONG: u64 = 2 * QUEUE_BYTES as u64 / (BLOCK / 8);
/// More samples than any of these captures gets to.
const ENDLESS: u64 = BLOCK << 16;

fn engine() -> Engine {
    Engine::new(engine_config())
}

fn engine_config() -> EngineConfig {
    EngineConfig { intake_thread: true, ..EngineConfig::default() }
}

/// Nothing calls the engine until the device came to block `LONG`, as while a long command runs.
fn a_long_command(seen: &Seen) {
    let there = || seen.done.load(Ordering::Acquire) || seen.blocks.load(Ordering::Acquire) > LONG;
    assert!(until(SOON, there), "the device waits for the engine");
}

#[test]
fn a_device_unplugged_during_a_command_leaves_every_sample_both_channels_have() {
    let e = &mut engine();
    let (capture, seen) = start(e, Ends::Unplugged, None);
    a_long_command(&seen);
    poll_to_the_end(e);
    let c = state(e, &capture);
    assert_eq!(c["state"], "aborted");
    assert!(c["failure"].as_str().unwrap().contains("unplugged"), "{c}");
    assert_eq!(has_everything(e, &capture, LONG), 0);
}

#[test]
fn a_driver_that_panics_during_a_command_leaves_every_sample_both_channels_have() {
    let e = &mut engine();
    let (capture, seen) = start(e, Ends::Panic, None);
    a_long_command(&seen);
    poll_to_the_end(e);
    assert_eq!(state(e, &capture)["state"], "aborted");
    assert_eq!(has_everything(e, &capture, LONG), 0);
}

#[test]
fn a_stop_after_a_long_command_keeps_everything_and_frees_the_device() {
    let e = &mut engine();
    let (capture, seen) = start(e, Ends::No, None);
    a_long_command(&seen);
    let began = Instant::now();
    run(e, "capture.stop", json!({ "device": DEVICE }));
    assert!(began.elapsed() < Duration::from_secs(20), "the stop took {:?}", began.elapsed());
    assert!(seen.done.load(Ordering::Acquire) && !e.is_capturing());
    let blocks = seen.blocks.load(Ordering::Acquire);
    assert_eq!(state(e, &capture)["state"], "aborted");
    assert_eq!(has_everything(e, &capture, blocks), 0);
    // the device is back for the next one
    run(e, "capture.start", json!({ "device": DEVICE, "wait": false }));
    run(e, "capture.stop", json!({ "device": DEVICE }));
}

#[test]
fn closing_a_capture_after_a_long_command_ends_its_device() {
    let e = &mut engine();
    let (capture, seen) = start(e, Ends::No, None);
    a_long_command(&seen);
    run(e, "capture.close", json!({ "capture": capture }));
    assert!(seen.done.load(Ordering::Acquire) && !e.is_capturing());
    let s = run(e, "session.get", json!({}));
    assert!(s["captures"].as_array().unwrap().is_empty(), "{s}");
}

#[test]
fn a_ring_read_at_its_oldest_part_beside_the_device_keeps_the_newest_samples_right() {
    // with its working file in segments, as in the app
    let dir = std::env::temp_dir().join(format!("logica-intake-ends-{}", std::process::id()));
    let config = EngineConfig { data_dir: Some(dir.clone()), cache_budget: 8 << 20, ..engine_config() };
    let e = &mut Engine::new(config);
    let (capture, seen) = start(e, Ends::No, Some(json!({ "seconds": 1.0 })));
    a_long_command(&seen);
    let (mut dropped, mut reads) = (0, 0);
    let mut last = 0;
    while seen.blocks.load(Ordering::Acquire) < 4 * LONG {
        assert!(!seen.done.load(Ordering::Acquire), "the capture ended by itself");
        let s = state(e, &capture);
        let first = s["firstSample"].as_u64().unwrap_or(0);
        assert!(first >= last, "the first sample went back from {last} to {first}");
        dropped += u32::from(first > last);
        last = first;
        // the oldest part, at the resolution that reads the chunks themselves
        let oldest = json!({ "capture": capture, "from": first, "to": first + 4_000, "buckets": 500 });
        run(e, "waveform.get", oldest);
        reads += 1;
    }
    run(e, "capture.stop", json!({ "device": DEVICE }));
    let blocks = seen.blocks.load(Ordering::Acquire);
    let first = has_everything(e, &capture, blocks);
    let kept = blocks * BLOCK - first;
    println!("{reads} reads, dropped {dropped} times, kept {kept} of {}", blocks * BLOCK);
    assert!(dropped > 0 && kept >= RATE as u64 && kept < 4 * RATE as u64, "{kept} samples kept");
    let _ = std::fs::remove_dir_all(dir);
}
