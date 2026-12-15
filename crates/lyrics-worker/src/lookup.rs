//! Asking every lyrics source about one song on the worker's schedule: the sources with native
//! timing straight away, the plain fallbacks once those have all answered or a moment has passed,
//! and each answer handed on the moment it lands.

use std::collections::HashSet;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures::Stream;
use music::{LyricsHit, LyricsProvider, LyricsQuery};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{Instant, sleep_until, timeout_at};
use tokio_stream::wrappers::ReceiverStream;

/// How long the fallbacks wait for the timed sources before they are asked anyway.
const FALLBACK_DELAY: Duration = Duration::from_millis(300);
/// The longest one source may take over one lookup, its wait for a free slot included.
const SOURCE_LIMIT: Duration = Duration::from_secs(8);
/// Optional catalogues can improve the next play without tying up an entire lookup.
const TRIAL_LIMIT: Duration = Duration::from_secs(3);
/// How many lookups one source serves at once across every request.
const SOURCE_CONCURRENCY: usize = 16;

/// When the fallbacks start and how long any source may take.
#[derive(Clone, Copy, Debug)]
pub struct Schedule {
    pub fallback_delay: Duration,
    pub source_limit: Duration,
}

/// One source with the slots it shares between every lookup, so a slow server holds at most
/// [`SOURCE_CONCURRENCY`] requests open however many songs are asked about.
#[derive(Clone)]
pub struct Source {
    provider: Arc<dyn LyricsProvider>,
    slots: Arc<Semaphore>,
}

/// Every source the worker asks, split by when they are asked.
#[derive(Clone)]
pub struct Sources {
    rich: Vec<Source>,
    trial: Vec<Source>,
    fallback: Vec<Source>,
    schedule: Schedule,
}

/// What one source answered, possibly nothing at all. A source that failed or ran out of time
/// gives no answer.
#[derive(Debug)]
pub struct Answer {
    pub source: &'static str,
    pub hits: Vec<LyricsHit>,
}

/// The answers to one lookup in the order they land. It ends once every core source has answered,
/// failed or run out of time. Dropping it stops every source still being asked.
pub struct Answers {
    answers: ReceiverStream<Answer>,
    task: AbortHandle,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            fallback_delay: FALLBACK_DELAY,
            source_limit: SOURCE_LIMIT,
        }
    }
}

impl Source {
    pub fn new(provider: Arc<dyn LyricsProvider>) -> Self {
        Self::with_slots(provider, SOURCE_CONCURRENCY)
    }

    /// A source that serves at most `slots` lookups at once.
    pub fn with_slots(provider: Arc<dyn LyricsProvider>, slots: usize) -> Self {
        Self {
            provider,
            slots: Arc::new(Semaphore::new(slots)),
        }
    }

    /// Asks this source about `query` within `limit`, waiting for a free slot inside it. Logs
    /// the source's name only, since an error can carry the song in a url.
    async fn ask(self, query: Arc<LyricsQuery>, limit: Duration) -> Option<Answer> {
        let source = self.provider.name();
        let deadline = Instant::now() + limit;
        let asked = async {
            let _slot = self.slots.acquire().await.ok()?;
            match self.provider.search_until(&query, deadline).await {
                Ok(mut hits) => {
                    // Keep unrelated recordings and their lyrics off the wire.
                    hits.retain(|hit| lyrics::matched(&query, hit));
                    Some(hits)
                }
                Err(_) => {
                    log::debug!("lyrics-worker: {source} failed");
                    None
                }
            }
        };
        match timeout_at(deadline, asked).await {
            Ok(hits) => hits.map(|hits| Answer { source, hits }),
            Err(_) => {
                log::debug!("lyrics-worker: {source} ran out of time");
                None
            }
        }
    }
}

impl Sources {
    /// A different set of catalogues must never reuse a previous trial's answers.
    pub fn names(&self) -> Vec<&'static str> {
        self.rich
            .iter()
            .chain(&self.fallback)
            .chain(&self.trial)
            .map(|source| source.provider.name())
            .collect()
    }

    pub fn new(rich: Vec<Source>, fallback: Vec<Source>, schedule: Schedule) -> Self {
        Self {
            rich,
            trial: Vec::new(),
            fallback,
            schedule,
        }
    }

    /// Trial sources race the core timed sources but never hold back their fallbacks.
    pub fn with_trial(mut self, trial: Vec<Source>) -> Self {
        self.trial = trial;
        self
    }

    /// Starts asking every source about `query` and hands back their answers as they land.
    pub fn lookup(&self, query: LyricsQuery) -> Answers {
        let capacity = self.rich.len() + self.fallback.len() + self.trial.len() + 1;
        let (sender, receiver) = mpsc::channel(capacity);
        let task = tokio::spawn(self.clone().run(Arc::new(query), sender)).abort_handle();
        Answers {
            answers: ReceiverStream::new(receiver),
            task,
        }
    }

    /// Asks the timed sources at once and the fallbacks after them, sending each answer on.
    /// Every source still being asked stops when this task is aborted, since the set that holds
    /// them aborts its tasks when dropped.
    async fn run(self, query: Arc<LyricsQuery>, sender: mpsc::Sender<Answer>) {
        let limit = self.schedule.source_limit;
        let fallback_at = Instant::now() + self.schedule.fallback_delay;
        let mut asks = JoinSet::new();
        let mut rich = HashSet::new();
        for source in self.rich {
            rich.insert(asks.spawn(source.ask(query.clone(), limit)).id());
        }
        // Dropping this set with the last core reply also cancels trials waiting for slots.
        let mut trials = JoinSet::new();
        start(&mut trials, self.trial, &query, limit.min(TRIAL_LIMIT));
        let mut fallback = Some(self.fallback).filter(|sources| !sources.is_empty());
        loop {
            if rich.is_empty()
                && let Some(sources) = fallback.take()
            {
                start(&mut asks, sources, &query, limit);
            }
            let joined = tokio::select! {
                // Forward a ready trial even when the core lookup is about to close.
                biased;
                joined = trials.join_next_with_id(), if !trials.is_empty() => joined,
                () = sleep_until(fallback_at), if fallback.is_some() => {
                    if let Some(sources) = fallback.take() {
                        start(&mut asks, sources, &query, limit);
                    }
                    continue;
                }
                joined = asks.join_next_with_id() => joined,
            };
            let answer = match joined {
                None => break,
                Some(Ok((id, answer))) => {
                    rich.remove(&id);
                    answer
                }
                Some(Err(error)) => {
                    rich.remove(&error.id());
                    log::warn!("lyrics-worker: a source stopped unexpectedly");
                    None
                }
            };
            if let Some(answer) = answer
                && sender.send(answer).await.is_err()
            {
                return;
            }
        }
    }
}

impl Stream for Answers {
    type Item = Answer;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Answer>> {
        Pin::new(&mut self.answers).poll_next(cx)
    }
}

impl Drop for Answers {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts asking each of `sources` within `limit`.
fn start(
    asks: &mut JoinSet<Option<Answer>>,
    sources: Vec<Source>,
    query: &Arc<LyricsQuery>,
    limit: Duration,
) {
    for source in sources {
        asks.spawn(source.ask(query.clone(), limit));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use futures::StreamExt as _;
    use tokio::time::sleep;

    use super::*;

    /// When each mock source started and finished, measured from the start of the test.
    #[derive(Default)]
    struct Log {
        started: Mutex<Vec<(&'static str, Duration)>>,
        finished: AtomicUsize,
        dropped: AtomicUsize,
    }

    /// How a mock source answers.
    #[derive(Clone)]
    enum Reply {
        Hits(usize),
        Fails,
    }

    /// A source that waits `delay` and then gives `reply`.
    struct Mock {
        name: &'static str,
        delay: Duration,
        reply: Reply,
        origin: Instant,
        log: Arc<Log>,
    }

    /// Counts the searches dropped before or after they finished.
    struct Dropped(Arc<Log>);

    #[async_trait]
    impl LyricsProvider for Mock {
        fn name(&self) -> &'static str {
            self.name
        }

        async fn search(&self, query: &LyricsQuery) -> anyhow::Result<Vec<LyricsHit>> {
            let _dropped = Dropped(self.log.clone());
            self.log
                .started
                .lock()
                .unwrap()
                .push((self.name, self.origin.elapsed()));
            sleep(self.delay).await;
            self.log.finished.fetch_add(1, Ordering::SeqCst);
            match self.reply {
                Reply::Hits(count) => Ok((0..count)
                    .map(|_| LyricsHit {
                        source: self.name,
                        title: query.title.clone(),
                        artist: query.artist.clone(),
                        ..LyricsHit::default()
                    })
                    .collect()),
                Reply::Fails => anyhow::bail!("unreachable server"),
            }
        }
    }

    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Builds mock sources sharing one log, from `(name, delay in ms, reply)`.
    fn mocks(origin: Instant, log: &Arc<Log>, specs: &[(&'static str, u64, Reply)]) -> Vec<Source> {
        specs
            .iter()
            .map(|(name, delay, reply)| {
                Source::new(Arc::new(Mock {
                    name,
                    delay: Duration::from_millis(*delay),
                    reply: reply.clone(),
                    origin,
                    log: log.clone(),
                }))
            })
            .collect()
    }

    /// Every answer with the time it landed, in landing order.
    async fn collect(answers: Answers, origin: Instant) -> Vec<(&'static str, usize, Duration)> {
        answers
            .map(|answer| (answer.source, answer.hits.len(), origin.elapsed()))
            .collect()
            .await
    }

    fn started(log: &Log, name: &str) -> Duration {
        log.started
            .lock()
            .unwrap()
            .iter()
            .find(|(started, _)| *started == name)
            .map(|(_, at)| *at)
            .expect("source was asked")
    }

    fn query() -> LyricsQuery {
        LyricsQuery {
            title: "Example".into(),
            artist: "Singer".into(),
            ..Default::default()
        }
    }

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[tokio::test(start_paused = true)]
    async fn answers_land_in_completion_order_and_fallbacks_wait_for_the_delay() {
        let origin = Instant::now();
        let log = Arc::new(Log::default());
        let sources = Sources::new(
            mocks(
                origin,
                &log,
                &[
                    ("Slow", 1_000, Reply::Hits(1)),
                    ("Quick", 500, Reply::Hits(2)),
                ],
            ),
            mocks(origin, &log, &[("Plain", 10, Reply::Hits(1))]),
            Schedule::default(),
        );
        let answers = collect(sources.lookup(query()), origin).await;
        assert_eq!(
            answers,
            vec![
                ("Plain", 1, ms(310)),
                ("Quick", 2, ms(500)),
                ("Slow", 1, ms(1_000)),
            ]
        );
        assert_eq!(started(&log, "Slow"), Duration::ZERO);
        assert_eq!(started(&log, "Plain"), ms(300));
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_trial_never_holds_back_fallbacks() {
        let origin = Instant::now();
        let log = Arc::new(Log::default());
        let sources = Sources::new(
            mocks(origin, &log, &[("Core", 60, Reply::Hits(0))]),
            mocks(origin, &log, &[("Plain", 10, Reply::Hits(1))]),
            Schedule::default(),
        )
        .with_trial(mocks(origin, &log, &[("Trial", 5000, Reply::Hits(1))]));
        let answers = collect(sources.lookup(query()), origin).await;
        assert_eq!(started(&log, "Trial"), Duration::ZERO);
        assert_eq!(answers, [("Core", 0, ms(60)), ("Plain", 1, ms(70))]);
        assert_eq!(origin.elapsed(), ms(70));
    }

    #[tokio::test(start_paused = true)]
    async fn trials_race_the_core_with_a_separate_time_limit() {
        let origin = Instant::now();
        let log = Arc::new(Log::default());
        let sources = Sources::new(
            mocks(origin, &log, &[("Core", 4000, Reply::Hits(1))]),
            vec![],
            Schedule::default(),
        )
        .with_trial(mocks(
            origin,
            &log,
            &[
                ("Quick", 20, Reply::Hits(1)),
                ("Late", 3500, Reply::Hits(1)),
            ],
        ));
        let answers = collect(sources.lookup(query()), origin).await;
        assert_eq!(answers, [("Quick", 1, ms(20)), ("Core", 1, ms(4000))]);
    }

    #[tokio::test(start_paused = true)]
    async fn fallbacks_start_as_soon_as_every_timed_source_is_done() {
        let origin = Instant::now();
        let log = Arc::new(Log::default());
        let sources = Sources::new(
            mocks(
                origin,
                &log,
                &[("Quick", 50, Reply::Hits(1)), ("Broken", 100, Reply::Fails)],
            ),
            mocks(
                origin,
                &log,
                &[("Plain", 0, Reply::Hits(1)), ("Video", 20, Reply::Hits(0))],
            ),
            Schedule::default(),
        );
        let answers = collect(sources.lookup(query()), origin).await;
        assert_eq!(started(&log, "Plain"), ms(100));
        assert_eq!(started(&log, "Video"), ms(100));
        assert_eq!(
            answers,
            vec![
                ("Quick", 1, ms(50)),
                ("Plain", 1, ms(100)),
                ("Video", 0, ms(120)),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn failures_and_timeouts_are_skipped_but_empty_answers_are_kept() {
        let origin = Instant::now();
        let log = Arc::new(Log::default());
        let sources = Sources::new(
            mocks(
                origin,
                &log,
                &[
                    ("Broken", 10, Reply::Fails),
                    ("Stuck", 60_000, Reply::Hits(1)),
                    ("Empty", 30, Reply::Hits(0)),
                ],
            ),
            Vec::new(),
            Schedule::default(),
        );
        let answers = collect(sources.lookup(query()), origin).await;
        assert_eq!(answers, vec![("Empty", 0, ms(30))]);
        assert_eq!(origin.elapsed(), SOURCE_LIMIT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lookup_where_everything_fails_ends_without_answers() {
        let origin = Instant::now();
        let log = Arc::new(Log::default());
        let sources = Sources::new(
            mocks(origin, &log, &[("Broken", 10, Reply::Fails)]),
            mocks(origin, &log, &[("Plain", 10, Reply::Fails)]),
            Schedule::default(),
        );
        assert!(collect(sources.lookup(query()), origin).await.is_empty());
        assert_eq!(log.finished.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_the_answers_stops_every_source() {
        let origin = Instant::now();
        let log = Arc::new(Log::default());
        let sources = Sources::new(
            mocks(
                origin,
                &log,
                &[
                    ("Slow", 5_000, Reply::Hits(1)),
                    ("Slower", 6_000, Reply::Hits(1)),
                ],
            ),
            mocks(origin, &log, &[("Plain", 5_000, Reply::Hits(1))]),
            Schedule::default(),
        );
        let answers = sources.lookup(query());
        sleep(ms(400)).await;
        assert_eq!(log.started.lock().unwrap().len(), 3);
        drop(answers);
        sleep(ms(10_000)).await;
        assert_eq!(log.finished.load(Ordering::SeqCst), 0);
        assert_eq!(log.dropped.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_busy_source_holds_later_lookups_within_their_limit() {
        let origin = Instant::now();
        let log = Arc::new(Log::default());
        let busy = Source::with_slots(
            Arc::new(Mock {
                name: "Busy",
                delay: ms(5_000),
                reply: Reply::Hits(1),
                origin,
                log: log.clone(),
            }),
            1,
        );
        let sources = Sources::new(vec![busy], Vec::new(), Schedule::default());
        let first = sources.lookup(query());
        let second = sources.lookup(query());
        let (first, second) = tokio::join!(collect(first, origin), collect(second, origin));
        assert_eq!(first, vec![("Busy", 1, ms(5_000))]);
        // The second waited 5 s for the slot and had 3 s left, so it ran out of time.
        assert!(second.is_empty());
        assert_eq!(origin.elapsed(), SOURCE_LIMIT);
    }
}
