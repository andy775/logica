//! Real-time scheduling for the threads that read a stream (macOS), only while it runs.
//!
//! The analyser's stream comes in reads of one burst (4 KiB), some 61,000 a second at the top
//! rates, and each is asked for with a call into the kernel. When every core has other work, that
//! call took about 40 us instead of 3 on a MacBook with an M5, which holds the stream to some
//! 90 MB/s for seconds. The class for user-interactive work did not change that; the time
//! constraint policy, which audio programs use, did.
//!
//! [`stream`] is held by the thread that reads. The one thread of nusb's events joins when it
//! first wakes the reader ([`waker`]). Both go back to the standard policy when the guard is
//! dropped, also after an error or a panic. Elsewhere than on macOS, and when the system refuses
//! the policy, nothing is changed: [`waker`] gives none and the transport waits as it always did.
//!
//! [`keep_up`] is for a thread that takes in what the reader delivers. On Windows it gets the highest
//! priority a program may give without special rights, which is not real time.
//!
//! A thread in real time that computes without a pause does not take a core for good: the system
//! takes the policy from one that runs far longer than it said.

use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Wake, Waker};
use std::thread::Thread;

thread_local!(static STREAM: RefCell<Option<Arc<Reading>>> = const { RefCell::new(None) });
// whether the thread has the policy from `keep_up`
thread_local!(static KEEPS_UP: Cell<bool> = const { Cell::new(false) });

/// The threads of one stream that have the policy.
struct Reading {
    reader: Thread,
    /// Each that was asked for, and whether the system gave it the policy. `None` once the stream
    /// has ended: a thread that comes later stays as it is.
    threads: Mutex<Option<Vec<(imp::Port, bool)>>>,
}

impl Reading {
    fn threads(&self) -> MutexGuard<'_, Option<Vec<(imp::Port, bool)>>> {
        self.threads.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Gives the calling thread the policy and says whether it has it. The system is asked once
    /// for a thread, as this runs for every read; one it refuses goes on as it was.
    fn join(&self) -> bool {
        let me = imp::this_thread();
        let mut threads = self.threads();
        let Some(threads) = threads.as_mut() else { return false };
        if let Some(&(_, given)) = threads.iter().find(|&&(thread, _)| thread == me) {
            return given;
        }
        let given = imp::time_constraint(me);
        threads.push((me, given));
        given
    }
}

impl Wake for Reading {
    fn wake(self: Arc<Self>) {
        self.reader.unpark();
        self.join();
    }
}

/// The reading thread and the one that wakes it are scheduled in real time until this is dropped.
#[must_use = "the threads have the policy only as long as this is kept"]
pub struct Stream {
    reading: Arc<Reading>,
    /// It belongs to the thread that made it.
    own_thread: PhantomData<*const ()>,
}

/// Starts it for a stream that the calling thread reads.
pub fn stream() -> Stream {
    let reading = Arc::new(Reading { reader: std::thread::current(), threads: Mutex::new(Some(Vec::new())) });
    if reading.join() {
        STREAM.set(Some(Arc::clone(&reading)));
    }
    Stream { reading, own_thread: PhantomData }
}

impl Drop for Stream {
    fn drop(&mut self) {
        STREAM.set(None);
        let threads = self.reading.threads().take().unwrap_or_default();
        for (thread, _) in threads.into_iter().filter(|&(_, given)| given) {
            imp::standard(thread);
        }
    }
}

/// The calling thread goes before others until this is dropped: in real time on macOS, with a raised
/// priority on Windows, and as it was elsewhere or when the system refuses.
#[must_use = "the thread has the policy only as long as this is kept"]
pub struct KeepUp {
    /// It belongs to the thread that made it.
    own_thread: PhantomData<*const ()>,
}

/// Starts it for a thread that takes in a stream another one reads. It must not wait for a disk in
/// real time ([`step_aside`]).
pub fn keep_up() -> KeepUp {
    KEEPS_UP.set(imp::raise());
    KeepUp { own_thread: PhantomData }
}

impl Drop for KeepUp {
    fn drop(&mut self) {
        if KEEPS_UP.take() {
            imp::lower();
        }
    }
}

/// Does `work`, which can wait for a disk, with the standard policy, when the thread is one that
/// keeps up with a stream.
pub fn step_aside<T>(work: impl FnOnce() -> T) -> T {
    /// Back in real time, also after a panic.
    struct Back;
    impl Drop for Back {
        fn drop(&mut self) {
            KEEPS_UP.set(imp::raise());
        }
    }
    if !KEEPS_UP.take() {
        return work();
    }
    imp::lower();
    let _back = Back;
    work()
}

/// Whether the calling thread reads a stream in real time now.
pub fn reads() -> bool {
    STREAM.with_borrow(Option::is_some)
}

/// What wakes the calling thread out of `park`, when it reads a stream in real time.
pub(crate) fn waker() -> Option<Waker> {
    STREAM.with_borrow(|stream| stream.clone().map(Waker::from))
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod imp {
    use std::ffi::{c_int, c_void};

    pub type Port = u32;

    // <mach/thread_policy.h>, <mach/mach_time.h>, <pthread.h>
    const STANDARD: u32 = 1;
    const TIME_CONSTRAINT: u32 = 2;
    /// A read ends about every 16 us, and 256 that wait hold 4 ms of the stream. So the thread
    /// must run again well within 4 ms.
    const PERIOD_US: u64 = 1_000;
    /// It runs for about 0.3 ms of each 1 ms.
    const WORK_US: u64 = 500;
    const WITHIN_US: u64 = 1_000;

    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }

    unsafe extern "C" {
        safe fn pthread_self() -> *mut c_void;
        fn pthread_mach_thread_np(thread: *mut c_void) -> Port;
        fn thread_policy_set(thread: Port, flavor: u32, policy: *const u32, count: u32) -> c_int;
        fn mach_timebase_info(info: *mut Timebase) -> c_int;
    }

    /// The calling thread's port; no right to it is added, so none has to be given back.
    pub fn this_thread() -> Port {
        // SAFETY: `pthread_self` is the calling thread, which lives.
        unsafe { pthread_mach_thread_np(pthread_self()) }
    }

    pub fn time_constraint(thread: Port) -> bool {
        let mut base = Timebase { numer: 0, denom: 0 };
        // SAFETY: `base` is writable and laid out as `struct mach_timebase_info`.
        if unsafe { mach_timebase_info(&raw mut base) } != 0 || base.numer == 0 {
            return false;
        }
        let ticks = |us: u64| {
            u32::try_from(us * 1_000 * u64::from(base.denom) / u64::from(base.numer)).unwrap_or(u32::MAX)
        };
        // the last says that others in real time may come between
        let policy = [ticks(PERIOD_US), ticks(WORK_US), ticks(WITHIN_US), 1];
        // SAFETY: `policy` holds the four 32-bit words of `thread_time_constraint_policy`, which the
        // call only reads; a port that names no thread is an error it returns.
        unsafe { thread_policy_set(thread, TIME_CONSTRAINT, policy.as_ptr(), 4) == 0 }
    }

    pub fn standard(thread: Port) {
        // SAFETY: this policy has no data, so nothing is read; the thread may have ended, which is
        // an error that needs no answer.
        unsafe { thread_policy_set(thread, STANDARD, std::ptr::null(), 0) };
    }

    /// The calling thread goes before others, and whether the system allowed it.
    pub fn raise() -> bool {
        time_constraint(this_thread())
    }

    /// The calling thread is one among others again.
    pub fn lower() {
        standard(this_thread());
    }

    /// Whether the calling thread goes before others now.
    #[cfg(test)]
    pub fn raised() -> bool {
        in_real_time(this_thread())
    }

    /// Whether the thread has the time constraint policy, as the system says.
    #[cfg(test)]
    pub fn in_real_time(thread: Port) -> bool {
        unsafe extern "C" {
            fn thread_policy_get(
                thread: Port,
                flavor: u32,
                policy: *mut u32,
                count: *mut u32,
                default: *mut c_int,
            ) -> c_int;
        }
        let (mut policy, mut count, mut default) = ([0; 4], 4, 0);
        // SAFETY: `policy` is writable for the `count` words said, and so are the other two.
        let result = unsafe {
            thread_policy_get(thread, TIME_CONSTRAINT, policy.as_mut_ptr(), &raw mut count, &raw mut default)
        };
        // for a thread that does not have it the call gives the policy's defaults and says so
        assert_eq!(result, 0, "the policy of a thread that lives can be read");
        default == 0
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    pub type Port = u32;

    pub const fn this_thread() -> Port {
        0
    }

    pub const fn time_constraint(_: Port) -> bool {
        false
    }

    pub const fn standard(_: Port) {}

    #[cfg(not(windows))]
    pub const fn raise() -> bool {
        false
    }

    #[cfg(not(windows))]
    pub const fn lower() {}

    #[cfg(windows)]
    pub use windows::*;

    #[cfg(windows)]
    #[allow(unsafe_code)]
    mod windows {
        use std::ffi::{c_int, c_void};

        // <winbase.h>
        const NORMAL: c_int = 0;
        const HIGHEST: c_int = 2;

        unsafe extern "system" {
            safe fn GetCurrentThread() -> *mut c_void;
            fn SetThreadPriority(thread: *mut c_void, priority: c_int) -> c_int;
        }

        fn set(priority: c_int) -> bool {
            // SAFETY: the handle always stands for the calling thread and need not be closed.
            unsafe { SetThreadPriority(GetCurrentThread(), priority) != 0 }
        }

        /// The calling thread goes before others, and whether the system allowed it.
        pub fn raise() -> bool {
            set(HIGHEST)
        }

        /// The calling thread is one among others again.
        pub fn lower() {
            set(NORMAL);
        }

        /// Whether the calling thread goes before others now.
        #[cfg(test)]
        pub fn raised() -> bool {
            unsafe extern "system" {
                fn GetThreadPriority(thread: *mut c_void) -> c_int;
            }
            // SAFETY: as in `set`.
            unsafe { GetThreadPriority(GetCurrentThread()) == HIGHEST }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    /// Parks until `done`, which another thread's wake makes true.
    fn park_until(done: impl Fn() -> bool) {
        let since = Instant::now();
        while !done() {
            assert!(since.elapsed() < Duration::from_secs(10), "the reader was not woken");
            std::thread::park_timeout(Duration::from_secs(10));
        }
    }

    #[test]
    fn there_is_a_waker_only_while_a_stream_is_read_in_real_time() {
        assert!(waker().is_none());
        let stream = stream();
        assert_eq!(waker().is_some(), cfg!(target_os = "macos"));
        assert!(std::thread::spawn(|| waker().is_none()).join().unwrap(), "it is the reader's own");
        drop(stream);
        assert!(waker().is_none());
    }

    #[test]
    fn a_wake_ends_the_reader_s_wait() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let _stream = stream();
        // (none elsewhere than on macOS, where the transport does not ask for one)
        let Some(waker) = waker() else { return };
        let woken = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                woken.store(true, Ordering::Release);
                waker.wake();
            });
            park_until(|| woken.load(Ordering::Acquire));
        });
    }

    #[cfg(target_os = "macos")]
    mod on_macos {
        use std::sync::mpsc::channel;

        use super::*;

        fn mine() -> bool {
            imp::in_real_time(imp::this_thread())
        }

        #[test]
        fn the_reader_has_the_policy_until_the_stream_ends_however_it_ends() {
            assert!(!mine());
            let stream = stream();
            assert!(mine());
            drop(stream);
            assert!(!mine());
            let ended = std::panic::catch_unwind(|| {
                let _stream = super::stream();
                assert!(mine());
                std::panic::resume_unwind(Box::new(()));
            });
            assert!(ended.is_err() && !mine());
            // and again on the same thread
            let _stream = super::stream();
            assert!(mine());
        }

        #[test]
        fn the_thread_that_wakes_joins_until_the_stream_ends_and_not_after_it() {
            let stream = stream();
            let waker = waker().unwrap();
            let (ask, asked) = channel::<bool>();
            let (tell, told) = channel();
            // as the thread of nusb's events, it lives longer than the stream
            let events = std::thread::spawn(move || {
                for wakes in asked {
                    if wakes {
                        waker.wake_by_ref();
                    }
                    tell.send(mine()).unwrap();
                }
            });
            let after = |wakes| {
                ask.send(wakes).unwrap();
                told.recv().unwrap()
            };
            assert!(!after(false));
            assert!(after(true), "the first wake");
            assert!(after(true), "and it stays");
            drop(stream);
            assert!(!after(false), "the end of the stream takes it back");
            assert!(!after(true), "a late wake");
            drop(ask);
            events.join().unwrap();
        }
    }

    #[test]
    #[cfg(any(target_os = "macos", windows))]
    fn a_thread_that_keeps_up_steps_aside_for_the_disk_and_leaves_at_the_end() {
        let now = imp::raised;
        std::thread::spawn(move || {
            assert!(!step_aside(now));
            let keeps = keep_up();
            assert!(now() && !step_aside(now) && now());
            let panicked = std::panic::catch_unwind(|| step_aside(|| panic!("on purpose")));
            assert!(panicked.is_err() && now());
            drop(keeps);
            assert!(!now() && !step_aside(now) && !now());
        })
        .join()
        .unwrap();
    }
}
