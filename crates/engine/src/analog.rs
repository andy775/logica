//! Virtual analog channels on a capture (ADR 0010): the definition a person or agent gives, the
//! value series computed from it, and the live computation that follows a running capture.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use logica_core::Sample;
use logica_core::analog::{Envelope, Scaling, ValueSeries};
use logica_core::capture::CaptureState;
use logica_core::store::CaptureStore;
use logica_protocols::analog::{Source, SourceOutput, source};
use logica_protocols::analyse::{Halt, LiveDecode, Room, Sourcing};
use logica_protocols::types::{DecodeResult, ProblemCode, Roles, SettingSpec, Settings};

use crate::guard::{Allowance, VALUE};

/// How a channel is drawn: the value held until the next point, or a line between points.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AnalogStyle {
    #[default]
    Step,
    Line,
}

/// A virtual analog channel's definition: what `analog.add` takes, an undo restores and a
/// `.lacap` saves.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AnalogConfig {
    /// The source's id (`analog.sources` lists them).
    pub source: String,
    pub roles: Roles,
    #[serde(default)]
    pub settings: Settings,
    pub scaling: Scaling,
    pub name: String,
    /// The unit of its values, such as `V` or `%`.
    #[serde(default)]
    pub unit: String,
    #[serde(default)]
    pub style: AnalogStyle,
    /// Height of its row in the waveform, in pixels (40 to 800).
    #[serde(default = "default_height")]
    pub height: u32,
    /// The decoder it reads from, if any: its channels and bus settings follow that decoder's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoder: Option<String>,
    /// Math channels (source `math`): the formula over other channels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<crate::math::Expr>,
}

/// A row tall enough to read a curve.
pub const DEFAULT_HEIGHT: u32 = 160;
/// The rows a person can still read, and no taller than a screen.
pub const HEIGHTS: std::ops::RangeInclusive<u32> = 40..=800;

fn default_height() -> u32 {
    DEFAULT_HEIGHT
}

pub struct Analog {
    pub config: AnalogConfig,
    /// What the source's points mean.
    pub output: SourceOutput,
    pub series: ValueSeries,
    /// Problems (as frames), notes and their counts; the points move to `series`.
    pub result: DecodeResult,
    /// The computation following the capture while it is captured.
    pub live: Option<LiveDecode>,
}

fn find_source(id: &str) -> Result<Box<dyn Source>, String> {
    source(id)
        .ok_or_else(|| format!("There is no virtual analog source \"{id}\"; analog.sources lists them."))
}

/// Checks a definition: the source exists and the scaling fits what its points mean.
pub fn check(cfg: &AnalogConfig) -> Result<SourceOutput, String> {
    if !HEIGHTS.contains(&cfg.height) {
        return Err(format!(
            "A row is {} to {} pixels high; {} is not possible.",
            HEIGHTS.start(),
            HEIGHTS.end(),
            cfg.height
        ));
    }
    if cfg.source == crate::math::MATH {
        let expr = cfg.expression.as_ref().ok_or("A math channel needs a formula (expression).")?;
        expr.check()?;
        let output = SourceOutput { unit: None, ..SourceOutput::quantity("") };
        cfg.scaling.validate(output.kind).map_err(|e| e.to_string())?;
        return Ok(output);
    }
    if cfg.expression.is_some() {
        return Err("Only a math channel has a formula; choose the source math.".into());
    }
    let src = find_source(&cfg.source)?;
    let output = src.output(&SettingSpec::with_defaults(src.settings(), &cfg.settings));
    cfg.scaling.validate(output.kind).map_err(|e| e.to_string())?;
    Ok(output)
}

impl Analog {
    /// A channel with no values yet: a math channel, which the engine computes from its inputs.
    pub fn empty(config: AnalogConfig) -> Result<Self, String> {
        let output = check(&config)?;
        Ok(Analog { config, output, series: ValueSeries::new(), result: DecodeResult::default(), live: None })
    }

    /// A channel that has read nothing of the capture yet and follows it from its start, or in a
    /// finished capture from where the decoder of the bus it reads begins ([`crate::starts`]).
    pub fn begin(config: AnalogConfig, c: &crate::state::Capture) -> Result<Self, String> {
        let mut a = Analog::empty(config)?;
        let src = find_source(&a.config.source)?;
        let (roles, settings) = (&a.config.roles, &a.config.settings);
        // nothing is found while it runs
        let from = crate::cmd::protocol_for(&a.config.source)
            .and_then(|p| crate::starts::for_source(c, p, roles, settings))
            .unwrap_or(0);
        a.live =
            Some(LiveDecode::starting(&Sourcing(src.as_ref()), &c.store, &c.meta, roles, settings, from)?);
        Ok(a)
    }

    /// Computes a channel over a capture as it is now: a finished capture whole; a running one as far
    /// as it gets in a moment, and the rest follows live.
    pub fn compute(
        config: AnalogConfig,
        c: &crate::state::Capture,
        allowance: &Allowance,
    ) -> Result<Self, String> {
        let mut a = Analog::begin(config, c)?;
        let (store, room) = (&c.store, allowance.room(0));
        let done = match a.live.take() {
            Some(mut live) if c.meta.state == CaptureState::Capturing => {
                let done = crate::state::join(&mut live, store, &mut a.result, room);
                done.map(|()| a.live = Some(live))
            }
            Some(live) => live.finish(store, store.sample_count(), &mut a.result, room),
            None => Ok(()),
        };
        a.take_points();
        match done {
            Ok(()) => {}
            Err(Halt::Failed(why)) => return Err(why),
            Err(halt) => a.result.notes.push(allowance.stopped("Computing", &halt)),
        }
        Ok(a)
    }

    /// Whether `new` needs the series computed again (anything but scaling, name, unit, style).
    pub fn needs_recompute(&self, new: &AnalogConfig) -> bool {
        (&self.config.source, &self.config.roles, &self.config.settings)
            != (&new.source, &new.roles, &new.settings)
    }

    fn take_points(&mut self) {
        for p in std::mem::take(&mut self.result.points) {
            let r = match p.x {
                Some(x) => self.series.push(p.sample, x),
                None => self.series.gap(p.sample),
            };
            if let Err(e) = r {
                self.result.notes.push(format!("A value was left out: {e}"));
            }
        }
    }

    /// Forgets the points no sample from `first` on needs (a ring capture).
    pub fn drop_before(&mut self, first: Sample) {
        self.series.drop_before(first);
    }

    /// Everything before this sample has been read by the computation that follows the capture.
    pub fn position(&self) -> Option<Sample> {
        self.live.as_ref().map(LiveDecode::position)
    }

    /// Memory it takes.
    pub fn bytes(&self) -> usize {
        self.series.len() * VALUE + self.result.bytes() + self.live.as_ref().map_or(0, LiveDecode::bytes)
    }

    /// The room its result may fill beside the values it holds already.
    fn room(&self, allowance: &Allowance) -> Room {
        let live = self.live.as_ref().map_or(0, LiveDecode::bytes);
        allowance.room(self.result.bytes() + live)
    }

    /// Takes in what arrived since the last call. Returns whether anything changed.
    pub fn advance_live(&mut self, store: &CaptureStore, allowance: &mut Allowance) -> bool {
        let (held, room) = (self.bytes(), self.room(allowance));
        let Some(live) = self.live.as_mut() else { return false };
        let changed = live.advance(store, &mut self.result, room).unwrap_or_else(|halt| {
            self.live = None;
            self.result.notes.push(allowance.stopped("Computing", &halt));
            true
        });
        self.take_points();
        allowance.moved(held, self.bytes());
        changed
    }

    /// The capture ended at `end`: computes the rest. Returns whether anything changed.
    pub fn finish_live(&mut self, store: &CaptureStore, end: Sample, allowance: &mut Allowance) -> bool {
        let (held, room) = (self.bytes(), self.room(allowance));
        let Some(live) = self.live.take() else { return false };
        if let Err(halt) = live.finish(store, end, &mut self.result, room) {
            self.result.notes.push(allowance.stopped("Computing", &halt));
        }
        self.take_points();
        allowance.moved(held, self.bytes());
        true
    }

    /// One step of the code in the channel's unit, where the points are codes.
    pub fn step(&self) -> Option<f64> {
        self.config.scaling.step(self.output.bits?)
    }

    /// An envelope in the channel's unit.
    pub fn scaled(&self, e: &Envelope) -> Envelope {
        let s = &self.config.scaling;
        let (min, max) = match (e.min, e.max) {
            (Some(lo), Some(hi)) => {
                let (a, b) = s.apply_range(lo, hi);
                (Some(a), Some(b))
            }
            _ => (None, None),
        };
        Envelope { held: e.held.map(|x| s.apply(x)), min, max, ..*e }
    }
}

/// What `session.get` says about a virtual analog channel.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AnalogSummary {
    pub id: String,
    pub config: AnalogConfig,
    pub output: SourceOutput,
    /// Entries in the series (values and gaps).
    pub points: usize,
    /// Lowest and highest value, in the channel's unit.
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// One step of the code in the channel's unit, where the points are codes.
    pub step: Option<f64>,
    pub problem_counts: BTreeMap<ProblemCode, u64>,
    pub notes: Vec<String>,
    /// Still following a running capture.
    pub live: bool,
}

impl AnalogSummary {
    pub fn of(id: &str, a: &Analog) -> Self {
        let e = a.scaled(&a.series.envelope(0, Sample::MAX));
        AnalogSummary {
            id: id.into(),
            config: a.config.clone(),
            output: a.output.clone(),
            points: a.series.len(),
            min: e.min,
            max: e.max,
            step: a.step(),
            problem_counts: a.result.problem_counts.clone(),
            notes: a.result.notes.clone(),
            live: a.live.is_some(),
        }
    }
}
