//! How the intake's stages did in one capture (#255): how full each queue got, how long a stage
//! waited for work or was held back by the next one, and how far apart the reads of the link
//! came. The stage that neither waited nor was held back is the one that sets the pace.
//!
//! Besides, which kinds of blocks came (issue #250): plain ones, runs and changes, and how often a
//! plain block followed one of changes or the other way round. With a design that sends changes only
//! when needed that is how often it switched, as far as the blocks show it.
//!
//! It costs one look at the clock a piece and two a wait, so it is always on. A bench program
//! gets it through [`Bench`]; the engine asks for nothing.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use logica_fnirsi_dla_protocol::fpga::LinkLevels;
use logica_fnirsi_dla_protocol::packed::{Block, holds_changes, holds_runs};

use crate::boot::{Reaped, Reaps};

/// The times something waited.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Waits {
    pub times: u64,
    pub together: Duration,
    pub longest: Duration,
}

impl Waits {
    pub(super) fn add(&mut self, waited: Duration) {
        self.times += 1;
        self.together += waited;
        self.longest = self.longest.max(waited);
    }
}

impl fmt::Display for Waits {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            "{} times, {:.3} s together, longest {:.2} ms",
            self.times,
            self.together.as_secs_f64(),
            self.longest.as_secs_f64() * 1e3
        )
    }
}

/// One queue between two stages.
#[derive(Clone, Copy, Debug, Default)]
pub struct QueueFlow {
    /// Bytes it may hold, and the most it held.
    pub capacity: usize,
    pub most: usize,
    /// The one that fills it found it full.
    pub full: Waits,
    /// The one that empties it waited for items, between its first and its last: it found none, or
    /// (the framing stage) fewer than it takes at once, which on a stream slower than the
    /// computer is most of the time and no fault.
    pub empty: Waits,
}

/// The thread that reads the link.
#[derive(Clone, Copy, Debug, Default)]
pub struct LinkFlow {
    pub reads: u64,
    pub bytes: u64,
    /// The longest time between two completed reads as the reading thread got them, and how
    /// long after the first read it ended.
    pub longest: Duration,
    pub longest_at: Duration,
    first: Option<Instant>,
    last: Option<Instant>,
}

impl LinkFlow {
    pub(super) fn arrived(&mut self, now: Instant, bytes: usize) {
        self.reads += 1;
        self.bytes += bytes as u64;
        let first = *self.first.get_or_insert(now);
        if let Some(last) = self.last.replace(now) {
            let between = now.saturating_duration_since(last);
            if between > self.longest {
                (self.longest, self.longest_at) = (between, now.saturating_duration_since(first));
            }
        }
    }

    /// From the first read to the last.
    pub fn seconds(&self) -> f64 {
        self.first.zip(self.last).map_or(0.0, |(first, last)| (last - first).as_secs_f64())
    }
}

/// The blocks that came, by their kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kinds {
    pub plain: u64,
    pub runs: u64,
    pub changes: u64,
    /// From plain to changes, and from changes to plain.
    pub to_changes: u64,
    pub to_plain: u64,
    /// The block before was one of changes; `None` before the first of either.
    last: Option<bool>,
}

impl Kinds {
    pub(super) fn count(&mut self, block: &Block) {
        if holds_runs(block) {
            self.runs += 1;
            return;
        }
        let changes = holds_changes(block);
        *if changes { &mut self.changes } else { &mut self.plain } += 1;
        if self.last.replace(changes).is_some_and(|before| before != changes) {
            *if changes { &mut self.to_changes } else { &mut self.to_plain } += 1;
        }
    }
}

/// One capture's stages.
#[derive(Clone, Copy, Debug, Default)]
pub struct Flow {
    pub link: LinkFlow,
    /// Before the framing, the decoding and the feeding stage.
    pub queues: [QueueFlow; 3],
    /// From the first read of the link to the end of the last stage.
    pub took: Duration,
    /// How the reads were got, when the link counts it.
    pub reaped: Reaped,
    pub kinds: Kinds,
    /// The most bytes the design's memory held, when a bench program asked for it
    /// ([`Bench::watching`]) and the design says it.
    pub held: Option<u64>,
}

impl Flow {
    pub(super) fn new(link: LinkFlow, queues: [QueueFlow; 3], ended: Instant) -> Self {
        let took = link.first.map_or(Duration::ZERO, |first| ended.saturating_duration_since(first));
        Self { link, queues, took, ..Self::default() }
    }
}

/// One line a stage.
impl fmt::Display for Flow {
    #[allow(clippy::cast_precision_loss)]
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let LinkFlow { reads, bytes, longest, longest_at, .. } = self.link;
        let rate = if self.link.seconds() > 0.0 { bytes as f64 / self.link.seconds() / 1e6 } else { 0.0 };
        write!(
            out,
            "Reading: {reads} reads, {rate:.1} MB/s; longest between two {:.2} ms, at {:.1} s; held back {}",
            longest.as_secs_f64() * 1e3,
            longest_at.as_secs_f64(),
            self.queues[0].full
        )?;
        let Reaped { ready, waited, waiting, asking } = self.reaped;
        if ready + waited > 0 {
            write!(
                out,
                "\nThe link: {ready} reads were there already, {waited} were waited for, {:.3} s together; asking for new ones took {:.3} s",
                waiting.as_secs_f64(),
                asking.as_secs_f64()
            )?;
        }
        for (at, name) in ["Framing", "Decoding", "Feeding"].into_iter().enumerate() {
            let queue = &self.queues[at];
            // the last stage hands to the sink, whose time is its own
            let held = self.queues.get(at + 1).map(|next| next.full);
            let idle = queue.empty.together + held.unwrap_or_default().together;
            let busy = if self.took.is_zero() {
                0.0
            } else {
                100.0 * (1.0 - idle.as_secs_f64() / self.took.as_secs_f64()).max(0.0)
            };
            write!(
                out,
                "\n{name}: working {busy:.0} %; its queue at most {:.1} of {:.0} MB; waited for work {}",
                queue.most as f64 / f64::from(1 << 20),
                queue.capacity as f64 / f64::from(1 << 20),
                queue.empty
            )?;
            if let Some(held) = held {
                write!(out, "; held back {held}")?;
            }
        }
        let Kinds { plain, runs, changes, to_changes, to_plain, .. } = self.kinds;
        if plain + runs + changes > 0 {
            write!(
                out,
                "\nBlocks: {plain} plain, {runs} of runs, {changes} of changes; {to_changes} times from plain to changes, {to_plain} times back"
            )?;
        }
        if let Some(held) = self.held {
            write!(out, "\nThe analyser's memory held at most {:.1} MiB", held as f64 / f64::from(1 << 20))?;
        }
        Ok(())
    }
}

/// What a bench program asks of the captures of an analyser it opens
/// ([`open_for_bench`](crate::adapter::FnirsiDlaEngineDriver::open_for_bench)). A clone is the
/// same one, so the program keeps one to read.
#[derive(Clone, Debug, Default)]
pub struct Bench {
    flow: Arc<Mutex<Option<Flow>>>,
    pub(crate) reaps: Arc<Reaps>,
    pub(super) watches: bool,
    pub(super) levels: LinkLevels,
}

impl Bench {
    /// One that also reads after each capture how full the design's memory was at most, and starts
    /// the captures with these levels, which only a design that takes them does.
    pub fn watching(levels: LinkLevels) -> Self {
        Self { watches: true, levels, ..Self::default() }
    }

    /// How the stages of the last capture did, also of one that failed. `None` before the first,
    /// and for FNIRSI's firmware, whose captures have no such stages.
    pub fn flow(&self) -> Option<Flow> {
        *self.flow.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn ran(&self, flow: Flow) {
        let flow = Flow { reaped: self.reaps.take(), ..flow };
        *self.flow.lock().unwrap_or_else(PoisonError::into_inner) = Some(flow);
    }
}

/// Takes an option of a bench program that sets one of the [`LinkLevels`]: `--plain-from <groups>`,
/// `--pressed-mib <n>` or `--eased-mib <n>`. `None` for another option, or a value that is no level.
pub fn level_option(levels: &mut LinkLevels, option: &str, value: &str) -> Option<()> {
    let value = Some(value.parse().ok()?);
    let mut asked = *levels;
    match option {
        "--plain-from" => asked.plain_from = value,
        "--pressed-mib" => asked.pressed_mib = value,
        "--eased-mib" => asked.eased_mib = value,
        _ => return None,
    }
    *levels = asked;
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_longest_time_between_reads_is_kept_with_its_place() {
        let start = Instant::now();
        let mut link = LinkFlow::default();
        // the first read is late after the start, which is no time between two
        for ms in [500, 501, 502, 540, 541] {
            link.arrived(start + Duration::from_millis(ms), 4_096);
        }
        assert_eq!((link.reads, link.bytes), (5, 5 * 4_096));
        assert_eq!((link.longest, link.longest_at), (Duration::from_millis(38), Duration::from_millis(40)));
        assert!((link.seconds() - 0.041).abs() < 1e-9);
    }

    #[test]
    fn a_line_a_stage_says_who_worked_and_who_waited() {
        let start = Instant::now();
        let mut link = LinkFlow::default();
        link.arrived(start, 1_000_000);
        link.arrived(start + Duration::from_secs(1), 1_000_000);
        let mut queues = [QueueFlow { capacity: 8 << 20, most: 4 << 20, ..QueueFlow::default() }; 3];
        queues[0].empty.add(Duration::from_millis(1_500));
        queues[2].full.add(Duration::from_millis(100));
        queues[2].full.add(Duration::from_millis(400));
        let text = Flow::new(link, queues, start + Duration::from_secs(2)).to_string();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[0].starts_with("Reading: 2 reads, 2.0 MB/s; longest between two 1000.00 ms, at 1.0 s"));
        assert!(lines[1].starts_with("Framing: working 25 %; its queue at most 4.0 of 8 MB"));
        assert!(lines[2].starts_with("Decoding: working 75 %"));
        assert!(lines[2].ends_with("held back 2 times, 0.500 s together, longest 400.00 ms"));
        assert!(lines[3].starts_with("Feeding: working 100 %"));
        assert!(!lines[3].contains("held back"));
    }

    #[test]
    fn a_capture_that_read_nothing_still_prints() {
        let text = Flow::new(LinkFlow::default(), [QueueFlow::default(); 3], Instant::now()).to_string();
        assert!(text.contains("0 reads, 0.0 MB/s") && text.contains("working 0 %"));
    }

    #[test]
    fn the_kinds_of_blocks_and_their_turns_are_counted() {
        let mut kinds = Kinds::default();
        let block = |flags| {
            let mut block: Block = [0; 256];
            block[0] = 0x4C50_0100 | flags;
            block
        };
        // a block of runs is no turn
        let (runs, changes) = (1u32 << 2, 1u32 << 6);
        for flags in [0, 0, changes, changes, runs, 0, changes | 2, 1] {
            kinds.count(&block(flags));
        }
        assert_eq!((kinds.plain, kinds.runs, kinds.changes), (4, 1, 3));
        assert_eq!((kinds.to_changes, kinds.to_plain), (2, 2));
        let text = Flow { kinds, held: Some(48 << 20), ..Flow::default() }.to_string();
        assert!(
            text.contains("4 plain, 1 of runs, 3 of changes; 2 times from plain to changes, 2 times back")
        );
        assert!(text.contains("held at most 48.0 MiB"));
        assert!(!Flow::default().to_string().contains("Blocks:"));
    }
    #[test]
    fn the_options_for_the_levels_are_read() {
        let mut levels = LinkLevels::default();
        for (option, value) in [("--plain-from", "128"), ("--pressed-mib", "8"), ("--eased-mib", "2")] {
            assert_eq!(level_option(&mut levels, option, value), Some(()));
        }
        assert_eq!(levels, LinkLevels { plain_from: Some(128), pressed_mib: Some(8), eased_mib: Some(2) });
        assert_eq!(level_option(&mut levels, "--eased-mib", "x"), None);
        assert_eq!(level_option(&mut levels, "--rate", "1"), None);
    }
    #[test]
    fn a_clone_of_the_bench_sees_the_last_capture() {
        let bench = Bench::default();
        let kept = bench.clone();
        assert!(kept.flow().is_none());
        assert!(!Flow::default().to_string().contains("The link:"), "nothing was counted");
        bench.ran(Flow { took: Duration::from_secs(3), ..Flow::default() });
        assert_eq!(kept.flow().unwrap().took, Duration::from_secs(3));
    }
}
