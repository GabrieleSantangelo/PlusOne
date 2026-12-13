//! Time across suspend. Every timer of the link (Instant, poll(), tokio's,
//! quinn's) runs on CLOCK_MONOTONIC, which stands still while the machine
//! sleeps (Linux and Android alike): a path last heard a second before a
//! multi-day suspend is, to its session, last heard a second ago, so it
//! looks alive for PATH_SILENCE of awake time after the resume, and the
//! timers it counts RESUME_WAIT with start late. CLOCK_BOOTTIME does not
//! stop: its excess over CLOCK_MONOTONIC is the time spent asleep, and a
//! change in it is a resume, found by whoever looks (a session's round,
//! each second or so while it lives; nothing wakes for it).

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Less asleep than this is no resume to speak of (a blip: the paths are
/// as they were); smaller ones add up until it is reached.
pub const MIN_SLEEP: Duration = Duration::from_secs(2);

#[cfg(unix)]
fn read(clock: libc::clockid_t) -> Duration {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(clock, &mut now) };
    Duration::new(now.tv_sec.max(0) as u64, now.tv_nsec.clamp(0, 999_999_999) as u32)
}

/// How long the machine has been suspended since it booted.
#[cfg(unix)]
pub fn asleep() -> Duration {
    let boot = read(libc::CLOCK_BOOTTIME);
    boot.saturating_sub(read(libc::CLOCK_MONOTONIC))
}

/// The same on Windows: the interrupt time counts the sleep, its unbiased
/// one does not (100 ns units, both).
#[cfg(windows)]
pub fn asleep() -> Duration {
    use windows_sys::Win32::System::WindowsProgramming::{QueryInterruptTime, QueryUnbiasedInterruptTime};
    let (mut with, mut without) = (0u64, 0u64);
    unsafe {
        QueryInterruptTime(&mut with);
        QueryUnbiasedInterruptTime(&mut without);
    }
    Duration::from_nanos(with.saturating_sub(without).saturating_mul(100))
}

/// What one watcher saw of the machine's sleep: asks whether it slept since
/// it last asked. Each watcher has its own (a session, the daemon): none
/// takes the news from another.
pub struct Resume {
    seen_us: AtomicU64,
    /// A test's suspend (µs), added to what the clocks say: no test sleeps the machine.
    pretended_us: AtomicU64,
}

impl Resume {
    pub fn new() -> Resume {
        Resume {
            seen_us: AtomicU64::new(asleep().as_micros() as u64),
            pretended_us: AtomicU64::new(0),
        }
    }

    fn now_us(&self) -> u64 {
        let now = asleep().as_micros() as u64;
        let now = now + self.pretended_us.load(Ordering::SeqCst);
        now
    }

    /// How long the machine slept since the last time this said so (or
    /// since this was made), if at least MIN_SLEEP.
    pub fn slept(&self) -> Option<Duration> {
        let now = self.now_us();
        loop {
            let seen = self.seen_us.load(Ordering::SeqCst);
            let slept = now.saturating_sub(seen);
            if slept < MIN_SLEEP.as_micros() as u64 {
                return None;
            }
            if self.seen_us.compare_exchange(seen, now, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                return Some(Duration::from_micros(slept));
            }
        }
    }

    /// The machine slept for this long, in a test.
    #[doc(hidden)]
    pub fn pretend(&self, slept: Duration) {
        self.pretended_us.fetch_add(slept.as_micros() as u64, Ordering::SeqCst);
    }
}

impl Default for Resume {
    fn default() -> Resume {
        Resume::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_time_is_never_less_than_monotonic() {
        // Whatever this machine did since it booted: the clocks agree to a sleep's length.
        let slept = asleep();
        assert!(slept < Duration::from_secs(60 * 60 * 24 * 365 * 10), "{slept:?}");
    }

    #[test]
    fn a_sleep_is_told_once_and_a_blip_is_not_told() {
        let resume = Resume::new();
        assert_eq!(resume.slept(), None, "nothing slept");
        resume.pretend(Duration::from_millis(900));
        assert_eq!(resume.slept(), None, "a blip");
        resume.pretend(Duration::from_millis(1500));
        let slept = resume.slept().expect("the blips add up");
        assert!(slept >= Duration::from_millis(2400) && slept < Duration::from_millis(2600), "{slept:?}");
        assert_eq!(resume.slept(), None, "told once");
        resume.pretend(Duration::from_secs(3 * 24 * 3600));
        assert!(resume.slept().is_some_and(|slept| slept >= Duration::from_secs(3 * 24 * 3600)));
    }

    #[test]
    fn each_watcher_has_its_own_news() {
        let (a, b) = (Resume::new(), Resume::new());
        a.pretend(Duration::from_secs(10));
        assert!(a.slept().is_some());
        assert_eq!(b.slept(), None, "the other watcher's sleep is the other's");
    }
}
