//! A ring capture says the same before and after it is saved and opened again (issue #230): every
//! decoder, stacked decoder and virtual analog channel holds what decoding the kept samples alone
//! gives, wherever the cut fell in the traffic, and nothing that began before the cut. With
//! `keep.wholePackets` (issue #378) every decoder begins at its first whole packet there instead,
//! where it says what a decode that never lost anything says, and that too survives the file.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use logica_core::capture::ChannelInfo;
use logica_core::store::edges::{Edge, EdgeBatch};
use logica_core::{Level, Sample};
use logica_device::{
    Block, BlockSink, Capabilities, CaptureConfig, Device, DeviceError, DeviceInfo, RunOutcome, StopSignal,
    VirtualDriver,
};
use logica_engine::{Actor, Engine, EngineConfig, Event, Invocation};
use logica_protocols::analyse::{analyse_capture, bind_roles, decoding_protocol};
use logica_protocols::examples::EXAMPLES;
use logica_protocols::stream::{DecoderSetup, collect_into};
use logica_protocols::synth::{
    GenCapture, I2cTransfer, Lane, UartOptions, i2c_transaction, make_capture, spi_frame, text_bytes,
    uart_send,
};
use logica_protocols::types::{DecodeResult, Frame, Packet, Roles, SettingSpec, Settings};

const C: u64 = 1 << 24;
const PLAYER: &str = "ring/player";

/// SplitMix64: the same numbers on every platform.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % n
    }
}

fn run(e: &mut Engine, command: &str, input: Value) -> Value {
    e.execute(&Actor::User, &Invocation { command: command.into(), input })
        .unwrap_or_else(|x| panic!("{command}: {}", x.message))
}

/// Plays a generated capture, as far as `allowed` says: the test lets the engine take each piece
/// in, and drop what the ring no longer keeps, before the next one.
struct Player {
    info: DeviceInfo,
    capabilities: Capabilities,
    signal: Arc<GenCapture>,
    allowed: Arc<AtomicU64>,
}

impl Device for Player {
    fn gone(&mut self) -> bool {
        false
    }

    fn info(&self) -> &DeviceInfo {
        &self.info
    }
    fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }
    fn configure(&mut self, _: &CaptureConfig) -> Result<(), DeviceError> {
        Ok(())
    }
    fn run(&mut self, sink: &mut dyn BlockSink, _: &StopSignal) -> Result<RunOutcome, DeviceError> {
        let g = self.signal.clone();
        let channels: Vec<ChannelInfo> = g.meta().channels;
        let initial: Vec<Level> = g.channels.iter().map(|c| c.2.initial).collect();
        sink.begin(&channels, &initial, g.rate)?;
        let mut at = 0;
        while at < g.sample_count {
            let end = self.allowed.load(Ordering::SeqCst).min(g.sample_count);
            if end == at {
                std::thread::sleep(Duration::from_micros(200));
                continue;
            }
            for (slot, (_, _, lane)) in g.channels.iter().enumerate() {
                let (a, b) =
                    (lane.edges.partition_point(|&e| e < at), lane.edges.partition_point(|&e| e < end));
                sink.block(Block::Transitions { slot, edges: &lane.edges[a..b] })?;
            }
            sink.block(Block::Advance { end })?;
            at = end;
        }
        Ok(RunOutcome { samples: g.sample_count, stopped: false })
    }
    fn close(&mut self) {}
}

struct PlayerDriver(Arc<GenCapture>, Arc<AtomicU64>);

impl VirtualDriver for PlayerDriver {
    fn id(&self) -> &str {
        PLAYER
    }
    fn name(&self) -> &str {
        "Player"
    }
    fn enumerate(&self) -> Vec<DeviceInfo> {
        let mut info = logica_synthetic::SyntheticDriver.enumerate().remove(0);
        info.id = PLAYER.into();
        info.driver = PLAYER.into();
        vec![info]
    }
    fn open(&self, _: &str) -> Result<Box<dyn Device>, DeviceError> {
        let inner = logica_synthetic::SyntheticDriver.open("synthetic/mix")?;
        Ok(Box::new(Player {
            info: self.enumerate().remove(0),
            capabilities: inner.capabilities().clone(),
            signal: self.0.clone(),
            allowed: self.1.clone(),
        }))
    }
}

/// A decoder of the test: protocol, roles, settings, and a protocol stacked on it.
#[derive(Clone)]
struct Decode {
    protocol: String,
    roles: Roles,
    settings: Settings,
    stacked: Option<&'static str>,
}

fn decode(protocol: &str, roles: &[(&str, u32)], settings: Value, stacked: Option<&'static str>) -> Decode {
    Decode {
        protocol: protocol.into(),
        roles: roles.iter().map(|&(k, c)| (k.to_string(), Some(c))).collect(),
        settings: serde_json::from_value(settings).unwrap(),
        stacked,
    }
}

/// One stretch of traffic, what decodes it, and the analog channels read from it.
struct Traffic {
    name: &'static str,
    burst: GenCapture,
    decoders: Vec<Decode>,
    analog: Vec<Value>,
}

/// UART lines and an endless UART without a gap, SPI flash commands (with and without the chip
/// select) and an I2C memory, all at once.
fn buses() -> Traffic {
    let rate = 50e6;
    let (mut lines, mut dense) = (Lane::high(rate), Lane::high(rate));
    let mut t = 2e-6;
    for text in ["first line\n", "a second, longer line\n", "third\n"] {
        t = uart_send(&mut lines, t, &text_bytes(text), UartOptions::baud(1e6)) + 40e-6;
    }
    let end = t;
    let bytes: Vec<u8> = (0..50u8).map(|i| i.wrapping_mul(37) ^ 0x5a).collect();
    uart_send(&mut dense, 1e-6, &bytes, UartOptions::baud(1e6));

    let (mut clk, mut cs) = (Lane::low(rate), Lane::high(rate));
    let (mut mosi, mut miso) = (Lane::low(rate), Lane::low(rate));
    let mut read = vec![0x03, 0x00, 0x10, 0x00];
    read.extend([0u8; 16]);
    let mut answer = vec![0u8; 4];
    answer.extend(b"SIXTEEN BYTES OK");
    let commands: [(&[u8], &[u8]); 4] = [
        (&[0x9f, 0, 0, 0], &[0, 0xef, 0x40, 0x18]),
        (&[0x06], &[0]),
        (&read, &answer),
        (&[0x05, 0], &[0, 2]),
    ];
    let mut t = 3e-6;
    for (out, inp) in commands {
        t = spi_frame(&mut clk, Some(&mut cs), Some(&mut mosi), Some(&mut miso), t, 2e6, 0, out, inp, true)
            + 20e-6;
    }
    let (mut scl, mut sda) = (Lane::high(rate), Lane::high(rate));
    let transfer = |read, data: &[u8]| I2cTransfer { address: 0x50, read, data: data.into(), nack: false };
    let mut t = 4e-6;
    for (at, data) in [(0x10u8, b"abcd"), (0x20, b"efgh")] {
        t = i2c_transaction(&mut scl, &mut sda, t, 1e6, &[transfer(false, &[at]), transfer(true, data)])
            + 15e-6;
    }
    let burst = make_capture(
        "buses",
        rate,
        end,
        vec![
            (0, "TX", lines),
            (1, "DENSE", dense),
            (2, "CLK", clk),
            (3, "CS", cs),
            (4, "MOSI", mosi),
            (5, "MISO", miso),
            (6, "SCL", scl),
            (7, "SDA", sda),
        ],
    );
    let spi = [("clk", 2), ("cs", 3), ("mosi", 4), ("miso", 5)];
    Traffic {
        name: "buses",
        burst,
        decoders: vec![
            decode("uart", &[("data", 0)], json!({ "baud": 1e6 }), None),
            decode("uart", &[("data", 1)], json!({ "baud": 1e6 }), None),
            decode("spi", &spi, json!({ "mode": "0" }), Some("spi-flash")),
            decode("spi", &[("clk", 2), ("mosi", 4)], json!({ "mode": "0" }), None),
            decode("i2c", &[("scl", 6), ("sda", 7)], json!({}), Some("i2c-eeprom")),
        ],
        analog: vec![
            json!({ "source": "spi-adc", "roles": { "clk": 2, "cs": 3, "miso": 5 }, "settings": { "bits": 8 },
                    "scaling": { "kind": "range", "low": 0, "high": 3.3 } }),
            json!({ "source": "pwm", "roles": { "signal": 2 }, "scaling": { "kind": "range", "low": 0, "high": 100 } }),
        ],
    }
}

/// The generated example of each other protocol, decoded as detection finds it.
fn examples() -> Vec<Traffic> {
    let registry = logica_protocols::registry();
    let one = |x: &logica_protocols::examples::Example| {
        let burst = (x.build)();
        let found = analyse_capture(&burst.store().unwrap(), &burst.meta(), &registry).unwrap();
        let decoders: Vec<Decode> = found
            .chosen()
            .map(|d| Decode {
                protocol: d.protocol_id.clone(),
                roles: d.roles.clone(),
                settings: d.settings.clone(),
                stacked: None,
            })
            .collect();
        assert!(!decoders.is_empty(), "{}", x.id);
        Traffic { name: x.id, burst, decoders, analog: Vec::new() }
    };
    EXAMPLES.iter().map(one).collect()
}

/// `burst` once per start in `starts`, in a capture of `samples`. The levels go back to where they
/// began after each.
fn repeated(burst: &GenCapture, starts: &[Sample], samples: Sample) -> GenCapture {
    let mut g = burst.clone();
    g.sample_count = samples;
    for (_, _, lane) in &mut g.channels {
        let mut one = std::mem::take(&mut lane.edges);
        if one.len() % 2 == 1 {
            one.push(burst.sample_count + 1);
        }
        lane.edges = starts.iter().flat_map(|s| one.iter().map(move |e| s + e)).collect();
    }
    g
}

/// What decoder `d` says given only the samples of `g` from `first` on (and the level each channel
/// had just before, as the store keeps it): the decoder itself, without a store or a ring.
fn kept_alone(g: &GenCapture, first: Sample, d: &Decode) -> DecodeResult {
    let registry = logica_protocols::registry();
    let p = decoding_protocol(&registry, &d.protocol).unwrap();
    let (mut channels, mut start_levels, mut edges) = (Vec::new(), Vec::new(), Vec::new());
    for (i, (bound, slot)) in bind_roles(p, &g.meta(), &d.roles).unwrap().into_iter().enumerate() {
        let lane = &g.channels[slot].2;
        let mut level = lane.initial;
        for &sample in &lane.edges {
            level = !level;
            if sample >= first {
                edges.push(Edge { sample, slot: u8::try_from(i).unwrap(), level });
            }
        }
        let before = lane.edges.partition_point(|&e| e < first);
        start_levels.push(if before % 2 == 1 { !lane.initial } else { lane.initial });
        channels.push(bound);
    }
    edges.sort_by_key(|e| (e.sample, e.slot));
    let settings = SettingSpec::with_defaults(p.settings(), &d.settings);
    let setup = DecoderSetup { sample_rate_hz: g.rate, start: first, start_levels, channels, settings };
    let mut decoder = p.decoder(&setup, None).unwrap();
    decoder.push(&EdgeBatch { edges, end: g.sample_count });
    decoder.finish(g.sample_count);
    let mut r = DecodeResult::default();
    collect_into(&mut r, decoder.drain());
    // a JTAG state that ends where it began, at the cut, has no sample: `decoder.frames` lists none
    r.frames.retain_from(0, |f| f.end > first);
    r
}

/// Every frame and packet of a decoder.
fn decoded(e: &mut Engine, capture: &str, decoder: &str) -> (Vec<Frame>, Vec<Packet>) {
    let (mut frames, mut packets) = (Vec::new(), Vec::new());
    for whole in [false, true] {
        let mut cursor = Value::Null;
        loop {
            let ask = json!({ "capture": capture, "decoder": decoder, "packets": whole, "cursor": cursor, "limit": 1000 });
            let o = run(e, "decoder.frames", ask);
            frames.extend(serde_json::from_value::<Vec<Frame>>(o["frames"].clone()).unwrap());
            for p in o["packets"].as_array().unwrap() {
                packets.push(serde_json::from_value::<Packet>(p["packet"].clone()).unwrap());
            }
            cursor = o["nextCursor"].clone();
            if cursor.is_null() {
                break;
            }
        }
    }
    (frames, packets)
}

fn summary(e: &mut Engine, id: &str) -> Value {
    let s = run(e, "session.get", json!({}));
    s["captures"].as_array().unwrap().iter().find(|c| c["id"] == id).cloned().unwrap()
}

/// All a capture says that is derived from its samples: its decoders' and analog channels'
/// summaries, every frame and packet, every value, and its first sample.
fn derived(e: &mut Engine, id: &str) -> BTreeMap<String, Value> {
    let c = summary(e, id);
    let (first, samples) = (c["firstSample"].as_u64().unwrap_or(0), c["sampleCount"].as_u64().unwrap());
    let mut all = BTreeMap::from([("first".to_string(), json!(first))]);
    for d in c["decoders"].as_array().unwrap() {
        let did = d["id"].as_str().unwrap();
        let (frames, packets) = decoded(e, id, did);
        all.insert(format!("{did} summary"), d.clone());
        all.insert(format!("{did} frames"), json!(frames));
        all.insert(format!("{did} packets"), json!(packets));
    }
    for a in c["analog"].as_array().unwrap() {
        let aid = a["id"].as_str().unwrap();
        let v = json!({ "capture": id, "analog": aid, "from": first, "to": samples, "buckets": 8192 });
        all.insert(format!("{aid} values"), run(e, "analog.values", v));
        all.insert(format!("{aid} summary"), a.clone());
    }
    all.insert("detected".into(), run(e, "analysis.detect", json!({ "capture": id })));
    for from in [0, first] {
        let v = json!({ "capture": id, "from": from, "to": samples, "buckets": 5000 });
        all.insert(format!("waveform from {from}"), run(e, "waveform.get", v));
    }
    all
}

fn same(a: &BTreeMap<String, Value>, b: &BTreeMap<String, Value>, what: &str) {
    assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>(), "{what}");
    for (k, v) in a {
        if v != &b[k] {
            let n = |v: &Value| v.as_array().map_or(0, Vec::len);
            let list = [v, &b[k]].map(|v| v.as_array().cloned().unwrap_or_else(|| vec![v.clone()]));
            let at = list[0].iter().zip(&list[1]).position(|(x, y)| x != y);
            let shown = at.map(|i| format!("{}\n  then {}", list[0][i], list[1][i]));
            panic!("{what}: {k} differs ({} and {} entries): {shown:?}", n(v), n(&b[k]));
        }
    }
}

/// Where the decoders of a ring that starts them at whole packets began, over all cases.
#[derive(Default)]
struct Starts {
    /// At a packet, by protocol.
    whole: BTreeMap<String, usize>,
    /// At a byte or beside the point of other settings, by protocol.
    unsure: BTreeMap<String, usize>,
    /// At the cut, as nothing was found, by protocol.
    at_cut: BTreeMap<String, usize>,
}

/// A decoder began at `start` in the kept part of `g`: from there on it says what a decode of the
/// whole signal says, and it passed over no packet that is whole.
fn check_start(g: &GenCapture, d: &Decode, first: Sample, start: &Value, frames: &[Frame], n: &mut Starts) {
    let (at, certain) = (start["at"].as_u64().unwrap(), start["certain"].as_bool().unwrap());
    let because = start["because"].as_str().unwrap();
    let last = first + (g.sample_count - first) / 10;
    let what = format!("{} from {at}, cut at {first}: {because}", d.protocol);
    assert!((first..=last).contains(&at), "{what}");
    let all = kept_alone(g, 0, d);
    // JTAG's point is a reset, not a packet; a CAN frame needs its idle time before it
    let packets = !matches!(d.protocol.as_str(), "jtag" | "i2s" | "pwm");
    if because.starts_with("Starts at the cut") {
        assert!(!certain && at == first, "{what}");
        let missed = all.packets.iter().find(|p| p.start > first + 1000 && p.start <= last);
        assert!(!packets || missed.is_none(), "{what}, but {missed:?} was there");
        *n.at_cut.entry(d.protocol.clone()).or_default() += 1;
        return;
    }
    *if certain { &mut n.whole } else { &mut n.unsure }.entry(d.protocol.clone()).or_default() += 1;
    let shown = |f: &&Frame| f.start > at;
    let list = |f: &Frame| (f.start, f.label.clone(), f.lane);
    let now: Vec<_> = frames.iter().filter(shown).map(list).collect();
    let whole: Vec<_> = all.frames.iter().filter(shown).map(list).collect();
    let differs = (0..now.len().max(whole.len())).find(|&i| now.get(i) != whole.get(i));
    assert!(
        differs.is_none(),
        "{what}: {:?}, not {:?}",
        differs.map(|i| now.get(i)),
        differs.map(|i| whole.get(i))
    );
    if certain && packets {
        let missed = all.packets.iter().find(|p| p.start > first + 1000 && p.start < at);
        assert!(missed.is_none(), "{what}, but {missed:?} was whole");
    }
}

static RUNS: AtomicU64 = AtomicU64::new(0);

/// A decoder's id, and that of the one stacked on it.
type Ids = (String, Option<String>);

/// A finished ring capture: its engine, working folder and id, and the decoders that followed it.
struct Ring {
    e: Engine,
    dir: std::path::PathBuf,
    id: String,
    live: Vec<Ids>,
}

impl Drop for Ring {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

fn add_to(e: &mut Engine, id: &str, d: &Decode) -> Ids {
    let input = json!({ "capture": id, "protocol": d.protocol, "roles": d.roles, "settings": d.settings });
    let wires = run(e, "decoder.add", input)["decoder"]["id"].as_str().unwrap().to_string();
    let stacked = d.stacked.map(|p| {
        let o = run(e, "decoder.add", json!({ "capture": id, "protocol": p, "input": wires }));
        o["decoder"]["id"].as_str().unwrap().to_string()
    });
    (wires, stacked)
}

/// Captures `g` with a ring that keeps about `keep` samples, its decoders there from the start,
/// in pieces of `piece` samples; `whole` when they are to begin at whole packets.
fn ring(t: &Traffic, g: GenCapture, keep: Sample, piece: Sample, whole: bool, what: &str) -> Ring {
    let dir = std::env::temp_dir().join(format!(
        "logica-ring-reopen-{}-{}-{}",
        t.name,
        std::process::id(),
        RUNS.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let mut e =
        Engine::new(EngineConfig { synthetic: true, data_dir: Some(dir.clone()), ..EngineConfig::default() });
    let (g, allowed) = (Arc::new(g), Arc::new(AtomicU64::new(0)));
    e.add_driver(Box::new(PlayerDriver(g.clone(), allowed.clone())));
    let rx = e.subscribe();
    run(&mut e, "device.list", json!({}));
    run(&mut e, "device.connect", json!({ "device": PLAYER }));
    let config = json!({ "channels": [0], "sampleRateHz": 1e8, "samples": 1000, "mode": "stream" });
    run(&mut e, "device.configure", json!({ "device": PLAYER, "config": config }));
    #[allow(clippy::cast_precision_loss)]
    let seconds = keep as f64 / g.rate;
    let mut start = json!({ "device": PLAYER, "wait": false, "keep": { "seconds": seconds } });
    if whole {
        start["keep"]["wholePackets"] = json!(true);
    }
    let id = run(&mut e, "capture.start", start)["id"].as_str().unwrap().to_string();
    let began = Instant::now();
    let held = |e: &mut Engine| {
        let s = run(e, "session.get", json!({}));
        let c = s["captures"].as_array().unwrap().iter().find(|c| c["id"] == id.as_str()).cloned();
        c.map(|c| c["sampleCount"].as_u64().unwrap())
    };
    while held(&mut e).is_none() {
        assert!(began.elapsed() < Duration::from_secs(60), "{what}: the capture did not begin");
        e.poll();
    }

    let live: Vec<_> = t.decoders.iter().map(|d| add_to(&mut e, &id, d)).collect();
    let mut analog = Vec::new();
    for a in &t.analog {
        let mut a = a.clone();
        a["capture"] = json!(id);
        analog.push(run(&mut e, "analog.add", a)["analog"]["id"].as_str().unwrap().to_string());
    }
    if let Some(a) = analog.first() {
        let twice = json!({ "mul": [{ "channel": a }, { "constant": 2 }] });
        let math = json!({ "capture": id, "source": "math", "roles": {}, "expression": twice,
                           "scaling": { "kind": "linear", "gain": 1 } });
        run(&mut e, "analog.add", math);
    }

    let mut at = 0;
    while at < g.sample_count {
        at = (at + piece).min(g.sample_count);
        allowed.store(at, Ordering::SeqCst);
        while held(&mut e) != Some(at) {
            assert!(began.elapsed() < Duration::from_secs(60), "{what}: the capture stands still");
            e.poll();
        }
        if at == g.sample_count {
            break;
        }
        // while it runs: nothing that began in the dropped part
        let first = summary(&mut e, &id)["firstSample"].as_u64().unwrap_or(0);
        for d in live.iter().flat_map(|(w, s)| std::iter::once(w).chain(s)) {
            let (frames, packets) = decoded(&mut e, &id, d);
            assert!(frames.iter().all(|f| f.start >= first), "{what}: {d} has a frame from before {first}");
            assert!(packets.iter().all(|p| p.start >= first), "{what}: {d} has a packet from before {first}");
        }
    }
    loop {
        if rx.try_iter().any(|ev| matches!(ev, Event::CaptureDone { capture, .. } if capture == id)) {
            break;
        }
        assert!(began.elapsed() < Duration::from_secs(60), "{what}: the capture did not end");
        e.poll();
    }
    Ring { e, dir, id, live }
}

/// A capture of `g` by a [`ring`]; `starts` when its decoders are to begin at whole packets: what
/// it holds is what the kept samples alone decode to, a decoder added now says the same, and so
/// does the capture saved and opened again.
fn check(
    t: &Traffic,
    g: GenCapture,
    keep: Sample,
    piece: Sample,
    mut starts: Option<&mut Starts>,
    what: &str,
) {
    let mut r = ring(t, g.clone(), keep, piece, starts.is_some(), what);
    let (e, id, live, dir) = (&mut r.e, r.id.clone(), r.live.clone(), r.dir.clone());
    let before = derived(e, &id);
    let first = before["first"].as_u64().unwrap();
    for (d, _) in &live {
        assert_ne!(before[&format!("{d} frames")], json!([]), "{what}: {d} decoded nothing");
    }
    assert_eq!(first, (g.sample_count - keep) / C * C, "{what}");

    // the kept samples alone, from where the decoder begins
    let c = summary(e, &id);
    assert_eq!(c["wholePackets"], json!(starts.is_some()), "{what}");
    let of = |id: &str| c["decoders"].as_array().unwrap().iter().find(|d| d["id"] == id).unwrap().clone();
    for (d, (wires, stacked)) in t.decoders.iter().zip(&live) {
        let start = of(wires)["start"].clone();
        assert_eq!(start.is_null(), starts.is_none(), "{what}: {wires} {start}");
        if let Some(n) = &mut starts {
            check_start(&g, d, first, &start, &decoded(e, &id, wires).0, n);
        }
        if let Some(s) = stacked {
            assert_eq!(of(s)["start"]["at"], start["at"], "{what}: {s} starts where {wires} does");
        }
        let r = kept_alone(&g, start["at"].as_u64().unwrap_or(first), d);
        let of = |f, p| BTreeMap::from([("frames".to_string(), f), ("packets".to_string(), p)]);
        let (alone, now) = (of(json!(r.frames), json!(r.packets)), {
            let (frames, packets) = decoded(e, &id, wires);
            of(json!(frames), json!(packets))
        });
        same(&alone, &now, &format!("{what}: {wires}, kept part alone and live"));
    }

    // saved and opened again
    let path = dir.join("ring.lacap");
    run(e, "file.save", json!({ "capture": id, "path": path }));
    let opened = run(e, "file.open", json!({ "path": path }))["capture"]["id"].as_str().unwrap().to_string();
    same(&before, &derived(e, &opened), &format!("{what}: live and reopened"));

    // a decoder added after the capture ended
    for (d, (wires, stacked)) in t.decoders.iter().zip(&live) {
        let (w, s) = add_to(e, &id, d);
        for (old, new) in std::iter::once((wires, &w)).chain(stacked.iter().zip(&s)) {
            let new = decoded(e, &id, new);
            assert_eq!(decoded(e, &id, old), new, "{what}: {old} and one added later");
        }
        let c = summary(e, &id);
        let start = |id: &str| {
            c["decoders"].as_array().unwrap().iter().find(|d| d["id"] == id).unwrap()["start"].clone()
        };
        assert_eq!(start(wires), start(&w), "{what}");
    }
}

/// A UART line every 100,000 samples, in a capture of 40 million.
fn lines() -> (Traffic, GenCapture) {
    let rate = 1e6;
    let mut lane = Lane::high(rate);
    uart_send(&mut lane, 1e-3, &text_bytes("a line\n"), UartOptions::baud(1e4));
    let burst = make_capture("lines", rate, 10e-3, vec![(0, "TX", lane)]);
    let starts: Vec<Sample> = (0..400).map(|k| 1000 + k * 100_000).collect();
    let g = repeated(&burst, &starts, 40_000_000);
    let decoders = vec![decode("uart", &[("data", 0)], json!({ "baud": 1e4 }), None)];
    (Traffic { name: "lines", burst, decoders, analog: Vec::new() }, g)
}

#[test]
fn a_ring_that_dropped_nothing_has_no_starts() {
    let (t, g) = lines();
    let mut r = ring(&t, g, 50_000_000, 10_000_000, true, "nothing dropped");
    let c = summary(&mut r.e, &r.id);
    assert_eq!((&c["firstSample"], &c["wholePackets"]), (&Value::Null, &Value::Null));
    assert_eq!(c["decoders"][0]["start"], Value::Null);
}

#[test]
fn a_decoder_says_why_it_starts_where_it_does() {
    let (t, g) = lines();
    let mut r = ring(&t, g, 20_000_000, 10_000_000, true, "lines");
    let start = |e: &mut Engine, d: &str| {
        let c = summary(e, &r.id);
        let of = c["decoders"].as_array().unwrap().iter().find(|x| x["id"] == d).unwrap();
        (
            of["start"]["at"].as_u64().unwrap() - C,
            of["start"]["certain"] == true,
            of["start"]["because"].clone(),
        )
    };
    let id = &r.live[0].0;
    // the lines start at 2,000 + k * 100,000 samples
    let at = 16_802_000 - C;
    let first = "Starts at the first whole packet, 24.78 ms after the cut.";
    assert_eq!(start(&mut r.e, id), (at, true, json!(first)));

    // other settings: the same place, which is a packet's start only for the ones it had
    let ask = |s: Value| json!({ "capture": r.id, "decoder": id, "settings": s });
    run(&mut r.e, "decoder.update", ask(json!({ "baud": 4800 })));
    let (now, certain, because) = start(&mut r.e, id);
    assert!(now == at && !certain && because.as_str().unwrap().contains("other settings"), "{because}");
    run(&mut r.e, "history.undo", json!({}));
    assert_eq!(start(&mut r.e, id), (at, true, json!(first)));

    // one that was not there while it ran
    let input = json!({ "capture": r.id, "protocol": "dmx512", "roles": { "data": 0 } });
    let added = run(&mut r.e, "decoder.add", input)["decoder"]["id"].as_str().unwrap().to_string();
    let (now, certain, because) = start(&mut r.e, &added);
    assert!(now == 0 && !certain && because.as_str().unwrap().contains("did not follow"), "{because}");

    // removed and brought back
    run(&mut r.e, "decoder.remove", json!({ "capture": r.id, "decoder": id }));
    run(&mut r.e, "history.undo", json!({}));
    assert_eq!(start(&mut r.e, id), (at, true, json!(first)));
}

#[test]
fn switched_after_the_capture_it_is_as_if_it_was_captured_so() {
    let t = buses();
    let g = repeated(&t.burst, &[100, C - 3000, C + C / 2, 2 * C + 900], 40_000_000);
    let made = |whole| ring(&t, g.clone(), 20_000_000, 7_000_000, whole, "switched");
    let (mut off, mut on) = (made(false), made(true));
    let (at_cut, at_packets) = (derived(&mut off.e, &off.id), derived(&mut on.e, &on.id));
    assert_ne!(at_cut, at_packets);
    let switch = |r: &mut Ring, to: bool| {
        run(&mut r.e, "capture.wholePackets", json!({ "capture": r.id, "on": to }));
    };
    switch(&mut off, true);
    same(&derived(&mut off.e, &off.id), &at_packets, "switched");
    switch(&mut off, true);
    same(&derived(&mut off.e, &off.id), &at_packets, "on already");
    run(&mut off.e, "history.undo", json!({}));
    run(&mut off.e, "history.undo", json!({}));
    same(&derived(&mut off.e, &off.id), &at_cut, "undone");
    switch(&mut on, false);
    same(&derived(&mut on.e, &on.id), &at_cut, "switched");

    // saved while off, it can still be switched on
    let path = on.dir.join("off.lacap");
    run(&mut on.e, "file.save", json!({ "capture": on.id, "path": path }));
    let id =
        run(&mut on.e, "file.open", json!({ "path": path }))["capture"]["id"].as_str().unwrap().to_string();
    same(&derived(&mut on.e, &id), &at_cut, "switched");
    run(&mut on.e, "capture.wholePackets", json!({ "capture": id, "on": true }));
    same(&derived(&mut on.e, &id), &at_packets, "switched");
}

#[test]
fn a_capture_without_a_cut_cannot_be_switched() {
    let (t, g) = lines();
    let mut r = ring(&t, g, 50_000_000, 10_000_000, true, "no cut");
    let input = json!({ "capture": r.id, "on": true });
    let ask = Invocation { command: "capture.wholePackets".into(), input };
    let said = r.e.execute(&Actor::User, &ask).unwrap_err();
    assert!(said.message.contains("already start where it begins"), "{}", said.message);
}

/// What v0.2.0 reads of the saved session: it ignores what it does not know, as its structs did.
#[derive(serde::Deserialize)]
struct SessionOfV020 {
    decoders: BTreeMap<String, Value>,
    markers: Vec<Value>,
    groups: BTreeMap<String, Vec<u32>>,
    hidden: Vec<u32>,
}

#[test]
fn a_file_without_starts_or_with_impossible_ones_opens() {
    let (t, g) = lines();
    let mut r = ring(&t, g, 20_000_000, 10_000_000, true, "file");
    let path = r.dir.join("ring.lacap");
    run(&mut r.e, "file.save", json!({ "capture": r.id, "path": path }));
    let file = || Arc::new(logica_formats::fs::StdFile::open(&path).unwrap());
    let saved = logica_core::lacap::open(file(), 1 << 20).unwrap();
    let old: SessionOfV020 = serde_json::from_value(saved.session.clone()).unwrap();
    assert_eq!((old.decoders.len(), old.markers.len(), old.groups.len(), old.hidden.len()), (1, 0, 0, 0));

    let mut open = |change: &dyn Fn(&mut Value)| {
        let mut session = saved.session.clone();
        change(&mut session);
        let other = r.dir.join("changed.lacap");
        let to = logica_formats::fs::StdFile::create(&other).unwrap();
        logica_core::lacap::save_as(&saved.store, &saved.meta, &session, &to).unwrap();
        run(&mut r.e, "file.open", json!({ "path": other }))["capture"].clone()
    };
    let as_saved = open(&|_| {});
    assert_eq!(
        (&as_saved["wholePackets"], &as_saved["decoders"][0]["start"]["certain"]),
        (&json!(true), &json!(true))
    );
    // written before the option existed: from the cut, and there is nothing to switch
    let before = open(&|s| _ = s.as_object_mut().unwrap().remove("wholePackets").unwrap());
    assert_eq!((&before["wholePackets"], &before["decoders"][0]["start"]), (&Value::Null, &Value::Null));
    for at in [0, C - 1, 40_000_000, u64::MAX] {
        let c = open(&|s| s["wholePackets"]["starts"][0]["at"] = json!(at));
        let start = &c["decoders"][0]["start"];
        assert_eq!((&start["at"], &start["certain"]), (&json!(C), &json!(false)), "a start at {at}");
    }
}

/// Where in a burst the cut falls: in its first packet, exactly at its first and last edges and a
/// sample to either side, at an edge in between, and at random.
fn cuts(burst: &GenCapture, rng: &mut Rng) -> Vec<Sample> {
    let mut edges: Vec<Sample> = burst.channels.iter().flat_map(|c| c.2.edges.iter().copied()).collect();
    edges.sort_unstable();
    edges.dedup();
    let (a, b) = (edges[0], edges[edges.len() - 1]);
    let mut any = |n: u64| rng.below(n);
    let on = edges[usize::try_from(any(edges.len() as u64)).unwrap()];
    vec![a - 1, a, a + 1, b - 1, b, b + 1, on, a + any(b - a), a + any(b - a), a + any(b - a)]
}

fn check_all(t: &Traffic, seed: u64, found: &mut Starts) {
    let mut rng = Rng(seed);
    for cut in cuts(&t.burst, &mut rng) {
        // traffic across every chunk start, cut at the same place, and some in between
        let mut starts = vec![100];
        for k in 1..=5 {
            starts.extend([k * C - cut, k * C + C / 2 + rng.below(C / 8)]);
        }
        let samples = 5 * C + C / 2 + C / 4 + rng.below(C / 8);
        let keep = C + rng.below(2 * C);
        let piece = if rng.below(2) == 0 { C } else { C / 4 + rng.below(2 * C) };
        let g = repeated(&t.burst, &starts, samples);
        let what = format!("{}, cut at {cut}, seed {seed}", t.name);
        check(t, g.clone(), keep, piece, None, &what);
        check(t, g, keep, piece, Some(found), &format!("{what}, at whole packets"));
    }
}

#[test]
fn uart_spi_i2c_and_the_decoders_on_them_say_the_same_live_and_reopened() {
    let mut n = Starts::default();
    for seed in 1..=3 {
        check_all(&buses(), seed, &mut n);
    }
    // the endless UART begins at a byte, never at a packet; the cut after the last packet finds none
    for p in ["uart", "spi", "i2c"] {
        assert!(n.whole[p] > 0 && n.at_cut[p] > 0, "{p}: {:?}, {:?}", n.whole, n.at_cut);
    }
    assert!(n.unsure["uart"] > 0, "{:?}", n.unsure);
}

#[test]
fn every_other_protocol_says_the_same_live_and_reopened() {
    let mut n = Starts::default();
    for (t, seed) in examples().iter().zip(10..) {
        check_all(t, seed, &mut n);
    }
    for p in ["ir-nec", "dht", "onewire", "ws2812", "can", "i2s", "swd", "jtag", "pwm"] {
        assert!(n.whole.get(p).is_some_and(|&k| k > 0), "{p}: {:?}, {:?}", n.whole, n.at_cut);
    }
    println!("at a packet {:?}\nunsure {:?}\nat the cut {:?}", n.whole, n.unsure, n.at_cut);
}
