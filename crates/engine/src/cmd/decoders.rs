//! Decoders on a capture: add, update, remove, and paged decoded output.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use logica_core::Sample;
use logica_core::capture::CaptureState;
use logica_protocols::analyse::{Decoding, Halt, LiveDecode, decoding_protocol};
use logica_protocols::format::as_text;
use logica_protocols::pieces::Pieces;
use logica_protocols::protocol::Symptom;
use logica_protocols::types::{
    DataFormat, DecodeResult, Frame, FrameKind, Packet, ProblemCode, Roles, SettingSpec, Settings,
};

use crate::contract::{CommandError, ErrorCode, Event};
use crate::engine::{Ctx, Done, Engine, err};
use crate::stack::{LiveStack, StackOption, options, readers, reads_decoder};
use crate::starts::{DecoderStart, KeptStart};
use crate::state::{Decoder, DecoderConfig, DecoderSummary, Live};

use super::{Nothing, inv, kept_range, out};

/// A decoder from its configuration and decode, its channels in the protocol's role order; a
/// stacked decoder has the channels of the decoder it reads.
pub(crate) fn decoder(e: &Engine, capture: &str, cfg: DecoderConfig, result: DecodeResult) -> Decoder {
    let order: Vec<String> = e
        .registry
        .get(&cfg.protocol)
        .map(|p| p.roles().iter().map(|r| r.key.clone()).collect())
        .unwrap_or_default();
    let keys: Vec<&str> = order.iter().map(String::as_str).collect();
    let below =
        cfg.input.as_ref().and_then(|i| e.capture(capture).ok()?.decoders.get(i)).map(|b| b.channels.clone());
    let mut d = Decoder::new(cfg, result, &keys);
    if let Some(channels) = below {
        d.channels = channels;
    }
    d.start = e.capture(capture).ok().and_then(|c| start_of(e, c, &d.config));
    d
}

/// All settings of a decoder, defaults filled in.
fn all_settings(e: &Engine, cfg: &DecoderConfig) -> Settings {
    let specs = e.registry.get(&cfg.protocol).map(|p| p.settings().to_vec()).unwrap_or_default();
    SettingSpec::with_defaults(&specs, &cfg.settings)
}

/// Where a decoder begins in a ring capture that starts its decoders at whole packets.
fn start_of(e: &Engine, c: &crate::state::Capture, cfg: &DecoderConfig) -> Option<DecoderStart> {
    c.whole_packets.as_ref()?;
    crate::starts::for_decoder(c, cfg, &all_settings(e, cfg))
}

/// Decodes a whole capture with a configuration (a capture that is not running).
pub(crate) fn run_decode(
    e: &Engine,
    capture: &str,
    cfg: &DecoderConfig,
) -> Result<DecodeResult, CommandError> {
    decode_now(e, capture, cfg).map(|(result, _)| result)
}

/// Decodes a capture as it is now: a finished capture whole; a capture still running as far as it
/// gets in a moment, with a live decode that goes on from there (issue #396). A stacked decoder reads the
/// decode of the decoder below it instead of the capture. One that uses up the memory for decoded
/// data ends there, with a note.
fn decode_now(
    e: &Engine,
    capture: &str,
    cfg: &DecoderConfig,
) -> Result<(DecodeResult, Option<Live>), CommandError> {
    decode_with(e, capture, cfg, begin(e, capture, cfg)?)
}

/// [`decode_now`] in place of what decoder `id` holds, which is given back first: both together
/// could take twice the memory for decoded data. It is kept when the configuration does not fit.
fn decode_instead(
    e: &mut Engine,
    capture: &str,
    id: &str,
    cfg: &DecoderConfig,
) -> Result<(DecodeResult, Option<Live>), CommandError> {
    let live = begin(e, capture, cfg)?;
    if let Some(d) = e.capture_mut(capture)?.decoders.get_mut(id) {
        (d.result, d.live) = (DecodeResult::default(), None);
    }
    decode_with(e, capture, cfg, live)
}

/// A decode that has read nothing yet. An error says what does not fit.
fn begin(e: &Engine, capture: &str, cfg: &DecoderConfig) -> Result<Live, CommandError> {
    let c = e.capture(capture)?;
    let bad = |m: String| err(ErrorCode::InvalidInput, m);
    if reads_decoder(&e.registry, cfg).map_err(bad)? {
        let input = cfg.input.as_deref().unwrap_or_default();
        let below = c.decoders.get(input).ok_or_else(|| {
            err(ErrorCode::NotFound, format!("There is no decoder \"{input}\" on this capture to read."))
        })?;
        let live = LiveStack::new(&e.registry, cfg, input, &below.config, c.meta.sample_rate_hz);
        return Ok(Live::Stack(live.map_err(bad)?));
    }
    // while it runs a decoder follows the capture from its start
    let from = match c.meta.state {
        CaptureState::Capturing => 0,
        _ => start_of(e, c, cfg).map_or(0, |s| s.at),
    };
    decoding_protocol(&e.registry, &cfg.protocol)
        .and_then(|p| LiveDecode::starting(&Decoding(p), &c.store, &c.meta, &cfg.roles, &cfg.settings, from))
        .map(Live::Wires)
        .map_err(bad)
}

fn decode_with(
    e: &Engine,
    capture: &str,
    cfg: &DecoderConfig,
    mut live: Live,
) -> Result<(DecodeResult, Option<Live>), CommandError> {
    let c = e.capture(capture)?;
    let below = cfg.input.as_ref().and_then(|i| c.decoders.get(i));
    // the decoder it reads may still read a capture that ended
    let more = c.meta.state == CaptureState::Capturing || below.is_some_and(|b| b.live.is_some());
    let below = below.map(|b| &b.result);
    let allowance = e.allowance(c);
    let (mut result, room) = (DecodeResult::default(), allowance.room(0));
    let done = if more {
        live.join(&c.store, below, &mut result, room).map(|()| Some(live))
    } else {
        live.finish(&c.store, c.store.sample_count(), below, &mut result, room).map(|()| None)
    };
    match done {
        Ok(live) => Ok((result, live)),
        Err(Halt::Failed(m)) => Err(err(ErrorCode::InvalidInput, m)),
        Err(halt) => {
            result.notes.push(allowance.stopped("Decoding", &halt));
            Ok((result, None))
        }
    }
}

/// After a decoder changed: the decoders that read it decode again, and so on up the stack. They
/// are derived from it, so this is part of its command and its undo, not an entry of its own. One
/// that no longer fits (the SPI decoder went to 16-bit words) keeps its settings and says why it
/// is empty.
fn follow_stack(e: &mut Engine, capture: &str, decoder_id: &str) {
    let Ok(c) = e.capture(capture) else { return };
    let name = c.decoders.get(decoder_id).map(|d| d.config.name.clone()).unwrap_or_default();
    for id in readers(&c.decoders, decoder_id) {
        let Ok(c) = e.capture(capture) else { return };
        let cfg = c.decoders[&id].config.clone();
        let (result, live) = decode_instead(e, capture, &id, &cfg).unwrap_or_else(|x| {
            let note = format!("{}{}", nothing_since(&name), x.message);
            (DecodeResult { notes: vec![note], ..DecodeResult::default() }, None)
        });
        let mut d = decoder(e, capture, cfg, result);
        d.live = live;
        let Ok(c) = e.capture_mut(capture) else { return };
        c.decoders.insert(id.clone(), d);
        e.emit(Event::DecoderUpdated { capture: capture.into(), decoder: id.clone() });
        follow_stack(e, capture, &id);
    }
}

/// A ring capture ended and holds only its newest part (ADR 0018): its decoders and virtual analog
/// channels begin again at the samples kept, as they do when its file is opened, and follow the
/// capture from there. The live decode knew the samples before the cut, so it holds packets that
/// began there, was in step where a decode that starts at the cut is not yet, and counted problems
/// of the dropped part (issue #230).
pub(crate) fn decode_kept(e: &mut Engine, capture: &str) {
    let followed = keep_starts(e, capture);
    let Ok(c) = e.capture(capture) else { return };
    let analog: Vec<String> = c.analog.keys().cloned().collect();
    for id in crate::stack::order(&c.decoders) {
        let Ok(c) = e.capture(capture) else { return };
        let (cfg, was_live) = (c.decoders[&id].config.clone(), c.decoders[&id].live.is_some());
        let made = begin(e, capture, &cfg).map(|live| {
            let mut d = decoder(e, capture, cfg, DecodeResult::default());
            d.live = Some(live);
            d
        });
        let Some(d) = e.capture_mut(capture).ok().and_then(|c| c.decoders.get_mut(&id)) else { return };
        match made {
            Ok(made) => *d = made,
            // one that decoded keeps what it had; one that no longer fits its input said so before
            Err(x) if was_live || followed.contains(&id) => {
                d.live = None;
                d.result.notes.push(kept_not_decoded(&x.message))
            }
            Err(_) => {}
        }
    }
    for id in analog {
        let Ok(c) = e.capture(capture) else { return };
        let made = super::analog::begun(c, c.analog[&id].config.clone());
        let Some(a) = e.capture_mut(capture).ok().and_then(|c| c.analog.get_mut(&id)) else { return };
        match made {
            Ok(made) => *a = made,
            Err(why) => {
                a.live = None;
                a.result.notes.push(kept_not_decoded(&why));
            }
        }
    }
}

/// Everything decoded of a finished capture is computed anew; what cannot be keeps what it had.
/// Returns the decoders and channels, for their events.
fn decode_again(e: &mut Engine, capture: &str) -> (Vec<String>, Vec<String>) {
    let Ok(c) = e.capture(capture) else { return Default::default() };
    let decoders = crate::stack::order(&c.decoders);
    let analog: Vec<String> = c.analog.keys().cloned().collect();
    for id in &decoders {
        let Ok(c) = e.capture(capture) else { break };
        let cfg = c.decoders[id].config.clone();
        let was_live = c.decoders[id].live.is_some();
        let made = decode_instead(e, capture, id, &cfg).map(|(result, _)| decoder(e, capture, cfg, result));
        let Some(d) = e.capture_mut(capture).ok().and_then(|c| c.decoders.get_mut(id)) else { break };
        match made {
            Ok(made) => *d = made,
            // one that decoded keeps what it had; one that no longer fits its input said so before
            Err(x) if was_live => {
                d.live = None;
                d.result.notes.push(kept_not_decoded(&x.message))
            }
            Err(_) => {}
        }
    }
    for id in &analog {
        let Ok(c) = e.capture(capture) else { break };
        let was = &c.analog[id];
        let made = super::analog::computed(c, was.config.clone(), &e.allowance(c).without(was.bytes()));
        let Some(a) = e.capture_mut(capture).ok().and_then(|c| c.analog.get_mut(id)) else { break };
        match made {
            Ok(made) => *a = made,
            Err(why) => {
                a.live = None;
                a.result.notes.push(kept_not_decoded(&why));
            }
        }
    }
    e.refresh_math(capture);
    (decoders, analog)
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WholePacketsIn {
    pub capture: String,
    /// Whether each decoder starts at its first whole packet instead of at the cut.
    pub on: bool,
}

/// Switches where a ring capture's decoders start. While it runs only the choice is kept: they
/// follow it from what came before and start anew when it ends.
pub(crate) fn whole_packets(e: &mut Engine, _: &Ctx, i: WholePacketsIn) -> Result<Done, CommandError> {
    let c = e.capture_mut(&i.capture)?;
    let ended = c.meta.state != CaptureState::Capturing;
    let title = c.meta.title.clone();
    let Some(w) = &mut c.whole_packets else {
        return Err(err(
            ErrorCode::InvalidInput,
            format!(
                "The decoders of {title} already start where it begins: only a capture that kept its newest \
                 part has a cut, and only one made since this option exists knows where packets begin after it."
            ),
        ));
    };
    let was = std::mem::replace(&mut w.on, i.on);
    let back = WholePacketsIn { capture: i.capture.clone(), on: was };
    if was != i.on && ended {
        let (decoders, analog) = decode_again(e, &i.capture);
        for decoder in decoders {
            e.emit(Event::DecoderUpdated { capture: i.capture.clone(), decoder });
        }
        for analog in analog {
            e.emit(Event::AnalogUpdated { capture: i.capture.clone(), analog });
        }
    }
    let at = if i.on { "whole packets" } else { "the cut" };
    Ok(Done::edit(
        out(&Nothing {}),
        inv("capture.wholePackets", &back),
        format!("made the decoders of {title} start at {at}"),
    ))
}

/// The decoders on channels emit what is pending, and where each can start in the kept part is
/// remembered with the capture: the samples left do not tell. One that was behind
/// knows a start only if it got that far. Returns the decoders that followed it.
fn keep_starts(e: &mut Engine, capture: &str) -> Vec<String> {
    let Ok(c) = e.capture(capture) else { return Vec::new() };
    let wires = |d: &&Decoder| matches!(d.live, Some(Live::Wires(_)));
    let list = c.decoders.iter().filter(|(_, d)| wires(d));
    let settings: Vec<(String, Settings)> =
        list.map(|(id, d)| (id.clone(), all_settings(e, &d.config))).collect();
    let mut allowance = e.allowance(c);
    let Ok(c) = e.capture_mut(capture) else { return Vec::new() };
    let (first, end) = (c.store.first_sample(), c.store.sample_count());
    let (mut starts, mut followed) = (Vec::new(), Vec::new());
    for (id, settings) in settings {
        let Some(d) = c.decoders.get_mut(&id) else { continue };
        let decoded = d.position().unwrap_or(end);
        if decoded >= end {
            d.finish_live(&c.store, end, None, &mut allowance);
        }
        let of = (d.config.protocol.as_str(), &d.config.roles, settings);
        let start = KeptStart::choose(of, &d.result.starts, first, end);
        if start.whole || decoded >= KeptStart::last(first, end) {
            starts.push(start);
        }
        followed.push(id);
    }
    if let Some(w) = &mut c.whole_packets {
        w.starts = starts;
    }
    followed
}

fn kept_not_decoded(why: &str) -> String {
    format!(
        "The kept part could not be decoded on its own, so this may still show what came before it: {why}"
    )
}

/// The start of the note of a stacked decoder that no longer fits the decoder it reads.
fn nothing_since(name: &str) -> String {
    format!("Nothing is decoded since {name} changed: ")
}

/// A decoder was renamed: the decoders reading it that say why they decode nothing name it anew.
/// What they decode does not change.
fn rename_in_notes(e: &mut Engine, capture: &str, decoder_id: &str, old: &str, new: &str) {
    let Ok(c) = e.capture_mut(capture) else { return };
    let (from, to) = (nothing_since(old), nothing_since(new));
    let mut renamed = Vec::new();
    for id in readers(&c.decoders, decoder_id) {
        let Some(d) = c.decoders.get_mut(&id) else { continue };
        for n in &mut d.result.notes {
            if let Some(why) = n.strip_prefix(&from) {
                *n = format!("{to}{why}");
                renamed.push(id.clone());
            }
        }
    }
    for decoder in renamed {
        e.emit(Event::DecoderUpdated { capture: capture.into(), decoder });
    }
}

/// After a channel was renamed: the decoders reading it decode again, as what they decode names
/// the channel (a UART's packets), and the decoders and channels reading them follow. Part of the
/// rename and its undo, not an entry of its own.
pub(crate) fn follow_channel(e: &mut Engine, capture: &str, channel: u32) {
    let Ok(c) = e.capture(capture) else { return };
    let reading: Vec<String> = c
        .decoders
        .iter()
        .filter(|(_, d)| d.config.roles.values().any(|r| *r == Some(channel)))
        .map(|(id, _)| id.clone())
        .collect();
    for id in reading {
        let Ok(c) = e.capture(capture) else { return };
        let cfg = c.decoders[&id].config.clone();
        // it decoded before with the same settings, so it does again
        let Ok((result, live)) = decode_instead(e, capture, &id, &cfg) else { continue };
        let mut d = decoder(e, capture, cfg, result);
        d.live = live;
        let Ok(c) = e.capture_mut(capture) else { return };
        c.decoders.insert(id.clone(), d);
        e.emit(Event::DecoderUpdated { capture: capture.into(), decoder: id.clone() });
        super::analog::follow_decoder(e, capture, &id);
        follow_stack(e, capture, &id);
    }
}

fn channels_text(r: &Roles) -> String {
    let mut chs: Vec<u32> = r.values().flatten().copied().collect();
    chs.sort_unstable();
    chs.dedup();
    let list: Vec<String> = chs.iter().map(|c| format!("CH{c}")).collect();
    match list.len() {
        0 => String::new(),
        1 => format!(" on {}", list[0]),
        n => format!(" on {} and {}", list[..n - 1].join(", "), list[n - 1]),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecoderAddIn {
    pub capture: String,
    /// A protocol id from protocol.list, such as "i2c".
    pub protocol: String,
    /// Role to physical channel, such as {"scl": 5, "sda": 4}. Empty for a stacked decoder.
    #[serde(default)]
    pub roles: Roles,
    /// For a stacked decoder (a protocol with `stacksOn` in protocol.list, such as "spi-flash"):
    /// the id of the decoder it reads instead of channels.
    pub input: Option<String>,
    #[serde(default)]
    pub settings: Settings,
    pub name: Option<String>,
    /// How its data is written in the waveform's text row (default ASCII).
    pub data_format: Option<DataFormat>,
    /// A second line in the waveform with each whole packet as one text (default off).
    pub packet_line: Option<bool>,
    /// The decoder id to use (redo and undo use the id it had); a new one when absent.
    pub id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DecoderOut {
    pub decoder: DecoderSummary,
    /// Stacked protocols the new decoder's data reads as and no decoder reads yet (ADR 0015),
    /// each with its reason: a suggestion to add one with `input`. `decoder.stacks` lists all
    /// that fit the decoder.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub looks_like: Vec<StackOption>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct DecoderStacksOut {
    /// The stacked protocols that can read the decoder, found ones first.
    pub stacks: Vec<StackOption>,
}

/// The stacked protocols that can read a decoder, and whether its data reads as each.
pub(crate) fn stacks(e: &mut Engine, _: &Ctx, i: DecoderRef) -> Result<Done, CommandError> {
    find(e, &i.capture, &i.decoder)?;
    let c = e.capture(&i.capture)?;
    let stacks = options(&e.registry, &c.decoders, &i.decoder, c.meta.sample_rate_hz);
    Ok(Done::query(out(&DecoderStacksOut { stacks })))
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecoderRef {
    pub capture: String,
    pub decoder: String,
}

pub(crate) fn add(e: &mut Engine, ctx: &Ctx, i: DecoderAddIn) -> Result<Done, CommandError> {
    let p = e.registry.get(&i.protocol).ok_or_else(|| {
        err(
            ErrorCode::NotFound,
            format!("There is no protocol \"{}\". protocol.list shows them all.", i.protocol),
        )
    })?;
    let title = p.title(&i.settings);
    let cfg = DecoderConfig {
        protocol: i.protocol.clone(),
        roles: i.roles.clone(),
        settings: i.settings.clone(),
        name: i.name.clone().unwrap_or_else(|| title.clone()),
        data_format: i.data_format.unwrap_or_default(),
        packet_line: i.packet_line.unwrap_or(false),
        input: i.input.clone(),
    };
    let below = i.input.as_ref().and_then(|b| e.capture(&i.capture).ok()?.decoders.get(b));
    let below = below.map(|b| b.config.name.clone());
    let (result, live) = match (decode_now(e, &i.capture, &cfg), below) {
        (Ok(done), _) => done,
        // an undo or redo brings back a stacked decoder whose decoder changed so that it no
        // longer fits: it stays empty and says why, as it did
        (Err(x), Some(name)) if ctx.replay => {
            let note = format!("{}{}", nothing_since(&name), x.message);
            (DecodeResult { notes: vec![note], ..DecodeResult::default() }, None)
        }
        (Err(x), _) => return Err(x),
    };
    // what it is on: its channels, or the decoder it reads
    let on = match &i.input {
        Some(input) => {
            format!(" on {}", e.capture(&i.capture)?.decoders.get(input).map_or(input, |b| &b.config.name))
        }
        None => channels_text(&i.roles),
    };
    let id = match &i.id {
        Some(id) => {
            e.reserve_id(id);
            id.clone()
        }
        None => e.new_id(&format!("{}-", i.protocol)),
    };
    let mut d = decoder(e, &i.capture, cfg.clone(), result);
    d.live = live;
    let c = e.capture_mut(&i.capture)?;
    if c.decoders.contains_key(&id) {
        return Err(err(ErrorCode::InvalidInput, format!("A decoder with the id \"{id}\" already exists.")));
    }
    let summary = DecoderSummary::of(&id, &d);
    c.decoders.insert(id.clone(), d);
    let c = e.capture(&i.capture)?;
    let looks_like: Vec<StackOption> = options(&e.registry, &c.decoders, &id, c.meta.sample_rate_hz)
        .into_iter()
        .filter(|o| o.found && o.decoder.is_none())
        .collect();
    e.emit(Event::DecoderUpdated { capture: i.capture.clone(), decoder: id.clone() });
    super::analog::follow_decoder(e, &i.capture, &id);
    let canonical = DecoderAddIn {
        id: Some(id.clone()),
        name: Some(cfg.name.clone()),
        data_format: Some(cfg.data_format),
        packet_line: Some(cfg.packet_line),
        ..i.clone()
    };
    Ok(Done::edit(
        out(&DecoderOut { decoder: summary, looks_like }),
        inv("decoder.remove", &DecoderRef { capture: i.capture.clone(), decoder: id }),
        format!("added {} {title} decoder{on}", article(&title)),
    )
    .canonical(out(&canonical)))
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecoderUpdateIn {
    pub capture: String,
    pub decoder: String,
    /// New roles (all of them). A stacked decoder has none; the decoder it reads cannot be
    /// changed, so remove it and add it on the other one.
    pub roles: Option<Roles>,
    /// Settings to change; the others keep their values.
    pub settings: Option<Settings>,
    /// Replace all settings instead of merging (what an undo uses).
    #[serde(default)]
    pub replace_settings: bool,
    pub name: Option<String>,
    /// How its data is written in the waveform's text row; changing only this does not decode
    /// again.
    pub data_format: Option<DataFormat>,
    /// A second line in the waveform with each whole packet as one text; changing only this
    /// does not decode again.
    pub packet_line: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProblemChange {
    pub code: ProblemCode,
    pub before: u64,
    pub after: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DecoderUpdateOut {
    pub decoder: DecoderSummary,
    /// How the problem counts changed. Empty while the decoder is still `decoding`: its problems are
    /// not all counted yet.
    pub problem_changes: Vec<ProblemChange>,
}

fn packet_text(p: &Packet) -> String {
    match p.streams.as_slice() {
        [one] => as_text(&one.bytes),
        many => {
            many.iter().map(|s| format!("{}: {}", s.label, as_text(&s.bytes))).collect::<Vec<_>>().join(" | ")
        }
    }
}

fn find(e: &Engine, capture: &str, decoder: &str) -> Result<(), CommandError> {
    if e.capture(capture)?.decoders.contains_key(decoder) {
        Ok(())
    } else {
        Err(err(ErrorCode::NotFound, format!("There is no decoder \"{decoder}\" on this capture.")))
    }
}

pub(crate) fn update(e: &mut Engine, _: &Ctx, i: DecoderUpdateIn) -> Result<Done, CommandError> {
    find(e, &i.capture, &i.decoder)?;
    let old = e.capture(&i.capture)?.decoders[&i.decoder].config.clone();
    let before = e.capture(&i.capture)?.decoders[&i.decoder].result.problem_counts.clone();
    let mut cfg = old.clone();
    if let Some(r) = &i.roles {
        cfg.roles = r.clone();
    }
    if let Some(s) = &i.settings {
        if i.replace_settings {
            cfg.settings = s.clone();
        } else {
            cfg.settings.extend(s.clone());
        }
    }
    if let Some(n) = &i.name {
        cfg.name = n.clone();
    }
    if let Some(f) = i.data_format {
        cfg.data_format = f;
    }
    if let Some(p) = i.packet_line {
        cfg.packet_line = p;
    }
    // the name and how the data is shown do not change what is decoded
    let same = cfg.roles == old.roles && cfg.settings == old.settings;
    let (result, live) = if same {
        let c = e.capture_mut(&i.capture)?;
        let d = c
            .decoders
            .get_mut(&i.decoder)
            .ok_or_else(|| err(ErrorCode::NotFound, "There is no such decoder."))?;
        (std::mem::take(&mut d.result), d.live.take())
    } else {
        decode_instead(e, &i.capture, &i.decoder, &cfg)?
    };
    let after = if live.is_some() { before.clone() } else { result.problem_counts.clone() };
    let mut d = decoder(e, &i.capture, cfg, result);
    d.live = live;
    let c = e.capture_mut(&i.capture)?;
    let summary = DecoderSummary::of(&i.decoder, &d);
    c.decoders.insert(i.decoder.clone(), d);
    e.emit(Event::DecoderUpdated { capture: i.capture.clone(), decoder: i.decoder.clone() });
    super::analog::follow_decoder(e, &i.capture, &i.decoder);
    if !same {
        follow_stack(e, &i.capture, &i.decoder);
    } else if let Some(name) = i.name.as_deref().filter(|n| *n != old.name) {
        rename_in_notes(e, &i.capture, &i.decoder, &old.name, name);
    }
    let codes: std::collections::BTreeSet<ProblemCode> = before.keys().chain(after.keys()).copied().collect();
    let problem_changes = codes
        .into_iter()
        .map(|code| ProblemChange {
            code,
            before: before.get(&code).copied().unwrap_or(0),
            after: after.get(&code).copied().unwrap_or(0),
        })
        .filter(|p| p.before != p.after)
        .collect();
    let back = DecoderUpdateIn {
        capture: i.capture.clone(),
        decoder: i.decoder.clone(),
        roles: Some(old.roles),
        settings: Some(old.settings),
        replace_settings: true,
        name: Some(old.name.clone()),
        data_format: Some(old.data_format),
        packet_line: Some(old.packet_line),
    };
    Ok(Done::edit(
        out(&DecoderUpdateOut { decoder: summary, problem_changes }),
        inv("decoder.update", &back),
        format!("changed the {} decoder", old.name),
    ))
}

pub(crate) fn remove(e: &mut Engine, _: &Ctx, i: DecoderRef) -> Result<Done, CommandError> {
    find(e, &i.capture, &i.decoder)?;
    let c = e.capture_mut(&i.capture)?;
    // a decoder another one reads stays: removing it would take that one's data away with it
    if let Some(reader) = readers(&c.decoders, &i.decoder).first() {
        let (name, on) = (&c.decoders[reader].config.name, &c.decoders[&i.decoder].config.name);
        return Err(err(
            ErrorCode::InvalidInput,
            format!("{name} ({reader}) reads {on}. Remove {name} first, then {on}."),
        ));
    }
    let d =
        c.decoders.remove(&i.decoder).ok_or_else(|| err(ErrorCode::NotFound, "There is no such decoder."))?;
    e.emit(Event::DecoderUpdated { capture: i.capture.clone(), decoder: i.decoder.clone() });
    super::analog::follow_decoder(e, &i.capture, &i.decoder);
    let back = DecoderAddIn {
        capture: i.capture.clone(),
        protocol: d.config.protocol.clone(),
        roles: d.config.roles.clone(),
        input: d.config.input.clone(),
        settings: d.config.settings.clone(),
        name: Some(d.config.name.clone()),
        data_format: Some(d.config.data_format),
        packet_line: Some(d.config.packet_line),
        id: Some(i.decoder.clone()),
    };
    Ok(Done::edit(
        out(&Nothing {}),
        inv("decoder.add", &back),
        format!("removed the {} decoder", d.config.name),
    ))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecoderFramesIn {
    pub capture: String,
    pub decoder: String,
    /// Packets (a UART line, an I2C transaction) instead of single frames.
    #[serde(default)]
    pub packets: bool,
    pub from: Option<Sample>,
    pub to: Option<Sample>,
    /// Only frames of this kind.
    pub kind: Option<FrameKind>,
    /// Only frames (or packets with frames) that have problems.
    #[serde(default)]
    pub problems: bool,
    /// Only items whose label, detail, title or text contains this (any case).
    pub text: Option<String>,
    /// From the previous page's `nextCursor`.
    pub cursor: Option<usize>,
    /// Items per page (default 100, at most 1,000).
    pub limit: Option<usize>,
    /// Group the problems and explain likely causes.
    #[serde(default)]
    pub explain: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PacketItem {
    pub packet: Packet,
    /// Every stream as text, labelled: "Write to 0x57: ·· | Read from 0x57: CALIBRATED 2026".
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProblemGroup {
    pub code: ProblemCode,
    pub count: u64,
    /// Sample of the first one, to jump to.
    pub first: Option<Sample>,
    /// Different messages seen (at most three).
    pub messages: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Explanation {
    pub problems: Vec<ProblemGroup>,
    /// Symptoms, causes and actions for this protocol (`docs/architecture.md`, symptom tables).
    pub causes: Vec<Symptom>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DecoderFramesOut {
    /// Items that match, over all pages.
    pub total: usize,
    pub frames: Vec<Frame>,
    pub packets: Vec<PacketItem>,
    pub next_cursor: Option<usize>,
    pub explanation: Option<Explanation>,
    /// More is still to come: the capture runs, or it ended and is still being decoded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub decoding: bool,
}

/// `limit` of the items from the one numbered `start` on, and in `total` how many there are; only
/// the page is held.
fn paged<'a, T>(
    items: impl Iterator<Item = &'a T>,
    start: usize,
    limit: usize,
    total: &mut usize,
) -> Vec<&'a T> {
    let mut page = Vec::new();
    for item in items {
        if *total >= start && page.len() < limit {
            page.push(item);
        }
        *total += 1;
    }
    page
}

/// Whether every one of `items` lies in `from..to`, as `span` has them, without looking at each:
/// they are in the order they began, so only the first and the last can lie outside.
fn all_within<T>(items: &Pieces<T>, span: impl Fn(&T) -> (Sample, Sample), from: Sample, to: Sample) -> bool {
    items.iter().take_while(|t| span(t).0 <= from).all(|t| span(t).1 > from)
        && items.last().is_none_or(|t| span(t).0 < to)
}

pub(crate) fn frames(e: &mut Engine, _: &Ctx, i: DecoderFramesIn) -> Result<Done, CommandError> {
    find(e, &i.capture, &i.decoder)?;
    let c = e.capture(&i.capture)?;
    let d = &c.decoders[&i.decoder];
    let r = &d.result;
    // frames of a ring capture's dropped part are gone with it: a range there says so
    let (from, to, _) = kept_range(&c.store, i.from, i.to)?;
    let text = i.text.as_ref().map(|t| t.to_lowercase());
    let has = |s: &str| text.as_ref().is_none_or(|t| super::contains_lower(s, t));
    let limit = i.limit.unwrap_or(100).clamp(1, 1000);
    let start = i.cursor.unwrap_or(0);
    let whole = i.from.is_none() && i.to.is_none() && text.is_none() && !i.problems;
    let frame_ok = |f: &Frame| {
        f.end > from
            && f.start < to
            && i.kind.is_none_or(|k| f.kind == k)
            && (!i.problems || !f.problems.is_empty())
            && (has(&f.label) || f.detail.as_deref().is_some_and(has))
    };
    let mut o = DecoderFramesOut {
        total: 0,
        frames: Vec::new(),
        packets: Vec::new(),
        next_cursor: None,
        explanation: None,
        decoding: d.live.is_some(),
    };
    if i.packets {
        let with_problems: std::collections::BTreeSet<u64> = if i.problems {
            r.frames.iter().filter(|f| !f.problems.is_empty()).map(|f| f.packet).collect()
        } else {
            Default::default()
        };
        let matching = r.packets.iter().filter(|p| {
            p.end > from
                && p.start < to
                && (!i.problems || with_problems.contains(&p.index))
                && (has(&p.title) || has(&packet_text(p)))
        });
        // the window asks this again and again while a capture runs: a page takes as long as a page
        let page = if whole && all_within(&r.packets, |p| (p.start, p.end), from, to) {
            o.total = r.packets.len();
            r.packets.iter_from(start).take(limit).collect()
        } else {
            paged(matching, start, limit, &mut o.total)
        };
        o.packets =
            page.into_iter().map(|p| PacketItem { packet: p.clone(), text: packet_text(p) }).collect();
    } else {
        let matching = r.frames.iter().filter(|f| frame_ok(f));
        let page = if whole && i.kind.is_none() && all_within(&r.frames, |f| (f.start, f.end), from, to) {
            o.total = r.frames.len();
            r.frames.iter_from(start).take(limit).collect()
        } else {
            paged(matching, start, limit, &mut o.total)
        };
        o.frames = page.into_iter().cloned().collect();
    }
    // a cursor far past the end (u64::MAX) must not overflow
    if start.saturating_add(limit) < o.total {
        o.next_cursor = Some(start + limit);
    }
    if i.explain {
        let mut groups: BTreeMap<ProblemCode, ProblemGroup> = BTreeMap::new();
        for f in r.frames.iter().filter(|f| f.end > from && f.start < to) {
            for p in &f.problems {
                let g = groups.entry(p.code).or_insert(ProblemGroup {
                    code: p.code,
                    count: 0,
                    first: Some(f.start),
                    messages: vec![],
                });
                g.count += 1;
                if g.messages.len() < 3 && !g.messages.contains(&p.message) {
                    g.messages.push(p.message.clone());
                }
            }
        }
        let causes =
            e.registry.get(&d.config.protocol).map(|p| p.info().symptoms.clone()).unwrap_or_default();
        o.explanation = Some(Explanation { problems: groups.into_values().collect(), causes });
    }
    Ok(Done::query(out(&o)))
}

/// "a" or "an" before a protocol name as it is spoken: initialisms by their first letter
/// ("an I2C", "an SPI", "a UART"), words by their first letter ("a CAN", "an Infrared").
pub(crate) fn article(name: &str) -> &'static str {
    const WORDS: &[&str] = &["CAN", "JTAG", "DALI", "LIN", "MIDI", "DMX512"];
    let Some(c) = name.chars().next().map(|c| c.to_ascii_uppercase()) else { return "a" };
    let first = name.split(|c: char| !c.is_alphanumeric()).next().unwrap_or("");
    let initialism = first.len() <= 5 && first.chars().all(|c| !c.is_lowercase()) && !WORDS.contains(&first);
    let vowel_sound = if initialism {
        // "U" is spoken "you": a UART, a USB
        "AEFHILMNORSX".contains(c)
    } else {
        "AEIO".contains(c)
    };
    if vowel_sound { "an" } else { "a" }
}

#[cfg(test)]
mod tests {
    use super::article;

    #[test]
    fn articles_follow_how_names_are_spoken() {
        for (name, a) in [
            ("I2C", "an"),
            ("SPI", "an"),
            ("UART", "a"),
            ("PWM", "a"),
            ("CAN", "a"),
            ("JTAG", "a"),
            ("SWD", "an"),
            ("NEC", "an"),
            ("1-Wire", "a"),
            ("Infrared remote", "an"),
            ("Servo PWM", "a"),
            ("DMX512", "a"),
            ("", "a"),
        ] {
            assert_eq!(article(name), a, "{name}");
        }
    }
}
