//! The live catalog the playlist import matcher searches: the current session's recording search
//! and, when the session offers it, SoundCloud's upload search. Every request waits its turn on
//! its host's shared [`Pace`], a request that fails for a passing reason is tried again, and a
//! failure is always handed to the matcher as a [`Lookup`], never as an empty answer.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::Either;
use logic::matching::{Candidate, Catalog, Lookup, Upload};
use music::features::{RecordingHit, RecordingSearch, UploadKind, UploadSearch};
use music::pace::{Host, Pace, Throttled};
use music::{Album, ContentKind, Features, ItemId, Track, TrackId, trouble};

/// The waits before each further try of a request that failed for a passing reason, when the
/// service named no wait of its own.
const BACKOFF: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
/// The longest wait a lookup sits through before trying again itself. A service that asks for
/// longer has the lookup handed back, so the job waits and goes again under its own retries,
/// which count towards setting it aside.
/// The most song ids one lookup by id asks for at once, so Stop is heard between lookups of a
/// long file rather than after all of them.
const IDS_AT_ONCE: usize = 50;
const LONGEST_WAIT: Duration = Duration::from_secs(5);
/// How often a lookup waiting for its turn or its next try checks whether Stop was pressed.
const TICK: Duration = Duration::from_millis(100);

/// The matcher's view of the signed-in session's catalogs. Build it with [`MatchCatalog::of`]
/// from the streaming shelf's features and hand it to `logic::matching::Import::new`.
pub struct MatchCatalog {
    recordings: Arc<dyn RecordingSearch>,
    uploads: Option<Arc<dyn UploadSearch>>,
    youtube: Arc<Pace>,
    soundcloud: Arc<Pace>,
    /// The import's Stop, when it has one: once set, no request or retry more is sent.
    stop: Option<Arc<AtomicBool>>,
}

/// Why a request failed, and whether trying again may help.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fault {
    lookup: Lookup,
    passing: bool,
}

impl MatchCatalog {
    /// The catalog over `features`, the streaming shelf's, as `Session::features_of` gives
    /// them. `None` when the session offers no recording search, so nothing can be matched.
    pub fn of(features: &Features) -> Option<Self> {
        Some(Self {
            recordings: features.get::<dyn RecordingSearch>()?,
            // By the owner's decision, imports use SoundCloud as a fallback for matching whatever
            // the listener's setting for SoundCloud in search says.
            uploads: features.get::<dyn UploadSearch>(),
            youtube: Host::YouTubeMusic.pace(),
            soundcloud: Host::SoundCloud.pace(),
            stop: None,
        })
    }

    /// Sends no request, a retry included, once `stop` is set; the lookup then fails as
    /// `Offline`, which a caller that set `stop` reads as stopped.
    pub fn stopping(mut self, stop: Arc<AtomicBool>) -> Self {
        self.stop = Some(stop);
        self
    }

    /// Runs `call` on `pace`, trying a request that failed for a passing reason up to three
    /// more times, after the service's own wait or 1, 2 and 4 seconds, and never after a wait
    /// longer than [`LONGEST_WAIT`]. Nothing is sent once `stop` is set, and a wait for the
    /// pace or the next try ends as soon as it is. A call already under way runs the YouTube
    /// Music or SoundCloud client's own retries, which are bounded, to its end.
    async fn ask<T, F, Fut>(
        pace: &Pace,
        stop: Option<&AtomicBool>,
        mut call: F,
    ) -> Result<T, Lookup>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = anyhow::Result<T>>,
    {
        let mut tries = 0;
        loop {
            let Some(turn) = unless_stopped(stop, pace.turn()).await else {
                return Err(Lookup::Offline);
            };
            if stop.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
                return Err(Lookup::Offline);
            }
            let error = match call().await {
                Ok(answer) => {
                    turn.succeeded();
                    return Ok(answer);
                }
                Err(error) => error,
            };
            let fault = fault(&error);
            if let Lookup::Throttled { retry_after } = fault.lookup {
                turn.throttled(retry_after);
            } else {
                drop(turn);
            }
            let Some(wait) = retry_wait(fault, tries) else {
                log::warn!(
                    "imports: a catalog lookup failed: {}",
                    trouble::log_category(&error)
                );
                return Err(fault.lookup);
            };
            tries += 1;
            if unless_stopped(stop, tokio::time::sleep(wait))
                .await
                .is_none()
            {
                return Err(Lookup::Offline);
            }
        }
    }

    async fn hits<F, Fut>(&self, call: F) -> Result<Vec<Candidate>, Lookup>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = anyhow::Result<Vec<RecordingHit>>>,
    {
        let hits = Self::ask(&self.youtube, self.stop.as_deref(), call).await?;
        Ok(hits
            .into_iter()
            .map(|hit| Candidate::new(hit.track, upload(hit.kind)))
            .collect())
    }
}

#[async_trait]
impl Catalog for MatchCatalog {
    fn has_soundcloud(&self) -> bool {
        self.uploads.is_some()
    }

    async fn songs(&self, query: &str) -> Result<Vec<Candidate>, Lookup> {
        self.hits(|| self.recordings.songs(query)).await
    }

    async fn videos(&self, query: &str) -> Result<Vec<Candidate>, Lookup> {
        self.hits(|| self.recordings.videos(query)).await
    }

    async fn albums(&self, query: &str) -> Result<Vec<Album>, Lookup> {
        Self::ask(&self.youtube, self.stop.as_deref(), || {
            self.recordings.albums(query)
        })
        .await
    }

    /// An album's rows. A row is a song only when the provider shows it is official audio;
    /// any other row, one whose kind it cannot tell included, is held to an official video's
    /// rules, so an album's video never goes in on its own.
    async fn album_tracks(&self, album: &ItemId) -> Result<Vec<Candidate>, Lookup> {
        let hits = Self::ask(&self.youtube, self.stop.as_deref(), || {
            self.recordings.album_tracks(album.as_str())
        })
        .await?;
        Ok(hits
            .into_iter()
            .map(|hit| {
                let upload = album_row(&hit);
                Candidate::new(hit.track, upload)
            })
            .collect())
    }

    async fn soundcloud(&self, query: &str) -> Result<Vec<Candidate>, Lookup> {
        let Some(uploads) = &self.uploads else {
            return Err(Lookup::Failed);
        };
        let hits = Self::ask(&self.soundcloud, self.stop.as_deref(), || {
            uploads.uploads(query)
        })
        .await?;
        Ok(hits
            .into_iter()
            .map(|hit| Candidate::new(hit.track, Upload::SoundCloud))
            .collect())
    }

    async fn tracks(&self, ids: &[TrackId]) -> Result<Vec<Track>, Lookup> {
        let catalog: Vec<&str> = ids.iter().filter_map(TrackId::provider).collect();
        let outside: Vec<String> = match &self.uploads {
            Some(uploads) => ids
                .iter()
                .filter(|id| id.service() == Some(uploads.service()))
                .filter_map(|id| id.inside()?.into_provider())
                .collect(),
            None => Vec::new(),
        };
        let mut tracks = Vec::new();
        for chunk in catalog.chunks(IDS_AT_ONCE) {
            tracks.extend(
                Self::ask(&self.youtube, self.stop.as_deref(), || {
                    self.recordings.tracks(chunk)
                })
                .await?,
            );
        }
        if let Some(uploads) = &self.uploads {
            let outside: Vec<&str> = outside.iter().map(String::as_str).collect();
            for chunk in outside.chunks(IDS_AT_ONCE) {
                tracks.extend(
                    Self::ask(&self.soundcloud, self.stop.as_deref(), || {
                        uploads.uploads_by_id(chunk)
                    })
                    .await?,
                );
            }
        }
        Ok(tracks)
    }
}

/// The matcher's kind for an upload kind the provider read.
fn upload(kind: UploadKind) -> Upload {
    match kind {
        UploadKind::OfficialAudio => Upload::Song,
        UploadKind::OfficialVideo => Upload::OfficialVideo,
        UploadKind::FanUpload => Upload::FanVideo,
    }
}

/// The matcher's kind for an album row: a song only when the provider read it as official
/// audio and nothing about the track says video.
fn album_row(hit: &RecordingHit) -> Upload {
    match (hit.kind, hit.track.content_kind) {
        (UploadKind::OfficialAudio, ContentKind::Song | ContentKind::Unspecified) => Upload::Song,
        _ => Upload::OfficialVideo,
    }
}

/// What a provider's failure means to the matcher. A refusal to go faster, a lost connection
/// and a server error pass; a refused network and anything else do not.
fn fault(error: &anyhow::Error) -> Fault {
    if let Some(throttled) = error.downcast_ref::<Throttled>() {
        return Fault {
            lookup: Lookup::Throttled {
                retry_after: throttled.retry_after,
            },
            passing: true,
        };
    }
    let reason = format!("{error:#}");
    if trouble::busy(&reason) {
        return Fault {
            lookup: Lookup::Throttled { retry_after: None },
            passing: true,
        };
    }
    if trouble::blocked(&reason) {
        return Fault {
            lookup: Lookup::Failed,
            passing: false,
        };
    }
    if trouble::offline(&reason) {
        return Fault {
            lookup: Lookup::Offline,
            passing: true,
        };
    }
    let reason = reason.to_lowercase();
    Fault {
        lookup: Lookup::Failed,
        passing: ["500 internal server error", "502 bad gateway"]
            .iter()
            .any(|status| reason.contains(status)),
    }
}

/// How long to wait before another try of a request that failed `tries` times before with
/// `fault`, or `None` when it is not tried again here: a lasting failure, a fourth one, or a
/// service asking for a wait longer than [`LONGEST_WAIT`].
fn retry_wait(fault: Fault, tries: usize) -> Option<Duration> {
    if !fault.passing {
        return None;
    }
    let backoff = *BACKOFF.get(tries)?;
    let wait = match fault.lookup {
        Lookup::Throttled {
            retry_after: Some(wait),
        } => wait,
        _ => backoff,
    };
    (wait <= LONGEST_WAIT).then_some(wait)
}

/// Waits for `work` until `stop` is set, `None` once it is. Without a stop it simply waits.
async fn unless_stopped<T>(stop: Option<&AtomicBool>, work: impl Future<Output = T>) -> Option<T> {
    let Some(stop) = stop else {
        return Some(work.await);
    };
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
    use anyhow::anyhow;

    use super::*;

    #[test]
    fn upload_kinds_become_the_matchers_kinds() {
        assert_eq!(upload(UploadKind::OfficialAudio), Upload::Song);
        assert_eq!(upload(UploadKind::OfficialVideo), Upload::OfficialVideo);
        assert_eq!(upload(UploadKind::FanUpload), Upload::FanVideo);
    }

    #[test]
    fn an_album_row_of_unknown_kind_is_never_taken_for_a_song() {
        let row = |kind, content_kind| RecordingHit {
            track: Track {
                content_kind,
                ..Track::default()
            },
            kind,
        };
        assert_eq!(
            album_row(&row(UploadKind::OfficialAudio, ContentKind::Song)),
            Upload::Song
        );
        for (kind, content) in [
            (UploadKind::OfficialAudio, ContentKind::Video),
            (UploadKind::OfficialAudio, ContentKind::Unknown),
            (UploadKind::OfficialVideo, ContentKind::Song),
            (UploadKind::FanUpload, ContentKind::Unspecified),
        ] {
            assert_eq!(album_row(&row(kind, content)), Upload::OfficialVideo);
        }
    }

    #[test]
    fn provider_failures_map_to_lookups() {
        let named = anyhow::Error::new(Throttled {
            retry_after: Some(Duration::from_secs(9)),
        })
        .context("cannot search SoundCloud uploads");
        assert_eq!(
            fault(&named),
            Fault {
                lookup: Lookup::Throttled {
                    retry_after: Some(Duration::from_secs(9))
                },
                passing: true
            }
        );
        let lookup = |text: &str| fault(&anyhow!(text.to_owned()));
        assert_eq!(
            lookup("search failed with status 429 Too Many Requests").lookup,
            Lookup::Throttled { retry_after: None }
        );
        assert_eq!(
            lookup("cannot reach search: error sending request").lookup,
            Lookup::Offline
        );
        assert_eq!(
            lookup(
                "search answered 403 with google's sorry page: youtube refuses requests from this network"
            ),
            Fault {
                lookup: Lookup::Failed,
                passing: false
            }
        );
        assert_eq!(
            lookup("search failed (500 Internal Server Error): oops"),
            Fault {
                lookup: Lookup::Failed,
                passing: true
            }
        );
        assert_eq!(
            fault(&anyhow!("missing field").context("cannot decode SoundCloud response")),
            Fault {
                lookup: Lookup::Failed,
                passing: false
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn no_try_follows_a_stop() {
        let stop = AtomicBool::new(false);
        let tries = std::sync::atomic::AtomicU32::new(0);
        // a lost connection is tried again, but Stop pressed during the first try ends it
        let answer: Result<(), Lookup> =
            MatchCatalog::ask(&Host::YouTubeMusic.pace(), Some(&stop), || async {
                tries.fetch_add(1, Ordering::Relaxed);
                stop.store(true, Ordering::Relaxed);
                Err(anyhow!("cannot reach search: error sending request"))
            })
            .await;
        assert_eq!(answer, Err(Lookup::Offline));
        assert_eq!(tries.load(Ordering::Relaxed), 1);
        // with Stop already pressed, nothing is tried
        let answer: Result<(), Lookup> =
            MatchCatalog::ask(&Host::YouTubeMusic.pace(), Some(&stop), || async {
                tries.fetch_add(1, Ordering::Relaxed);
                Ok(())
            })
            .await;
        assert_eq!(answer, Err(Lookup::Offline));
        assert_eq!(tries.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_passing_failure_is_tried_three_more_times_only_after_short_waits() {
        let offline = Fault {
            lookup: Lookup::Offline,
            passing: true,
        };
        let waits: Vec<_> = (0..4).map(|tries| retry_wait(offline, tries)).collect();
        assert_eq!(
            waits,
            [
                Some(Duration::from_secs(1)),
                Some(Duration::from_secs(2)),
                Some(Duration::from_secs(4)),
                None
            ]
        );
        let named = |seconds| Fault {
            lookup: Lookup::Throttled {
                retry_after: Some(Duration::from_secs(seconds)),
            },
            passing: true,
        };
        assert_eq!(retry_wait(named(5), 0), Some(Duration::from_secs(5)));
        assert_eq!(retry_wait(named(5), 3), None);
        // a longer wait is the job's to sit out, not the lookup's
        assert_eq!(retry_wait(named(6), 0), None);
        assert_eq!(retry_wait(named(30), 0), None);
        let lasting = Fault {
            lookup: Lookup::Failed,
            passing: false,
        };
        assert_eq!(retry_wait(lasting, 0), None);
    }
}
