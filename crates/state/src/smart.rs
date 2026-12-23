use std::sync::Arc;

use anyhow::Result;
use gpui::{App, Context, Entity, Task};
use logic::smart::{self, Feed, Mixed, Seen, Source, Step};
use logic::station::recommendations;
use music::Track;
use music::connect::Shuffle;
use music::features::AiMarks;

use crate::ai_filter::drop_marked;
use crate::{
    AppSettings, Devices, Halt, Io, Network, Origin, Playback, Queue, Session, SessionEvent,
    Whence, join,
};

/// Keeps a queue that shuffles smartly supplied with recommendations. It watches the queue and
/// draws more whenever the ones ahead run short, so nothing else has to ask for them. What it
/// decides it decides from the queue as it is each time it looks: [`Feed`] holds the rules, and
/// this only reads the app, asks them and fetches.
pub struct SmartShuffle {
    playback: Entity<Playback>,
    queue: Entity<Queue>,
    session: Entity<Session>,
    settings: Entity<AppSettings>,
    devices: Entity<Devices>,
    /// The run being supplied and how far its recommendations have been drawn.
    feed: Feed<Run>,
    /// The draw under way. One runs at a time, and dropping it calls it off: the answer does
    /// not land and the request stops on the runtime.
    drawing: Option<Task<()>>,
}

/// One pass through a collection in one queue, which starts with no recommendations of its own.
/// A queue that is replaced or restored is another queue, and one laid out afresh, as by a new
/// loop of repeat all, is another pass, so neither takes what was drawn for the one before.
#[derive(Clone, PartialEq)]
struct Run {
    origin: Origin,
    /// [`logic::queue::Order::replacements`] of the queue.
    queue: u64,
    /// [`logic::queue::Order::layouts`] of the queue.
    layout: u64,
}

impl SmartShuffle {
    pub fn new(
        playback: Entity<Playback>,
        queue: Entity<Queue>,
        session: Entity<Session>,
        settings: Entity<AppSettings>,
        devices: Entity<Devices>,
        network: &Entity<Network>,
        cx: &mut Context<Self>,
    ) -> Self {
        // a song moving on, a session taking the queue over or giving it back and a change of
        // shuffle all edit the queue, so the queue is what says something may have changed
        cx.observe(&queue, |this, _, cx| this.follow(cx)).detach();
        cx.observe(&session, |this, _, cx| this.follow(cx)).detach();
        cx.observe(&devices, |this, _, cx| this.follow(cx)).detach();
        cx.observe(network, |this, _, cx| this.follow(cx)).detach();
        cx.subscribe(&session, |this, _, event, _| {
            if matches!(event, SessionEvent::SignedOut) {
                this.feed = Feed::default();
                this.drawing = None;
            }
        })
        .detach();
        Self {
            playback,
            queue,
            session,
            settings,
            devices,
            feed: Feed::default(),
            drawing: None,
        }
    }

    /// The run there is to supply now, or `None` while the queue does not shuffle smartly or
    /// may not be mixed into.
    fn run(&self, cx: &App) -> Option<Run> {
        let queue = self.queue.read(cx);
        if queue.shuffle_mode() != Shuffle::Smart
            || !self.playback.read(cx).smart_standing(cx).mixes()
        {
            return None;
        }
        Some(Run {
            origin: queue.context_origin()?.clone(),
            queue: queue.replacements(),
            layout: queue.layouts(),
        })
    }

    /// Looks at the queue and the app around it and does what the rules say: nothing, calling
    /// off the draw that is out, or drawing more.
    fn follow(&mut self, cx: &mut Context<Self>) {
        let run = self.run(cx);
        let queue = self.queue.read(cx);
        let step = self.feed.follow(Seen {
            run,
            wants: queue.wants_recommendations(),
            // songs a handover named are still on their way into the queue while it fills
            reachable: !Network::lost(cx) && !self.devices.read(cx).filling(),
            playing: queue.current_uid(),
            drawing: self.drawing.is_some(),
        });
        match step {
            Step::Hold => {}
            Step::Stop => self.drawing = None,
            Step::Draw(source) => self.draw(source, cx),
        }
    }

    /// Fetches the next recommendations for the run being supplied from `source`, replacing
    /// any draw still out.
    fn draw(&mut self, source: Source, cx: &mut Context<Self>) {
        self.drawing = None;
        let Some(run) = self.feed.run().cloned() else {
            return;
        };
        let shelf = run.origin.shelf();
        let session = self.session.read(cx);
        let Some(client) = session.client_of(shelf) else {
            return;
        };
        let features = session.features_of(shelf).clone();
        let settings = self.settings.read(cx);
        let include_videos = settings.include_music_videos();
        let marks: Option<Arc<dyn AiMarks>> = match settings.skip_ai_music() {
            true => features.get(),
            false => None,
        };
        let mixed = mixed(&run.origin, self.queue.read(cx));
        log::debug!("smart shuffle: drawing recommendations");
        let work = Io::global(cx).spawn(async move {
            let (mut tracks, next) =
                smart::draw(&*client, &features, &mixed, source, include_videos).await?;
            drop_marked(marks, &mut tracks).await;
            anyhow::Ok((tracks, next))
        });
        let halt = Halt::of(&work);
        self.drawing = Some(cx.spawn(async move |this, cx| {
            let _halt = halt;
            let drawn = join(work).await;
            this.update(cx, |this, cx| this.land(&run, drawn, cx)).ok();
        }));
    }

    /// Takes the answer of the draw for `run`. One that comes back after the queue became
    /// another, started a new pass or stopped being mixed into is thrown away, and so is one
    /// that comes back while a handover's songs are still being read in, which nothing else may
    /// add to. A draw that fails is noted, and the rules say when the next one may be tried.
    ///
    /// An answer that comes back after the network went still lands: it is for this run, and
    /// the songs are already here. The look that follows starts no other draw while offline.
    fn land(
        &mut self,
        run: &Run,
        drawn: Result<(Vec<Track>, Option<Source>)>,
        cx: &mut Context<Self>,
    ) {
        self.drawing = None;
        if self.run(cx).as_ref() != Some(run) || self.devices.read(cx).filling() {
            log::debug!("smart shuffle: the queue moved on while its recommendations were drawn");
            return self.follow(cx);
        }
        let queue = self.queue.read(cx);
        let (mut tracks, next) = match drawn {
            Ok(drawn) => drawn,
            Err(error) => {
                log::warn!("smart shuffle: cannot draw recommendations: {error:#}");
                self.feed.failed(run, queue.current_uid());
                return crate::noted(&error, cx);
            }
        };
        // a queue that wants nothing now takes nothing, as while it waits for an Undo on offer:
        // the answer is thrown away uncounted, and the same stretch is drawn again once it wants
        if !queue.wants_recommendations() {
            log::debug!("smart shuffle: the queue wants no recommendations now");
            return self.follow(cx);
        }
        // the videos setting may have changed while the draw was out
        recommendations(&mut tracks, self.settings.read(cx).include_music_videos());
        // the queue leaves out what it holds and what the collection has as it takes them
        let origin = run.origin.clone();
        let mixed = self
            .queue
            .update(cx, |queue, cx| queue.recommend(tracks, origin, cx));
        log::debug!("smart shuffle: mixed in {mixed} new songs");
        self.feed.landed(run, mixed, next);
        self.follow(cx);
    }
}

/// What recommendations are drawn for. The liked songs have no id, so the queue's own copy of
/// them stands for the collection. So it does for a playlist of the connected account, which is
/// read whole through its sign-in with a search for every video in it, as only a press is
/// reason for.
fn mixed(origin: &Origin, queue: &Queue) -> Mixed {
    match origin.whence {
        Whence::Playlist if !origin.is_linked() => Mixed::Playlist(origin.id.as_str().to_owned()),
        _ => Mixed::Songs(queue.collection().cloned().collect()),
    }
}
