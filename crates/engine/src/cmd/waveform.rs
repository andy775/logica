//! `waveform.get`: what the window draws for a range (`docs/development/ui.md`). Zoomed in, every edge; zoomed out,
//! level-of-detail buckets (`docs/architecture.md`), so the answer's size follows the width in pixels, not the
//! length of the range.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use logica_core::Sample;
use logica_core::store::{COARSE_SHIFT, FINE_SHIFT, Level};
use logica_protocols::format::value_as;
use logica_protocols::types::{DataFormat, FrameKind, Packet};

use crate::contract::{CommandError, ErrorCode};
use crate::engine::{Ctx, Done, Engine, err};
use crate::state::{DecoderConfig, is_data};

use super::out;

/// Most buckets (pixel columns) per request.
pub const MAX_BUCKETS: u32 = 8192;

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WaveformIn {
    pub capture: String,
    pub from: Sample,
    /// End sample (exclusive); limited to the capture's length.
    pub to: Sample,
    /// Pixel columns to fill (1 to 8192).
    pub buckets: u32,
    /// Physical channels; the visible ones when absent.
    pub channels: Option<Vec<u32>>,
    /// Include decoder frames (default true).
    pub decoders: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WaveTrace {
    pub channel: u32,
    /// Level just before `from` (the capture's first level when `from` is 0): the edges switch
    /// it, including one at `from` itself.
    pub start_level: Level,
    /// Every edge in the range (first samples at a new level), when there are few enough to draw.
    pub edges: Option<Vec<Sample>>,
    /// Otherwise transitions per bucket of `bucket` samples from `from`.
    pub counts: Option<Vec<u32>>,
    /// And the level at the start of each bucket: "0" or "1" per bucket.
    pub levels: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WaveFrame {
    pub start: Sample,
    pub end: Sample,
    pub label: String,
    pub kind: FrameKind,
    /// Physical channel it is drawn under: one of the decoder's data channels (`lanes` in the
    /// session); frames on another channel (an I2C start on SCL) go under the first of them.
    pub lane: u32,
    pub problem: bool,
    /// For data frames: the value in the decoder's data format ("A", "65", "01000001").
    pub text: Option<String>,
    /// Packet it belongs to: neighbours in one packet join into a string in the text row.
    pub packet: u64,
}

/// A whole packet (a UART line, an I2C transaction) for a decoder's packet line.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WavePacket {
    pub start: Sample,
    pub end: Sample,
    /// Its data in the decoder's data format, each stream named where the name says more than
    /// the channel does ("Write to 0x50: 00 10", "MOSI: 9F | MISO: EF 40 18"); the packet's
    /// title when it carries no data.
    pub text: String,
    /// Whether one of its frames has a problem.
    pub problem: bool,
}

/// Bytes of one stream written out at most; a packet line is a glance, the table has it all.
const PACKET_BYTES: usize = 64;

fn packet_line_text(p: &Packet, cfg: &DecoderConfig) -> String {
    let bytes = |b: &[u8]| {
        let shown = &b[..b.len().min(PACKET_BYTES)];
        // as the frames above write them: ASCII runs together, the other formats with spaces
        let sep = if cfg.data_format == DataFormat::Ascii { "" } else { " " };
        let mut t =
            shown.iter().map(|&v| value_as(f64::from(v), cfg.data_format)).collect::<Vec<_>>().join(sep);
        if b.len() > shown.len() {
            t.push('…');
        }
        t
    };
    // a stream named after a signal ("RX", "MOSI"), its role or its channel says nothing the row
    // does not; "Write to 0x50" does
    let plain = |label: &str| {
        label.starts_with("channel ")
            || (label.len() <= 4 && label.chars().all(|c| c.is_ascii_uppercase()))
            || cfg.roles.keys().any(|role| role.eq_ignore_ascii_case(label))
    };
    match p.streams.as_slice() {
        [] => p.title.clone(),
        [one] if plain(&one.label) => bytes(&one.bytes),
        many => {
            many.iter().map(|s| format!("{}: {}", s.label, bytes(&s.bytes))).collect::<Vec<_>>().join(" | ")
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WaveDecoder {
    pub id: String,
    pub name: String,
    /// Frames in the range, when there are few enough to draw one by one.
    pub frames: Option<Vec<WaveFrame>>,
    /// Otherwise stretches of frames closer than a bucket, per channel drawn under, as
    /// (start, end, any problem, lane).
    pub spans: Option<Vec<(Sample, Sample, bool, u32)>>,
    /// With the decoder's packet line on: the packets in the range, when there are few enough
    /// to draw one by one.
    pub packets: Option<Vec<WavePacket>>,
    /// Otherwise stretches of packets closer than a bucket, as (start, end, any problem).
    pub packet_spans: Option<Vec<(Sample, Sample, bool)>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WaveformOut {
    /// Where the first bucket begins: at the `from` asked for, or a little before it (less than a
    /// quarter of a bucket) where buckets are wide.
    pub from: Sample,
    pub to: Sample,
    /// Samples per bucket (at least 1).
    pub bucket: u64,
    pub traces: Vec<WaveTrace>,
    pub decoders: Vec<WaveDecoder>,
}

/// The buckets for `buckets` columns over `from..to`: where the first begins and how long each is.
/// Wide ones line up with the store's levels of detail (`docs/architecture.md`, "Level of
/// detail"): a bucket that ends between two of their samples would be counted from the chunk's
/// samples, and an overview of a long capture would read all of it back from the disk. They
/// begin less than a quarter of a bucket before `from` and are at most a quarter longer.
fn columns(from: Sample, to: Sample, buckets: u32) -> (Sample, u64) {
    let long = |from: Sample| (to - from).div_ceil(u64::from(buckets)).max(1);
    let level = [COARSE_SHIFT, FINE_SHIFT].map(|shift| 1u64 << shift);
    match level.into_iter().find(|level| long(from) >= 4 * level) {
        Some(level) => {
            let from = from - from % level;
            (from, long(from).next_multiple_of(level))
        }
        None => (from, long(from)),
    }
}

/// Stretches of frames or packets closer than a bucket, as (start, end, any problem), put together
/// while they are read: there can be millions of them.
#[derive(Default)]
struct Stretches(Vec<(Sample, Sample, bool)>);

impl Stretches {
    fn add(&mut self, start: Sample, end: Sample, problem: bool, bucket: u64) {
        match self.0.last_mut() {
            Some(last) if (last.0..=last.1.saturating_add(bucket)).contains(&start) => {
                last.1 = last.1.max(end);
                last.2 |= problem;
            }
            _ => self.0.push((start, end, problem)),
        }
    }

    /// In order, with those joined that came out of order.
    fn joined(mut self, bucket: u64) -> Vec<(Sample, Sample, bool)> {
        self.0.sort_unstable();
        let mut all = Stretches::default();
        self.0.into_iter().for_each(|(start, end, problem)| all.add(start, end, problem, bucket));
        all.0
    }
}

fn level_char(l: Level) -> char {
    if l == Level::High { '1' } else { '0' }
}

pub(crate) fn get(e: &mut Engine, _: &Ctx, i: WaveformIn) -> Result<Done, CommandError> {
    let c = e.capture(&i.capture)?;
    let count = c.store.sample_count();
    let to = i.to.min(count);
    if i.from >= to {
        return Err(err(
            ErrorCode::InvalidInput,
            format!("The range is empty: choose from < to inside 0 to {count}."),
        ));
    }
    if i.buckets == 0 || i.buckets > MAX_BUCKETS {
        return Err(err(
            ErrorCode::InvalidInput,
            format!("The number of buckets must be 1 to {MAX_BUCKETS}; {} was asked for.", i.buckets),
        ));
    }
    let (from, bucket) = columns(i.from, to, i.buckets);
    let n = usize::try_from((to - from).div_ceil(bucket)).unwrap_or(0);
    // edges are cheap to draw while there are about two per pixel column or fewer
    let edge_limit = u64::from(i.buckets) * 2;
    let wanted: Vec<u32> = match &i.channels {
        Some(list) => list.clone(),
        None => c.meta.channels.iter().map(|ch| ch.index).filter(|x| !c.hidden.contains(x)).collect(),
    };
    let fail = |x: logica_core::store::StoreError| err(ErrorCode::Failed, x.to_string());
    let mut traces = Vec::with_capacity(wanted.len());
    for ch in wanted {
        let slot = c.meta.channels.iter().position(|x| x.index == ch).ok_or_else(|| {
            err(ErrorCode::NotFound, format!("Channel {ch} is not in capture {}.", i.capture))
        })?;
        // the level before `from`, so an edge exactly at `from` is not counted twice (a view that
        // started on an edge was drawn inverted)
        let before = |s: Sample| c.store.level_before(slot, s);
        let start_level = before(from).map_err(fail)?;
        let total = c.store.transitions_in(slot, from, to).map_err(fail)?;
        if total <= edge_limit {
            let edges = c.store.edges_in(slot, from, to).map_err(fail)?;
            traces.push(WaveTrace {
                channel: ch,
                start_level,
                edges: Some(edges),
                counts: None,
                levels: None,
            });
        } else {
            let lod = c.store.lod(slot, from, bucket, n).map_err(fail)?;
            let counts = lod.iter().map(|b| u32::try_from(b.transitions).unwrap_or(u32::MAX)).collect();
            let levels = lod.iter().map(|b| level_char(b.start_level)).collect();
            traces.push(WaveTrace {
                channel: ch,
                start_level,
                edges: None,
                counts: Some(counts),
                levels: Some(levels),
            });
        }
    }
    let mut decoders = Vec::new();
    if i.decoders.unwrap_or(true) {
        for (id, d) in &c.decoders {
            let inside = || d.result.frames.iter().filter(|f| f.row == 0 && f.end > from && f.start < to);
            let lane = |l: u32| match d.lanes.first() {
                Some(&first) if !d.lanes.contains(&l) => first,
                _ => l,
            };
            // one more than there may be says that there are too many; there can be millions
            let few = |n: usize| n as u64 <= u64::from(i.buckets);
            let (frames, spans) = if few(inside().take(i.buckets as usize + 1).count()) {
                let frames = inside()
                    .map(|f| WaveFrame {
                        start: f.start,
                        end: f.end,
                        label: f.label.clone(),
                        kind: f.kind,
                        lane: lane(f.lane),
                        problem: !f.problems.is_empty(),
                        text: f.value.filter(|_| is_data(f.kind)).map(|v| value_as(v, d.config.data_format)),
                        packet: f.packet,
                    })
                    .collect();
                (Some(frames), None)
            } else {
                let mut lanes: BTreeMap<u32, Stretches> = BTreeMap::new();
                for f in inside() {
                    let l = lane(f.lane);
                    lanes.entry(l).or_default().add(f.start, f.end, !f.problems.is_empty(), bucket);
                }
                let of = |(l, s): (u32, Stretches)| {
                    s.joined(bucket).into_iter().map(move |(start, end, problem)| (start, end, problem, l))
                };
                (None, Some(lanes.into_iter().flat_map(of).collect()))
            };
            let (packets, packet_spans) = if d.config.packet_line {
                let troubled: std::collections::BTreeSet<u64> = d
                    .result
                    .frames
                    .iter()
                    .filter(|f| !f.problems.is_empty() && f.end > from && f.start < to)
                    .map(|f| f.packet)
                    .collect();
                let inside = || d.result.packets.iter().filter(|p| p.end > from && p.start < to);
                if few(inside().take(i.buckets as usize + 1).count()) {
                    let packets = inside()
                        .map(|p| WavePacket {
                            start: p.start,
                            end: p.end,
                            text: packet_line_text(p, &d.config),
                            problem: troubled.contains(&p.index),
                        })
                        .collect();
                    (Some(packets), None)
                } else {
                    let mut spans = Stretches::default();
                    for p in inside() {
                        spans.add(p.start, p.end, troubled.contains(&p.index), bucket);
                    }
                    (None, Some(spans.joined(bucket)))
                }
            } else {
                (None, None)
            };
            decoders.push(WaveDecoder {
                id: id.clone(),
                name: d.config.name.clone(),
                frames,
                spans,
                packets,
                packet_spans,
            });
        }
    }
    Ok(Done::query(out(&WaveformOut { from, to, bucket, traces, decoders })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_buckets_line_up_with_the_levels_of_detail() {
        let (fine, coarse) = (1u64 << FINE_SHIFT, 1u64 << COARSE_SHIFT);
        // narrow ones are as asked for
        assert_eq!(columns(7, 1_007, 100), (7, 10));
        assert_eq!(columns(7, 7 + 1_023 * 100, 100), (7, 1_023));
        for (from, to, buckets, level) in [
            (300, 300 + 1_024 * 100, 100, fine),
            (999_999, 999_999 + 4 * coarse * 100 - 1_000, 100, fine),
            (1, 1 + 4 * coarse * 100, 100, coarse),
            (0, 5_000_000_000, 1_500, coarse),
            (123_456_789, 5_000_000_000, MAX_BUCKETS, coarse),
        ] {
            let (first, bucket) = columns(from, to, buckets);
            let asked = (to - from).div_ceil(u64::from(buckets));
            assert!(first.is_multiple_of(level) && bucket.is_multiple_of(level), "{from}..{to}");
            assert!(first <= from && from - first < level && 4 * level <= bucket, "{from}..{to}");
            assert!(bucket >= asked && bucket <= asked + asked / 4 + level / 4, "{from}..{to}: {bucket}");
            assert!((to - first).div_ceil(bucket) <= u64::from(buckets), "{from}..{to}");
        }
    }

    #[test]
    fn stretches_join_what_is_closer_than_a_bucket_in_any_order() {
        let of = |list: &[(Sample, Sample, bool)]| {
            let mut s = Stretches::default();
            list.iter().for_each(|&(start, end, problem)| s.add(start, end, problem, 10));
            s.joined(10)
        };
        assert_eq!(of(&[(0, 5, false), (15, 20, true), (31, 40, false)]), [(0, 20, true), (31, 40, false)]);
        // a long one first, then one inside it, then one from before
        assert_eq!(
            of(&[(100, 200, false), (120, 130, true), (50, 60, false)]),
            [(50, 60, false), (100, 200, true)]
        );
        // the one that closes the gap comes last
        assert_eq!(of(&[(0, 10, false), (40, 50, false), (15, 35, false)]), [(0, 50, false)]);
        assert_eq!(of(&[]), []);
    }
}
