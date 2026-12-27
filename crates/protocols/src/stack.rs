//! Stacked decoders (ADR 0015, `docs/architecture.md`): a decoder that reads what another decoder
//! decoded instead of channels. SPI flash commands are spoken inside SPI frames and the memory
//! addresses of an EEPROM inside I2C transactions, so their decoders sit on an SPI or I2C decoder
//! and take its frames and packets.
//!
//! A stacked decoder is a [`Layer`]: it is handed one packet of the decoder below at a time (a
//! chip-select frame, an I2C transaction) with that packet's frames, once the packet is complete.
//! What it emits for a packet depends only on that packet and on what it remembers of earlier
//! ones, so the output is the same however the decoder below was fed, and for snapshot and restore
//! in between: the batching rules of streaming decoders hold for a stack as a whole.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use logica_core::Sample;

use crate::format;
use crate::pieces::Pieces;
use crate::stream::{Out, Output};
use crate::types::{DecodeResult, Frame, Packet, Settings};

/// The decoder a stacked decoder reads.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Below {
    /// Its protocol's id, such as `spi`.
    pub protocol: String,
    /// Its settings with defaults applied.
    pub settings: Settings,
    /// The roles it has a channel for, such as `clk`, `cs`, `mosi`.
    pub roles: Vec<String>,
}

/// What a stacked decoder is created from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StackSetup {
    pub sample_rate_hz: f64,
    pub below: Below,
    /// The stacked decoder's own settings with defaults applied.
    pub settings: Settings,
}

/// Whether what a decoder decoded reads as a stacked protocol ([`crate::Protocol::recognise`]).
/// It is a suggestion with its reason: nothing is added from it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Recognised {
    pub found: bool,
    /// Why it was found, or why not.
    pub because: String,
    /// Settings read off the decoded data, to add the decoder with; the others keep their
    /// defaults.
    pub settings: Settings,
}

impl Recognised {
    pub fn found(because: impl Into<String>) -> Self {
        Recognised { found: true, because: because.into(), settings: Settings::new() }
    }
    pub fn not(because: impl Into<String>) -> Self {
        Recognised { found: false, because: because.into(), settings: Settings::new() }
    }
    /// With `more` after the reason.
    #[must_use]
    pub fn and(mut self, more: &str) -> Self {
        self.because += more;
        self
    }
}

/// Packets handed over at once by [`feed`].
const PACKETS: usize = 256;

/// Hands what `below` holds from the frame and packet at `at` on to `push`, some packets at a time
/// with their frames, and moves `at` on. `push` takes a copy of the frames, so they are never all
/// copied at once; those whose packet is not complete yet stay where they are. Ends early when
/// `push` returns `false`.
pub fn feed(
    below: &DecodeResult,
    at: &mut (usize, usize),
    mut push: impl FnMut(&mut dyn Iterator<Item = &Frame>, &mut dyn Iterator<Item = &Packet>) -> bool,
) {
    let mut frames = below.frames.iter_from(at.0).peekable();
    let mut packets = below.packets.iter_from(at.1);
    loop {
        let some: Vec<&Packet> = packets.by_ref().take(PACKETS).collect();
        let Some(last) = some.last().map(|p| p.index) else { return };
        at.1 += some.len();
        let read = &mut at.0;
        let mut theirs = std::iter::from_fn(|| {
            let f = frames.next_if(|f| f.packet <= last)?;
            *read += 1;
            Some(f)
        });
        let more = push(&mut theirs, &mut some.into_iter());
        // whatever `push` did not look at is read all the same
        theirs.for_each(drop);
        if !more {
            return;
        }
    }
}

/// A decoder fed by the output of another decoder.
pub trait StackedDecoder: Send {
    /// What the decoder below emitted since the last push, in its order. A packet comes once it
    /// is complete, after all of its frames.
    fn push(&mut self, frames: &mut dyn Iterator<Item = &Frame>, packets: &mut dyn Iterator<Item = &Packet>);
    /// The decoder below has finished: the capture ends at `end`.
    fn finish(&mut self, end: Sample);
    /// Frames, complete packets and notes since the last drain.
    fn drain(&mut self) -> Output;
    /// As [`crate::stream::StreamDecoder::limit`].
    fn limit(&mut self, bytes: usize);
    /// The whole state as data, to resume later.
    fn snapshot(&self) -> serde_json::Value;
}

/// The protocol-specific part of a stacked decoder.
pub trait Layer: Send + Serialize + DeserializeOwned + 'static {
    /// One complete packet of the decoder below with its frames, in order.
    fn transaction(&mut self, packet: &Packet, frames: &Pieces<Frame>, out: &mut Out);
    /// Called once, after the last packet.
    fn at_end(&mut self, _end: Sample, _out: &mut Out) {}
}

#[derive(Serialize, Deserialize)]
#[serde(bound = "")]
struct Driver<L: Layer> {
    layer: L,
    /// Frames whose packet is not complete yet.
    waiting: Pieces<Frame>,
    out: Out,
    ended: bool,
}

impl<L: Layer> StackedDecoder for Driver<L> {
    fn push(&mut self, frames: &mut dyn Iterator<Item = &Frame>, packets: &mut dyn Iterator<Item = &Packet>) {
        if self.ended {
            return;
        }
        self.waiting.extend(frames.cloned());
        for p in packets {
            let mut own = Pieces::default();
            while self.waiting.first().is_some_and(|f| f.packet <= p.index) {
                let Some(f) = self.waiting.pop_front() else { break };
                // frames from before the first packet carry its index too
                if f.packet == p.index && f.end > p.start {
                    own.push(f);
                }
            }
            self.layer.transaction(p, &own, &mut self.out);
        }
    }

    fn finish(&mut self, end: Sample) {
        if self.ended {
            return;
        }
        self.ended = true;
        self.waiting = Pieces::default();
        self.layer.at_end(end, &mut self.out);
        self.out.finish();
    }

    fn drain(&mut self) -> Output {
        self.out.drain()
    }

    fn limit(&mut self, bytes: usize) {
        self.out.limit(bytes);
    }

    fn snapshot(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

/// Wraps a layer as a stacked decoder, or restores one from a snapshot.
pub fn decoder<L: Layer>(
    layer: L,
    snapshot: Option<serde_json::Value>,
) -> Result<Box<dyn StackedDecoder>, String> {
    if let Some(v) = snapshot {
        let d: Driver<L> = serde_json::from_value(v)
            .map_err(|e| format!("The saved decoder state cannot be read ({e})."))?;
        return Ok(Box::new(d));
    }
    Ok(Box::new(Driver { layer, waiting: Pieces::default(), out: Out::new(true), ended: false }))
}

/// Packets [`look`] reads at each end of what was decoded.
const LOOK: usize = 2_500;
/// Frames of a packet [`look`] reads: more than any command with its address takes.
const LOOK_FRAMES: usize = 64;

/// Hands packets of a decode to `layer`, to tell what they look like, and returns the layer with
/// what it counted; what it emitted is dropped. The window asks this again and again while a
/// capture runs, so a long decode is not read whole: its first and its newest packets are, and of
/// each the first frames. The text says so for the answer's reason; it is empty when every packet
/// was looked at.
pub fn look<L: Layer>(mut layer: L, below: &DecodeResult) -> (L, String) {
    let all = below.packets.len();
    let newest = all.saturating_sub(LOOK).max(LOOK.min(all));
    let mut out = Out::new(true);
    for p in below.packets.iter().take(LOOK).chain(below.packets.iter_from(newest)) {
        let mut own = Pieces::default();
        let from = below.frames.partition_point(|f| f.packet < p.index);
        // frames from before the first packet carry its index too
        let theirs = below.frames.iter_from(from).take_while(|f| f.packet == p.index);
        own.extend(theirs.filter(|f| f.end > p.start).take(LOOK_FRAMES).cloned());
        layer.transaction(p, &own, &mut out);
        out.drain();
    }
    let seen = if all > 2 * LOOK {
        let n = format::int(LOOK as f64);
        format!(" Looked at the first {n} and the newest {n} of {} transfers.", format::int(all as f64))
    } else {
        String::new()
    };
    (layer, seen)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::NewFrame;
    use crate::types::FrameKind;

    /// Says how many frames each packet had.
    #[derive(Default, Serialize, Deserialize)]
    struct Count {
        packets: u64,
    }

    impl Layer for Count {
        fn transaction(&mut self, p: &Packet, frames: &Pieces<Frame>, out: &mut Out) {
            self.packets += 1;
            out.open_packet(p.start, format!("{} frames", frames.len()));
            out.add(NewFrame::new(p.start, p.end, 0, FrameKind::Info, p.title.clone()));
        }
        fn at_end(&mut self, _: Sample, out: &mut Out) {
            out.note(format!("{} packets", self.packets));
        }
    }

    fn frame(start: Sample, packet: u64) -> Frame {
        Frame {
            start,
            end: start + 5,
            lane: 0,
            kind: FrameKind::Data,
            value: None,
            label: String::new(),
            detail: None,
            problems: Vec::new(),
            packet,
            row: 0,
        }
    }

    fn packet(index: u64, start: Sample) -> Packet {
        Packet { index, start, end: start + 20, title: format!("p{index}"), streams: Vec::new() }
    }

    #[test]
    fn a_packet_is_handed_over_with_its_own_frames_however_they_arrive() {
        // a frame before the first packet, two frames of packet 0, one of packet 1
        let frames = [frame(2, 0), frame(10, 0), frame(16, 0), frame(40, 1)];
        let packets = [packet(0, 10), packet(1, 40)];
        let titles = |d: &mut Box<dyn StackedDecoder>| -> Vec<String> {
            d.finish(100);
            let o = d.drain();
            assert_eq!(o.notes, ["2 packets"]);
            assert_eq!(o.frames.iter().map(|f| f.label.as_str()).collect::<Vec<_>>(), ["p0", "p1"]);
            o.packets.into_iter().map(|p| p.title).collect()
        };
        let mut whole = decoder(Count::default(), None).unwrap();
        whole.push(&mut frames.iter(), &mut packets.iter());
        assert_eq!(titles(&mut whole), ["2 frames", "1 frames"]);

        // frames first, each packet later, with a snapshot and restore in between
        let mut d = decoder(Count::default(), None).unwrap();
        d.push(&mut frames[..3].iter(), &mut [].iter());
        d.push(&mut frames[3..].iter(), &mut packets[..1].iter());
        let mut d = decoder(Count::default(), Some(d.snapshot())).unwrap();
        d.push(&mut [].iter(), &mut packets[1..].iter());
        assert_eq!(titles(&mut d), ["2 frames", "1 frames"]);
    }

    #[test]
    fn nothing_is_taken_after_the_end() {
        let mut d = decoder(Count::default(), None).unwrap();
        d.finish(10);
        d.push(&mut [frame(1, 0)].iter(), &mut [packet(0, 0)].iter());
        d.finish(20);
        let o = d.drain();
        assert_eq!((o.packets.len(), o.notes), (0, vec!["0 packets".to_string()]));
    }
    /// Counts what it is handed.
    #[derive(Default, Serialize, Deserialize)]
    struct Handed {
        packets: Vec<u64>,
        frames: usize,
        most: usize,
    }

    impl Layer for Handed {
        fn transaction(&mut self, p: &Packet, frames: &Pieces<Frame>, _: &mut Out) {
            assert!(frames.iter().all(|f| f.packet == p.index && f.end > p.start));
            self.packets.push(p.index);
            self.frames += frames.len();
            self.most = self.most.max(frames.len());
        }
    }

    /// `n` packets of three frames each, after one frame from before the first, as after a ring
    /// capture dropped the packets before number `first`.
    fn decoded(first: u64, n: u64) -> DecodeResult {
        let mut r = DecodeResult::default();
        r.frames.push(frame(first * 100, first));
        for i in first..first + n {
            let at = i * 100 + 50;
            r.frames.extend((0..3).map(|k| frame(at + k * 5, i)));
            r.packets.push(packet(i, at));
        }
        r
    }

    #[test]
    fn a_look_takes_no_longer_for_a_longer_decode() {
        let limit = 2 * LOOK as u64;
        for (first, n) in [(0, 0), (0, 1), (7, 2_500), (0, 2_501), (3, limit)] {
            let (l, seen) = look(Handed::default(), &decoded(first, n));
            assert_eq!(l.packets, (first..first + n).collect::<Vec<_>>(), "each packet once, in order");
            assert_eq!((l.frames as u64, seen.as_str()), (3 * n, ""));
        }
        for n in [limit + 1, 20_000, 200_000] {
            let (l, seen) = look(Handed::default(), &decoded(9, n));
            assert_eq!((l.packets.len() as u64, l.frames as u64), (limit, 3 * limit), "{n}");
            assert_eq!((l.packets[0], l.packets[LOOK - 1]), (9, 9 + LOOK as u64 - 1));
            assert_eq!(l.packets.last(), Some(&(9 + n - 1)), "the newest too");
            let of = format::int(n as f64);
            assert_eq!(seen, format!(" Looked at the first 2,500 and the newest 2,500 of {of} transfers."));
        }
    }

    #[test]
    fn of_a_long_packet_a_look_takes_the_first_frames() {
        let mut r = DecodeResult::default();
        r.frames.extend((0..100_000).map(|k| frame(10 + k * 5, 0)));
        r.frames.push(frame(600_000, 1));
        // the last packet is not complete yet
        r.frames.push(frame(700_000, 2));
        r.packets.push(packet(0, 10));
        r.packets.push(packet(1, 600_000));
        let (l, seen) = look(Handed::default(), &r);
        assert_eq!((l.packets, l.frames, l.most), (vec![0, 1], LOOK_FRAMES + 1, LOOK_FRAMES));
        assert_eq!(seen, "");
    }
}
