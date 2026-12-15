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

/// When the next MusicBrainz request of this process may start.
static NEXT: Mutex<Option<Instant>> = Mutex::const_new(None);

/// Waits until this process may send its next MusicBrainz request, and books the slot after it.
/// Every MusicBrainz request of the app waits here first, whichever crate sends it.
pub async fn turn() {
    let mut next = NEXT.lock().await;
    if let Some(due) = *next {
        let now = Instant::now();
        if due > now {
            tokio::time::sleep(due - now).await;
        }
    }
    *next = Some(Instant::now() + SPACING);
}

/// Holds every MusicBrainz request of this process back for `wait`, as a `Retry-After` or a 503
/// asks. A hold never brings the next slot forward.
pub async fn hold(wait: Duration) {
    let mut next = NEXT.lock().await;
    let due = Instant::now() + wait.max(SPACING);
    if next.is_none_or(|booked| booked < due) {
        *next = Some(due);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_names_the_app_and_its_site() {
        assert!(AGENT.starts_with("MusicatDesktop/"));
        assert!(AGENT.ends_with(" ( https://musicat.studio )"));
    }

    #[tokio::test]
    async fn requests_of_the_process_start_a_second_apart() {
        let start = Instant::now();
        turn().await;
        turn().await;
        assert!(start.elapsed() >= SPACING);
    }
}
