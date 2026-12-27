//! A capture started without waiting joins the session when its device delivers the first data,
//! because only then are its channels, sample rate and first levels known. Until then a command
//! that names it says so, instead of claiming there is no such capture.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use logica_core::Level;
use logica_core::capture::ChannelInfo;
use logica_device::{
    Block, BlockSink, Capabilities, CaptureConfig, Device, DeviceError, DeviceInfo, RunOutcome, StopSignal,
    VirtualDriver,
};
use logica_engine::{Actor, Engine, EngineConfig, Event, Invocation};

const SLOW: &str = "slow/begin";

/// A device that begins its capture only when the test lets it.
struct Slow {
    inner: Box<dyn Device>,
    info: DeviceInfo,
    go: Arc<AtomicBool>,
}

impl Device for Slow {
    fn gone(&mut self) -> bool {
        false
    }

    fn info(&self) -> &DeviceInfo {
        &self.info
    }
    fn capabilities(&self) -> &Capabilities {
        self.inner.capabilities()
    }
    fn configure(&mut self, c: &CaptureConfig) -> Result<(), DeviceError> {
        self.inner.configure(c)
    }
    fn run(&mut self, sink: &mut dyn BlockSink, stop: &StopSignal) -> Result<RunOutcome, DeviceError> {
        while !self.go.load(Ordering::SeqCst) {
            if stop.is_stopped() {
                return Ok(RunOutcome { samples: 0, stopped: true });
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let ch =
            ChannelInfo { index: 0, name: "CH0".into(), colour: None, enabled: true, threshold_volts: None };
        sink.begin(&[ch], &[Level::Low], 1e6)?;
        sink.block(Block::Transitions { slot: 0, edges: &[10] })?;
        sink.block(Block::Advance { end: 100 })?;
        Ok(RunOutcome { samples: 100, stopped: false })
    }
    fn close(&mut self) {}
}

#[derive(Default)]
struct SlowDriver {
    go: Arc<AtomicBool>,
    /// How often the engine asked which devices there are.
    looks: Arc<AtomicU32>,
}

impl VirtualDriver for SlowDriver {
    fn id(&self) -> &str {
        SLOW
    }
    fn name(&self) -> &str {
        "Slow device"
    }
    fn hotplug(&self) -> bool {
        true
    }
    fn enumerate(&self) -> Vec<DeviceInfo> {
        self.looks.fetch_add(1, Ordering::SeqCst);
        let mut info = logica_synthetic::SyntheticDriver.enumerate().remove(0);
        info.id = SLOW.into();
        info.driver = SLOW.into();
        vec![info]
    }
    fn open(&self, _: &str) -> Result<Box<dyn Device>, DeviceError> {
        let inner = logica_synthetic::SyntheticDriver.open("synthetic/mix")?;
        Ok(Box::new(Slow { inner, info: self.enumerate().remove(0), go: self.go.clone() }))
    }
}

fn run(e: &mut Engine, command: &str, input: Value) -> Result<Value, String> {
    e.execute(&Actor::User, &Invocation { command: command.into(), input }).map_err(|x| x.message)
}

#[test]
fn a_command_on_a_capture_that_has_not_begun_says_so_and_works_once_it_has() {
    let go = Arc::new(AtomicBool::new(false));
    let mut e = Engine::new(EngineConfig { synthetic: true, ..EngineConfig::default() });
    e.add_driver(Box::new(SlowDriver { go: go.clone(), ..SlowDriver::default() }));
    let rx = e.subscribe();
    run(&mut e, "device.list", json!({})).unwrap();
    run(&mut e, "device.connect", json!({ "device": SLOW })).unwrap();
    run(
        &mut e,
        "device.configure",
        json!({ "device": SLOW, "config": { "channels": [0], "sampleRateHz": 1e8, "samples": 100, "mode": "stream" } }),
    )
    .unwrap();
    let o = run(&mut e, "capture.start", json!({ "device": SLOW, "wait": false })).unwrap();
    let id = o["id"].as_str().unwrap().to_string();

    let add = json!({ "capture": id, "protocol": "uart", "roles": { "data": 0 } });
    let said = run(&mut e, "decoder.add", add.clone()).unwrap_err();
    assert!(said.contains("has started but the device has not delivered its first data yet"), "{said}");
    assert!(said.contains(&format!("\"{id}\"")), "{said}");
    // a capture that never existed is still just missing
    let other =
        run(&mut e, "decoder.add", json!({ "capture": "c99", "protocol": "uart", "roles": { "data": 0 } }));
    assert!(other.unwrap_err().contains("There is no capture \"c99\""));
    // the mutating edits refuse the same way
    let m = run(&mut e, "marker.add", json!({ "capture": id, "at": 5, "label": "x" })).unwrap_err();
    assert!(m.contains("has not delivered its first data yet"), "{m}");

    go.store(true, Ordering::SeqCst);
    until_done(&mut e, &rx, &id);
    run(&mut e, "decoder.add", add).unwrap();
}

/// A driver can take a second to say which devices there are, and while the engine waits for it,
/// nothing takes in what the capture's device brings: samples would be lost (issue #396).
#[test]
fn no_driver_is_asked_for_devices_while_a_capture_runs() {
    let (go, looks) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicU32::new(0)));
    let mut e = Engine::new(EngineConfig::default());
    e.add_driver(Box::new(SlowDriver { go: go.clone(), looks: looks.clone() }));
    let rx = e.subscribe();
    run(&mut e, "device.list", json!({})).unwrap();
    run(&mut e, "device.connect", json!({ "device": SLOW })).unwrap();
    let config = json!({ "channels": [0], "sampleRateHz": 1e8, "samples": 100, "mode": "stream" });
    run(&mut e, "device.configure", json!({ "device": SLOW, "config": config })).unwrap();
    let o = run(&mut e, "capture.start", json!({ "device": SLOW, "wait": false })).unwrap();

    let before = looks.load(Ordering::SeqCst);
    let listed = run(&mut e, "device.list", json!({})).unwrap();
    assert_eq!(listed["devices"][0]["info"]["id"], SLOW);
    assert_eq!(listed["devices"][0]["capturing"], true);
    let said = run(&mut e, "device.connect", json!({ "device": "slow/other" })).unwrap_err();
    assert!(said.contains("when the running capture has ended"), "{said}");
    assert_eq!(looks.load(Ordering::SeqCst), before, "a driver was asked beside the capture");

    go.store(true, Ordering::SeqCst);
    until_done(&mut e, &rx, o["id"].as_str().unwrap());
    let listed = run(&mut e, "device.list", json!({})).unwrap();
    assert_eq!(listed["devices"][0]["capturing"], false);
    assert!(looks.load(Ordering::SeqCst) > before, "and again after it");
}

fn until_done(e: &mut Engine, rx: &Receiver<Event>, id: &str) {
    let began = Instant::now();
    loop {
        e.poll();
        if rx.try_iter().any(|ev| matches!(ev, Event::CaptureDone { capture, .. } if capture == id)) {
            break;
        }
        assert!(began.elapsed() < Duration::from_secs(30), "the capture did not end");
        std::thread::sleep(Duration::from_millis(2));
    }
}
