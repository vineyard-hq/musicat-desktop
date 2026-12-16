//! Asking every lyrics source at once and putting what comes back in order.

use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use lyrics::romanize::{Romanizer, Scripts};
use music::lyrics_wire::{ONLINE, Request, Revision};
use music::{LyricsHit, LyricsProvider, LyricsQuery, TrackKey};
use tokio::task::JoinSet;

/// Hits sent to a lookup, with the provider that has now answered. Hits held from an earlier
/// lookup come with no provider.
pub type Reply = (Option<&'static str>, Vec<LyricsHit>);

/// How long one source may take to search before the lookup counts it as failed. A failed
/// source is not a reply, so its silence is never kept as a track with no lyrics.
const SOURCE_TIME_LIMIT: Duration = Duration::from_secs(10);

/// Cold lookup budget for word timing before showing an available fallback. Cached,
/// local and excellent results can appear immediately.
pub const PATIENCE: Duration = Duration::from_millis(1_300);

/// Where `source` stands in the user's priority. Sources missing from it come last.
pub fn rank_in(priority: &[String], source: &str) -> usize {
    priority
        .iter()
        .position(|name| name == source)
        .unwrap_or(priority.len())
}

/// Ranks matching sheets, with romanization in every supported script.
pub fn ordered(
    query: &LyricsQuery,
    hits: Vec<LyricsHit>,
    priority: &[String],
    worded_first: bool,
) -> Vec<LyricsHit> {
    ordered_with_romanizer(
        query,
        hits,
        priority,
        worded_first,
        &mut Romanizer::new(Scripts::ALL),
    )
}

/// Ranks matching sheets by source priority, then romanizes the sheets that survive.
pub fn ordered_with_romanizer(
    query: &LyricsQuery,
    hits: Vec<LyricsHit>,
    priority: &[String],
    worded_first: bool,
    romanizer: &mut Romanizer,
) -> Vec<LyricsHit> {
    let mut ranked = lyrics::rank_with_priority(query, hits, priority, worded_first);
    // Keep native timing intact. Reshaping can interpolate words from an unrelated guide.
    romanizer.hits(&mut ranked);
    ranked
}

/// Whether a source still to answer could take the place of `shown`, the hit on display. The
/// best kind of lyrics can only lose to a source ranked higher, anything else to whichever
/// source answers next.
pub fn awaits_better(
    query: &LyricsQuery,
    shown: &LyricsHit,
    pending: &[&str],
    priority: &[String],
    worded_first: bool,
) -> bool {
    let place = match lyrics::best_hit(query, shown, worded_first) {
        true => rank_in(priority, shown.source),
        false => usize::MAX,
    };
    pending.iter().any(|name| rank_in(priority, name) < place)
}

/// The sources that alone answer for `track`, by name, or `None` when every source may be
/// asked about it. It reads every source the app has, enabled or not, so switching such a
/// source off leaves its tracks with no lyrics rather than sending them to the others.
pub fn sole(
    providers: &[Arc<dyn LyricsProvider>],
    track: Option<&TrackKey>,
) -> Option<Vec<&'static str>> {
    let track = track?;
    let names: Vec<&'static str> = providers
        .iter()
        .filter(|provider| provider.sole(track))
        .map(|provider| provider.name())
        .collect();
    (!names.is_empty()).then_some(names)
}

/// `items` without whatever `only` leaves out, where `name` says which source an item is or
/// comes from. With no `only` every item stays.
pub fn allowed<T>(
    items: Vec<T>,
    only: Option<&[&'static str]>,
    name: impl Fn(&T) -> &str,
) -> Vec<T> {
    match only {
        Some(only) => items
            .into_iter()
            .filter(|item| only.contains(&name(item)))
            .collect(),
        None => items,
    }
}

/// What the providers asked in one lookup said, beyond their hits: the ones that replied, and
/// the ones still looking for the track's lyrics. A provider in neither failed, and its silence
/// is not a reply. `stale` says Musicat Online completed, every core source included, from a
/// saved answer it wants asked again. It is never set for a partial or failed lookup, which
/// stays retryable on its own. `revision` is the reusable representation of a complete, fresh
/// Musicat Online answer for the queried recording, and is never set otherwise.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Gathered {
    pub answered: Vec<&'static str>,
    pub pending: Vec<&'static str>,
    pub stale: bool,
    pub revision: Option<Revision>,
}

/// Asks every provider at once and sends each one's name and hits for the queried track as
/// they arrive. A provider that fails, runs past [`SOURCE_TIME_LIMIT`] or is still looking
/// sends its name with no hits, so the receiver knows it is done.
pub async fn gather(
    providers: Vec<Arc<dyn LyricsProvider>>,
    query: LyricsQuery,
    sender: tokio::sync::mpsc::UnboundedSender<Reply>,
) -> anyhow::Result<Gathered> {
    gather_with_revision(providers, query, sender, None).await
}

/// [`gather`], with `prior`, a revision held from an earlier complete Musicat Online answer,
/// offered to Musicat Online alone so it can check it rather than fetch it again. A revision
/// made for another recording is never offered or returned.
pub async fn gather_with_revision(
    providers: Vec<Arc<dyn LyricsProvider>>,
    query: LyricsQuery,
    sender: tokio::sync::mpsc::UnboundedSender<Reply>,
    prior: Option<Revision>,
) -> anyhow::Result<Gathered> {
    // A skip or permission change may drop the consumer before tokio starts this lookup.
    if sender.is_closed() {
        return Ok(Gathered::default());
    }
    let request = Request::from(&query);
    let prior = prior.filter(|prior| prior.matches(&request));
    let mut tasks = JoinSet::new();
    let (replies, mut sources) = tokio::sync::mpsc::unbounded_channel();
    for provider in providers {
        let query = query.clone();
        let updates = replies.clone();
        let online = provider.name() == ONLINE;
        let prior = prior.clone().filter(|_| online);
        tasks.spawn(async move {
            let name = provider.name();
            let mut pending = false;
            let mut stale = false;
            let mut revision = None;
            // A failed conditional GET must leave time for the full discovery POST.
            let limit = match prior.is_some() {
                true => SOURCE_TIME_LIMIT + music::lyrics_wire::CHECK_TIME,
                false => SOURCE_TIME_LIMIT,
            };
            let found = tokio::time::timeout(limit, provider.revalidate(&query, updates, prior))
                .await
                .unwrap_or_else(|_| Err(anyhow!("timed out after {limit:?}")))
                .inspect_err(|error| {
                    pending = error.downcast_ref::<music::LyricsPending>().is_some();
                    match pending {
                        true => log::debug!("lyrics: {name} is still looking"),
                        false => log::warn!("lyrics: {name} did not answer: {error:#}"),
                    }
                })
                .ok()
                .map(|(streamed, revised)| {
                    stale = streamed.stale;
                    revision = revised.filter(|_| online);
                    let mut found = streamed.hits;
                    // Hits for another track are dropped here, before the lookup holds and
                    // copies them.
                    found.retain(|hit| lyrics::matched(&query, hit));
                    log::debug!(
                        "lyrics: {name} returned {} matching answer(s) for {}",
                        found.len(),
                        query.title
                    );
                    found
                });
            (name, found, pending, stale, revision)
        });
    }
    drop(replies);
    let mut gathered = Gathered::default();
    let mut online_stale = false;
    let mut revision = None;
    while !tasks.is_empty() || !sources.is_empty() {
        tokio::select! {
            // Dropping the foreground lookup (including on a provider change) must also
            // stop its network requests. Dropping this JoinSet aborts the remaining tasks.
            _ = sender.closed() => {
                revision = None;
                break;
            }
            // A stream can deliver several source batches before finishing. An upstream that
            // returned nothing still answered, while a missing batch must remain retryable.
            Some((name, mut hits)) = sources.recv() => {
                hits.retain(|hit| lyrics::matched(&query, hit));
                gathered.answered.push(name);
                sender.send((Some(name), hits)).ok();
            }
            found = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Ok((name, found, pending, stale, revised))) = found {
                    online_stale |= stale && name == ONLINE;
                    if revised.is_some() {
                        revision = revised;
                    }
                    match (&found, pending) {
                        (Some(_), _) => gathered.answered.push(name),
                        (None, true) => gathered.pending.push(name),
                        (None, false) => {}
                    }
                    sender.send((Some(name), found.unwrap_or_default())).ok();
                }
            }
        }
    }
    // The transport finishing does not mean that every remote source replied.
    if !music::lyrics_wire::SOURCES
        .iter()
        .all(|s| gathered.answered.contains(s))
    {
        gathered
            .answered
            .retain(|s| *s != music::lyrics_wire::ONLINE);
    }
    let online = gathered.answered.contains(&ONLINE);
    gathered.stale = online_stale && online;
    // Only a whole fresh answer for this recording can be checked again later.
    gathered.revision =
        revision.filter(|revision| online && !online_stale && revision.matches(&request));
    Ok(gathered)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use music::Lyrics;

    use super::*;

    /// What a counted source answers with.
    #[derive(Clone, Copy)]
    enum Answer {
        Sheet,
        Nothing,
        Error,
        Pending,
    }

    /// A source that counts how often it is asked. One made with `owning` says it alone answers
    /// for the tracks of that provider, the way Musicat's source does.
    struct Counted {
        name: &'static str,
        owns: Option<&'static str>,
        answer: Answer,
        calls: AtomicUsize,
    }

    impl Counted {
        fn outside(name: &'static str) -> Arc<Self> {
            Arc::new(Self {
                name,
                owns: None,
                answer: Answer::Sheet,
                calls: AtomicUsize::new(0),
            })
        }

        fn owning(name: &'static str, provider: &'static str, answer: Answer) -> Arc<Self> {
            Arc::new(Self {
                name,
                owns: Some(provider),
                answer,
                calls: AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl LyricsProvider for Counted {
        fn name(&self) -> &'static str {
            self.name
        }

        async fn search(&self, query: &LyricsQuery) -> anyhow::Result<Vec<LyricsHit>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.answer {
                Answer::Sheet => Ok(vec![LyricsHit {
                    source: self.name,
                    lyrics: Lyrics::Plain {
                        text: "one\ntwo".to_owned(),
                        romanized: None,
                    },
                    title: query.title.clone(),
                    artist: query.artist.clone(),
                    ..LyricsHit::default()
                }]),
                Answer::Nothing => Ok(Vec::new()),
                Answer::Error => anyhow::bail!("the source is down"),
                Answer::Pending => {
                    Err(anyhow::Error::new(music::LyricsPending)
                        .context("musicat is still looking"))
                }
            }
        }

        fn sole(&self, track: &TrackKey) -> bool {
            self.owns == Some(track.provider)
        }
    }

    fn query(provider: &'static str) -> LyricsQuery {
        LyricsQuery {
            title: "Song".to_owned(),
            artist: "Singer".to_owned(),
            track: Some(TrackKey {
                provider,
                kind: provider,
                id: "1".to_owned(),
            }),
            ..LyricsQuery::default()
        }
    }

    /// Runs one lookup the way the app does: the enabled sources, cut down to the ones that
    /// may be asked about the track, all asked at once. Returns the sources that sent hits.
    fn look_up(
        every: &[Arc<dyn LyricsProvider>],
        enabled: Vec<Arc<dyn LyricsProvider>>,
        query: LyricsQuery,
    ) -> Vec<&'static str> {
        let only = sole(every, query.track.as_ref());
        let asked = allowed(enabled, only.as_deref(), |provider| provider.name());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a runtime");
        runtime.block_on(async {
            let (sender, mut incoming) = tokio::sync::mpsc::unbounded_channel();
            gather(asked, query, sender).await.expect("the lookup");
            let mut sent = Vec::new();
            while let Ok((_, hits)) = incoming.try_recv() {
                sent.extend(hits.into_iter().map(|hit| hit.source));
            }
            sent
        })
    }

    #[test]
    fn a_track_with_a_sole_source_never_reaches_the_outside_sources() {
        for answer in [Answer::Sheet, Answer::Nothing, Answer::Error] {
            let own = Counted::owning("Musicat", "musicat", answer);
            let outside = [Counted::outside("LrcLib"), Counted::outside("Kugou")];
            let every: Vec<Arc<dyn LyricsProvider>> =
                vec![own.clone(), outside[0].clone(), outside[1].clone()];
            let sent = look_up(&every, every.clone(), query("musicat"));
            assert_eq!(own.calls(), 1);
            assert_eq!(outside[0].calls() + outside[1].calls(), 0);
            assert!(sent.iter().all(|source| *source == "Musicat"));
        }
    }

    #[test]
    fn a_sole_source_that_is_switched_off_sends_the_track_nowhere() {
        let own = Counted::owning("Musicat", "musicat", Answer::Sheet);
        let outside = Counted::outside("LrcLib");
        let every: Vec<Arc<dyn LyricsProvider>> = vec![own.clone(), outside.clone()];
        let sent = look_up(&every, vec![outside.clone()], query("musicat"));
        assert_eq!(own.calls() + outside.calls(), 0);
        assert!(sent.is_empty());
    }

    #[test]
    fn a_track_of_another_provider_is_asked_about_everywhere() {
        let own = Counted::owning("Musicat", "musicat", Answer::Sheet);
        let outside = Counted::outside("LrcLib");
        let every: Vec<Arc<dyn LyricsProvider>> = vec![own.clone(), outside.clone()];
        let sent = look_up(&every, every.clone(), query("jellyfin"));
        assert_eq!((own.calls(), outside.calls()), (1, 1));
        assert_eq!(sent.len(), 2);
        let untracked = LyricsQuery {
            track: None,
            ..query("jellyfin")
        };
        look_up(&every, every.clone(), untracked);
        assert_eq!((own.calls(), outside.calls()), (2, 2));
    }

    #[test]
    fn stored_sheets_of_other_sources_are_left_out_for_a_sole_source() {
        let own = Counted::owning("Musicat", "musicat", Answer::Sheet);
        let every: Vec<Arc<dyn LyricsProvider>> = vec![own, Counted::outside("LrcLib")];
        let enabled = vec!["LrcLib".to_owned(), "Musicat".to_owned()];
        let key = query("musicat").track;
        let only = sole(&every, key.as_ref());
        let shown = allowed(enabled.clone(), only.as_deref(), |name| name.as_str());
        assert_eq!(shown, ["Musicat"]);
        let key = query("jellyfin").track;
        let only = sole(&every, key.as_ref());
        assert_eq!(
            allowed(enabled.clone(), only.as_deref(), |name| name.as_str()),
            enabled
        );
    }

    #[test]
    fn a_source_still_looking_is_told_apart_from_one_that_failed_or_found_nothing() {
        let looking = Counted::owning("Musicat", "musicat", Answer::Pending);
        let down = Counted::owning("Down", "musicat", Answer::Error);
        let empty = Counted::owning("Empty", "musicat", Answer::Nothing);
        let found = Counted::owning("Found", "musicat", Answer::Sheet);
        let asked: Vec<Arc<dyn LyricsProvider>> = vec![looking, down, empty, found];
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a runtime");
        let (gathered, sent) = runtime.block_on(async {
            let (sender, mut incoming) = tokio::sync::mpsc::unbounded_channel();
            let gathered = gather(asked, query("musicat"), sender)
                .await
                .expect("the lookup");
            let mut sent = Vec::new();
            while let Ok((from, hits)) = incoming.try_recv() {
                sent.push((from, hits.len()));
            }
            (gathered, sent)
        });
        assert_eq!(gathered.pending, ["Musicat"]);
        let mut answered = gathered.answered.clone();
        answered.sort();
        assert_eq!(answered, ["Empty", "Found"]);
        // every source still reports that it is done, the ones without hits with none
        assert_eq!(sent.len(), 4);
        assert!(sent.contains(&(Some("Musicat"), 0)) && sent.contains(&(Some("Down"), 0)));
    }

    #[tokio::test]
    async fn a_cancelled_lookahead_never_starts_a_provider() {
        let online = Counted::outside(music::lyrics_wire::ONLINE);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(rx);
        gather(vec![online.clone()], query("local"), tx)
            .await
            .unwrap();
        assert_eq!(online.calls(), 0);
    }

    /// A failed stream must preserve completed batches and leave missing sources retryable.
    struct Interrupted {
        wait_for_cancellation: bool,
    }

    #[async_trait]
    impl LyricsProvider for Interrupted {
        fn name(&self) -> &'static str {
            music::lyrics_wire::ONLINE
        }
        async fn search(&self, _: &LyricsQuery) -> anyhow::Result<Vec<LyricsHit>> {
            unreachable!()
        }
        async fn search_stream(
            &self,
            query: &LyricsQuery,
            replies: tokio::sync::mpsc::UnboundedSender<(&'static str, Vec<LyricsHit>)>,
        ) -> anyhow::Result<music::Streamed> {
            let good = lyrics::catalog::hit("Kugou", query, lyrics::plain("test"));
            let mut wrong = good.clone();
            wrong.title = "Another".to_owned();
            replies.send(("Kugou", vec![good, wrong])).unwrap();
            if self.wait_for_cancellation {
                return std::future::pending().await;
            }
            replies.send(("NetEase", vec![])).unwrap();
            anyhow::bail!("disconnected")
        }
    }

    #[tokio::test]
    async fn an_interrupted_stream_keeps_only_completed_answers_for_the_recording() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let provider = Interrupted {
            wait_for_cancellation: false,
        };
        let result = gather(vec![Arc::new(provider)], query("youtube"), tx)
            .await
            .unwrap();
        assert_eq!(result.answered, ["Kugou", "NetEase"]);
        assert!(!result.stale);
        let mut hits = vec![];
        while let Some((_, batch)) = rx.recv().await {
            hits.extend(batch);
        }
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Song");
    }

    #[tokio::test]
    async fn dropping_the_lookup_after_a_batch_stops_the_stream() {
        let provider = Arc::new(Interrupted {
            wait_for_cancellation: true,
        });
        let running = Arc::downgrade(&provider);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let lookup = tokio::spawn(gather(vec![provider], query("local"), tx));
        assert_eq!(rx.recv().await.unwrap().0, Some("Kugou"));
        drop(rx);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            lookup.await.unwrap().unwrap();
            while running.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the provider must stop before its own timeout");
    }

    /// A stream that ends with `stale` after replies from `sources`, under the name `name`.
    struct Ended {
        name: &'static str,
        sources: &'static [&'static str],
    }

    #[async_trait]
    impl LyricsProvider for Ended {
        fn name(&self) -> &'static str {
            self.name
        }
        async fn search(&self, _: &LyricsQuery) -> anyhow::Result<Vec<LyricsHit>> {
            unreachable!()
        }
        async fn search_stream(
            &self,
            _: &LyricsQuery,
            replies: tokio::sync::mpsc::UnboundedSender<(&'static str, Vec<LyricsHit>)>,
        ) -> anyhow::Result<music::Streamed> {
            for source in self.sources {
                replies.send((source, Vec::new())).unwrap();
            }
            Ok(music::Streamed {
                hits: Vec::new(),
                stale: true,
            })
        }
    }

    async fn ended(name: &'static str, sources: &'static [&'static str]) -> Gathered {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        gather(
            vec![Arc::new(Ended { name, sources })],
            query("youtube"),
            tx,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_complete_stale_online_answer_is_kept_and_marked_stale() {
        let gathered = ended(music::lyrics_wire::ONLINE, music::lyrics_wire::SOURCES).await;
        assert!(gathered.stale);
        assert!(gathered.answered.contains(&music::lyrics_wire::ONLINE));
        for source in music::lyrics_wire::SOURCES {
            assert!(gathered.answered.contains(source));
        }
    }

    #[tokio::test]
    async fn a_partial_stale_online_answer_is_neither_stale_nor_complete() {
        let gathered = ended(music::lyrics_wire::ONLINE, &["Kugou", "NetEase"]).await;
        assert!(!gathered.stale);
        assert_eq!(gathered.answered, ["Kugou", "NetEase"]);
    }

    #[tokio::test]
    async fn only_musicat_online_can_mark_a_lookup_stale() {
        let gathered = ended("Elsewhere", music::lyrics_wire::SOURCES).await;
        assert!(!gathered.stale);
    }

    /// A complete body for `query` from every core source, with no sheets.
    fn revision(query: &LyricsQuery, handle: &str) -> Revision {
        let mut body = String::new();
        for source in music::lyrics_wire::SOURCES {
            let event = music::lyrics_wire::Event::reply(source, Vec::new());
            body += &(serde_json::to_string(&event).unwrap() + "\n");
        }
        body += "{\"type\":\"done\"}\n";
        Revision::new(Request::from(query).fingerprint(), handle, body.as_bytes()).unwrap()
    }

    const HANDLE: &str = "0123456789abcdef0123456789abcdef";

    /// A source that remembers the revision it was offered, replies for `sources`, then ends
    /// with `stale` and `returns`, or waits to be cancelled.
    struct Revising {
        name: &'static str,
        sources: &'static [&'static str],
        stale: bool,
        returns: Option<Revision>,
        offered: std::sync::Mutex<Vec<Option<Revision>>>,
        hang: bool,
    }

    impl Revising {
        fn new(name: &'static str, returns: Option<Revision>) -> Self {
            Self {
                name,
                sources: music::lyrics_wire::SOURCES,
                stale: false,
                returns,
                offered: std::sync::Mutex::default(),
                hang: false,
            }
        }
    }

    #[async_trait]
    impl LyricsProvider for Revising {
        fn name(&self) -> &'static str {
            self.name
        }
        async fn search(&self, _: &LyricsQuery) -> anyhow::Result<Vec<LyricsHit>> {
            unreachable!()
        }
        async fn revalidate(
            &self,
            _: &LyricsQuery,
            replies: tokio::sync::mpsc::UnboundedSender<(&'static str, Vec<LyricsHit>)>,
            prior: Option<Revision>,
        ) -> anyhow::Result<(music::Streamed, Option<Revision>)> {
            self.offered.lock().unwrap().push(prior);
            for source in self.sources {
                replies.send((source, Vec::new())).unwrap();
            }
            if self.hang {
                return std::future::pending().await;
            }
            let streamed = music::Streamed {
                hits: Vec::new(),
                stale: self.stale,
            };
            Ok((streamed, self.returns.clone()))
        }
    }

    async fn revised(providers: Vec<Arc<dyn LyricsProvider>>, prior: Option<Revision>) -> Gathered {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        gather_with_revision(providers, query("youtube"), tx, prior)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn only_musicat_online_is_offered_a_revision_of_this_recording() {
        let held = revision(&query("youtube"), HANDLE);
        let online = Arc::new(Revising::new(ONLINE, None));
        let other = Arc::new(Revising::new("Elsewhere", None));
        revised(vec![online.clone(), other.clone()], Some(held.clone())).await;
        assert_eq!(*online.offered.lock().unwrap(), [Some(held)]);
        assert_eq!(*other.offered.lock().unwrap(), [None]);

        let elsewhere = LyricsQuery {
            title: "Another song".to_owned(),
            ..query("youtube")
        };
        let foreign = revision(&elsewhere, HANDLE);
        let online = Arc::new(Revising::new(ONLINE, None));
        revised(vec![online.clone()], Some(foreign)).await;
        assert_eq!(*online.offered.lock().unwrap(), [None]);
    }

    #[tokio::test]
    async fn a_complete_fresh_online_answer_keeps_its_revision() {
        let fresh = revision(&query("youtube"), HANDLE);
        let gathered = revised(
            vec![Arc::new(Revising::new(ONLINE, Some(fresh.clone())))],
            None,
        )
        .await;
        assert_eq!(gathered.revision, Some(fresh));
        assert!(!gathered.stale);
        // the plain lookup reaches the same answer
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let plain = gather(
            vec![Arc::new(Revising::new(
                ONLINE,
                Some(revision(&query("youtube"), HANDLE)),
            ))],
            query("youtube"),
            tx,
        )
        .await
        .unwrap();
        assert!(plain.revision.is_some());
    }

    #[tokio::test]
    async fn stale_partial_foreign_or_other_revisions_are_dropped() {
        let fresh = || Some(revision(&query("youtube"), HANDLE));
        let stale = Revising {
            stale: true,
            ..Revising::new(ONLINE, fresh())
        };
        let gathered = revised(vec![Arc::new(stale)], None).await;
        assert!(gathered.stale && gathered.revision.is_none());

        let partial = Revising {
            sources: &["Kugou", "NetEase"],
            ..Revising::new(ONLINE, fresh())
        };
        assert!(
            revised(vec![Arc::new(partial)], None)
                .await
                .revision
                .is_none()
        );

        let elsewhere = LyricsQuery {
            title: "Another song".to_owned(),
            ..query("youtube")
        };
        let foreign = Revising::new(ONLINE, Some(revision(&elsewhere, HANDLE)));
        assert!(
            revised(vec![Arc::new(foreign)], None)
                .await
                .revision
                .is_none()
        );

        let other = Revising::new("Elsewhere", fresh());
        assert!(
            revised(vec![Arc::new(other)], None)
                .await
                .revision
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_cancelled_lookup_keeps_no_revision() {
        let hanging = Arc::new(Revising {
            hang: true,
            ..Revising::new(ONLINE, Some(revision(&query("youtube"), HANDLE)))
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let lookup = tokio::spawn(gather_with_revision(
            vec![hanging],
            query("youtube"),
            tx,
            None,
        ));
        rx.recv().await.unwrap();
        drop(rx);
        let gathered = tokio::time::timeout(std::time::Duration::from_secs(1), lookup)
            .await
            .expect("the lookup must stop")
            .unwrap()
            .unwrap();
        assert!(gathered.revision.is_none());
        assert!(!gathered.answered.contains(&ONLINE));
    }
}
