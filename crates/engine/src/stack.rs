//! Stacked decoders in a session (ADR 0015, `docs/architecture.md`): a decoder that reads the
//! frames and packets another decoder of the capture holds, not channels. It is fed from where it
//! got to in that decoder's output, so it follows a live decode at the cost of the new data only.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use logica_core::Sample;
use logica_protocols::analyse::{Halt, Room, decoding_protocol};
use logica_protocols::pieces::Held;
use logica_protocols::stack::{Below, StackSetup, StackedDecoder, feed};
use logica_protocols::stream::collect_into;
use logica_protocols::types::{DecodeResult, Frame, SettingSpec, Settings};
use logica_protocols::{Protocol, Registry};

use crate::cmd::decoders::article;
use crate::state::{Decoder, DecoderConfig};

/// "an SPI", "an SPI or I2C": the decoders a stacked protocol reads.
fn below_names(registry: &Registry, ids: &[&str]) -> String {
    let names: Vec<&str> = ids.iter().map(|id| registry.get(id).map_or(*id, |p| p.name())).collect();
    format!("{} {}", article(names.first().copied().unwrap_or("")), names.join(" or "))
}

/// What a protocol reads, checked against a configuration: channels (`false`) or the decoder
/// named by `input` (`true`). An error says what to give instead.
pub fn reads_decoder(registry: &Registry, cfg: &DecoderConfig) -> Result<bool, String> {
    // an unknown protocol is reported by the decode itself
    let Ok(p) = decoding_protocol(registry, &cfg.protocol) else { return Ok(cfg.input.is_some()) };
    let on = p.stacks_on();
    match (&cfg.input, on.is_empty()) {
        (None, true) => Ok(false),
        (Some(_), true) => Err(format!(
            "{} reads channels, not another decoder. Leave input out and give its roles.",
            p.name()
        )),
        (None, false) => Err(format!(
            "{} reads {} decoder, not channels. Add that decoder first and give its id as input.",
            p.name(),
            below_names(registry, on)
        )),
        (Some(_), false) if cfg.roles.values().any(Option::is_some) => {
            Err(format!("{} takes its channels from the decoder it reads. Leave the roles empty.", p.name()))
        }
        (Some(_), false) => Ok(true),
    }
}

/// What the stacked protocol `p` with `settings` is created from on a decoder `below` of `b`.
fn setup(
    p: &dyn Protocol,
    settings: &Settings,
    b: &dyn Protocol,
    below: &DecoderConfig,
    rate: f64,
) -> StackSetup {
    StackSetup {
        sample_rate_hz: rate,
        below: Below {
            protocol: b.id().into(),
            settings: SettingSpec::with_defaults(b.settings(), &below.settings),
            roles: below.roles.iter().filter(|(_, ch)| ch.is_some()).map(|(k, _)| k.clone()).collect(),
        },
        settings: SettingSpec::with_defaults(p.settings(), settings),
    }
}

/// A stacked protocol that can read a decoder, with whether the decoded data reads as it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StackOption {
    /// The stacked protocol's id: `decoder.add` takes it as `protocol`, with the decoder's id as
    /// `input`.
    pub protocol: String,
    pub name: String,
    /// Whether what the decoder decoded reads as this protocol. A suggestion: nothing is added.
    pub found: bool,
    /// Why it was found, or why not.
    pub because: String,
    /// Settings read off the decoded data, for `decoder.add`; the others keep their defaults.
    pub settings: Settings,
    /// The decoder of this protocol that reads the decoder already, if there is one.
    pub decoder: Option<String>,
}

/// The stacked protocols that can read the decoder `id`: found ones first, then by name.
pub fn options(
    registry: &Registry,
    decoders: &BTreeMap<String, Decoder>,
    id: &str,
    rate: f64,
) -> Vec<StackOption> {
    let Some(below) = decoders.get(id) else { return Vec::new() };
    let Ok(b) = decoding_protocol(registry, &below.config.protocol) else { return Vec::new() };
    let mut all: Vec<StackOption> = registry
        .all()
        .iter()
        .filter(|p| p.has_decoder() && p.stacks_on().contains(&b.id()))
        .map(|p| {
            let s = setup(p.as_ref(), &Settings::new(), b, &below.config, rate);
            let (found, because, settings) = match p.recognise(&s, &below.result) {
                Some(r) => (r.found, r.because, r.settings),
                None => (
                    false,
                    format!(
                        "{} does not tell from the data whether it fits. Add it to see what it reads.",
                        p.name()
                    ),
                    Settings::new(),
                ),
            };
            let decoder = decoders
                .iter()
                .find(|(_, d)| d.config.input.as_deref() == Some(id) && d.config.protocol == p.id())
                .map(|(k, _)| k.clone());
            StackOption { protocol: p.id().into(), name: p.name().into(), found, because, settings, decoder }
        })
        .collect();
    all.sort_by(|a, b| b.found.cmp(&a.found).then_with(|| a.name.cmp(&b.name)));
    all
}

/// A stacked decoder and how much of the decoder below it has read.
pub struct LiveStack {
    decoder: Box<dyn StackedDecoder>,
    /// Frames and packets read.
    read: (usize, usize),
}

impl LiveStack {
    /// A stacked decoder for `cfg` on a decoder with the configuration `below`.
    pub fn new(
        registry: &Registry,
        cfg: &DecoderConfig,
        below_id: &str,
        below: &DecoderConfig,
        sample_rate_hz: f64,
    ) -> Result<Self, String> {
        let p = decoding_protocol(registry, &cfg.protocol)?;
        let b = decoding_protocol(registry, &below.protocol)?;
        if !p.stacks_on().contains(&b.id()) {
            return Err(format!(
                "{} reads {} decoder; {} ({below_id}) is {} {} decoder.",
                p.name(),
                below_names(registry, p.stacks_on()),
                below.name,
                article(b.name()),
                b.name()
            ));
        }
        let setup = setup(p, &cfg.settings, b, below, sample_rate_hz);
        Ok(LiveStack { decoder: p.stacked(&setup, None)?, read: (0, 0) })
    }

    /// The decoder below forgot `frames` and `packets` from its front (a ring capture).
    pub fn shift(&mut self, frames: usize, packets: usize) {
        self.read = (self.read.0.saturating_sub(frames), self.read.1.saturating_sub(packets));
    }

    /// Reads the packets `below` holds beyond what was read before and appends what the decoder
    /// emitted to `into`, which takes no more memory than `room` allows. Returns whether anything
    /// was appended.
    pub fn advance(
        &mut self,
        below: &DecodeResult,
        into: &mut DecodeResult,
        room: Room,
    ) -> Result<bool, Halt> {
        let before = (into.frames.len(), into.packets.len(), into.notes.len());
        let (decoder, mut full) = (&mut self.decoder, None);
        feed(below, &mut self.read, |frames, packets| {
            let mut left = room.bytes.saturating_sub(into.bytes());
            decoder.limit(left);
            // it reads a copy of the frames, and a packet can have any number of them
            let mut cut = None;
            let mut fit = frames.take_while(|f| {
                let size = size_of::<Frame>() + f.held();
                if size > left {
                    cut = Some(f.start);
                }
                left = left.saturating_sub(size);
                cut.is_none()
            });
            decoder.push(&mut fit, packets);
            let o = decoder.drain();
            full = o.full.or(cut);
            collect_into(into, o);
            full.is_none()
        });
        match full {
            Some(at) => {
                self.decoder.finish(at);
                collect_into(into, self.decoder.drain());
                Err(Halt::Full { at })
            }
            None => Ok((into.frames.len(), into.packets.len(), into.notes.len()) != before),
        }
    }

    /// The decoder below is complete and the capture ends at `end`: reads the rest and lets the
    /// decoder emit what is pending.
    pub fn finish(
        mut self,
        below: &DecodeResult,
        end: Sample,
        into: &mut DecodeResult,
        room: Room,
    ) -> Result<(), Halt> {
        self.advance(below, into, room)?;
        self.decoder.limit(room.bytes.saturating_sub(into.bytes()));
        self.decoder.finish(end);
        collect_into(into, self.decoder.drain());
        Ok(())
    }
}

/// The decoders' ids with every decoder after the one it reads (ids in order otherwise). A
/// decoder whose input is missing comes last.
pub fn order(decoders: &BTreeMap<String, Decoder>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(decoders.len());
    let mut left: Vec<&String> = decoders.keys().collect();
    while !left.is_empty() {
        let before = left.len();
        left.retain(|id| {
            let ready = decoders[*id].config.input.as_ref().is_none_or(|i| out.contains(i));
            if ready {
                out.push((*id).clone());
            }
            !ready
        });
        if left.len() == before {
            out.extend(left.drain(..).cloned());
        }
    }
    out
}

/// The decoders that read `id`, directly.
pub fn readers(decoders: &BTreeMap<String, Decoder>, id: &str) -> Vec<String> {
    decoders.iter().filter(|(_, d)| d.config.input.as_deref() == Some(id)).map(|(k, _)| k.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use logica_protocols::types::{FrameKind, Packet, PacketStream};

    #[test]
    fn a_packet_that_is_too_large_to_copy_is_read_as_far_as_it_fits() {
        let registry = logica_protocols::registry();
        let config = |protocol: &str, roles: &[(&str, u32)], input: Option<&str>| DecoderConfig {
            protocol: protocol.into(),
            roles: roles.iter().map(|&(k, ch)| (k.to_string(), Some(ch))).collect(),
            settings: Settings::new(),
            name: protocol.into(),
            data_format: Default::default(),
            packet_line: false,
            input: input.map(Into::into),
        };
        let spi = config("spi", &[("clk", 0), ("cs", 1), ("mosi", 2)], None);
        let flash = config("spi-flash", &[], Some("spi-1"));
        // one read of a flash, with chip select active all the time
        let mut below = DecodeResult::default();
        for n in 0..10_000u64 {
            below.frames.push(Frame {
                start: n * 10,
                end: n * 10 + 10,
                lane: 2,
                kind: FrameKind::Data,
                value: Some(if n == 0 { 3.0 } else { 0.0 }),
                label: "00".into(),
                detail: None,
                problems: Vec::new(),
                packet: 0,
                row: 0,
            });
        }
        let mosi = PacketStream { label: "MOSI".into(), lane: 2, bytes: vec![3] };
        let title = String::new();
        below.packets.push(Packet { index: 0, start: 0, end: 100_000, title, streams: vec![mosi] });
        let advance = |bytes: usize| {
            let mut live = LiveStack::new(&registry, &flash, "spi-1", &spi, 1e6).unwrap();
            let mut into = DecodeResult::default();
            (live.advance(&below, &mut into, Room { bytes, ..Room::default() }), into)
        };
        let (end, whole) = advance(usize::MAX);
        assert_eq!((end, whole.packets.len()), (Ok(true), 0), "the last packet is given out at the end");
        let (end, part) = advance(below.frames.bytes() / 2);
        let Err(Halt::Full { at }) = end else { panic!("{end:?}") };
        assert!((49_000..=50_000).contains(&at), "{at}");
        assert_eq!(part.packets.len(), 1);
    }
}
