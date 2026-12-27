//! A ring capture that starts each decoder at a whole packet (ADR 0018, issue #378): where each
//! one can begin in the kept part, found while the capture ran, and why it begins there.
//!
//! The samples before a decoder's start stay: they are measured, searched and saved like any other.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use logica_core::Sample;
use logica_core::capture::CaptureState;
use logica_protocols::format;
use logica_protocols::stream::StartPoint;
use logica_protocols::types::{Roles, Settings};

use crate::state::{Capture, DecoderConfig};

/// Whether the decoders of a ring capture start at whole packets, and where they can. Saved with
/// the capture: the kept samples alone cannot tell where a packet begins.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WholePackets {
    pub on: bool,
    /// One for each decoder on channels there was when the capture ended.
    #[serde(default)]
    pub starts: Vec<KeptStart>,
}

/// Where a decoder that followed the capture can start in the kept part. It belongs to what was
/// decoded, not to a decoder's id: one removed and added again finds it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct KeptStart {
    pub protocol: String,
    pub roles: Roles,
    /// All its settings, defaults filled in.
    pub settings: Settings,
    /// Absent when nothing was found early enough in the kept part.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<Sample>,
    /// A packet begins there, not only a byte in the middle of one.
    #[serde(default)]
    pub whole: bool,
}

impl KeptStart {
    /// The last sample of the kept part `first..end` a decoder may start at: a tenth into it.
    pub fn last(first: Sample, end: Sample) -> Sample {
        first + end.saturating_sub(first) / 10
    }

    /// The first packet of `points` in the first tenth of the kept part `first..end`, else the
    /// first byte there.
    pub fn choose(
        (protocol, roles, settings): (&str, &Roles, Settings),
        points: &[StartPoint],
        first: Sample,
        end: Sample,
    ) -> Self {
        let last = Self::last(first, end);
        let earliest = |whole: bool| {
            let fits = |p: &&StartPoint| p.whole == whole && (first..=last).contains(&p.sample);
            points.iter().filter(fits).map(|p| p.sample).min()
        };
        let packet = earliest(true);
        KeptStart {
            protocol: protocol.into(),
            roles: roles.clone(),
            settings,
            at: packet.or_else(|| earliest(false)),
            whole: packet.is_some(),
        }
    }
}

/// Where a decoder begins in a ring capture that starts its decoders at whole packets.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DecoderStart {
    /// The first sample it reads. Its channels keep their samples before it, which it leaves out.
    pub at: Sample,
    /// Whether a packet surely begins there; otherwise its first bytes or its first packet can be
    /// wrong, and `because` says why.
    pub certain: bool,
    pub because: String,
}

impl WholePackets {
    /// The start of what reads `roles` with `settings` (defaults filled in; a virtual analog
    /// source may have more), and whether it was found with just these settings.
    fn find(&self, protocol: &str, roles: &Roles, settings: &Settings) -> Option<(&KeptStart, bool)> {
        let bound = |r: &Roles| r.iter().filter_map(|(k, c)| c.map(|c| (k.clone(), c))).collect::<Vec<_>>();
        let same = |s: &&KeptStart| s.protocol == protocol && bound(&s.roles) == bound(roles);
        let alike = |s: &&KeptStart| s.settings.iter().all(|(k, v)| settings.get(k) == Some(v));
        let found = self.starts.iter().filter(same);
        found.clone().find(alike).map(|s| (s, true)).or_else(|| found.clone().next().map(|s| (s, false)))
    }
}

/// The switched-on starts of a finished capture that dropped its oldest part.
fn starts(c: &Capture) -> Option<&WholePackets> {
    let ended = c.meta.state != CaptureState::Capturing && c.store.first_sample() > 0;
    c.whole_packets.as_ref().filter(|w| w.on && ended)
}

/// The first sample for a virtual analog source that reads the bus of `protocol`: where a decoder
/// of that bus starts. `None`: from the cut, as without the option.
pub fn for_source(c: &Capture, protocol: &str, roles: &Roles, settings: &Settings) -> Option<Sample> {
    starts(c)?.find(protocol, roles, settings)?.0.at
}

/// Where a decoder starts and why, or `None` when the capture does not start its decoders at whole
/// packets. A stacked decoder starts where the one it reads does.
pub fn for_decoder(c: &Capture, cfg: &DecoderConfig, settings: &Settings) -> Option<DecoderStart> {
    let w = starts(c)?;
    if let Some(below) = &cfg.input {
        let below = c.decoders.get(below)?.start.as_ref()?;
        return Some(DecoderStart {
            because: "Starts where the decoder it reads does.".into(),
            ..below.clone()
        });
    }
    let first = c.store.first_sample();
    let at_cut = |because: &str| DecoderStart { at: first, certain: false, because: because.into() };
    let what = match cfg.protocol.as_str() {
        "i2s" => "word",
        "pwm" => "cycle",
        _ => "packet",
    };
    let jtag = cfg.protocol == "jtag";
    let Some((s, alike)) = w.find(&cfg.protocol, &cfg.roles, settings) else {
        return Some(at_cut(
            "Starts at the cut: this decoder did not follow the capture up to there, so where a packet begins is \
             not known. Its first bytes can be wrong.",
        ));
    };
    let Some(at) = s.at else {
        return Some(at_cut(if jtag {
            "Starts at the cut: the port was not reset in the first tenth of the kept part, so its \
             state there is not known. What it shows can be wrong up to the next reset."
        } else {
            "Starts at the cut: no packet begins in the first tenth of the kept part. Its first bytes \
             can be wrong."
        }));
    };
    let after = match at - first {
        0 => "right at the cut".to_string(),
        n => format!("{} after the cut", format::time(c.seconds(n))),
    };
    let because = if !alike {
        format!(
            "Starts {after}, where one with other settings did while capturing. With these settings its \
             first bytes can be wrong."
        )
    } else if !s.whole {
        format!(
            "Starts at a whole byte {after}: no packet begins clearly in the first tenth of the kept part, \
             so its first packet can have begun earlier."
        )
    } else if jtag {
        format!("Starts at the first reset of the port, {after}.")
    } else {
        format!("Starts at the first whole {what}, {after}.")
    };
    Some(DecoderStart { at, certain: alike && s.whole, because })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(sample: Sample, whole: bool) -> StartPoint {
        StartPoint { sample, whole }
    }

    fn choose(points: &[StartPoint]) -> (Option<Sample>, bool) {
        let s = KeptStart::choose(("uart", &Roles::new(), Settings::new()), points, 1000, 2000);
        (s.at, s.whole)
    }

    #[test]
    fn the_first_packet_in_the_first_tenth_is_chosen_before_any_byte() {
        let (byte, packet) = (point(1001, false), point(1100, true));
        assert_eq!(choose(&[byte, packet]), (Some(1100), true), "the tenth's last sample counts");
        assert_eq!(choose(&[byte, point(1101, true)]), (Some(1001), false), "a packet too late");
        assert_eq!(choose(&[point(999, true), point(1000, true)]), (Some(1000), true), "from the cut on");
        assert_eq!(choose(&[point(999, true), point(1101, false)]), (None, false));
        assert_eq!(choose(&[point(1050, true), point(1020, true)]), (Some(1020), true));
        assert_eq!(choose(&[]), (None, false));
    }
}
