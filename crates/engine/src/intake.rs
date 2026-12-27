//! The intake of a running capture ([ADR 0024](../../../docs/adr/0024-the-intake-owns-a-running-captures-store.md)):
//! it owns the capture's store, writes into it what the device delivers, and shows the engine a
//! view of it. The engine learns of everything else as [`News`], in order, and gets the store back
//! at the end. The intake never needs the engine, so no command can hold it up.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use logica_core::Sample;
use logica_core::capture::{ChannelInfo, Note};
use logica_core::lacap::StoreTarget;
use logica_core::store::CaptureStore;
use logica_device::StopSignal;

use crate::live::{Delivery, Feed};

/// How often the engine gets a newer view. A view makes the store copy the chunk each busy channel
/// is writing (2 MiB at most), once.
const VIEW_EVERY: Duration = Duration::from_millis(20);

/// What the engine has to know, in the order it happened.
pub enum News {
    Begin {
        channels: Vec<ChannelInfo>,
        view: Box<CaptureStore>,
        sample_rate_hz: f64,
    },
    Note(Note),
    /// The sample the hardware trigger fired at.
    Trigger(Sample),
    /// Data could not be taken in; the device is stopped and the rest of its data is left out.
    Failed(String),
    /// The device is done and everything it delivered is in the store, which the engine owns from
    /// now on; `None` when the device never began.
    End(Option<Box<CaptureStore>>),
    /// The intake is gone without its store. The last view has what arrived until then.
    Lost,
}

/// What both sides look at.
#[derive(Default)]
struct Slot {
    /// The newest view, until the engine takes it.
    view: Mutex<Option<CaptureStore>>,
    /// The first sample a ring capture still needs.
    keep_from: AtomicU64,
    /// The engine let go of the capture.
    gone: AtomicBool,
}

impl Slot {
    fn view(&self) -> MutexGuard<'_, Option<CaptureStore>> {
        self.view.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(PartialEq)]
enum Step {
    Took,
    Nothing,
    Done,
}

/// The side that takes in data.
pub struct Intake {
    feed: Feed,
    /// Where the store goes, until the device begins.
    target: Option<StoreTarget>,
    store: Option<CaptureStore>,
    stop: StopSignal,
    news: Sender<News>,
    slot: Arc<Slot>,
    failed: bool,
    /// Data arrived since the last view, which was made at `shown`.
    newer: bool,
    shown: Option<Instant>,
}

impl Intake {
    fn tell(&self, n: News) {
        // an engine that is gone needs no news
        let _ = self.news.send(n);
    }

    fn fail(&mut self, why: String) {
        self.failed = true;
        self.stop.stop();
        self.tell(News::Failed(why));
    }

    /// Takes in one delivery, waiting up to `wait` for it.
    fn step(&mut self, wait: Duration) -> Step {
        if self.slot.gone.load(Ordering::Acquire) {
            return Step::Done;
        }
        let step = match self.feed.recv_timeout(wait) {
            Ok(d) => {
                self.take(d);
                Step::Took
            }
            Err(RecvTimeoutError::Timeout) => Step::Nothing,
            Err(RecvTimeoutError::Disconnected) => Step::Done,
        };
        if let Some(store) = &mut self.store {
            store.drop_before(self.slot.keep_from.load(Ordering::Acquire));
            if self.newer && self.shown.is_none_or(|t| t.elapsed() >= VIEW_EVERY) {
                let mut view = self.slot.view();
                // one the engine did not take yet is replaced when it does
                if view.is_none() {
                    *view = Some(store.reader());
                    (self.newer, self.shown) = (false, Some(Instant::now()));
                }
            }
        }
        step
    }

    fn take(&mut self, d: Delivery) {
        match d {
            Delivery::Note(n) => self.tell(News::Note(n)),
            Delivery::Trigger(at) => self.tell(News::Trigger(at)),
            // what comes after a failure would leave a gap
            _ if self.failed => {}
            Delivery::Begin { channels, initial, sample_rate_hz } => {
                let Some(target) = self.target.take() else {
                    return self.fail("The device began the capture twice.".into());
                };
                match target.create(&initial) {
                    Ok(store) => {
                        self.tell(News::Begin { channels, view: Box::new(store.reader()), sample_rate_hz });
                        self.store = Some(store);
                    }
                    Err(e) => self.fail(e.to_string()),
                }
            }
            data => {
                let Some(store) = &mut self.store else {
                    return self.fail("The device sent data before it began the capture.".into());
                };
                self.newer = true;
                if let Err(e) = data.apply(store) {
                    let why = match store.write_failure() {
                        // a full disk: nothing that arrived is lost (`CaptureStore::write_failure`)
                        Some(_) => format!(
                            "{e}. Everything until then is kept in memory and can be saved to another disk."
                        ),
                        None => e.to_string(),
                    };
                    self.fail(why);
                }
            }
        }
    }

    fn end(&mut self) {
        let store = self.store.take().map(Box::new);
        self.tell(News::End(store));
    }
}

/// The engine's side of an intake. Dropping it ends the intake, and with it the device.
pub struct Handle {
    news: Receiver<News>,
    slot: Arc<Slot>,
    intake: Option<Box<Intake>>,
}

impl Handle {
    /// An intake that works when the engine lets it ([`Handle::work`]).
    pub fn polled(feed: Feed, target: StoreTarget, stop: StopSignal) -> Handle {
        let (news, slot, intake) = intake(feed, target, stop);
        Handle { news, slot, intake: Some(Box::new(intake)) }
    }

    /// Takes in what waits, for `most` at most.
    pub fn work(&mut self, most: Duration) {
        let until = Instant::now() + most;
        while let Some(i) = &mut self.intake
            && Instant::now() < until
        {
            match i.step(Duration::ZERO) {
                Step::Took => {}
                Step::Nothing => break,
                Step::Done => {
                    i.end();
                    self.intake = None;
                }
            }
        }
    }

    /// The next piece of news, waiting up to `wait` for it. To be asked until [`News::End`] or
    /// [`News::Lost`].
    pub fn next(&mut self, wait: Duration) -> Option<News> {
        if self.intake.is_some() {
            self.work(wait);
        }
        match self.news.try_recv() {
            Ok(n) => return Some(n),
            Err(TryRecvError::Disconnected) => return Some(News::Lost),
            Err(TryRecvError::Empty) if wait.is_zero() => return None,
            Err(TryRecvError::Empty) => {}
        }
        match self.news.recv_timeout(wait) {
            Ok(n) => Some(n),
            Err(RecvTimeoutError::Disconnected) => Some(News::Lost),
            Err(RecvTimeoutError::Timeout) => None,
        }
    }

    /// The newest view, if there is a newer one than the last.
    pub fn view(&self) -> Option<CaptureStore> {
        self.slot.view().take()
    }

    /// Lets the store forget what is before `first`.
    pub fn keep_from(&self, first: Sample) {
        self.slot.keep_from.store(first, Ordering::Release);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.slot.gone.store(true, Ordering::Release);
    }
}

fn intake(feed: Feed, target: StoreTarget, stop: StopSignal) -> (Receiver<News>, Arc<Slot>, Intake) {
    let (tx, news) = channel();
    let slot = Arc::new(Slot::default());
    let intake = Intake {
        feed,
        target: Some(target),
        store: None,
        stop,
        news: tx,
        slot: slot.clone(),
        failed: false,
        newer: false,
        shown: None,
    };
    (news, slot, intake)
}
