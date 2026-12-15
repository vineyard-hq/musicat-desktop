//! The requests of an import that change the account, each run under the job's Stop: none goes
//! out once Stop is pressed, a write waiting for its playlist's gate gives up its turn, and a
//! request already out is let finish so its answer can be kept.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use futures::future::Either;
use music::features::{Placed, Placement, PlaylistImport};
use music::import::Stopped;
use music::{Gone, ItemId};

/// How often a write waiting for its playlist's gate checks whether Stop was pressed.
const TICK: Duration = Duration::from_millis(100);

/// Makes the playlist `id` named `name` unless Stop was pressed first. Answers whether the
/// request went out and the account made it.
pub(super) async fn create(
    feature: Arc<dyn PlaylistImport>,
    id: String,
    name: String,
    stop: Arc<AtomicBool>,
) -> Result<bool> {
    if stop.load(Ordering::Relaxed) {
        return Ok(false);
    }
    match feature.create_with_id(&id, &name, &stop).await {
        Ok(()) => Ok(true),
        Err(error) if Stopped::of(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether the playlist `id` is there, asked after a create whose answer was lost, since the
/// request may have reached the account all the same. `None` when the account could not say.
pub(super) async fn made(feature: Arc<dyn PlaylistImport>, id: String) -> Option<bool> {
    match feature.held(&id).await {
        Ok(_) => Some(true),
        Err(error) if Gone::of(&error) => Some(false),
        Err(error) => {
            log::warn!("imports: cannot tell whether the playlist was made: {error:#}");
            None
        }
    }
}

/// Places `songs` in the playlist `id` once no other write holds it, unless Stop is pressed
/// first. `None` when Stop came before anything changed the playlist: while waiting for the
/// gate, once it was held, or between the requests of the write.
pub(super) async fn place(
    feature: Arc<dyn PlaylistImport>,
    id: String,
    songs: Vec<Placed>,
    stop: Arc<AtomicBool>,
) -> Result<Option<Placement>> {
    let playlist = [ItemId::provider(&id)];
    let gate = crate::gate::hold(&playlist);
    let Some(_held) = unless_stopped(&stop, gate).await else {
        return Ok(None);
    };
    if stop.load(Ordering::Relaxed) {
        return Ok(None);
    }
    match feature.place(&id, &songs, &stop).await {
        Ok(placement) => Ok(Some(placement)),
        Err(error) if Stopped::of(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Waits for `work` until Stop is pressed, `None` once it is.
async fn unless_stopped<T>(stop: &AtomicBool, work: impl Future<Output = T>) -> Option<T> {
    let mut work = std::pin::pin!(work);
    loop {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let tick = std::pin::pin!(tokio::time::sleep(TICK));
        if let Either::Left((value, _)) = futures::future::select(work.as_mut(), tick).await {
            return Some(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use music::{Track, TrackId};
    use tokio::sync::Notify;

    use super::*;

    /// An account that records every request it is sent, and holds a create open until told to
    /// answer when `hold` is set.
    #[derive(Default)]
    struct Recorder {
        calls: Mutex<Vec<&'static str>>,
        hold: Option<Arc<Notify>>,
        /// Whether the held create answers with a lost connection rather than success.
        lose: bool,
        /// Whether the playlist is there when read.
        there: bool,
    }

    #[async_trait]
    impl PlaylistImport for Recorder {
        fn mint_id(&self) -> String {
            "minted".to_owned()
        }

        async fn create_with_id(&self, _: &str, _: &str, stop: &AtomicBool) -> Result<()> {
            if stop.load(Ordering::Relaxed) {
                return Err(Stopped.into());
            }
            self.calls.lock().unwrap().push("create");
            if let Some(hold) = &self.hold {
                hold.notified().await;
            }
            match self.lose {
                true => anyhow::bail!("connection reset"),
                false => Ok(()),
            }
        }

        async fn held(&self, _: &str) -> Result<Vec<TrackId>> {
            self.calls.lock().unwrap().push("held");
            match self.there {
                true => Ok(Vec::new()),
                false => Err(Gone.into()),
            }
        }

        async fn place(&self, _: &str, songs: &[Placed], stop: &AtomicBool) -> Result<Placement> {
            if stop.load(Ordering::Relaxed) {
                return Err(Stopped.into());
            }
            self.calls.lock().unwrap().push("place");
            Ok(Placement {
                placed: songs
                    .iter()
                    .filter_map(|song| song.track.id.clone())
                    .collect(),
                no_room: Vec::new(),
            })
        }

        fn limit(&self) -> usize {
            100
        }
    }

    fn song() -> Placed {
        Placed {
            track: Track {
                id: Some(TrackId::Provider("song".to_owned())),
                ..Track::default()
            },
            after: Vec::new(),
            before: Vec::new(),
        }
    }

    fn calls(recorder: &Recorder) -> Vec<&'static str> {
        recorder.calls.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn nothing_is_sent_once_stop_is_pressed() {
        let recorder = Arc::new(Recorder::default());
        let stop = Arc::new(AtomicBool::new(true));
        let feature: Arc<dyn PlaylistImport> = recorder.clone();
        let made = create(feature.clone(), "a".into(), "A".into(), stop.clone()).await;
        assert!(!made.unwrap());
        let placed = place(feature, "a".into(), vec![song()], stop).await;
        assert_eq!(placed.unwrap(), None);
        assert!(calls(&recorder).is_empty());
    }

    #[tokio::test]
    async fn a_write_waiting_for_its_gate_sends_nothing_after_stop() {
        let recorder = Arc::new(Recorder::default());
        let stop = Arc::new(AtomicBool::new(false));
        let feature: Arc<dyn PlaylistImport> = recorder.clone();
        // the listener's own edit holds the playlist
        let edit = crate::gate::hold(&[ItemId::provider("gated")]).await;
        let waiting = tokio::spawn(place(feature, "gated".into(), vec![song()], stop.clone()));
        tokio::time::sleep(TICK * 2).await;
        stop.store(true, Ordering::Relaxed);
        let placed = waiting.await.unwrap();
        drop(edit);
        assert_eq!(placed.unwrap(), None);
        assert!(calls(&recorder).is_empty());
    }

    #[tokio::test]
    async fn a_write_after_stop_sends_nothing_once_it_holds_the_gate() {
        let recorder = Arc::new(Recorder::default());
        let stop = Arc::new(AtomicBool::new(false));
        let feature: Arc<dyn PlaylistImport> = recorder.clone();
        let edit = crate::gate::hold(&[ItemId::provider("handed")]).await;
        let waiting = tokio::spawn(place(feature, "handed".into(), vec![song()], stop.clone()));
        tokio::task::yield_now().await;
        // Stop and the gate's release land together
        stop.store(true, Ordering::Relaxed);
        drop(edit);
        assert_eq!(waiting.await.unwrap().unwrap(), None);
        assert!(calls(&recorder).is_empty());
    }

    #[tokio::test]
    async fn a_create_out_when_stop_is_pressed_counts_as_made() {
        let hold = Arc::new(Notify::new());
        let recorder = Arc::new(Recorder {
            hold: Some(hold.clone()),
            ..Recorder::default()
        });
        let stop = Arc::new(AtomicBool::new(false));
        let feature: Arc<dyn PlaylistImport> = recorder.clone();
        let out = tokio::spawn(create(feature, "a".into(), "A".into(), stop.clone()));
        while calls(&recorder).is_empty() {
            tokio::task::yield_now().await;
        }
        stop.store(true, Ordering::Relaxed);
        hold.notify_one();
        assert!(out.await.unwrap().unwrap());
        assert_eq!(calls(&recorder), ["create"]);
    }

    #[tokio::test]
    async fn a_create_whose_answer_was_lost_is_read_back() {
        let hold = Arc::new(Notify::new());
        let recorder = Arc::new(Recorder {
            hold: Some(hold.clone()),
            lose: true,
            there: true,
            ..Recorder::default()
        });
        let stop = Arc::new(AtomicBool::new(false));
        let feature: Arc<dyn PlaylistImport> = recorder.clone();
        let out = tokio::spawn(create(
            feature.clone(),
            "a".into(),
            "A".into(),
            stop.clone(),
        ));
        while calls(&recorder).is_empty() {
            tokio::task::yield_now().await;
        }
        stop.store(true, Ordering::Relaxed);
        hold.notify_one();
        assert!(out.await.unwrap().is_err());
        // the request reached the account, so the playlist is kept as made
        assert_eq!(made(feature, "a".into()).await, Some(true));
        assert_eq!(calls(&recorder), ["create", "held"]);
        // and one the account has no trace of is not
        let absent: Arc<dyn PlaylistImport> = Arc::new(Recorder::default());
        assert_eq!(made(absent, "b".into()).await, Some(false));
    }
}
