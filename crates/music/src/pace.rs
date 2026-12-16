//! How fast one host is asked. A [`Pace`] lets a few requests run at once and starts them no
//! closer together than its spacing, which widens when the host says to slow down and relaxes
//! again as requests succeed. It uses tokio alone, so the Android app can share it.
//!
//! The spacing arithmetic is [`Spacing`], a plain value that takes the time it is asked at, so
//! its rules are tested without waiting.

use std::fmt;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{Semaphore, SemaphorePermit};

/// The widest the spacing grows, however often the host refuses.
const MAX_GAP: Duration = Duration::from_secs(30);
/// The longest a `Retry-After` is honoured. A host asking for more is waited on this long and
/// asked again.
const MAX_HOLD: Duration = Duration::from_secs(5 * 60);
/// What each success multiplies a widened spacing by, on its way back to the starting one.
const RELAX: f64 = 0.9;

/// A host the app paces its requests to. Each has one [`Pace`] for the whole process, so every
/// feature that asks it shares one budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Host {
    YouTubeMusic,
    SoundCloud,
}

/// How hard a host may be asked: how many requests at once and how many start each second.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    pub in_flight: usize,
    pub per_second: f64,
}

/// The spacing between request starts to one host, and the earliest the next one may start.
#[derive(Clone, Debug)]
pub struct Spacing {
    base: Duration,
    gap: Duration,
    next: Option<Instant>,
    /// Until when the host asked to be left alone, as its last refusal said.
    held: Option<Instant>,
    /// How many refusals were heard, so a start booked before one can tell it came since.
    refusals: u64,
}

/// The request rate of one host, shared by everything that asks it.
pub struct Pace {
    spacing: Mutex<Spacing>,
    slots: Semaphore,
}

/// A request's turn at its host. Hold it while the request runs and say how it went, which is
/// what widens or relaxes the spacing. Dropping it says nothing.
pub struct Turn<'a> {
    pace: &'a Pace,
    _slot: SemaphorePermit<'a>,
}

/// The error a provider fails with when the host asked it to slow down, with the wait the host
/// named, so a caller can tell a refusal from any other failure without reading its text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Throttled {
    pub retry_after: Option<Duration>,
}

impl Host {
    /// The starting limits, polite enough that a long import never trips the host.
    pub fn limits(self) -> Limits {
        match self {
            Self::YouTubeMusic => Limits {
                in_flight: 4,
                per_second: 4.0,
            },
            Self::SoundCloud => Limits {
                in_flight: 2,
                per_second: 2.0,
            },
        }
    }

    /// The pace every request to this host in the process goes through.
    pub fn pace(self) -> Arc<Pace> {
        static YOUTUBE_MUSIC: LazyLock<Arc<Pace>> =
            LazyLock::new(|| Arc::new(Pace::new(Host::YouTubeMusic.limits())));
        static SOUNDCLOUD: LazyLock<Arc<Pace>> =
            LazyLock::new(|| Arc::new(Pace::new(Host::SoundCloud.limits())));
        match self {
            Self::YouTubeMusic => YOUTUBE_MUSIC.clone(),
            Self::SoundCloud => SOUNDCLOUD.clone(),
        }
    }
}

impl Spacing {
    /// Spacing for `per_second` request starts a second. A rate of zero or less is read as one a
    /// second.
    pub fn new(per_second: f64) -> Self {
        let per_second = match per_second > 0.0 {
            true => per_second,
            false => 1.0,
        };
        let base = Duration::from_secs_f64(1.0 / per_second).min(MAX_GAP);
        Self {
            base,
            gap: base,
            next: None,
            held: None,
            refusals: 0,
        }
    }

    /// How many refusals the host has sent so far, to hand back to [`Spacing::recheck`].
    pub fn refusals(&self) -> u64 {
        self.refusals
    }

    /// Checks a start booked after `refusals` refusals once it comes at `now`: when the host has
    /// refused since, the start is booked again under the widened spacing, after any wait the
    /// host asked for and after the starts booked again before it; otherwise, or when that
    /// still leaves it free to start at `now`, `None`, and the start stands.
    pub fn recheck(&mut self, refusals: u64, now: Instant) -> Option<Instant> {
        if self.refusals == refusals {
            return None;
        }
        let start = self.book(now);
        (start > now).then_some(start)
    }

    /// The time between two request starts now.
    pub fn gap(&self) -> Duration {
        self.gap
    }

    /// Books a start for a request asked for at `now`: `now` itself when the host is free, or
    /// the earliest start the spacing allows. The next booking comes one gap after it.
    pub fn book(&mut self, now: Instant) -> Instant {
        let start = self.next.map_or(now, |next| next.max(now));
        self.next = Some(start + self.gap);
        start
    }

    /// The host refused a request at `now`: the spacing doubles, and nothing starts before
    /// `retry_after` has passed, or one new gap when the host named no wait.
    pub fn throttled(&mut self, now: Instant, retry_after: Option<Duration>) {
        self.gap = (self.gap * 2).clamp(self.base, MAX_GAP.max(self.base));
        let hold = retry_after.unwrap_or(self.gap).min(MAX_HOLD);
        let resume = now + hold;
        self.next = Some(self.next.map_or(resume, |next| next.max(resume)));
        self.held = Some(self.held.map_or(resume, |held| held.max(resume)));
        self.refusals += 1;
    }

    /// A request went through, so a widened spacing relaxes a step towards where it started.
    pub fn succeeded(&mut self) {
        self.gap = self.gap.mul_f64(RELAX).max(self.base);
    }
}

impl Pace {
    pub fn new(limits: Limits) -> Self {
        Self {
            spacing: Mutex::new(Spacing::new(limits.per_second)),
            slots: Semaphore::new(limits.in_flight.max(1)),
        }
    }

    /// Waits for a free slot and then for the spacing, and hands the request its turn.
    pub async fn turn(&self) -> Turn<'_> {
        let slot = self
            .slots
            .acquire()
            .await
            .expect("a pace never closes its slots");
        self.spaced().await;
        Turn {
            pace: self,
            _slot: slot,
        }
    }

    /// Waits for the spacing alone and books the start, for a request sent inside a turn already
    /// held, such as a lookup one request of that turn needs: it takes no slot, which the turn
    /// may hold already, but still starts no closer than the spacing to any other.
    pub async fn space(&self) {
        self.spaced().await;
    }

    /// Books a start and waits for it. A refusal heard while the start waited holds it back
    /// too, not only later bookings, so it goes after the host's wait under the widened spacing.
    async fn spaced(&self) {
        let (mut start, mut refusals) = {
            let mut spacing = self.spacing();
            (spacing.book(Instant::now()), spacing.refusals())
        };
        loop {
            tokio::time::sleep_until(tokio::time::Instant::from_std(start)).await;
            let mut spacing = self.spacing();
            let Some(later) = spacing.recheck(refusals, Instant::now()) else {
                break;
            };
            (start, refusals) = (later, spacing.refusals());
        }
    }

    /// The spacing between request starts now.
    pub fn gap(&self) -> Duration {
        self.spacing().gap()
    }

    fn spacing(&self) -> std::sync::MutexGuard<'_, Spacing> {
        self.spacing.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Turn<'_> {
    /// The request went through.
    pub fn succeeded(self) {
        self.pace.spacing().succeeded();
    }

    /// The host asked to slow down, naming `retry_after` when it did.
    pub fn throttled(self, retry_after: Option<Duration>) {
        self.pace.spacing().throttled(Instant::now(), retry_after);
    }
}

impl Throttled {
    /// Reads a `Retry-After` header given in seconds. A date or anything else reads as no wait
    /// named.
    pub fn after(header: Option<&str>) -> Self {
        Self {
            retry_after: header
                .and_then(|value| value.trim().parse::<u64>().ok())
                .map(Duration::from_secs),
        }
    }
}

impl fmt::Display for Throttled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the service asked to slow down: too many requests")
    }
}

impl std::error::Error for Throttled {}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn a_request_inside_a_turn_is_spaced_without_a_slot_of_its_own() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let pace = Pace::new(Limits {
                in_flight: 1,
                per_second: 20.0,
            });
            // the turn books the first start, and each spacing one gap after the one before
            let start = Instant::now();
            let _turn = pace.turn().await;
            // the only slot is held, so waiting for one would never end
            tokio::time::timeout(Duration::from_secs(5), async {
                pace.space().await;
                pace.space().await;
            })
            .await
            .expect("spacing alone never waits for a slot");
            assert!(start.elapsed() >= ms(2 * 50 - 1));
        });
    }

    /// A lookup inside a turn, such as SoundCloud's hydration probe, booked before another
    /// request was refused, still waits out the hold the refusal asked for.
    #[test]
    fn a_request_spaced_inside_a_turn_waits_out_a_refusal_heard_meanwhile() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let pace = Arc::new(Pace::new(Limits {
                in_flight: 1,
                per_second: 20.0,
            }));
            let start = Instant::now();
            pace.spacing().book(start);
            let spaced = tokio::spawn({
                let pace = pace.clone();
                async move { pace.space().await }
            });
            // the lookup is booked one gap on, and waits, as another request is refused
            tokio::time::sleep(ms(10)).await;
            pace.spacing().throttled(Instant::now(), Some(ms(400)));
            tokio::time::timeout(Duration::from_secs(5), spaced)
                .await
                .expect("spacing alone never waits for a slot")
                .unwrap();
            assert!(start.elapsed() >= ms(400));
        });
    }

    #[test]
    fn starts_are_spaced_by_the_rate_and_a_free_host_starts_at_once() {
        let at = Instant::now();
        let mut spacing = Spacing::new(4.0);
        assert_eq!(spacing.gap(), ms(250));
        assert_eq!(spacing.book(at), at);
        assert_eq!(spacing.book(at), at + ms(250));
        assert_eq!(spacing.book(at + ms(100)), at + ms(500));
        // a host left alone for a while is free again
        assert_eq!(spacing.book(at + ms(2_000)), at + ms(2_000));
        assert_eq!(spacing.book(at + ms(2_000)), at + ms(2_250));
    }

    #[test]
    fn a_refusal_doubles_the_gap_and_holds_starts_for_the_named_wait() {
        let at = Instant::now();
        let mut spacing = Spacing::new(2.0);
        spacing.book(at);
        spacing.throttled(at, Some(Duration::from_secs(7)));
        assert_eq!(spacing.gap(), ms(1_000));
        assert_eq!(spacing.book(at + ms(10)), at + Duration::from_secs(7));
        assert_eq!(
            spacing.book(at + ms(10)),
            at + Duration::from_secs(7) + ms(1_000)
        );
    }

    #[test]
    fn a_start_booked_before_a_refusal_waits_out_its_hold() {
        let at = Instant::now();
        let mut spacing = Spacing::new(4.0);
        spacing.book(at);
        let booked = spacing.book(at);
        let before = spacing.refusals();
        spacing.throttled(at + ms(10), Some(Duration::from_secs(30)));
        // the start comes and finds the host still holding off, so it goes after the hold
        let again = spacing.recheck(before, booked).unwrap();
        assert!(again >= at + ms(10) + Duration::from_secs(30));
        // with no refusal since, or once the hold passed, the start stands
        assert_eq!(spacing.recheck(spacing.refusals(), again), None);
        assert_eq!(spacing.recheck(before, at + Duration::from_secs(31)), None);
    }

    #[test]
    fn a_start_booked_before_a_refusal_keeps_the_widened_spacing_once_the_hold_passed() {
        let at = Instant::now();
        let mut spacing = Spacing::new(4.0);
        let booked: Vec<Instant> = (0..4).map(|_| spacing.book(at)).collect();
        let before = spacing.refusals();
        // the first start is refused with no named wait: the gap is 500 ms, held until 510 ms
        spacing.throttled(at + ms(10), None);
        let second = spacing.recheck(before, booked[1]).unwrap();
        let third = spacing.recheck(before, booked[2]).unwrap();
        // the hold has passed by the fourth start's time, which still waits its turn
        let fourth = spacing.recheck(before, booked[3]).unwrap();
        assert!(third >= second + ms(500));
        assert!(fourth >= third + ms(500));
    }

    #[test]
    fn a_refusal_without_a_wait_holds_starts_for_one_new_gap() {
        let at = Instant::now();
        let mut spacing = Spacing::new(4.0);
        spacing.throttled(at, None);
        assert_eq!(spacing.gap(), ms(500));
        assert_eq!(spacing.book(at), at + ms(500));
    }

    #[test]
    fn a_refusal_never_pulls_a_later_start_forward() {
        let at = Instant::now();
        let mut spacing = Spacing::new(4.0);
        spacing.throttled(at, Some(Duration::from_secs(30)));
        spacing.throttled(at + ms(1), Some(Duration::from_secs(1)));
        assert_eq!(spacing.book(at + ms(2)), at + Duration::from_secs(30));
    }

    #[test]
    fn the_gap_and_the_wait_stay_bounded() {
        let at = Instant::now();
        let mut spacing = Spacing::new(4.0);
        for _ in 0..20 {
            spacing.throttled(at, None);
        }
        assert_eq!(spacing.gap(), MAX_GAP);
        let mut held = Spacing::new(4.0);
        held.throttled(at, Some(Duration::from_secs(86_400)));
        assert_eq!(held.book(at), at + MAX_HOLD);
    }

    #[test]
    fn successes_relax_a_widened_gap_back_to_the_rate_and_no_further() {
        let at = Instant::now();
        let mut spacing = Spacing::new(4.0);
        spacing.throttled(at, None);
        spacing.throttled(at, None);
        assert_eq!(spacing.gap(), ms(1_000));
        spacing.succeeded();
        assert_eq!(spacing.gap(), ms(900));
        for _ in 0..100 {
            spacing.succeeded();
        }
        assert_eq!(spacing.gap(), ms(250));
    }

    #[test]
    fn a_rate_of_nothing_reads_as_one_a_second() {
        assert_eq!(Spacing::new(0.0).gap(), Duration::from_secs(1));
        assert_eq!(Spacing::new(-3.0).gap(), Duration::from_secs(1));
    }

    #[test]
    fn hosts_start_at_the_agreed_limits() {
        assert_eq!(
            Host::YouTubeMusic.limits(),
            Limits {
                in_flight: 4,
                per_second: 4.0
            }
        );
        assert_eq!(
            Host::SoundCloud.limits(),
            Limits {
                in_flight: 2,
                per_second: 2.0
            }
        );
        assert!(Arc::ptr_eq(
            &Host::SoundCloud.pace(),
            &Host::SoundCloud.pace()
        ));
    }

    #[test]
    fn retry_after_reads_seconds_only() {
        assert_eq!(
            Throttled::after(Some(" 12 ")).retry_after,
            Some(Duration::from_secs(12))
        );
        assert_eq!(
            Throttled::after(Some("Wed, 21 Oct 2015 07:28:00 GMT")).retry_after,
            None
        );
        assert_eq!(Throttled::after(None).retry_after, None);
    }
}
