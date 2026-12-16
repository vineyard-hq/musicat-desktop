//! The worker's shared request slots. Every `POST` and `GET /lyrics` holds one from admission
//! until its last body bytes leave or the client disconnects. Background maintenance shares the
//! same slots but is admitted only while few are taken, so it can never crowd out a lookup for
//! the song a listener is playing.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A background request is admitted only while fewer than this share of all slots is taken.
const BACKGROUND_SHARE: usize = 8;

/// Who a request serves, as its single optional `Lyrics-Background: 1` field tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Playback, prefetch, Copy Lyrics and older clients: may take any free slot.
    Foreground,
    /// Background revalidation and offline backfill: admitted only while the worker is quiet.
    Background,
}

/// A fixed number of slots shared by both classes of request.
pub struct Slots {
    occupied: AtomicUsize,
    capacity: usize,
    background: usize,
}

/// One taken slot, given back when dropped.
pub struct Slot(Arc<Slots>);

impl Slots {
    /// `capacity` slots, of which background requests may start only while fewer than
    /// `max(1, capacity / 8)` are taken.
    pub fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            occupied: AtomicUsize::new(0),
            capacity,
            background: (capacity / BACKGROUND_SHARE).max(1).min(capacity),
        })
    }

    /// A slot for a request of `class`, or `None` when it must be turned away. The check and
    /// the take are one atomic step, so simultaneous attempts can never overshoot a limit, and
    /// a turned-away request never holds a slot, even for an instant.
    pub fn try_take(self: &Arc<Self>, class: Class) -> Option<Slot> {
        let limit = match class {
            Class::Foreground => self.capacity,
            Class::Background => self.background,
        };
        self.occupied
            .try_update(Ordering::AcqRel, Ordering::Acquire, |taken| {
                (taken < limit).then_some(taken + 1)
            })
            .ok()?;
        Some(Slot(self.clone()))
    }

    /// How many slots are taken right now, by either class.
    #[cfg(test)]
    pub fn occupied(&self) -> usize {
        self.occupied.load(Ordering::Acquire)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.occupied.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use super::*;

    fn take_all(slots: &Arc<Slots>, class: Class) -> Vec<Slot> {
        std::iter::from_fn(|| slots.try_take(class)).collect()
    }

    #[test]
    fn background_gets_an_eighth_of_the_slots_and_at_least_one() {
        for (capacity, background) in [(64, 8), (63, 7), (15, 1), (8, 1), (7, 1), (1, 1), (0, 0)] {
            let slots = Slots::new(capacity);
            let taken = take_all(&slots, Class::Background);
            assert_eq!(taken.len(), background, "{capacity}");
            assert_eq!(slots.occupied(), background);
        }
    }

    #[test]
    fn foreground_fills_every_slot_and_background_waits_for_a_quiet_worker() {
        let slots = Slots::new(64);
        let mut foreground = Vec::new();
        for _ in 0..7 {
            foreground.push(slots.try_take(Class::Foreground).unwrap());
        }
        let background = slots.try_take(Class::Background).unwrap();
        assert!(slots.try_take(Class::Background).is_none());
        foreground.extend(take_all(&slots, Class::Foreground));
        assert_eq!(slots.occupied(), 64);
        assert!(slots.try_take(Class::Foreground).is_none());
        drop(background);
        assert!(slots.try_take(Class::Background).is_none());
        foreground.truncate(7);
        assert_eq!(slots.occupied(), 7);
        let again = slots.try_take(Class::Background).unwrap();
        assert!(slots.try_take(Class::Background).is_none());
        drop((foreground, again));
        assert_eq!(slots.occupied(), 0);
    }

    /// Many threads racing at once never admit more background requests than the limit, and
    /// a foreground request racing them always finds a slot when the worker has one free.
    #[test]
    fn simultaneous_attempts_never_overshoot_or_starve_foreground() {
        const THREADS: usize = 48;
        for _ in 0..3 {
            let slots = Slots::new(64);
            let held: Vec<_> = (0..4)
                .map(|_| slots.try_take(Class::Foreground).unwrap())
                .collect();
            let start = Arc::new(Barrier::new(THREADS + 8));
            let mut racers = Vec::new();
            racers.extend((0..THREADS + 8).map(|n| {
                let (slots, start) = (slots.clone(), start.clone());
                std::thread::spawn(move || {
                    let class = match n < THREADS {
                        true => Class::Background,
                        false => Class::Foreground,
                    };
                    start.wait();
                    (class, slots.try_take(class))
                })
            }));
            let taken: Vec<_> = racers.into_iter().map(|r| r.join().unwrap()).collect();
            let admitted = |class| {
                taken
                    .iter()
                    .filter(|(c, slot)| *c == class && slot.is_some())
                    .count()
            };
            assert!(admitted(Class::Background) <= 4);
            assert_eq!(admitted(Class::Foreground), 8);
            drop((taken, held));
            assert_eq!(slots.occupied(), 0);
        }
    }
}
