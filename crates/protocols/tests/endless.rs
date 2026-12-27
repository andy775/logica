//! Signals without an end (issue #403): a packet that goes on for the whole capture, and lines that
//! are busy while the one a decoder waits for is silent. A live capture can bring both for hours,
//! so what a decoder keeps must not grow with them, and what it reads must come out meanwhile.

#![allow(clippy::cast_possible_truncation)]

use logica_core::store::edges::{Edge, EdgeBatch};
use logica_core::{Level, Sample};
use logica_protocols::analog;
use logica_protocols::stream::{BoundChannel, DecoderSetup, StreamDecoder};
use logica_protocols::types::*;

/// The lines of a bus, written piece by piece.
struct Wires {
    now: Sample,
    high: Vec<bool>,
    edges: Vec<Edge>,
    random: u64,
}

impl Wires {
    fn new(high: &[bool]) -> Self {
        Wires { now: 1_000, high: high.to_vec(), edges: Vec::new(), random: 0x9E37_79B9_7F4A_7C15 }
    }

    /// `slot` has this level from `after` samples from now on.
    fn set(&mut self, slot: usize, after: Sample, high: bool) {
        if self.high[slot] != high {
            self.high[slot] = high;
            let level = if high { Level::High } else { Level::Low };
            self.edges.push(Edge { sample: self.now + after, slot: slot as u8, level });
        }
    }

    /// Eight clocks, each with a rising edge in its middle; the other lines change as it falls.
    fn clocks(&mut self, clock: usize, mut others: impl FnMut(&mut Self, u32)) {
        for bit in 0..8 {
            self.set(clock, 0, false);
            others(self, bit);
            self.set(clock, 5, true);
            self.now += 10;
        }
    }

    fn below(&mut self, n: u64) -> u64 {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        self.random % n
    }

    fn batch(&mut self) -> EdgeBatch {
        let mut edges = std::mem::take(&mut self.edges);
        edges.sort_by_key(|e| (e.sample, e.slot));
        EdgeBatch { edges, end: self.now }
    }
}

fn setup(
    roles: &[&str],
    high: &[bool],
    specs: &[SettingSpec],
    given: &[(&str, SettingValue)],
) -> DecoderSetup {
    let channel = |(i, r): (usize, &&str)| BoundChannel {
        role: (*r).into(),
        channel: i as u32,
        name: format!("CH{i}"),
    };
    DecoderSetup {
        sample_rate_hz: 10e6,
        start: 0,
        start_levels: high.iter().map(|&h| if h { Level::High } else { Level::Low }).collect(),
        channels: roles.iter().enumerate().map(channel).collect(),
        settings: SettingSpec::with_defaults(specs, &settings(given)),
    }
}

/// Edges of one push.
const PUSH: usize = 4_096;

/// Pushes pieces until `edges` are in, and says what was kept at most: edges of one line, and bytes.
fn feed(
    d: &mut dyn StreamDecoder,
    w: &mut Wires,
    edges: usize,
    mut piece: impl FnMut(&mut Wires),
    mut pushed: impl FnMut(&mut dyn StreamDecoder),
) -> (usize, usize) {
    let (mut done, mut most) = (0, (0, 0));
    while done < edges {
        while w.edges.len() < PUSH {
            piece(w);
        }
        let b = w.batch();
        done += b.edges.len();
        d.push(&b);
        let kept = d.waiting();
        most = (most.0.max(kept.0), most.1.max(kept.1));
        pushed(d);
    }
    most
}

/// A packet of a million edges: at most `keeps` edges of a line are kept, and nearly all frames are
/// out before the packet ends.
fn endless(
    id: &str,
    roles: &[&str],
    high: &[bool],
    given: &[(&str, SettingValue)],
    keeps: usize,
    piece: impl FnMut(&mut Wires),
) -> DecodeResult {
    let registry = logica_protocols::registry();
    let p = registry.get(id).unwrap();
    let mut d = p.decoder(&setup(roles, high, p.settings(), given), None).unwrap();
    let mut w = Wires::new(high);
    let mut all = logica_protocols::stream::Collected::default();
    let most = feed(d.as_mut(), &mut w, 1_000_000, piece, |d| all.take(d.drain()));
    assert!(most.0 <= keeps, "{id} kept {} edges of a line", most.0);
    let before = all.result.frames.len();
    d.finish(w.now);
    all.take(d.drain());
    let frames = all.result.frames.len();
    println!("{id}: {frames} frames, {before} before the end, {} edges and {} bytes kept", most.0, most.1);
    assert!(before > 0 && before * 100 >= frames * 99, "{id}: {before} of {frames} frames before the end");
    all.result
}

/// The byte `n` of a pattern.
fn byte(n: u64) -> u8 {
    (n * 37) as u8
}

fn spi_byte(n: &mut u64) -> impl FnMut(&mut Wires) + '_ {
    move |w| {
        let v = byte(*n);
        w.clocks(0, |w, bit| w.set(1, 0, v << bit & 0x80 != 0));
        *n += 1;
    }
}

fn values(r: &DecodeResult) -> impl Iterator<Item = u8> {
    r.frames.iter().filter(|f| f.kind == FrameKind::Data).filter_map(|f| f.value).map(|v| {
        #[allow(clippy::cast_sign_loss)]
        let v = v as u8;
        v
    })
}

#[test]
fn spi_with_chip_select_held_active() {
    let mut n = 0;
    let (roles, high) = (["clk", "mosi", "cs"], [false, false, false]);
    let r = endless("spi", &roles, &high, &[], 3 * PUSH, spi_byte(&mut n));
    assert!(values(&r).eq((0..n).map(byte)), "every byte in its place");
    assert_eq!((r.packets.len(), r.problem_counts.len()), (1, 0));
    // one word follows on the other, also from one part to the next
    let frames: Vec<&Frame> = r.frames.iter().collect();
    assert!(frames.windows(2).all(|f| f[0].end == f[1].start));
}

#[test]
fn spi_with_a_clock_that_never_pauses() {
    let mut n = 0;
    let r = endless("spi", &["clk", "mosi"], &[false; 2], &[], 3 * PUSH, spi_byte(&mut n));
    assert!(values(&r).eq((0..n).map(byte)), "every byte in its place");
    assert_eq!(r.packets.len(), 1);
}

#[test]
fn uart_without_a_gap() {
    let mut n = 0;
    let baud = [("baud", SettingValue::Number(1e6))];
    let r = endless("uart", &["data"], &[true], &baud, PUSH, |w| {
        w.set(0, 0, false);
        for bit in 0..8 {
            w.set(0, 10 + 10 * bit, byte(n) >> bit & 1 != 0);
        }
        w.set(0, 90, true);
        w.now += 100;
        n += 1;
    });
    assert!(values(&r).eq((0..n).map(byte)), "every byte in its place");
}

/// Nine clocks with a byte that is acknowledged. The clock is low before and after.
fn i2c_byte(w: &mut Wires, v: u8) {
    for bit in 0..9 {
        w.set(1, 2, bit < 8 && v << bit & 0x80 != 0);
        w.set(0, 5, true);
        w.set(0, 10, false);
        w.now += 10;
    }
}

/// A start mark, also a repeated one.
fn i2c_start(w: &mut Wires) {
    w.set(1, 2, true);
    w.set(0, 4, true);
    w.set(1, 6, false);
    w.set(0, 8, false);
    w.now += 10;
}

#[test]
fn i2c_without_a_stop() {
    let mut n = 0;
    let r = endless("i2c", &["scl", "sda"], &[true; 2], &[], PUSH, |w| {
        if n == 0 {
            i2c_start(w);
            i2c_byte(w, 0xA0);
        }
        i2c_byte(w, byte(n));
        n += 1;
    });
    assert_eq!(values(&r).count() as u64, n);
    assert_eq!(r.packets.len(), 1);
}

#[test]
fn i2c_with_a_repeated_start_for_every_byte() {
    let mut n = 0u64;
    let r = endless("i2c", &["scl", "sda"], &[true; 2], &[], PUSH, |w| {
        i2c_start(w);
        i2c_byte(w, 0xA0);
        i2c_byte(w, byte(n));
        n += 1;
    });
    let title = &r.packets.iter().next().unwrap().title;
    assert!(title.len() < 5_000 && title.ends_with(" more"), "{} letters", title.len());
}

#[test]
fn jtag_in_one_shift() {
    let mut n = 0;
    let r = endless("jtag", &["tck", "tms", "tdi", "tdo"], &[false; 4], &[], PUSH, |w| {
        w.clocks(0, |w, bit| {
            // out of reset, and through Run-Test, Select-DR and Capture-DR into Shift-DR
            w.set(1, 0, n == 0 && (bit < 2 || bit == 3));
            w.set(2, 0, byte(n) >> bit & 1 != 0);
            w.set(3, 0, byte(n + 1) >> bit & 1 != 0);
        });
        n += 1;
    });
    let long: Vec<&Frame> = r.frames.iter().filter(|f| f.kind == FrameKind::Data).collect();
    assert!(long.len() > 10, "{}", long.len());
    assert!(long.windows(2).all(|f| f[0].end == f[1].start));
    assert!(long.iter().all(|f| f.label.len() < 3_000));
    assert!(long[1].detail.as_deref().unwrap().starts_with("Bits 4,097 to 8,192 of a long shift"));
}

#[test]
fn i2s_goes_on_for_ever() {
    let mut n = 0;
    let r = endless("i2s", &["sck", "ws", "sd"], &[false; 3], &[], PUSH, |w| {
        w.clocks(0, |w, bit| {
            w.set(1, 0, n / 2 % 2 == 1);
            w.set(2, 0, byte(n) >> bit & 1 != 0);
        });
        n += 1;
    });
    assert!(r.frames.len() > 10_000);
}

#[test]
fn a_led_strip_without_a_reset() {
    // the protocol says how long a frame can be: a million bits
    let mut n = 0u64;
    let registry = logica_protocols::registry();
    let p = registry.get("ws2812").unwrap();
    let mut d = p.decoder(&setup(&["data"], &[false], p.settings(), &[]), None).unwrap();
    let mut w = Wires::new(&[false]);
    let mut frames = 0;
    let most = feed(
        d.as_mut(),
        &mut w,
        5_000_000,
        |w| {
            w.set(0, 0, true);
            w.set(0, if n.is_multiple_of(3) { 8 } else { 4 }, false);
            w.now += 12;
            n += 1;
        },
        |d| frames += d.drain().frames.len(),
    );
    assert!(frames > 0, "nothing came out");
    assert!(most.0 <= 2_000_000 + 2 * PUSH, "{} edges kept", most.0);
}

/// A decoder for the roles, whose lines have these levels at first.
type Make<'a> = &'a dyn Fn(&[&str], &[bool]) -> Option<Box<dyn StreamDecoder>>;

/// Every decoder and every virtual analog source, on lines that change at random while one of them,
/// or none, is silent: nothing piles up for a line that says nothing.
#[test]
fn busy_lines_beside_a_silent_one_take_no_memory() {
    const EDGES: usize = 150_000;
    let registry = logica_protocols::registry();
    let sources = analog::sources();
    let mut checked = 0;
    let mut check = |id: &str, roles: &[RoleSpec], make: Make<'_>| {
        let keys: Vec<&str> = roles.iter().map(|r| r.key.as_str()).collect();
        for silent in 0..=keys.len() {
            for rest in [false, true] {
                let high = vec![rest; keys.len()];
                let Some(mut d) = make(&keys, &high) else { continue };
                let mut w = Wires::new(&high);
                if keys.len() == 1 && silent == 0 {
                    continue;
                }
                let noise = |w: &mut Wires| {
                    let slot = w.below(keys.len() as u64) as usize;
                    if slot != silent {
                        let level = !w.high[slot];
                        w.set(slot, 0, level);
                    }
                    w.now += 1 + w.below(20);
                };
                let most = feed(d.as_mut(), &mut w, EDGES, noise, |d| drop(d.drain()));
                let what = keys.get(silent).unwrap_or(&"none");
                assert!(
                    most.0 <= 4 * PUSH,
                    "{id} with {what} silent and lines that rest at {rest} kept {} edges of a line",
                    most.0
                );
                checked += 1;
            }
        }
    };
    for p in registry.all().iter().filter(|p| p.has_decoder() && p.stacks_on().is_empty()) {
        check(p.id(), p.roles(), &|keys, high| p.decoder(&setup(keys, high, p.settings(), &[]), None).ok());
    }
    for s in &sources {
        check(s.id(), s.roles(), &|keys, high| s.create(&setup(keys, high, s.settings(), &[]), None).ok());
    }
    println!("{checked} combinations");
    assert!(checked > 60, "{checked}");
}

/// Where a long frame is given out in parts depends on its clocks alone, not on how they came.
#[test]
fn the_parts_are_the_same_however_the_signal_comes() {
    let registry = logica_protocols::registry();
    // frames around the length of a part and of two, and with clocks left over
    let clocks = [2_040u32, 2_047, 2_048, 2_049, 2_056, 4_095, 4_096, 4_097, 5_000, 1, 8];
    for with_cs in [true, false] {
        let (roles, high) = (["clk", "mosi", "cs"], [false, false, true]);
        let n = if with_cs { 3 } else { 2 };
        let mut w = Wires::new(&high[..n]);
        for (i, &c) in clocks.iter().enumerate() {
            if with_cs {
                w.set(2, 0, false);
            }
            w.now += 3;
            for k in 0..c {
                w.set(1, 0, k * 7 % 11 < 5);
                w.set(0, 5, true);
                // every other frame ends on the sample of its last clock
                if with_cs && k + 1 == c && i % 2 == 0 {
                    w.set(2, 5, true);
                }
                w.set(0, 10, false);
                w.now += 10 + u64::from(k % 5 == 0);
            }
            if with_cs {
                w.set(2, 10, true);
            }
            w.now += 300;
        }
        let whole = w.batch();
        let p = registry.get("spi").unwrap();
        let decode = |size: usize| {
            let mut d = p.decoder(&setup(&roles[..n], &high[..n], p.settings(), &[]), None).unwrap();
            let mut all = logica_protocols::stream::Collected::default();
            for (i, edges) in whole.edges.chunks(size).enumerate() {
                let next = whole.edges.get((i + 1) * size).map_or(whole.end, |e| e.sample);
                d.push(&EdgeBatch { edges: edges.to_vec(), end: next });
                all.take(d.drain());
            }
            d.finish(whole.end);
            all.take(d.drain());
            all.result
        };
        let once = decode(usize::MAX);
        assert_eq!(once.packets.len(), clocks.len());
        let bytes: usize = clocks.iter().map(|&c| c as usize / 8).sum();
        assert_eq!(once.frames.iter().filter(|f| f.kind == FrameKind::Data).count(), bytes);
        let cut = once.frames.iter().find_map(|f| f.problems.first()).unwrap();
        assert!(cut.message.starts_with("2047 clock pulses"), "{}", cut.message);
        for size in [1, 7, 1_000, 4_097] {
            assert!(decode(size) == once, "in pushes of {size} edges, chip select: {with_cs}");
        }
    }
}
