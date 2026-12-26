//! The rules of a station, the radio a queue is topped up from so it never runs dry.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use music::features::{CollectionRadio, Radio};
use music::{MusicApi, RadioSeed, Track, TrackId};

/// How few tracks may be left to play before the next stretch of radio is asked for. Asking this
/// early keeps the wait for the station off the gap between two tracks.
pub const LOOKAHEAD: usize = 10;

/// How many continuations in a row may bring nothing the queue has not heard before the station
/// is dropped. An empty stretch lands with the queue still short, which asks for the next one
/// straight away, so a provider serving the same tracks over would otherwise never be let go of.
pub const DRY_LIMIT: u8 = 3;

/// How many times a stretch is asked for again while none of its tracks can be told song or
/// video, because the classification failed rather than found videos, before the station is
/// dropped as if it had run dry.
pub const UNANSWERED_LIMIT: u8 = 4;

/// How many times a radio's first page is asked about again while none of its tracks can be
/// told song or video, before the start counts it as dry and moves on. Fewer than a running
/// station gets, since the start replaces the queue once it lands, songs queued by hand
/// meanwhile included.
pub const START_UNANSWERED_LIMIT: u8 = 2;

/// How long a station waits before asking again for its first unanswered stretch. Each retry
/// after it waits twice as long, so an outage of the classification is never hammered.
pub const UNANSWERED_WAIT: Duration = Duration::from_secs(5);

/// How long autoplay may stay silent, once the queue has ended, while it finds out whether the
/// radio it fetched holds songs. Past it the queue ends as it would with nothing found.
pub const AUTOPLAY_WAIT: Duration = Duration::from_secs(5);

/// How many of a collection's songs seed one stretch of its blended radio.
const BLEND_WIDTH: usize = 3;

/// How many of a collection's songs a blended radio is seeded from before it ends.
const BLEND_SEEDS: usize = 24;

/// Where a station goes on from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Next {
    /// The continuation the provider handed out with the last stretch.
    Provider(String),
    /// A radio Musicat blends from a collection: every seed song, none of which is ever played as
    /// part of it, and the one the next stretch starts at.
    Blend { seeds: Arc<[String]>, at: usize },
}

impl Next {
    /// The provider's continuation, or `None` for a blended radio, which no provider continues.
    pub fn provider(&self) -> Option<&str> {
        match self {
            Self::Provider(token) => Some(token),
            Self::Blend { .. } => None,
        }
    }
}

/// How many stretches in a row have brought nothing new once one lands with `fresh` tracks the
/// queue had not heard, `dry` being the count before it.
pub fn dry_after(dry: u8, fresh: usize) -> u8 {
    match fresh {
        0 => dry.saturating_add(1),
        _ => 0,
    }
}

/// Whether a station that came back empty `dry` times in a row is dropped.
pub fn ran_dry(dry: u8) -> bool {
    dry >= DRY_LIMIT
}

/// How long to wait before asking again for a stretch that came back with nothing but tracks no
/// verdict could be found for, `before` being how many times in a row that already happened.
/// Such a stretch is neither fresh nor dry: the station keeps its place and the queue plays on.
/// `None` once [`UNANSWERED_LIMIT`] retries are spent, when the station is dropped.
pub fn unanswered_retry(before: u8) -> Option<Duration> {
    (before < UNANSWERED_LIMIT).then(|| UNANSWERED_WAIT * 2u32.pow(before.into()))
}

/// How long a starting radio waits before asking about its unanswered first page again, as
/// [`unanswered_retry`] does, `None` once [`START_UNANSWERED_LIMIT`] retries are spent.
pub fn start_unanswered_retry(before: u8) -> Option<Duration> {
    unanswered_retry(before).filter(|_| before < START_UNANSWERED_LIMIT)
}

/// Whether a queue with `ahead` tracks left to play is short enough to ask for more.
pub fn runs_low(ahead: usize) -> bool {
    ahead < LOOKAHEAD
}

/// Only classified catalogues opt into songs-only radio. A provider that has
/// no classification, a personal upload or a podcast keeps its old behavior.
pub fn automatic(track: &Track, include_videos: bool) -> bool {
    include_videos
        || !matches!(
            track.content_kind,
            music::ContentKind::Video | music::ContentKind::Unknown
        )
}

/// Filter before deduplicating so that a video cannot hide the matching song.
/// Returns unresolved candidates separately, in recommendation order.
pub fn recommendations(tracks: &mut Vec<Track>, include_videos: bool) -> Vec<Track> {
    if include_videos {
        return Vec::new();
    }
    let mut unknown = Vec::new();
    let mut seen = HashSet::new();
    tracks.retain(|track| {
        if track.content_kind == music::ContentKind::Unknown && track.playable {
            unknown.push(track.clone());
        }
        automatic(track, false)
            && (track.content_kind == music::ContentKind::Unspecified
                || track.id.as_ref().is_none_or(|id| seen.insert(id.clone())))
    });
    unknown.retain(|track| track.id.as_ref().is_some_and(|id| seen.insert(id.clone())));
    unknown
}

/// Keeps the playable tracks that are not among `heard`, the ids a queue already holds.
pub fn unheard(tracks: &mut Vec<Track>, heard: &HashSet<TrackId>) {
    tracks
        .retain(|track| track.playable && track.id.as_ref().is_some_and(|id| !heard.contains(id)));
}

/// The radio of the `seed` collection `id`, from its start or from the continuation `from`.
///
/// A provider that builds such a radio itself (`native`, when its seeds name `seed`) is asked
/// first. Any other, or one that fails or answers with nothing, gets a blend of the track radios
/// of a few of the collection's songs picked at random. It opens with the first of them alone,
/// the way a song's radio opens with the song, so playback starts as soon as the collection is
/// read and the radio follows. Each later stretch blends a few more of them until the seeds run
/// out, and none of the seeds is dealt out again.
pub async fn collection_radio(
    client: &dyn MusicApi,
    radio: &dyn Radio,
    native: Option<&dyn CollectionRadio>,
    seed: RadioSeed,
    id: &str,
    from: Option<&Next>,
) -> Result<(Vec<Track>, Option<Next>)> {
    match from {
        Some(Next::Blend { seeds, at }) => return blend(radio, seeds.clone(), *at).await,
        Some(Next::Provider(token)) => {
            let (tracks, next) = native
                .context("the provider builds no radio from a collection")?
                .collection_radio(seed, id, Some(token))
                .await?;
            return Ok((tracks, next.map(Next::Provider)));
        }
        None => {}
    }
    if let Some(native) = native.filter(|native| native.seeds().contains(&seed)) {
        match native.collection_radio(seed, id, None).await {
            Ok((tracks, next)) if !tracks.is_empty() => {
                return Ok((tracks, next.map(Next::Provider)));
            }
            Ok(_) => log::warn!("station: the requested radio came back empty, blending"),
            Err(error) => log::warn!(
                "station: no radio, blending: {}",
                music::trouble::log_category(&error)
            ),
        }
    }
    let songs = match seed {
        RadioSeed::Album => client.album_tracks(id).await?,
        RadioSeed::Playlist => client.playlist_tracks(id).await?,
        RadioSeed::Artist => client.artist_tracks(id).await?,
    };
    let mut songs = distinct_seeds(songs);
    fastrand::shuffle(&mut songs);
    songs.truncate(BLEND_SEEDS);
    let seeds: Arc<[String]> = songs
        .iter()
        .filter_map(|song| radio_id(song.id.as_ref()?))
        .collect();
    let opener = songs
        .into_iter()
        .next()
        .context("the collection has no song to seed a radio")?;
    Ok((vec![opener], Some(Next::Blend { seeds, at: 0 })))
}

/// The radio of `songs`, for a collection no provider knows by an id, from its start or from the
/// continuation `from`. It is blended from the track radios of a few of them picked at random,
/// none of which it deals out. Songs no radio can be seeded with, such as files, seed nothing, and
/// a collection of only those gets an empty radio.
pub async fn songs_radio(
    radio: &dyn Radio,
    songs: &[Track],
    from: Option<&Next>,
) -> Result<(Vec<Track>, Option<Next>)> {
    match from {
        Some(Next::Blend { seeds, at }) => blend(radio, seeds.clone(), *at).await,
        Some(Next::Provider(_)) => anyhow::bail!("no provider continues a blended radio"),
        None => {
            let mut seen = HashSet::new();
            let seeds = songs
                .iter()
                .filter(|song| song.playable)
                .filter_map(|song| radio_id(song.id.as_ref()?))
                .filter(|seed| seen.insert(seed.clone()));
            // the ones chosen come in the collection's order, which would always open the radio
            // with its first songs
            let mut seeds = fastrand::choose_multiple(seeds, BLEND_SEEDS);
            fastrand::shuffle(&mut seeds);
            blend(radio, seeds.into(), 0).await
        }
    }
}

/// A station a queue is following: the collection its tracks are tagged with, where its next
/// stretch goes on from, and how many stretches in a row brought nothing new.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Station<O> {
    pub origin: O,
    next: Next,
    dry: u8,
}

impl<O> Station<O> {
    /// The station of `origin`, which goes on from `next`.
    pub fn of(origin: O, next: Next) -> Self {
        Self {
            origin,
            next,
            dry: 0,
        }
    }

    /// Where the next stretch goes on from.
    pub fn next(&self) -> &Next {
        &self.next
    }

    /// The station after a stretch landed with `fresh` tracks the queue had not heard and the
    /// continuation `next`. It is gone when the provider has no more of it, or when it came back
    /// empty [`DRY_LIMIT`] times in a row.
    pub fn landed(self, fresh: usize, next: Option<Next>) -> Option<Self> {
        let dry = dry_after(self.dry, fresh);
        next.filter(|_| !ran_dry(dry)).map(|next| Self {
            origin: self.origin,
            next,
            dry,
        })
    }
}

/// What an ended queue (`track.is_none()`) is waiting on before it can either play on or finish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waiting {
    /// An explicit collection or radio start (`start_classification` or `sought && fetch`).
    ExplicitStart,
    /// A station page fetch (`topping`).
    StationFetch,
    /// Pending track classification for a station page (`classification`).
    StationClassification,
    /// A backoff timer before retrying an unanswered station stretch (`station_wait`).
    StationRetry,
}

/// Whether anything playable is queued ahead, and whether it is a chosen/station song or only a
/// radio suggestion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ahead {
    /// No playable track is ahead.
    None,
    /// A playable queued or station track is ahead.
    Chosen,
    /// Only playable radio suggestions are ahead.
    Suggested,
}

/// Inputs to [`settle_ended_queue`], the single rule deciding what happens when nothing is playing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndedQueue {
    /// What playable track, if any, is ahead in the queue.
    pub ahead: Ahead,
    /// Whether an explicit collection or radio start is in flight.
    pub explicit_start: bool,
    /// Whether a station page fetch (`topping`) is in flight.
    pub station_fetch: bool,
    /// Whether a station page classification (`classification`) is in flight.
    pub station_classification: bool,
    /// Whether a station retry timer (`station_wait`) is armed.
    pub station_retry: bool,
    /// Whether the listener's intent is to play (`true`) or stay paused (`false`).
    pub playing: bool,
    /// Whether repeat is off (`true`) or repeating (`false`).
    pub repeat_off: bool,
    /// Whether the ended track may be handed to `advance` (repeat-all rewind or radio autoplay).
    /// `false` when settling Clear or yielding an autoplay lookup so neither starts autoplay.
    pub may_advance: bool,
    /// Whether radio autoplay is enabled.
    pub radio: bool,
}

/// What playback should do for an ended queue (`track.is_none()`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndedAction {
    /// Keep waiting; `Waiting` names the active work whose completion or cancellation will call
    /// [`settle_ended_queue`] again.
    Wait(Waiting),
    /// Move on to the next playable queued track, preserving a pause asked for in the gap.
    FollowQueue,
    /// Hand the ended track back through `advance` (repeat-all rewind or radio autoplay).
    Stranded,
    /// Finish the queue now so Play can restart it.
    Finish,
}

impl EndedQueue {
    /// The station work currently in flight, if any.
    fn station_waiting(&self) -> Option<Waiting> {
        if self.station_fetch {
            Some(Waiting::StationFetch)
        } else if self.station_classification {
            Some(Waiting::StationClassification)
        } else if self.station_retry {
            Some(Waiting::StationRetry)
        } else {
            None
        }
    }
}

/// Decides how an ended queue (`track.is_none()`) settles once any station or lookup callback
/// finishes or is cancelled.
pub fn settle_ended_queue(state: EndedQueue) -> EndedAction {
    if state.explicit_start {
        return EndedAction::Wait(Waiting::ExplicitStart);
    }
    match state.ahead {
        Ahead::Chosen => EndedAction::FollowQueue,
        Ahead::Suggested => match state.station_waiting() {
            Some(waiting) => EndedAction::Wait(waiting),
            None => EndedAction::FollowQueue,
        },
        Ahead::None => match state.station_waiting() {
            Some(waiting) => EndedAction::Wait(waiting),
            None if state.playing && state.may_advance && (state.radio || !state.repeat_off) => {
                EndedAction::Stranded
            }
            None => EndedAction::Finish,
        },
    }
}

/// One stretch of a blended radio: the track radios of the [`BLEND_WIDTH`] seeds from `at`, asked
/// for at once and dealt out in turn, with every seed left out. A seed whose radio fails is
/// skipped, and the stretch fails only when every one of them did. It ends the radio once no
/// seed is left after it.
async fn blend(
    radio: &dyn Radio,
    seeds: Arc<[String]>,
    at: usize,
) -> Result<(Vec<Track>, Option<Next>)> {
    let round = seeds
        .get(at..(at + BLEND_WIDTH).min(seeds.len()))
        .unwrap_or_default();
    let radios = futures::future::join_all(
        round
            .iter()
            .map(|seed| async move { radio.track_radio(seed, None).await }),
    )
    .await;
    let mut failure = None;
    let mut lanes = Vec::new();
    for (seed, radio) in round.iter().zip(radios) {
        match radio {
            Ok((mut tracks, _)) => {
                tracks.retain(|track| !seeded(track, &seeds));
                lanes.push(tracks);
            }
            Err(error) => {
                log::warn!("station: no radio of {seed} to blend: {error:#}");
                failure.get_or_insert(error);
            }
        }
    }
    if let (true, Some(error)) = (lanes.is_empty(), failure) {
        return Err(error);
    }
    let after = at + round.len();
    let next = (after < seeds.len()).then(|| Next::Blend {
        seeds: seeds.clone(),
        at: after,
    });
    Ok((deal(lanes), next))
}

/// Keep each recording's first playable row before sampling the collection.
fn distinct_seeds(songs: Vec<Track>) -> Vec<Track> {
    let mut seen = HashSet::new();
    songs
        .into_iter()
        .filter(|song| song.playable)
        .filter(|song| {
            song.id
                .as_ref()
                .and_then(radio_id)
                .is_some_and(|key| seen.insert(key))
        })
        .collect()
}

/// Whether `track` is one of the collection's songs the radio grew from.
fn seeded(track: &Track, seeds: &[String]) -> bool {
    track
        .id
        .as_ref()
        .and_then(radio_id)
        .is_some_and(|id| seeds.contains(&id))
}

/// The Musicat radio route also accepts fully qualified guest track ids.
fn radio_id(id: &TrackId) -> Option<String> {
    match id.service() {
        Some(music::SOUNDCLOUD) => Some(id.membership_key().to_string()),
        _ => id.provider().map(str::to_owned),
    }
}

/// Deals the tracks of `lanes` out in turn, first of each, then second of each, leaving out any
/// track an earlier lane already dealt.
fn deal(lanes: Vec<Vec<Track>>) -> Vec<Track> {
    let mut seen = HashSet::new();
    let mut lanes = lanes.into_iter().map(Vec::into_iter).collect::<Vec<_>>();
    let mut dealt = Vec::new();
    loop {
        let mut any = false;
        for lane in &mut lanes {
            let Some(track) = lane.next() else {
                continue;
            };
            any = true;
            if track
                .id
                .as_ref()
                .is_none_or(|id| seen.insert(id.membership_key().into_owned()))
            {
                dealt.push(track);
            }
        }
        if !any {
            return dealt;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use music::ContentKind::*;

    #[test]
    fn radio_filters_legacy_soundcloud_seeds_by_recording() {
        let seed = TrackId::outside(music::SOUNDCLOUD, "soundcloud:tracks:42");
        let related = Track {
            id: Some(TrackId::outside(music::SOUNDCLOUD, "42")),
            ..Default::default()
        };
        assert!(seeded(&related, &[radio_id(&seed).unwrap()]));
        assert_eq!(
            music::ItemId::of_track(&seed),
            music::ItemId::of_track(related.id.as_ref().unwrap())
        );
        let legacy = Track {
            id: Some(seed.clone()),
            playable: true,
            ..Default::default()
        };
        let seeds = distinct_seeds(vec![
            legacy,
            Track {
                playable: true,
                ..related
            },
        ]);
        assert_eq!(seeds.len(), 1);
        assert_eq!(seeds[0].id.as_ref(), Some(&seed));
    }

    /// A radio that answers every seed with the seed and one song like it, and notes the seeds
    /// it was asked for.
    #[derive(Default)]
    struct Echo(std::sync::Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl Radio for Echo {
        async fn track_radio(
            &self,
            track_id: &str,
            _: Option<&str>,
        ) -> Result<(Vec<Track>, Option<String>)> {
            self.0.lock().unwrap().push(track_id.to_owned());
            let like = TrackId::Provider(format!("like-{track_id}"));
            let tracks = [TrackId::from(track_id), like].map(|id| Track {
                id: Some(id),
                playable: true,
                ..Default::default()
            });
            Ok((tracks.into(), None))
        }
    }

    #[tokio::test]
    async fn a_radio_of_songs_blends_a_few_of_them_and_deals_none_out() {
        let mut songs: Vec<Track> = (0..40)
            .map(|index| Track {
                id: Some(TrackId::Provider(format!("song-{index}"))),
                playable: index != 0,
                ..Default::default()
            })
            .collect();
        songs.push(Track {
            id: Some(TrackId::Local("/music/file.flac".into())),
            playable: true,
            ..Default::default()
        });
        let own: HashSet<TrackId> = songs.iter().filter_map(|song| song.id.clone()).collect();
        let radio = Echo::default();

        let (tracks, next) = songs_radio(&radio, &songs, None).await.unwrap();
        assert_eq!(tracks.len(), BLEND_WIDTH);
        assert!(
            tracks
                .iter()
                .all(|track| !own.contains(track.id.as_ref().unwrap()))
        );
        let Some(Next::Blend { seeds, at }) = &next else {
            panic!("a blended radio goes on from its seeds");
        };
        assert_eq!((seeds.len(), *at), (BLEND_SEEDS, BLEND_WIDTH));
        // neither the song that cannot play nor the file seeds a radio
        assert!(seeds.iter().all(|seed| seed != "song-0"));
        assert!(
            seeds
                .iter()
                .all(|seed| own.contains(&TrackId::Provider(seed.clone())))
        );

        let (more, _) = songs_radio(&radio, &songs, next.as_ref()).await.unwrap();
        assert_eq!(more.len(), BLEND_WIDTH);
        assert_eq!(*radio.0.lock().unwrap(), seeds[..2 * BLEND_WIDTH]);

        let provider = Next::Provider("token".to_owned());
        assert!(songs_radio(&radio, &songs, Some(&provider)).await.is_err());
        assert_eq!(
            songs_radio(&radio, &[], None).await.unwrap(),
            (vec![], None)
        );
    }

    #[test]
    fn unanswered_stretches_back_off_then_drop_the_station() {
        let waits: Vec<_> = (0..=UNANSWERED_LIMIT).map(unanswered_retry).collect();
        assert_eq!(
            waits,
            [5, 10, 20, 40]
                .map(|secs| Some(Duration::from_secs(secs)))
                .into_iter()
                .chain([None])
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn an_unanswered_radio_start_gives_up_sooner_than_a_station() {
        let waits: Vec<_> = (0..=START_UNANSWERED_LIMIT)
            .map(start_unanswered_retry)
            .collect();
        assert_eq!(
            waits,
            [
                Some(Duration::from_secs(5)),
                Some(Duration::from_secs(10)),
                None
            ]
        );
    }

    #[test]
    fn automatic_recommendations_prefer_confirmed_audio_before_deduplication() {
        let row = |id: &str, content_kind| Track {
            id: Some(TrackId::from(id)),
            content_kind,
            playable: true,
            ..Default::default()
        };
        let mut rows = vec![
            row("a", Video),
            row("b", Unknown),
            row("c", Unspecified),
            row("d", Unknown),
            row("a", Song),
            row("b", Song),
            row("e", Video),
        ];
        let all = rows.clone();
        assert!(recommendations(&mut rows, true).is_empty());
        assert_eq!(rows, all);
        assert_eq!(recommendations(&mut rows, false), [row("d", Unknown)]);
        assert_eq!(
            rows,
            [row("c", Unspecified), row("a", Song), row("b", Song)]
        );
    }

    #[test]
    fn ended_queue_decision_never_waits_without_work_or_strands_playback() {
        let bools = [false, true];
        for ahead in [Ahead::None, Ahead::Chosen, Ahead::Suggested] {
            for explicit_start in bools {
                for station_fetch in bools {
                    for station_classification in bools {
                        for station_retry in bools {
                            for playing in bools {
                                for repeat_off in bools {
                                    for may_advance in bools {
                                        for radio in bools {
                                            let state = EndedQueue {
                                                ahead,
                                                explicit_start,
                                                station_fetch,
                                                station_classification,
                                                station_retry,
                                                playing,
                                                repeat_off,
                                                may_advance,
                                                radio,
                                            };
                                            let action = settle_ended_queue(state);
                                            let any_pending = explicit_start
                                                || station_fetch
                                                || station_classification
                                                || station_retry;
                                            // (a) Wait always names active work that will re-enter.
                                            match action {
                                                EndedAction::Wait(Waiting::ExplicitStart) => {
                                                    assert!(explicit_start);
                                                }
                                                EndedAction::Wait(Waiting::StationFetch) => {
                                                    assert!(station_fetch);
                                                }
                                                EndedAction::Wait(
                                                    Waiting::StationClassification,
                                                ) => {
                                                    assert!(station_classification);
                                                }
                                                EndedAction::Wait(Waiting::StationRetry) => {
                                                    assert!(station_retry);
                                                }
                                                EndedAction::FollowQueue => {
                                                    assert!(!explicit_start);
                                                    assert_ne!(ahead, Ahead::None);
                                                }
                                                EndedAction::Stranded => {
                                                    assert!(!any_pending);
                                                    assert_eq!(ahead, Ahead::None);
                                                    assert!(playing && may_advance);
                                                    assert!(radio || !repeat_off);
                                                }
                                                EndedAction::Finish => {
                                                    assert!(!any_pending);
                                                    assert_eq!(ahead, Ahead::None);
                                                    assert!(
                                                        !playing
                                                            || !may_advance
                                                            || (!radio && repeat_off)
                                                    );
                                                }
                                            }
                                            // (b) With nothing pending, playback never stays idle.
                                            if !any_pending {
                                                assert!(!matches!(action, EndedAction::Wait(_)));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // F1: a dry refill settling with a playable album queued follows it regardless of station.
        assert_eq!(
            settle_ended_queue(EndedQueue {
                ahead: Ahead::Chosen,
                explicit_start: false,
                station_fetch: false,
                station_classification: false,
                station_retry: false,
                playing: true,
                repeat_off: true,
                may_advance: true,
                radio: false,
            }),
            EndedAction::FollowQueue
        );
        // F2: Clear on an ended queue never routes into autoplay.
        assert_eq!(
            settle_ended_queue(EndedQueue {
                ahead: Ahead::None,
                explicit_start: false,
                station_fetch: false,
                station_classification: false,
                station_retry: false,
                playing: true,
                repeat_off: true,
                may_advance: false,
                radio: true,
            }),
            EndedAction::Finish
        );
    }
}
