//! Live decoding (`docs/architecture.md`): a decode that follows a growing capture gives exactly the decode of
//! the finished capture, however the data arrives, and one of a ring capture begins where its kept
//! part does.

use std::sync::Arc;

use logica_core::io::MemFile;
use logica_core::store::CaptureStore;
use logica_protocols::analyse::{Batching, Halt, LiveDecode, Room, analyse_capture, decode_store};
use logica_protocols::examples::EXAMPLES;
use logica_protocols::synth::{Lane, UartOptions, uart_send};
use logica_protocols::types::{DecodeResult, Frame, Packet, roles};

/// Feeds a generated capture into a new store in `steps` pieces, advancing the live decode after
/// each, as the engine does while a device streams.
fn live(
    g: &logica_protocols::synth::GenCapture,
    protocol: &str,
    r: &logica_protocols::types::Roles,
    s: &logica_protocols::types::Settings,
    steps: u64,
) -> DecodeResult {
    let reg = logica_protocols::registry();
    let levels: Vec<_> = g.channels.iter().map(|c| c.2.initial).collect();
    let mut store = CaptureStore::new(&levels, Arc::new(MemFile::new()), 16, 64 << 20);
    let mut meta = g.meta();
    meta.state = logica_core::capture::CaptureState::Capturing;
    let mut dec = LiveDecode::new(&reg, &store, &meta, protocol, r, s).unwrap();
    let mut out = DecodeResult::default();
    let n = g.sample_count;
    let mut done = 0;
    for k in 1..=steps {
        // uneven steps, ending exactly at the capture's end
        let end = if k == steps { n } else { (n * k * k / (steps * steps)).max(done) };
        for (slot, (_, _, lane)) in g.channels.iter().enumerate() {
            let new: Vec<u64> = lane.edges.iter().copied().filter(|&e| e >= done && e < end).collect();
            store.push_edges(slot, &new).unwrap();
        }
        store.advance_to(end).unwrap();
        dec.advance(&store, &mut out, Room::default()).unwrap();
        done = end;
    }
    store.finish(n).unwrap();
    dec.finish(&store, n, &mut out, Room::default()).unwrap();
    out
}

#[test]
fn every_example_decodes_live_exactly_as_a_whole() {
    let reg = logica_protocols::registry();
    let mut checked = 0;
    for ex in &EXAMPLES {
        let g = (ex.build)();
        let store = g.store().unwrap();
        let meta = g.meta();
        let a = analyse_capture(&store, &meta, &reg).unwrap();
        for d in a.chosen() {
            let Ok(whole) =
                decode_store(&reg, &store, &meta, &d.protocol_id, &d.roles, &d.settings, Batching::Whole)
            else {
                continue;
            };
            for steps in [1, 7, 64] {
                let got = live(&g, &d.protocol_id, &d.roles, &d.settings, steps);
                assert_eq!(got, whole, "{} as {} in {steps} steps", ex.id, d.protocol_id);
            }
            checked += 1;
        }
    }
    assert!(checked >= 5, "only {checked} decodes checked");
}

#[test]
fn a_decode_out_of_memory_keeps_everything_up_to_there() {
    let reg = logica_protocols::registry();
    let mut checked = 0;
    for ex in &EXAMPLES {
        let g = (ex.build)();
        let (store, meta) = (g.store().unwrap(), g.meta());
        for d in analyse_capture(&store, &meta, &reg).unwrap().chosen() {
            let (id, r, s) = (&d.protocol_id, &d.roles, &d.settings);
            let Ok(whole) = decode_store(&reg, &store, &meta, id, r, s, Batching::Whole) else { continue };
            for part in [0, 3, 9] {
                let room = Room { bytes: whole.bytes() * part / 10, ..Room::default() };
                let mut got = DecodeResult::default();
                let dec = LiveDecode::new(&reg, &store, &meta, id, r, s).unwrap();
                let end = dec.finish(&store, store.sample_count(), &mut got, room);
                let Err(Halt::Full { at }) = end else { panic!("{} as {id}, {part}: {end:?}", ex.id) };
                // one item may pass the limit, never more
                let one = 2 * (size_of::<Frame>() + size_of::<Packet>()) + 4096;
                assert!(got.bytes() <= room.bytes + one, "{} of {}", got.bytes(), room.bytes);
                // what is kept has no hole: it is where the whole decode begins
                assert!(got.frames.iter().eq(whole.frames.iter().take(got.frames.len())), "{} {id}", ex.id);
                assert!(got.frames.len() < whole.frames.len() || got.packets.len() <= whole.packets.len());
                if let Some(next) = whole.frames.get(got.frames.len()) {
                    assert!(at <= next.start.max(next.end), "{} {id}: ends at {at}, before {next:?}", ex.id);
                }
            }
            checked += 1;
        }
    }
    assert!(checked >= 5, "only {checked} decodes checked");
}

#[test]
fn a_decoder_that_waits_without_end_gives_up() {
    let reg = logica_protocols::registry();
    // the clock on channel 0 stops before its usual pace is known; the data goes on
    let levels = [logica_core::Level::Low; 3];
    let mut store = CaptureStore::new(&levels, Arc::new(MemFile::new()), 16, 64 << 20);
    let edges: Vec<u64> = (1..=300_000).map(|i| i * 4).collect();
    store.push_edges(0, &edges[..32]).unwrap();
    store.push_edges(2, &edges).unwrap();
    store.finish(1_300_000).unwrap();
    let meta = logica_protocols::synth::GenCapture { sample_count: 1_300_000, ..(EXAMPLES[0].build)() };
    let mut meta = meta.meta();
    meta.channels = (0u32..3)
        .map(|index| logica_core::capture::ChannelInfo { index, ..meta.channels[0].clone() })
        .collect();
    let r = roles(&[("clk", Some(0)), ("cs", None), ("mosi", Some(2))]);
    let decode = |room: Room| {
        let mut got = DecodeResult::default();
        let dec = LiveDecode::new(&reg, &store, &meta, "spi", &r, &Default::default()).unwrap();
        (dec.finish(&store, 1_300_000, &mut got, room), got)
    };
    // it ends before the list of edges could grow past what it may have
    let (end, got) = decode(Room { edges: 1 << 17, ..Room::default() });
    let Err(Halt::Endless { at }) = end else { panic!("{end:?}") };
    assert!((1 << 18..1 << 19).contains(&at), "{at}");
    // the two bytes that came are there
    assert_eq!((got.packets.len(), got.frames.len()), (1, 2));
    // the edges it keeps count towards its memory
    let (end, _) = decode(Room { bytes: 1_000_000, ..Room::default() });
    assert!(matches!(end, Err(Halt::Full { .. })), "{end:?}");
    assert_eq!(decode(Room::default()).0, Ok(()));
}

#[test]
fn a_live_decode_explains_wrong_roles_and_waits_for_data() {
    let reg = logica_protocols::registry();
    let g = (EXAMPLES[0].build)();
    let levels: Vec<_> = g.channels.iter().map(|c| c.2.initial).collect();
    let store = CaptureStore::new(&levels, Arc::new(MemFile::new()), 16, 64 << 20);
    let meta = g.meta();
    let none = Default::default();
    let e = LiveDecode::new(&reg, &store, &meta, "uart", &roles(&[("data", Some(9))]), &none).err().unwrap();
    assert!(e.contains("Channel 9"), "{e}");
    let e = LiveDecode::new(&reg, &store, &meta, "nothing", &roles(&[]), &none).err().unwrap();
    assert!(e.contains("no decoder"), "{e}");
    // an empty store gives nothing yet, and says so
    let mut d = LiveDecode::new(&reg, &store, &meta, "uart", &roles(&[("data", Some(0))]), &none).unwrap();
    let mut out = DecodeResult::default();
    assert!(!d.advance(&store, &mut out, Room::default()).unwrap());
    assert!(out.frames.is_empty());
}

/// A UART line that is dropped up to `cut` while it is decoded. The line goes on at `cut` exactly.
#[test]
fn a_ring_that_dropped_all_it_had_still_sees_an_edge_at_its_first_sample() {
    const C: u64 = 1 << 24;
    let reg = logica_protocols::registry();
    let (rate, r) = (1e6, roles(&[("data", Some(0))]));
    let s = [("baud".to_string(), logica_protocols::types::SettingValue::Number(1e4))].into();
    let mut lane = Lane::high(rate);
    uart_send(&mut lane, C as f64 / rate - 0.01, b"early", UartOptions::baud(1e4));
    lane.edges.retain(|&e| e < C - 2000);
    let g = logica_protocols::synth::make_capture("ring", rate, 1.0, vec![(0, "TX", lane)]);
    let mut store = CaptureStore::new(&[logica_core::Level::High], Arc::new(MemFile::new()), 16, 64 << 20);
    store.push_edges(0, &g.channels[0].2.edges).unwrap();
    store.advance_to(C).unwrap();
    let mut before = LiveDecode::new(&reg, &store, &g.meta(), "uart", &r, &s).unwrap();
    let mut out = DecodeResult::default();
    before.advance(&store, &mut out, Room::default()).unwrap();

    assert_eq!(store.drop_before(C), C, "nothing is left");
    let after = LiveDecode::new(&reg, &store, &g.meta(), "uart", &r, &s).unwrap();
    // the start bit of the next byte is the first sample kept
    let mut next = Lane::high(rate);
    uart_send(&mut next, 0.0, b"U!", UartOptions::baud(1e4));
    let edges: Vec<u64> = next.edges.iter().map(|e| e + C).collect();
    assert_eq!(edges[0], C);
    store.push_edges(0, &edges).unwrap();
    store.finish(C + 100_000).unwrap();
    let end = store.sample_count();
    let mut fresh = DecodeResult::default();
    before.finish(&store, end, &mut out, Room::default()).unwrap();
    after.finish(&store, end, &mut fresh, Room::default()).unwrap();
    let whole = decode_store(&reg, &store, &g.meta(), "uart", &r, &s, Batching::Whole).unwrap();
    for (d, what) in [(&out, "running on"), (&fresh, "added then"), (&whole, "added at the end")] {
        let kept: Vec<_> = d.frames.iter().filter(|f| f.start >= C).map(|f| (f.start, f.value)).collect();
        assert_eq!(kept, [(C, Some(85.0)), (C + 1000, Some(33.0))], "{what}: {:?}", d.frames);
    }
    assert_eq!(fresh, whole);
}
