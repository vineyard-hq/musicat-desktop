//! Casting to the YouTube app on a Cast device, the way YouTube Music's own apps do it: the
//! device's YouTube receiver is launched, and playback is handed to it through the Lounge API. The
//! device then streams from YouTube itself, so it plays on after Musicat closes or the computer
//! sleeps. The Cast devices that run YouTube are the device list, and the one that plays is
//! steered from the player like any other device.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use futures::future::BoxFuture;
use mdns_sd::ServiceDaemon;
use music::connect::{
    Command, Connect, Device, Elsewhere, Event, Mode, QueuedTrack, Request, Roster, Snapshot, Start,
};
use serde_json::json;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{OwnedRwLockReadGuard, RwLock, oneshot};
use tokio::task::JoinHandle;

use crate::googlecast::{self, Channel, Found, Seen};
use crate::lounge::{Account, Ended, Held, Lounge, Screen, TURN, Turn};

/// The YouTube receiver of a device with a screen, then the YouTube Music receiver a speaker
/// runs instead, in the order a device is asked about them. Each names the theme a remote binds
/// with, since a screen turns away a remote of the other app.
const RECEIVERS: [(&str, &str); 2] = [("233637DE", "cl"), ("2DB7CC49", "m")];
/// The namespace the YouTube receiver answers its screen id on.
const MDX: &str = "urn:x-cast:com.google.youtube.mdx";
/// This app's id among the devices, which a transfer back here names.
const HERE: &str = "musicat";
/// What the screen calls this remote.
const REMOTE_NAME: &str = "Musicat";
/// How long to wait before polling a screen again after the poll failed.
const RETRY: Duration = Duration::from_secs(5);
/// How often a bind is tried on a screen whose app was only just launched, and how long apart.
const BIND_TRIES: usize = 3;
const BIND_WAIT: Duration = Duration::from_secs(2);
/// How often a device is asked whether it runs YouTube, and how long apart. A device that is
/// still starting up turns the connection away or says no before its apps are ready.
const ASK_TRIES: usize = 4;
const ASK_WAIT: Duration = Duration::from_secs(30);
const CONNECT: Duration = Duration::from_secs(10);
/// How long the screen's long poll may stay silent. The server sends a no-op well within it, so
/// silence this long means the connection died, as it does while the computer sleeps.
const SILENCE: Duration = Duration::from_secs(90);
/// How long a move waits for a queued command already on its way to a screen: one request. A
/// command that takes longer is binding to the screen again, and the move goes ahead of it.
const HOLD: Duration = Duration::from_secs(15);

/// Starts the worker and answers its handle, which ends the worker once the last copy drops.
/// Screens are bound signed in to `account`, without which a speaker plays nothing. The network
/// has no group sessions, so the handle offers none. `remote` is the id the screens know this
/// app by.
pub(crate) fn start(remote: String, account: Option<Account>) -> Arc<Connect> {
    let (connect, requests, out) = Connect::new(HERE.to_owned());
    let http = reqwest::Client::builder()
        .connect_timeout(CONNECT)
        .read_timeout(SILENCE)
        .build()
        .unwrap_or_default();
    let shared = Arc::new(Shared {
        out,
        http,
        account,
        remote,
        now: Mutex::new(None),
        casts: Mutex::new(HashMap::new()),
        asked: Mutex::new(HashMap::new()),
        probes: AtomicU64::new(0),
        term: Arc::new(RwLock::new(Term::default())),
    });
    tokio::spawn(
        Worker {
            shared,
            daemon: None,
            discovery: None,
        }
        .run(requests),
    );
    Arc::new(connect)
}

/// What the worker and its tasks share.
struct Shared {
    out: UnboundedSender<Event>,
    http: reqwest::Client,
    account: Option<Account>,
    /// This remote's id on every screen.
    remote: String,
    /// The last snapshot of this app's playback, which a handoff carries.
    now: Mutex<Option<Arc<Snapshot>>>,
    /// The Cast devices that run YouTube, by device id.
    casts: Mutex<HashMap<String, Cast>>,
    /// The devices asked whether they run YouTube, so an announcement repeated is not asked
    /// again, each with the probe that asks. A probe whose entry is gone or replaced, because
    /// the device left or discovery stopped, drops its answer.
    asked: Mutex<HashMap<String, u64>>,
    /// Numbers the probes, so one from before discovery stopped is told from its successor.
    probes: AtomicU64,
    /// How often playback moved, and the screen a waiting take-back leaves. A command waiting in
    /// a screen's queue acts only if playback has not moved since it was asked. A move takes it
    /// for writing, so it waits briefly for a queued command already on its way to a screen, and
    /// every queued command asked before the move is dropped when its turn comes.
    term: Arc<RwLock<Term>>,
}

/// The moves of playback asked for so far, which a queued command is checked against before it
/// acts. It says nothing of which screen has playback, since a screen can be resumed from its
/// own remote without this app knowing why.
#[derive(Default)]
struct Term {
    moves: u64,
    /// The screen a take-back waiting in its queue moves playback off. Nothing else asked of it
    /// acts until the take-back has run or another move replaced it.
    leaving: Option<String>,
}

impl Term {
    /// Whether a command asked of `screen` when `moves` moves had been asked for may still act
    /// on it: playback has not moved since, and the screen is not being left, unless the command
    /// is the take-back that `leaves` it.
    fn holds(&self, screen: &str, moves: u64, leaves: bool) -> bool {
        self.moves == moves && (leaves || self.leaving.as_deref() != Some(screen))
    }

    /// Ends the term, as every move does when it is asked for or carried out, so nothing asked
    /// before it acts on a screen once its turn comes.
    fn end(&mut self) {
        self.moves += 1;
        self.leaving = None;
    }
}

/// A Cast device that runs YouTube, and the lounge on it once playback was handed there.
struct Cast {
    found: Found,
    /// The YouTube receiver the device runs, and the theme a remote binds to it with.
    app: (&'static str, &'static str),
    lounge: Option<Arc<Lounge>>,
    reported: Screen,
    /// The videos handed to the screen, which tell the queue around the one it plays.
    handed: Vec<String>,
    /// When this app last handed playback to the screen. Of two screens that both play or are
    /// both paused, the later one is where playback is.
    handed_at: Option<Instant>,
    /// Polls the screen while the lounge is bound.
    watch: Option<JoinHandle<()>>,
    /// Queues the rest of a handoff and later user enqueues on the screen, one track at a time.
    queuing: Option<JoinHandle<()>>,
    /// Feeds `queuing`, so user enqueues stay serialized behind a handoff and each other.
    queue: Option<UnboundedSender<QueueItem>>,
    /// Each pending user enqueue, skip or take-back holds a clone until it finishes.
    pending: Arc<()>,
    /// What follows the latest skip waiting in `queue`, so a play, pause or seek pressed meanwhile
    /// runs right after it rather than land on the video it moves away from. Kept with the moves
    /// counted when the skip was asked, since one a move dropped no longer leads anywhere.
    follow: Option<(u64, Follow)>,
    /// The video of a handoff of a paused song. The screen starts whatever it is handed, so it
    /// is paused again once it says it plays this one.
    paused: Option<String>,
    /// That pause on its way to the screen, which a Play pressed meanwhile calls off.
    pausing: Option<JoinHandle<()>>,
    /// When the latest handoff began. A refusal the screen reports after it is news once, since
    /// a screen skips through a queue it may not play, which is one failure.
    armed: Option<Instant>,
    /// Whether the refusal of the latest handoff was already told.
    warned: bool,
    /// Whether the device stopped announcing itself while this app held its lounge. The lounge
    /// runs through YouTube rather than the network, so the device stays listed until its screen
    /// leaves. Its announcement lapses whenever the computer sleeps.
    lost: bool,
}

impl Cast {
    fn new(found: Found, app: (&'static str, &'static str)) -> Self {
        Self {
            found,
            app,
            lounge: None,
            reported: Screen::default(),
            handed: Vec::new(),
            handed_at: None,
            watch: None,
            queuing: None,
            queue: None,
            pending: Arc::new(()),
            follow: None,
            paused: None,
            pausing: None,
            armed: None,
            warned: false,
            lost: false,
        }
    }

    /// Stops the tasks that follow and fill the screen.
    fn abort(&mut self) {
        for task in [self.watch.take(), self.queuing.take(), self.pausing.take()]
            .into_iter()
            .flatten()
        {
            task.abort();
        }
    }
}

/// A command to the screen that waits in its queue, with the number of moves asked for when it was
/// asked, which [`Term::holds`] checks before it runs.
struct Asked {
    action: BoxFuture<'static, Result<()>>,
    moves: u64,
}

/// The play, pause and seek pressed while a skip waits, which run right after it in the order
/// they were pressed. `None` inside once the skip and all of them ran, so what is pressed later
/// goes at once.
type Follow = Arc<Mutex<Option<VecDeque<Asked>>>>;

/// Work serialized behind a handoff's remaining tracks so user enqueues land in order.
enum QueueItem {
    /// A track carried by the handoff itself; failure stops the rest of the handoff.
    Handoff(String),
    /// A track explicitly queued by the user, answered back to its caller.
    User {
        id: String,
        reply: oneshot::Sender<Result<()>>,
        pending: Arc<()>,
    },
    /// A skip or a take-back, which needs the results of preceding user enqueues. Holds a clone
    /// of `pending`.
    Control {
        asked: Asked,
        pending: Arc<()>,
        /// For a skip, the commands that run right after it.
        follow: Option<Follow>,
        /// Whether it moves playback off the screen, as a take-back does, so it ends the term
        /// itself once its turn comes.
        leaves: bool,
    },
}

/// What a command to the screen has to wait for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wait {
    /// The listener's songs still on their way to the screen, which a take-back reads before it
    /// moves playback off the screen. Nothing waits behind it, so a play pressed meanwhile is not
    /// sent after the take-back paused the screen.
    Leave,
    /// The listener's songs, which a skip may play. A play, pause or seek pressed meanwhile
    /// follows it.
    Skip,
    /// Only a skip already waiting, which play, pause and seek run right after, so they reach the
    /// video it leads to without being held up by enqueues alone.
    Controls,
}

/// Sends `action` now, or behind what it has to `wait` for in the screen's queue. Once queued, it
/// acts only if playback has not moved since it was asked. While a take-back waits, nothing else
/// asked of its screen is sent at all, since playback is on its way off it.
async fn ordered(
    shared: &Shared,
    device: &str,
    wait: Wait,
    action: impl Future<Output = Result<()>> + Send + 'static,
) -> Result<()> {
    let action: BoxFuture<'static, Result<()>> = Box::pin(action);
    if wait == Wait::Leave {
        return leave_ordered(shared, device, action).await;
    }
    let moves = {
        let term = shared.term.read().await;
        if term.leaving.as_deref() == Some(device) {
            log::info!("youtube: playback is leaving {device}, so a command to it is dropped");
            return Ok(());
        }
        term.moves
    };
    {
        let mut casts = lock(&shared.casts);
        if let Some(cast) = casts.get_mut(device) {
            if wait == Wait::Controls
                && let Some((asked, follow)) = &cast.follow
                && *asked == moves
                && let Some(waiting) = lock(follow).as_mut()
            {
                waiting.push_back(Asked { action, moves });
                return Ok(());
            }
            if wait == Wait::Skip
                && Arc::strong_count(&cast.pending) > 1
                && let Some(queue) = &cast.queue
            {
                let follow: Follow = Arc::new(Mutex::new(Some(VecDeque::new())));
                let item = QueueItem::Control {
                    asked: Asked { action, moves },
                    pending: cast.pending.clone(),
                    follow: Some(follow.clone()),
                    leaves: false,
                };
                queue
                    .send(item)
                    .map_err(|_| anyhow::anyhow!("the screen queue stopped"))?;
                cast.follow = Some((moves, follow));
                return Ok(());
            }
        }
    }
    action.await
}

/// Sends a take-back now, ending the term, or queues it behind the songs still on their way to
/// the screen and marks the screen as being left until it runs.
async fn leave_ordered(
    shared: &Shared,
    device: &str,
    action: BoxFuture<'static, Result<()>>,
) -> Result<()> {
    let mut term = shared.term.write().await;
    {
        let casts = lock(&shared.casts);
        if let Some(cast) = casts.get(device)
            && Arc::strong_count(&cast.pending) > 1
            && let Some(queue) = &cast.queue
        {
            let item = QueueItem::Control {
                asked: Asked {
                    action,
                    moves: term.moves,
                },
                pending: cast.pending.clone(),
                follow: None,
                leaves: true,
            };
            queue
                .send(item)
                .map_err(|_| anyhow::anyhow!("the screen queue stopped"))?;
            term.leaving = Some(device.to_owned());
            return Ok(());
        }
    }
    term.end();
    drop(term);
    action.await
}

/// Runs a command that waited in the queue of `screen`, unless playback moved since it was
/// asked. One that `leaves` the screen ends the term first, so nothing queued after it acts on the
/// screen. Any other holds the term while it is sent, for at most [`HOLD`], so a move waits for
/// it to arrive rather than overtake it. A resend on a session bound again keeps the term, or
/// past that checks it once more and holds it while the resend is on its way.
async fn act(shared: &Shared, screen: &str, asked: Asked, leaves: bool) {
    let Asked { action, moves } = asked;
    let result = match leaves {
        true => {
            let mut term = shared.term.write().await;
            if !term.holds(screen, moves, true) {
                log::info!("youtube: playback moved again before the move off {screen}");
                return;
            }
            term.end();
            drop(term);
            action.await
        }
        false => {
            let term = shared.term.clone().read_owned().await;
            if !term.holds(screen, moves, false) {
                log::info!("youtube: playback moved off {screen} before a queued command");
                return;
            }
            let hold = Arc::new(Hold {
                term: shared.term.clone(),
                screen: screen.to_owned(),
                moves,
                held: Mutex::new(Some(term)),
            });
            let mut action = std::pin::pin!(TURN.scope(hold.clone(), action));
            match tokio::time::timeout(HOLD, &mut action).await {
                Ok(result) => result,
                // the screen is binding again, which a move need not wait out
                Err(_) => {
                    hold.release();
                    action.await
                }
            }
        }
    };
    if let Err(error) = result {
        log::warn!("youtube: queued control failed: {error:#}");
    }
}

/// A queued command's hold on the term while it is sent, which a resend takes over, or takes
/// back once [`HOLD`] let it go.
struct Hold {
    term: Arc<RwLock<Term>>,
    screen: String,
    moves: u64,
    held: Mutex<Option<OwnedRwLockReadGuard<Term>>>,
}

impl Hold {
    /// Lets a move through, as one waits for a command no longer than [`HOLD`].
    fn release(&self) {
        lock(&self.held).take();
    }
}

impl Turn for Hold {
    fn again(&self) -> BoxFuture<'static, Option<Held>> {
        // still held, so playback has not moved, and taking it again could wait behind a move
        // that waits for it
        if let Some(held) = lock(&self.held).take() {
            return Box::pin(std::future::ready(Some(Box::new(held) as Held)));
        }
        let (term, screen, moves) = (self.term.clone(), self.screen.clone(), self.moves);
        Box::pin(async move {
            let term = term.read_owned().await;
            term.holds(&screen, moves, false)
                .then(|| Box::new(term) as Held)
        })
    }
}

/// Sends one video to a bound YouTube screen, abstracted so batch queuing can be tested without
/// binding a live Lounge session.
trait Enqueue: Sync {
    fn enqueue(&self, video: &str) -> impl Future<Output = Result<()>> + Send;
}

impl Enqueue for Lounge {
    async fn enqueue(&self, video: &str) -> Result<()> {
        Lounge::enqueue(self, video).await
    }
}

struct Worker {
    shared: Arc<Shared>,
    /// Browses for Cast devices while the device list is on. Dropping it does not stop it.
    daemon: Option<ServiceDaemon>,
    discovery: Option<JoinHandle<()>>,
}

impl Worker {
    async fn run(mut self, mut requests: UnboundedReceiver<Request>) {
        while let Some(request) = requests.recv().await {
            let mut pending = vec![request];
            while let Ok(request) = requests.try_recv() {
                pending.push(request);
            }
            for request in coalesce(pending) {
                if let Err(error) = self.handle(request).await {
                    log::warn!("youtube: casting failed: {error:#}");
                }
            }
        }
        self.stop();
    }

    async fn handle(&mut self, request: Request) -> Result<()> {
        // a screen choice ends the term at once, so nothing asked before it acts on a screen
        if let Request::Transfer(_) = request {
            self.shared.term.write().await.end();
        }
        match request {
            Request::Mode(mode) => self.enable(mode != Mode::Off)?,
            Request::Publish(now) => *lock(&self.shared.now) = now,
            Request::Transfer(device) if device == HERE => self.take_back().await?,
            Request::Transfer(device) => {
                if let Err(error) = self.transfer(&device).await {
                    self.shared.out.send(Event::TransferFailed(device)).ok();
                    return Err(error);
                }
            }
            Request::Control(device, command) => control(&self.shared, &device, command).await?,
            Request::Jump { .. } => {}
        }
        Ok(())
    }

    /// Starts or stops looking for Cast devices. Stopping lets go of every screen, which plays
    /// on regardless.
    fn enable(&mut self, on: bool) -> Result<()> {
        if on == self.daemon.is_some() {
            return Ok(());
        }
        self.stop();
        if !on {
            self.shared.out.send(Event::Roster(Roster::default())).ok();
            return Ok(());
        }
        let (seen, found) = unbounded_channel();
        self.daemon = Some(googlecast::browse(seen)?);
        self.discovery = Some(tokio::spawn(discover(self.shared.clone(), found)));
        log::info!("youtube: looking for cast devices");
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(daemon) = self.daemon.take() {
            daemon.shutdown().ok();
        }
        if let Some(discovery) = self.discovery.take() {
            discovery.abort();
        }
        for (_, mut cast) in lock(&self.shared.casts).drain() {
            cast.abort();
        }
        lock(&self.shared.asked).clear();
    }

    /// Hands playback to the screen of `device`: what this app plays, which then lets go of it,
    /// or else what another screen plays, which is then paused. With nothing to hand, the screen
    /// is made ready and becomes where playback is, so what is picked next starts there.
    async fn transfer(&self, device: &str) -> Result<()> {
        let now = lock(&self.shared.now).clone();
        let (state, source) = match now {
            Some(now) => (now, None),
            None => {
                let playing = {
                    let casts = lock(&self.shared.casts);
                    casts
                        .iter()
                        .filter(|(id, _)| *id != device)
                        .filter_map(|(_, cast)| {
                            Some((cast.lounge.clone()?, snapshot(cast)?, cast.handed_at))
                        })
                        .filter(|(_, state, _)| state.track.is_some())
                        .max_by_key(|(_, state, at)| (state.playing, *at))
                        .map(|(lounge, state, _)| (lounge, state))
                };
                let Some((lounge, state)) = playing else {
                    return ready(&self.shared, device).await;
                };
                (Arc::new(state), Some(lounge))
            }
        };
        if !hand(&self.shared, device, &state, state.live_position()).await? {
            anyhow::bail!("nothing queued can play on {device}");
        }
        match source {
            Some(source) => source.send("pause", Vec::new()).await,
            None => {
                self.shared.out.send(Event::Command(Command::Released)).ok();
                Ok(())
            }
        }
    }

    /// Moves playback from the screen that has it back to this app, with the queue that was
    /// handed to it, and pauses the screen. It waits for the songs still on their way there, and
    /// is dropped if playback moves again meanwhile.
    async fn take_back(&self) -> Result<()> {
        let taken = {
            let casts = lock(&self.shared.casts);
            casts
                .values()
                .filter(|cast| cast.reported.video.is_some() || cast.handed_at.is_some())
                .filter_map(|cast| Some((cast, cast.lounge.clone()?)))
                .max_by_key(|(cast, _)| {
                    (
                        cast.reported.video.is_some() && cast.reported.playing,
                        cast.handed_at,
                    )
                })
                .map(|(cast, lounge)| (cast.found.id.clone(), lounge))
        };
        let Some((device, lounge)) = taken else {
            return Ok(());
        };
        let shared = self.shared.clone();
        let screen = device.clone();
        ordered(&self.shared, &device, Wait::Leave, async move {
            take_back_screen(&shared, &screen, lounge).await
        })
        .await
    }
}

/// Read the queue only once all earlier user enqueues have settled.
async fn take_back_screen(shared: &Shared, device: &str, lounge: Arc<Lounge>) -> Result<()> {
    let Some(state) = lock(&shared.casts).get(device).and_then(snapshot) else {
        return Ok(());
    };
    // a screen made ready that was never handed anything has nothing to give back, and is
    // only let go of
    if state.track.is_none() {
        if let Some(cast) = lock(&shared.casts).get_mut(device) {
            cast.handed_at = None;
        }
        report(shared);
        return Ok(());
    }
    shared
        .out
        .send(Event::Command(Command::Start(Start {
            state: Arc::new(state),
            preserve_queue: true,
            restart: true,
        })))
        .ok();
    lounge.send("pause", Vec::new()).await
}

/// Asks every Cast device that turns up whether it runs YouTube, lists the ones that do, and
/// takes off the ones that leave.
async fn discover(shared: Arc<Shared>, mut found: UnboundedReceiver<Seen>) {
    while let Some(seen) = found.recv().await {
        match seen {
            Seen::Found(device) => {
                if let Some(cast) = lock(&shared.casts).get_mut(&device.id) {
                    cast.found = device;
                    cast.lost = false;
                    continue;
                }
                let probe = shared.probes.fetch_add(1, Ordering::Relaxed);
                match lock(&shared.asked).entry(device.id.clone()) {
                    Entry::Occupied(_) => continue,
                    Entry::Vacant(entry) => entry.insert(probe),
                };
                tokio::spawn(ask(shared.clone(), device, probe));
            }
            Seen::Lost(id) => {
                {
                    let mut casts = lock(&shared.casts);
                    match casts.get_mut(&id) {
                        Some(cast) if cast.lounge.is_some() => cast.lost = true,
                        _ => {
                            lock(&shared.asked).remove(&id);
                            if let Some(mut cast) = casts.remove(&id) {
                                cast.abort();
                            }
                        }
                    }
                }
                report(&shared);
            }
        }
    }
}

/// Lists `device` when it runs one of YouTube's receivers. A device that cannot be reached or
/// says no is asked again a few times, and after that the next time it announces itself.
async fn ask(shared: Arc<Shared>, device: Found, probe: u64) {
    let current = |asked: &HashMap<String, u64>| asked.get(&device.id) == Some(&probe);
    let mut tries = 0;
    let found = loop {
        tries += 1;
        let answer = async {
            let mut channel = Channel::open(device.address).await?;
            for app in RECEIVERS {
                if channel.available(app.0).await? {
                    return Ok(Some(app));
                }
            }
            anyhow::Ok(None)
        };
        match answer.await {
            Ok(Some(app)) => break Some(app),
            Ok(None) => log::debug!("youtube: {} does not run youtube", device.name),
            Err(error) => log::info!(
                "youtube: cannot ask {} about youtube: {error:#}",
                device.name
            ),
        }
        if tries == ASK_TRIES {
            break None;
        }
        tokio::time::sleep(ASK_WAIT).await;
        // the device left, or discovery stopped, while this waited
        if !current(&lock(&shared.asked)) {
            return;
        }
    };
    let mut casts = lock(&shared.casts);
    let mut asked = lock(&shared.asked);
    if !current(&asked) {
        return;
    }
    match found {
        // a device listed already keeps its entry, which may hold the screen it plays on
        Some(app) if !casts.contains_key(&device.id) => {
            log::info!("youtube: found the cast device {}", device.name);
            casts.insert(device.id.clone(), Cast::new(device, app));
            drop(asked);
            drop(casts);
            report(&shared);
        }
        Some(_) => {}
        None => {
            asked.remove(&device.id);
        }
    }
}

/// Hands `state` to the screen of `device` from `at`: its track and what follows it, in place of
/// whatever the screen played. The snapshot names provider songs only, so a playing local file
/// is already missing from it and what follows starts from its beginning. Answers whether
/// anything was handed.
async fn hand(shared: &Arc<Shared>, device: &str, state: &Snapshot, at: Duration) -> Result<bool> {
    let at = match state.track.is_some() {
        true => at,
        false => Duration::ZERO,
    };
    let videos: Vec<String> = state
        .track
        .iter()
        .chain(state.upcoming.iter())
        .take(music::connect::CAST_UPCOMING_LIMIT + 1)
        .map(|track| track.id.clone())
        .collect();
    let Some(first) = videos.first() else {
        return Ok(false);
    };
    let lounge = lounge(shared, device).await?;
    shared.term.write().await.end();
    if let Some(cast) = lock(&shared.casts).get_mut(device) {
        // a handoff still queueing or pausing would carry on with the one this replaces
        for task in [cast.queuing.take(), cast.pausing.take()]
            .into_iter()
            .flatten()
        {
            task.abort();
        }
        cast.queue = None;
        cast.pending = Arc::new(());
        cast.follow = None;
        cast.armed = Some(Instant::now());
        cast.warned = false;
        cast.paused = (!state.playing).then(|| first.clone());
    }
    lounge.play(first, at).await?;
    log::info!("youtube: handed playback to {device}");
    // the rest is queued one request at a time, which takes a while, so it runs on its own
    let (queue, rest) = unbounded_channel::<QueueItem>();
    for video in &videos[1..] {
        queue.send(QueueItem::Handoff(video.clone())).ok();
    }
    // a handoff that failed before here is not where playback is, so only now is it the latest
    if let Some(cast) = lock(&shared.casts).get_mut(device) {
        cast.handed = videos;
        cast.queue = Some(queue);
        cast.handed_at = Some(Instant::now());
    }
    let queuing = tokio::spawn(run_queue(shared.clone(), device.to_owned(), lounge, rest));
    if let Some(cast) = lock(&shared.casts).get_mut(device) {
        cast.queuing = Some(queuing);
    }
    Ok(true)
}

/// Sends handoff tracks then user enqueues to the screen in order. A failed handoff track stops
/// the remaining handoff tracks and drops them from `handed`, while user enqueues still run in
/// order and report each outcome to their caller.
async fn run_queue<E: Enqueue + Send + 'static>(
    owner: Arc<Shared>,
    screen: String,
    lounge: Arc<E>,
    mut rest: UnboundedReceiver<QueueItem>,
) {
    let mut handoff_failed = false;
    let mut dirty = false;
    while let Some(item) = rest.recv().await {
        match item {
            QueueItem::Handoff(video) => {
                if !handoff_failed {
                    match lounge.enqueue(&video).await {
                        Ok(()) => continue,
                        Err(error) => {
                            log::warn!("youtube: cannot queue on the screen: {error:#}");
                            handoff_failed = true;
                        }
                    }
                }
                if let Some(cast) = lock(&owner.casts).get_mut(&screen)
                    && let Some(at) = cast.handed.iter().rposition(|handed| *handed == video)
                {
                    cast.handed.remove(at);
                    dirty = true;
                }
            }
            QueueItem::Control {
                asked,
                pending: _pending,
                follow,
                leaves,
            } => {
                if std::mem::take(&mut dirty) {
                    report(&owner);
                }
                act(&owner, &screen, asked, leaves).await;
                // each follower is checked on its own, since it may be asked after a move that
                // dropped the skip, or before one that drops it
                while let Some(asked) = follow.as_ref().and_then(next) {
                    act(&owner, &screen, asked, false).await;
                }
            }
            QueueItem::User { id, reply, pending } => match lounge.enqueue(&id).await {
                Ok(()) => {
                    if let Some(cast) = lock(&owner.casts).get_mut(&screen)
                        && Arc::ptr_eq(&pending, &cast.pending)
                    {
                        cast.handed.push(id);
                        dirty = true;
                    }
                    reply.send(Ok(())).ok();
                }
                Err(error) => {
                    if let Err(Err(error)) = reply.send(Err(error)) {
                        log::warn!("youtube: cannot queue on the screen: {error:#}");
                    }
                }
            },
        }
        if dirty && rest.is_empty() {
            dirty = false;
            report(&owner);
        }
    }
    if dirty {
        report(&owner);
    }
}

/// Binds to the screen of `device` with nothing to play yet and makes it where playback is, so
/// the next start goes there.
async fn ready(shared: &Arc<Shared>, device: &str) -> Result<()> {
    lounge(shared, device).await?;
    shared.term.write().await.end();
    if let Some(cast) = lock(&shared.casts).get_mut(device) {
        for task in [cast.queuing.take(), cast.pausing.take()]
            .into_iter()
            .flatten()
        {
            task.abort();
        }
        cast.handed.clear();
        cast.queue = None;
        cast.pending = Arc::new(());
        cast.follow = None;
        cast.paused = None;
        cast.handed_at = Some(Instant::now());
    }
    log::info!("youtube: connected to {device} with nothing to play yet");
    report(shared);
    Ok(())
}

/// The lounge on the YouTube app of `device`, launching the app and binding to it when this app
/// holds none yet.
async fn lounge(shared: &Arc<Shared>, device: &str) -> Result<Arc<Lounge>> {
    let (address, app) = {
        let casts = lock(&shared.casts);
        let cast = casts
            .get(device)
            .with_context(|| format!("no cast device {device}"))?;
        if let Some(lounge) = &cast.lounge {
            return Ok(lounge.clone());
        }
        (cast.found.address, cast.app)
    };
    let mut channel = Channel::open(address).await?;
    let (app, theme) = app;
    let running = channel.launch(app, MDX).await?;
    let status = channel
        .app_request(
            &running,
            MDX,
            json!({ "type": "getMdxSessionStatus" }),
            "mdxSessionStatus",
        )
        .await?;
    drop(channel);
    let screen = status["data"]["screenId"]
        .as_str()
        .context("the youtube app named no screen")?
        .to_owned();
    let mut tries = 0;
    let (lounge, reported) = loop {
        tries += 1;
        match Lounge::bind(
            shared.http.clone(),
            screen.clone(),
            shared.remote.clone(),
            REMOTE_NAME.to_owned(),
            theme,
            shared.account.clone(),
        )
        .await
        {
            Ok(bound) => break bound,
            Err(error) if tries < BIND_TRIES => {
                log::info!("youtube: the screen is not ready yet: {error:#}");
                tokio::time::sleep(BIND_WAIT).await;
            }
            Err(error) => return Err(error),
        }
    };
    let lounge = Arc::new(lounge);
    let mut casts = lock(&shared.casts);
    let cast = casts
        .get_mut(device)
        .with_context(|| format!("the cast device {device} left"))?;
    // another handoff may have bound while this one waited
    if let Some(bound) = &cast.lounge {
        return Ok(bound.clone());
    }
    cast.lounge = Some(lounge.clone());
    cast.reported = reported.clone();
    cast.watch = Some(tokio::spawn(watch(
        shared.clone(),
        device.to_owned(),
        lounge.clone(),
        reported,
    )));
    Ok(lounge)
}

/// Follows what the screen reports until it leaves, binding again whenever the server forgets
/// the session, as it does after the computer slept.
async fn watch(shared: Arc<Shared>, device: String, lounge: Arc<Lounge>, mut reported: Screen) {
    let update = |reported: &Screen| {
        let refused = match lock(&shared.casts).get_mut(&device) {
            Some(cast) => {
                let refused = !cast.warned
                    && reported
                        .refused
                        .zip(cast.armed)
                        .is_some_and(|(refused, armed)| refused > armed);
                cast.warned |= refused;
                if reported.playing && cast.paused.is_some() && reported.video == cast.paused {
                    cast.paused = None;
                    let lounge = lounge.clone();
                    let pausing = tokio::spawn(async move {
                        lounge.send("pause", Vec::new()).await.ok();
                    });
                    // one pause at a time, so a play or handoff can still call off any of them
                    if let Some(earlier) = cast.pausing.replace(pausing) {
                        earlier.abort();
                    }
                }
                cast.reported = reported.clone();
                refused
            }
            None => false,
        };
        if refused {
            shared.out.send(Event::TransferFailed(device.clone())).ok();
        }
        report(&shared);
    };
    loop {
        match lounge.poll(&mut reported, update).await {
            Ok(Ended::Done) => {}
            Ok(Ended::Rebind) => match lounge.rebind(&mut reported).await {
                Ok(()) => update(&reported),
                Err(error) => {
                    log::info!("youtube: cannot bind to the screen again: {error:#}");
                    tokio::time::sleep(RETRY).await;
                }
            },
            Ok(Ended::Gone) => break,
            Err(error) => {
                log::info!("youtube: lost the screen for now: {error:#}");
                tokio::time::sleep(RETRY).await;
            }
        }
    }
    log::info!("youtube: the screen of {device} left");
    {
        let mut casts = lock(&shared.casts);
        if let Some(cast) = casts.get_mut(&device) {
            if let Some(queuing) = cast.queuing.take() {
                queuing.abort();
            }
            // this task is the watch, which ends here by itself
            cast.watch = None;
            match cast.lost {
                true => {
                    casts.remove(&device);
                    lock(&shared.asked).remove(&device);
                }
                false => *cast = Cast::new(cast.found.clone(), cast.app),
            }
        }
    }
    report(&shared);
}

/// Asks the screen of `device` to do `command`. A start on a screen this app holds no lounge on
/// hands playback there. A start the screen does not take comes back to play here, since the
/// caller left it to the screen, and the screen is paused so the two do not play at once.
async fn control(shared: &Arc<Shared>, device: &str, command: Command) -> Result<()> {
    let lounge = || {
        lock(&shared.casts)
            .get(device)
            .and_then(|cast| cast.lounge.clone())
    };
    if let Command::Start(start) = command {
        let handed = hand(shared, device, &start.state, start.state.position).await;
        if !matches!(handed, Ok(true)) {
            // read after the handoff, which may have bound the screen before it failed
            leave(shared, device).await;
            shared.out.send(Event::Command(Command::Start(start))).ok();
        }
        handed?;
        return Ok(());
    }
    if let Command::Released = command {
        leave(shared, device).await;
        return Ok(());
    }
    let Some(lounge) = lounge() else {
        return Ok(());
    };
    // a play to a screen being left is dropped, so it does not call off the pause either
    if let Command::Play = command
        && shared.term.read().await.leaving.as_deref() != Some(device)
        && let Some(cast) = lock(&shared.casts).get_mut(device)
    {
        // a song handed over paused that is played before the screen started it, or before the
        // pause reached it, stays playing
        cast.paused = None;
        if let Some(pausing) = cast.pausing.take() {
            pausing.abort();
        }
    }
    // a play, pause or seek waits only behind a skip that is itself waiting, and then follows
    // it, so it reaches the video the skip leads to
    let send = |wait, name: &'static str, arguments: Vec<(&'static str, String)>| {
        let lounge = lounge.clone();
        ordered(shared, device, wait, async move {
            lounge.send(name, arguments).await
        })
    };
    match command {
        Command::Play => send(Wait::Controls, "play", Vec::new()).await,
        Command::Pause => send(Wait::Controls, "pause", Vec::new()).await,
        Command::Next => send(Wait::Skip, "next", Vec::new()).await,
        Command::Previous => send(Wait::Skip, "previous", Vec::new()).await,
        Command::Seek(at) => {
            let at = format!("{:.3}", at.as_secs_f64());
            send(Wait::Controls, "seekTo", vec![("newTime", at)]).await
        }
        Command::Volume(level) => {
            let level = ((level * 100.).round() as u32).to_string();
            lounge.send("setVolume", vec![("volume", level)]).await
        }
        Command::Enqueue { id, .. } => {
            submit_enqueues(shared, device, lounge, vec![id]);
            Ok(())
        }
        Command::EnqueueBatch { ids, .. } => {
            submit_enqueues(shared, device, lounge, ids);
            Ok(())
        }
        Command::Shuffle(_)
        | Command::Repeat(_)
        | Command::SetQueue { .. }
        | Command::SelectQueue(_)
        | Command::Start(_)
        | Command::Released => Ok(()),
    }
}

/// Moves playback off the screen of `device` to this app: ends the term, so nothing waiting in
/// the screen's queue acts on it any more, and pauses it at once rather than behind them. The
/// pause runs on its own, so a screen slow to answer holds up no other command, and a handoff to
/// the screen or a play pressed on it calls it off.
async fn leave(shared: &Shared, device: &str) {
    shared.term.write().await.end();
    let mut casts = lock(&shared.casts);
    let Some(cast) = casts.get_mut(device) else {
        return;
    };
    let Some(lounge) = cast.lounge.clone() else {
        return;
    };
    if let Some(pausing) = cast.pausing.take() {
        pausing.abort();
    }
    // a paused handoff keeps its marker: the screen may start it only after this pause arrives
    let device = device.to_owned();
    cast.pausing = Some(tokio::spawn(async move {
        if let Err(error) = lounge.send("pause", Vec::new()).await {
            log::info!("youtube: cannot pause {device}: {error:#}");
        }
    }));
}

/// Submits videos to the screen's serialized queue worker in arrival order, preserving repeats
/// and returning each video's completion handle without blocking the control worker.
fn submit_enqueues<E: Enqueue + Send + 'static>(
    shared: &Arc<Shared>,
    device: &str,
    lounge: Arc<E>,
    ids: Vec<String>,
) -> Vec<oneshot::Receiver<Result<()>>> {
    if ids.is_empty() {
        return Vec::new();
    }
    let mut casts = lock(&shared.casts);
    let Some(cast) = casts.get_mut(device) else {
        return Vec::new();
    };
    if cast.queue.as_ref().is_none_or(UnboundedSender::is_closed) {
        if let Some(queuing) = cast.queuing.take() {
            queuing.abort();
        }
        let (queue, rest) = unbounded_channel();
        cast.pending = Arc::new(());
        // what waited on a skip in the stopped queue never runs
        cast.follow = None;
        cast.queue = Some(queue);
        cast.queuing = Some(tokio::spawn(run_queue(
            shared.clone(),
            device.to_owned(),
            lounge,
            rest,
        )));
    }
    let Some(queue) = cast.queue.as_ref() else {
        return Vec::new();
    };
    let mut outcomes = Vec::with_capacity(ids.len());
    for id in ids {
        let (reply, outcome) = oneshot::channel();
        if queue
            .send(QueueItem::User {
                id,
                reply,
                pending: cast.pending.clone(),
            })
            .is_ok()
        {
            outcomes.push(outcome);
        }
    }
    outcomes
}

/// Sends the devices that run YouTube, and the one whose screen plays what this app handed it.
/// One that plays wins over one that is paused, and of two alike the one handed playback last.
fn report(shared: &Shared) {
    let roster = {
        let casts = lock(&shared.casts);
        let mut devices: Vec<Device> = casts.values().map(device).collect();
        devices.sort_by(|a, b| a.name.cmp(&b.name));
        let elsewhere = casts
            .values()
            .filter_map(|cast| Some((cast, snapshot(cast)?)))
            .max_by_key(|(cast, state)| (state.playing, cast.handed_at))
            .map(|(cast, state)| Elsewhere {
                device: device(cast),
                state: Arc::new(state),
            });
        Roster { devices, elsewhere }
    };
    shared.out.send(Event::Roster(roster)).ok();
}

fn device(cast: &Cast) -> Device {
    Device {
        id: cast.found.id.clone(),
        name: cast.found.name.clone(),
        kind: cast.found.kind,
        volume: cast.reported.volume.unwrap_or(1.),
    }
}

/// What the screen plays, with the queue around it from what was handed to it. A screen made
/// ready with nothing yet has an empty one, and any other screen without a video has none.
fn snapshot(cast: &Cast) -> Option<Snapshot> {
    let reported = &cast.reported;
    // a screen this app connected to with nothing on it yet still has playback, playing nothing
    let Some(video) = reported.video.clone() else {
        return cast.handed_at.map(|_| Snapshot {
            volume: reported.volume.unwrap_or(1.),
            ..Snapshot::default()
        });
    };
    let at = reported
        .index
        .filter(|index| cast.handed.get(*index) == Some(&video))
        .or_else(|| cast.handed.iter().position(|handed| *handed == video));
    let queued = |ids: &[String]| -> Vec<QueuedTrack> {
        ids.iter()
            .map(|id| QueuedTrack::new(id.clone(), false))
            .collect()
    };
    let (previous, upcoming) = match at {
        Some(at) => (queued(&cast.handed[..at]), queued(&cast.handed[at + 1..])),
        None => (Vec::new(), Vec::new()),
    };
    Some(Snapshot {
        track: Some(QueuedTrack::new(video, false)),
        previous,
        upcoming,
        playing: reported.playing,
        position: reported.position,
        duration: reported.duration,
        volume: reported.volume.unwrap_or(1.),
        stamp: reported.stamp,
        ..Snapshot::default()
    })
}

/// Drops each volume or seek that a later one for the same device makes moot, since every
/// command is a request of its own that the screen takes a while to answer.
fn coalesce(pending: Vec<Request>) -> Vec<Request> {
    let moot = |at: usize| {
        let Request::Control(device, command) = &pending[at] else {
            return false;
        };
        pending[at + 1..]
            .iter()
            .any(|later| match (command, later) {
                (Command::Volume(_), Request::Control(other, Command::Volume(_)))
                | (Command::Seek(_), Request::Control(other, Command::Seek(_))) => other == device,
                _ => false,
            })
    };
    let keep: Vec<bool> = (0..pending.len()).map(|at| !moot(at)).collect();
    pending
        .into_iter()
        .zip(keep)
        .filter_map(|(request, keep)| keep.then_some(request))
        .collect()
}

/// The next command waiting on a skip that ran, or `None` once there is none, which also lets
/// what is pressed later go at once.
fn next(follow: &Follow) -> Option<Asked> {
    let mut waiting = lock(follow);
    let asked = waiting.as_mut().and_then(VecDeque::pop_front);
    if asked.is_none() {
        *waiting = None;
    }
    asked
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use music::connect::DeviceKind;

    use super::*;

    struct FakeLounge {
        seen: Mutex<Vec<String>>,
        failures: HashMap<String, &'static str>,
    }

    impl Enqueue for FakeLounge {
        async fn enqueue(&self, video: &str) -> Result<()> {
            lock(&self.seen).push(video.to_owned());
            match self.failures.get(video) {
                Some(error) => anyhow::bail!("{error}"),
                None => Ok(()),
            }
        }
    }

    async fn collect_outcomes(outcomes: Vec<oneshot::Receiver<Result<()>>>) -> Vec<Result<()>> {
        let mut results = Vec::with_capacity(outcomes.len());
        for outcome in outcomes {
            let result = match outcome.await {
                Ok(result) => result,
                Err(_) => Err(anyhow::anyhow!(
                    "the youtube screen queue stopped before answering"
                )),
            };
            results.push(result);
        }
        results
    }

    #[tokio::test]
    async fn enqueue_batch_continues_after_middle_failure_and_keeps_successful_handed() {
        let shared = test_shared(&["seed"], None);
        let lounge = Arc::new(FakeLounge {
            seen: Mutex::new(Vec::new()),
            failures: HashMap::from([
                ("b".to_owned(), "the youtube screen answered 500"),
                ("c".to_owned(), "the youtube screen answered 503"),
            ]),
        });

        let outcomes = submit_enqueues(
            &shared,
            "tv-1",
            lounge.clone(),
            Vec::from(["a", "b", "c", "d"].map(str::to_owned)),
        );
        let results = collect_outcomes(outcomes).await;

        let queuing = {
            let mut casts = lock(&shared.casts);
            let cast = casts.get_mut("tv-1").unwrap();
            cast.queue = None;
            cast.queuing.take()
        };
        if let Some(queuing) = queuing {
            queuing.await.unwrap();
        }

        assert_eq!(*lock(&lounge.seen), ["a", "b", "c", "d"]);
        assert_eq!(lock(&shared.casts)["tv-1"].handed, ["seed", "a", "d"]);
        assert_eq!(results.len(), 4);
        assert!(results[0].is_ok());
        assert!(format!("{:#}", results[1].as_ref().unwrap_err()).contains("500"));
        assert!(format!("{:#}", results[2].as_ref().unwrap_err()).contains("503"));
        assert!(results[3].is_ok());
    }

    fn test_shared(handed: &[&str], queue: Option<UnboundedSender<QueueItem>>) -> Arc<Shared> {
        rustls::crypto::ring::default_provider()
            .install_default()
            .ok();
        let (out, _events) = unbounded_channel();
        let mut cast = Cast::new(
            Found {
                id: "tv-1".to_owned(),
                name: "Living Room TV".to_owned(),
                kind: DeviceKind::Tv,
                address: SocketAddr::from(([127, 0, 0, 1], 8009)),
            },
            RECEIVERS[0],
        );
        cast.handed = handed.iter().copied().map(str::to_owned).collect();
        cast.queue = queue;
        Arc::new(Shared {
            out,
            http: reqwest::Client::new(),
            account: None,
            remote: "remote-1".to_owned(),
            now: Mutex::new(None),
            casts: Mutex::new(HashMap::from([("tv-1".to_owned(), cast)])),
            asked: Mutex::new(HashMap::new()),
            probes: AtomicU64::new(0),
            term: Arc::new(RwLock::new(Term::default())),
        })
    }

    /// A screen whose first enqueue waits until the sender is used, and which notes every video
    /// and command it is sent in one list.
    struct GatedLounge {
        sent: Arc<Mutex<Vec<String>>>,
        release: Mutex<Option<oneshot::Receiver<()>>>,
    }

    impl Enqueue for GatedLounge {
        async fn enqueue(&self, video: &str) -> Result<()> {
            let release = lock(&self.release).take();
            if let Some(release) = release {
                release.await.ok();
            }
            lock(&self.sent).push(video.to_owned());
            Ok(())
        }
    }

    fn gated(sent: &Arc<Mutex<Vec<String>>>) -> (Arc<GatedLounge>, oneshot::Sender<()>) {
        let (release, gate) = oneshot::channel();
        let lounge = Arc::new(GatedLounge {
            sent: sent.clone(),
            release: Mutex::new(Some(gate)),
        });
        (lounge, release)
    }

    /// Asks the screen for `name` the way `control` does, noting it in `sent` once it is sent.
    async fn command(shared: &Shared, sent: &Arc<Mutex<Vec<String>>>, wait: Wait, name: &str) {
        let sent = sent.clone();
        let name = name.to_owned();
        ordered(shared, "tv-1", wait, async move {
            lock(&sent).push(name);
            Ok(())
        })
        .await
        .unwrap();
    }

    /// Lets the queue of tv-1 run dry and waits for it to stop.
    async fn drain(shared: &Shared) {
        let queuing = {
            let mut casts = lock(&shared.casts);
            let cast = casts.get_mut("tv-1").unwrap();
            cast.queue = None;
            cast.queuing.take()
        };
        queuing.unwrap().await.unwrap();
    }

    #[tokio::test]
    async fn enqueue_batch_through_handoff_worker_isolates_handoff_and_user_failures() {
        let (queue, rest) = unbounded_channel();
        queue.send(QueueItem::Handoff("h1".to_owned())).unwrap();
        queue.send(QueueItem::Handoff("h2".to_owned())).unwrap();
        let shared = test_shared(&["seed", "h1", "h2"], Some(queue));
        let lounge = Arc::new(FakeLounge {
            seen: Mutex::new(Vec::new()),
            failures: HashMap::from([
                ("h1".to_owned(), "handoff failed"),
                ("b".to_owned(), "the youtube screen answered 500"),
                ("c".to_owned(), "the youtube screen answered 503"),
            ]),
        });
        let queuing = tokio::spawn(run_queue(
            shared.clone(),
            "tv-1".to_owned(),
            lounge.clone(),
            rest,
        ));

        let outcomes = submit_enqueues(
            &shared,
            "tv-1",
            lounge.clone(),
            Vec::from(["a", "b", "c", "d"].map(str::to_owned)),
        );
        let results = collect_outcomes(outcomes).await;

        lock(&shared.casts).get_mut("tv-1").unwrap().queue = None;
        queuing.await.unwrap();

        assert_eq!(*lock(&lounge.seen), ["h1", "a", "b", "c", "d"]);
        assert_eq!(lock(&shared.casts)["tv-1"].handed, ["seed", "a", "d"]);
        assert_eq!(results.len(), 4);
        assert!(results[0].is_ok());
        assert!(format!("{:#}", results[1].as_ref().unwrap_err()).contains("500"));
        assert!(format!("{:#}", results[2].as_ref().unwrap_err()).contains("503"));
        assert!(results[3].is_ok());
        assert!(!format!("{:#}", results[1].as_ref().unwrap_err()).contains("handoff"));
    }

    #[tokio::test]
    async fn enqueue_one_does_not_retry_when_handoff_worker_stops_mid_request() {
        struct BlockingLounge {
            seen: Mutex<Vec<String>>,
            entered: Mutex<Option<oneshot::Sender<()>>>,
        }

        impl Enqueue for BlockingLounge {
            async fn enqueue(&self, video: &str) -> Result<()> {
                lock(&self.seen).push(video.to_owned());
                if let Some(entered) = lock(&self.entered).take() {
                    entered.send(()).ok();
                }
                std::future::pending::<Result<()>>().await
            }
        }

        let (queue, rest) = unbounded_channel();
        let (entered_tx, entered_rx) = oneshot::channel();
        let shared = test_shared(&["seed"], Some(queue));
        let lounge = Arc::new(BlockingLounge {
            seen: Mutex::new(Vec::new()),
            entered: Mutex::new(Some(entered_tx)),
        });
        let queuing = tokio::spawn(run_queue(
            shared.clone(),
            "tv-1".to_owned(),
            lounge.clone(),
            rest,
        ));

        let outcomes = submit_enqueues(&shared, "tv-1", lounge.clone(), vec!["a".to_owned()]);

        entered_rx.await.unwrap();
        queuing.abort();

        let results = collect_outcomes(outcomes).await;
        assert_eq!(results.len(), 1);
        assert!(results[0].is_err());
        assert_eq!(*lock(&lounge.seen), ["a"]);
        assert_eq!(lock(&shared.casts)["tv-1"].handed, ["seed"]);
    }

    #[tokio::test]
    async fn pause_and_seek_follow_a_skip_waiting_on_an_enqueue() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let shared = test_shared(&["seed"], None);
        let (lounge, release) = gated(&sent);
        let outcomes = submit_enqueues(&shared, "tv-1", lounge, vec!["u1".to_owned()]);

        // with no skip waiting, play, pause, seek and volume are not held up by the enqueue
        command(&shared, &sent, Wait::Controls, "play").await;
        command(&shared, &sent, Wait::Skip, "next").await;
        command(&shared, &sent, Wait::Controls, "pause").await;
        command(&shared, &sent, Wait::Controls, "seekTo").await;
        assert_eq!(*lock(&sent), ["play"]);

        release.send(()).unwrap();
        collect_outcomes(outcomes).await;
        drain(&shared).await;
        assert_eq!(*lock(&sent), ["play", "u1", "next", "pause", "seekTo"]);
        // once the queue is idle, nothing waits any more
        command(&shared, &sent, Wait::Controls, "play").await;
        assert_eq!(lock(&sent).last().unwrap(), "play");
    }

    #[tokio::test]
    async fn a_pause_after_a_waiting_skip_does_not_wait_for_songs_queued_after_the_skip() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let shared = test_shared(&["seed"], None);
        let (lounge, release) = gated(&sent);
        let mut outcomes = submit_enqueues(&shared, "tv-1", lounge.clone(), vec!["u1".to_owned()]);
        command(&shared, &sent, Wait::Skip, "next").await;
        outcomes.extend(submit_enqueues(
            &shared,
            "tv-1",
            lounge,
            Vec::from(["u2", "u3"].map(str::to_owned)),
        ));
        command(&shared, &sent, Wait::Controls, "pause").await;

        release.send(()).unwrap();
        collect_outcomes(outcomes).await;
        drain(&shared).await;
        assert_eq!(*lock(&sent), ["u1", "next", "pause", "u2", "u3"]);
    }

    #[tokio::test]
    async fn a_pause_does_not_wait_behind_a_skip_a_move_dropped() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let shared = test_shared(&["seed"], None);
        let (lounge, release) = gated(&sent);
        let outcomes = submit_enqueues(&shared, "tv-1", lounge, vec!["u1".to_owned()]);
        command(&shared, &sent, Wait::Skip, "next").await;
        // a transfer to another screen that fails leaves playback here, with the skip dropped
        shared.term.write().await.end();
        command(&shared, &sent, Wait::Controls, "pause").await;
        assert_eq!(*lock(&sent), ["pause"]);

        release.send(()).unwrap();
        collect_outcomes(outcomes).await;
        drain(&shared).await;
        assert_eq!(*lock(&sent), ["pause", "u1"]);
    }

    #[tokio::test]
    async fn nothing_but_the_take_back_acts_on_a_screen_once_playback_moves_back_here() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let shared = test_shared(&["seed"], None);
        let (lounge, release) = gated(&sent);
        let outcomes = submit_enqueues(&shared, "tv-1", lounge, vec!["u1".to_owned()]);
        command(&shared, &sent, Wait::Skip, "next").await;
        // the listener moves playback here, which the worker ends the term for on receipt
        shared.term.write().await.end();
        command(&shared, &sent, Wait::Leave, "take-back").await;
        // what reaches the screen while the take-back waits would land on a screen being left
        command(&shared, &sent, Wait::Controls, "play").await;
        command(&shared, &sent, Wait::Skip, "previous").await;
        command(&shared, &sent, Wait::Controls, "pause").await;
        assert!(lock(&sent).is_empty());

        release.send(()).unwrap();
        collect_outcomes(outcomes).await;
        drain(&shared).await;
        assert_eq!(*lock(&sent), ["u1", "take-back"]);
        assert_eq!(shared.term.read().await.leaving, None);
    }

    #[tokio::test]
    async fn a_screen_taken_back_from_takes_queued_commands_again() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let shared = test_shared(&["seed"], None);
        // a take-back with nothing on its way runs at once
        shared.term.write().await.end();
        command(&shared, &sent, Wait::Leave, "take-back").await;
        // the screen is resumed from its own remote and steered from here again
        let (lounge, release) = gated(&sent);
        let outcomes = submit_enqueues(&shared, "tv-1", lounge, vec!["u1".to_owned()]);
        command(&shared, &sent, Wait::Skip, "next").await;
        command(&shared, &sent, Wait::Controls, "pause").await;

        release.send(()).unwrap();
        collect_outcomes(outcomes).await;
        drain(&shared).await;
        assert_eq!(*lock(&sent), ["take-back", "u1", "next", "pause"]);
    }

    #[tokio::test]
    async fn nothing_waiting_on_a_screen_acts_after_playback_moves_to_another() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let shared = test_shared(&["seed"], None);
        let (lounge, release) = gated(&sent);
        let outcomes = submit_enqueues(&shared, "tv-1", lounge, vec!["u1".to_owned()]);
        command(&shared, &sent, Wait::Skip, "next").await;
        command(&shared, &sent, Wait::Controls, "play").await;
        // a transfer to another screen, which the worker ends the term for on receipt
        shared.term.write().await.end();

        release.send(()).unwrap();
        collect_outcomes(outcomes).await;
        drain(&shared).await;
        assert_eq!(*lock(&sent), ["u1"]);
    }

    /// Runs `action` as tv-1's queued command asked now, the way the screen's queue does.
    async fn queued(
        shared: &Arc<Shared>,
        action: impl Future<Output = Result<()>> + Send + 'static,
    ) -> JoinHandle<()> {
        let asked = Asked {
            action: Box::pin(action),
            moves: shared.term.read().await.moves,
        };
        let shared = shared.clone();
        tokio::spawn(async move { act(&shared, "tv-1", asked, false).await })
    }

    #[tokio::test(start_paused = true)]
    async fn a_command_resent_after_playback_moved_is_dropped() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let shared = test_shared(&["seed"], None);
        let (binding, bind) = oneshot::channel();
        let (rebound, rebinding) = oneshot::channel::<()>();
        let acting = queued(&shared, {
            let sent = sent.clone();
            // the session ran out, so the screen binds again before the command is resent
            crate::lounge::resend(
                async move {
                    binding.send(()).ok();
                    rebinding.await.ok();
                    Ok(())
                },
                async move {
                    lock(&sent).push("play");
                    Ok(())
                },
            )
        })
        .await;
        bind.await.unwrap();
        // a transfer to another screen, which pauses this one, waits out the hold first
        let asked = tokio::time::Instant::now();
        shared.term.write().await.end();
        assert!(asked.elapsed() >= HOLD);
        rebound.send(()).unwrap();
        acting.await.unwrap();
        assert!(lock(&sent).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_move_waits_for_a_resend_that_outlasts_the_hold() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let shared = test_shared(&["seed"], None);
        let (arrived, arriving) = oneshot::channel::<()>();
        let acting = queued(&shared, {
            let sent = sent.clone();
            crate::lounge::resend(async { Ok(()) }, async move {
                lock(&sent).push("play");
                arriving.await.ok();
                Ok(())
            })
        })
        .await;
        tokio::time::sleep(HOLD + Duration::from_secs(1)).await;
        let moving = tokio::spawn({
            let (shared, sent) = (shared.clone(), sent.clone());
            async move {
                shared.term.write().await.end();
                lock(&sent).push("move");
            }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(*lock(&sent), ["play"]);
        arrived.send(()).unwrap();
        acting.await.unwrap();
        moving.await.unwrap();
        assert_eq!(*lock(&sent), ["play", "move"]);
    }

    #[tokio::test]
    async fn submit_enqueues_returns_immediately_while_handoff_is_blocked_and_preserves_order() {
        struct GatedHandoffLounge {
            seen: Mutex<Vec<String>>,
            entered: Mutex<Option<oneshot::Sender<()>>>,
            release: Mutex<Option<oneshot::Receiver<()>>>,
        }

        impl Enqueue for GatedHandoffLounge {
            async fn enqueue(&self, video: &str) -> Result<()> {
                lock(&self.seen).push(video.to_owned());
                if video == "h1" {
                    if let Some(entered) = lock(&self.entered).take() {
                        entered.send(()).ok();
                    }
                    let release = lock(&self.release).take();
                    if let Some(release) = release {
                        release.await.ok();
                    }
                }
                Ok(())
            }
        }

        let (queue, rest) = unbounded_channel();
        queue.send(QueueItem::Handoff("h1".to_owned())).unwrap();
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let mut shared = test_shared(&["seed", "h1"], Some(queue));
        let (out, mut events) = unbounded_channel();
        Arc::get_mut(&mut shared).unwrap().out = out;
        lock(&shared.casts).get_mut("tv-1").unwrap().reported.video = Some("seed".into());
        let lounge = Arc::new(GatedHandoffLounge {
            seen: Mutex::new(Vec::new()),
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(Some(release_rx)),
        });
        let queuing = tokio::spawn(run_queue(
            shared.clone(),
            "tv-1".to_owned(),
            lounge.clone(),
            rest,
        ));

        entered_rx.await.unwrap();

        let mut outcomes = submit_enqueues(
            &shared,
            "tv-1",
            lounge.clone(),
            Vec::from(["u1", "u2"].map(str::to_owned)),
        );
        outcomes.extend(submit_enqueues(
            &shared,
            "tv-1",
            lounge.clone(),
            vec!["u3".to_owned()],
        ));

        let screen = shared.clone();
        let (send, received) = oneshot::channel();
        ordered(&shared, "tv-1", Wait::Leave, async move {
            let state = snapshot(&lock(&screen.casts)["tv-1"]).unwrap();
            send.send(state.upcoming).ok();
            Ok(())
        })
        .await
        .unwrap();

        // Submitting returns immediately while the preceding handoff request is still in flight.
        assert_eq!(outcomes.len(), 3);
        assert!(matches!(
            outcomes[0].try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(*lock(&lounge.seen), ["h1"]);

        release_tx.send(()).unwrap();
        let results = collect_outcomes(outcomes).await;

        lock(&shared.casts).get_mut("tv-1").unwrap().queue = None;
        queuing.await.unwrap();

        assert!(results.iter().all(Result::is_ok));
        assert_eq!(*lock(&lounge.seen), ["h1", "u1", "u2", "u3"]);
        let upcoming = received.await.unwrap();
        assert_eq!(
            upcoming
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            ["h1", "u1", "u2", "u3"]
        );
        let Event::Roster(roster) = events.try_recv().unwrap() else {
            panic!("expected an updated roster");
        };
        assert_eq!(roster.elsewhere.unwrap().state.upcoming, upcoming);
        assert_eq!(
            lock(&shared.casts)["tv-1"].handed,
            ["seed", "h1", "u1", "u2", "u3"]
        );
    }
}
