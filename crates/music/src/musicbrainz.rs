//! What every MusicBrainz lookup in the app shares: the User-Agent it names itself with and one
//! pace for the whole process, since MusicBrainz allows one request a second from an address and
//! declines every request above that.

use std::time::{Duration, Instant};

use tokio::sync::Mutex;

/// The User-Agent every MusicBrainz request carries. MusicBrainz throttles a client that does
/// not name itself, so this names the application and its public site, never a person.
pub const AGENT: &str = concat!(
    "MusicatDesktop/",
    env!("CARGO_PKG_VERSION"),
    " ( https://musicat.studio )"
);
/// The least time between two MusicBrainz requests of this process.
pub const SPACING: Duration = Duration::from_secs(1);
/// The longest one busy answer holds the process back. A caller asked to wait longer gives up
/// on its own request instead, so one `Retry-After: 3600` never stalls scrobbling, covers and
/// imports for an hour.
pub const LONGEST_HOLD: Duration = Duration::from_secs(20);

/// When the next MusicBrainz request of this process may start.
static NEXT: Mutex<Option<Instant>> = Mutex::const_new(None);

/// Waits until this process may send its next MusicBrainz request, and books the slot after it.
/// Every MusicBrainz request of the app waits here first, whichever crate sends it. The slot is
/// not held while waiting, so a hold a busy answer asks for meanwhile pushes this turn back too.
pub async fn turn() {
    loop {
        let due = {
            let mut next = NEXT.lock().await;
            let now = Instant::now();
            match *next {
                Some(due) if due > now => due,
                _ => {
                    *next = Some(now + SPACING);
                    return;
                }
            }
        };
        tokio::time::sleep_until(due.into()).await;
    }
}

/// Holds every MusicBrainz request of this process back for `wait`, as a `Retry-After` or a 503
/// asks, for [`LONGEST_HOLD`] at most. A hold never brings the next slot forward.
pub async fn hold(wait: Duration) {
    let mut next = NEXT.lock().await;
    let due = Instant::now() + held(wait);
    if next.is_none_or(|booked| booked < due) {
        *next = Some(due);
    }
}

/// How long a hold asking for `wait` lasts: at least the spacing, at most [`LONGEST_HOLD`].
fn held(wait: Duration) -> Duration {
    wait.clamp(SPACING, LONGEST_HOLD)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_names_the_app_and_its_site() {
        assert!(AGENT.starts_with("MusicatDesktop/"));
        assert!(AGENT.ends_with(" ( https://musicat.studio )"));
    }

    #[test]
    fn a_hold_lasts_between_the_spacing_and_the_longest_hold() {
        assert_eq!(held(Duration::ZERO), SPACING);
        assert_eq!(held(Duration::from_secs(3)), Duration::from_secs(3));
        assert_eq!(held(Duration::from_secs(3600)), LONGEST_HOLD);
    }

    #[tokio::test]
    async fn requests_of_the_process_start_a_second_apart() {
        let start = Instant::now();
        turn().await;
        turn().await;
        assert!(start.elapsed() >= SPACING);
    }
}
