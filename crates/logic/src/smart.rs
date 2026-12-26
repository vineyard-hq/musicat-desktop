//! The rules of smart shuffle, which mixes songs a shuffled collection lacks in with its own.
//! [`crate::queue::Order`] decides where they go. This decides whether a queue may be mixed into
//! at all, where the songs come from and when the next ones are asked for.

use anyhow::{Context as _, Result};
use music::connect::Shuffle;
use music::features::{CollectionRadio, Radio};
use music::{Features, MusicApi, RadioSeed, Track};

use crate::station::{self, dry_after, ran_dry};

/// How many draws in a row may fail before the supply of one run is let go.
pub const FAILED_LIMIT: u8 = 3;

/// How many draws may start while one row plays. Recommendations reach twelve rows ahead, one
/// after every three of the collection's songs, so filling that takes three of them, and a draw
/// that lands mixes in at least one or is counted dry: three draws are what one fill can need.
/// A queue that does not move on, as one restored and left paused, is asked for no more.
pub const ROW_DRAWS: u8 = 3;

/// What smart shuffle asks of the app around a queue before it mixes into it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Standing {
    /// Whether the queue plays a collection recommendations go with: a playlist or the liked
    /// songs.
    pub collection: bool,
    /// Whether the provider of that collection seeds a radio to recommend from.
    pub radio: bool,
    /// Whether a listen together session plays through the queue.
    pub together: bool,
    /// Whether another device has playback.
    pub elsewhere: bool,
}

impl Standing {
    /// Whether recommendations may be mixed into the queue now.
    pub fn mixes(self) -> bool {
        self.collection && self.radio && !self.together && !self.elsewhere
    }

    /// How a queue set to `mode` shuffles as far as the listener can tell. Smart shuffle left on
    /// over a queue it cannot mix into is plain shuffle until it can again.
    pub fn shown(self, mode: Shuffle) -> Shuffle {
        match mode {
            Shuffle::Smart if !self.mixes() => Shuffle::On,
            mode => mode,
        }
    }

    /// What a press on the shuffle button moves on to from what it shows: off, shuffle, smart
    /// shuffle and off again, leaving smart shuffle out where it cannot mix.
    pub fn after(self, shown: Shuffle) -> Shuffle {
        match shown {
            Shuffle::Off => Shuffle::On,
            Shuffle::On if self.mixes() => Shuffle::Smart,
            Shuffle::On | Shuffle::Smart => Shuffle::Off,
        }
    }
}

/// What recommendations are drawn for.
#[derive(Clone, Debug, PartialEq)]
pub enum Mixed {
    /// A playlist by its provider's id.
    Playlist(String),
    /// The collection's own songs, for one no provider builds a radio from by an id, such as
    /// the liked songs, or one that costs too much to read again.
    Songs(Vec<Track>),
}

/// Where the next recommendations come from: the start of the collection's radio, or where its
/// last stretch left off.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Source(Option<station::Next>);

/// How far the recommendations for one run of a collection have been drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Supply {
    next: Option<Source>,
    /// How many draws in a row brought nothing new.
    dry: u8,
    /// Whether anything new came since the supply last started from its beginning.
    fruitful: bool,
    /// How many draws in a row failed.
    failed: u8,
    /// The row that played when the supply last drew, and how many draws started while it
    /// played. A row gets [`ROW_DRAWS`] of them, and none after one that failed, so a radio that
    /// is down is asked once a song rather than on every change of the queue.
    row: Option<String>,
    drawn: u8,
}

impl Default for Supply {
    fn default() -> Self {
        Self {
            next: Some(Source::default()),
            dry: 0,
            fruitful: false,
            failed: 0,
            row: None,
            drawn: 0,
        }
    }
}

impl Supply {
    /// What to draw from next while the row `playing` plays. `None` once nothing new is left,
    /// and once that row has had its draws, until another row plays.
    pub fn next(&self, playing: Option<&str>) -> Option<&Source> {
        match self.row.as_deref() == playing && self.drawn >= ROW_DRAWS {
            true => None,
            false => self.next.as_ref(),
        }
    }

    /// Notes that a draw starts while the row `playing` plays.
    pub fn started(&mut self, playing: Option<&str>) {
        if self.row.as_deref() != playing {
            self.row = playing.map(str::to_owned);
            self.drawn = 0;
        }
        self.drawn = self.drawn.saturating_add(1);
    }

    /// Notes a draw that mixed `fresh` songs into the queue and goes on at `next`. A supply that
    /// ran out starts over, since the radio is seeded differently each time, unless the whole of
    /// it brought nothing new.
    pub fn landed(&mut self, fresh: usize, next: Option<Source>) {
        self.failed = 0;
        self.dry = dry_after(self.dry, fresh);
        self.fruitful |= fresh > 0;
        self.next = match next {
            _ if ran_dry(self.dry) => None,
            None if self.fruitful => {
                self.fruitful = false;
                Some(Source::default())
            }
            next => next,
        };
    }

    /// Notes a draw that failed while the row `playing` played. It is tried again from the same
    /// place once another row plays, and the supply is let go after [`FAILED_LIMIT`] in a row.
    pub fn failed(&mut self, playing: Option<&str>) {
        self.failed = self.failed.saturating_add(1);
        self.row = playing.map(str::to_owned);
        self.drawn = ROW_DRAWS;
        if self.failed >= FAILED_LIMIT {
            self.next = None;
        }
    }
}

/// What the queue and the app around it show at one moment, which is all [`Feed`] decides from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen<'a, R> {
    /// The run that may be mixed into: one pass through one collection. `None` while the queue
    /// does not shuffle smartly or may not be mixed into.
    pub run: Option<R>,
    /// Whether the queue is short of recommendations ahead.
    pub wants: bool,
    /// Whether a draw could reach the provider and land: the network is there and nothing else
    /// is still filling the queue.
    pub reachable: bool,
    /// The row playing.
    pub playing: Option<&'a str>,
    /// Whether a draw is out.
    pub drawing: bool,
}

/// What to do about the recommendations at one moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing. A draw that is out stays out.
    Hold,
    /// Call off the draw that is out, if there is one, and start none.
    Stop,
    /// Call off the draw that is out, if there is one, and draw from here.
    Draw(Source),
}

/// Keeps the supply of the run being mixed into and says when to draw. `R` names a run, and two
/// runs that differ never share a supply, so nothing drawn for one is asked for or counted in
/// another.
#[derive(Clone, Debug)]
pub struct Feed<R> {
    supply: Option<(R, Supply)>,
}

impl<R> Default for Feed<R> {
    fn default() -> Self {
        Self { supply: None }
    }
}

impl<R: PartialEq> Feed<R> {
    /// The run being supplied.
    pub fn run(&self) -> Option<&R> {
        self.supply.as_ref().map(|(run, _)| run)
    }

    /// What to do now. With no run the supply is let go, and a new run starts a new one, either
    /// of which calls off a draw still out for the run before. A draw still out is also called
    /// off once the queue wants no recommendations, as after a clear or while an Undo is on offer.
    /// One draw is out at a time, and none starts while the queue wants nothing, the provider
    /// cannot be reached, the row playing has had its draws or the supply has nothing left to
    /// give. A draw it asks for is counted as started.
    pub fn follow(&mut self, seen: Seen<'_, R>) -> Step {
        let Some(run) = seen.run else {
            self.supply = None;
            return Step::Stop;
        };
        let stale = self.run() != Some(&run);
        if stale {
            self.supply = Some((run, Supply::default()));
        }
        if !seen.wants {
            return Step::Stop;
        }
        let drawing = seen.drawing && !stale;
        let source = self
            .supply
            .as_mut()
            .filter(|_| !drawing && seen.reachable)
            .and_then(|(_, supply)| {
                let source = supply.next(seen.playing)?.clone();
                supply.started(seen.playing);
                Some(source)
            });
        match (source, stale) {
            (Some(source), _) => Step::Draw(source),
            (None, true) => Step::Stop,
            (None, false) => Step::Hold,
        }
    }

    /// Notes that the draw for `run` mixed `fresh` songs in and goes on at `next`. A draw for
    /// any other run than the one supplied is not counted.
    pub fn landed(&mut self, run: &R, fresh: usize, next: Option<Source>) {
        if let Some((_, supply)) = self.supply.as_mut().filter(|(held, _)| held == run) {
            supply.landed(fresh, next);
        }
    }

    /// Notes that the draw for `run` failed while the row `playing` played. A draw for any
    /// other run than the one supplied is not counted.
    pub fn failed(&mut self, run: &R, playing: Option<&str>) {
        if let Some((_, supply)) = self.supply.as_mut().filter(|(held, _)| held == run) {
            supply.failed(playing);
        }
    }
}

/// Whether a provider with `features` has anything to recommend songs from.
pub fn offered(features: &Features) -> bool {
    features.has::<dyn Radio>()
}

/// Draws recommendations for `mixed` from `source`, with where the next ones come from. They are
/// the collection's radio, without the videos and the songs that may be videos unless
/// `include_videos` is set, the way a station leaves them out.
pub async fn draw(
    client: &dyn MusicApi,
    features: &Features,
    mixed: &Mixed,
    source: Source,
    include_videos: bool,
) -> Result<(Vec<Track>, Option<Source>)> {
    let radio = features
        .get::<dyn Radio>()
        .context("the provider seeds no radio")?;
    let from = source.0.as_ref();
    let (mut tracks, next) = match mixed {
        Mixed::Playlist(id) => {
            let native = features.get::<dyn CollectionRadio>();
            station::collection_radio(
                client,
                &*radio,
                native.as_deref(),
                RadioSeed::Playlist,
                id,
                from,
            )
            .await?
        }
        Mixed::Songs(songs) => station::songs_radio(&*radio, songs, from).await?,
    };
    // a song whose kind is still unknown may be a video, so it is left out rather than looked up
    station::recommendations(&mut tracks, include_videos);
    Ok((tracks, next.map(|next| Source(Some(next)))))
}

#[cfg(test)]
mod tests {
    use music::connect::Shuffle;

    use super::{FAILED_LIMIT, Feed, ROW_DRAWS, Seen, Source, Standing, Step, Supply};
    use crate::station::{DRY_LIMIT, Next};

    const MIXES: Standing = Standing {
        collection: true,
        radio: true,
        together: false,
        elsewhere: false,
    };

    fn on(blend: usize) -> Source {
        Source(Some(Next::Blend {
            seeds: Vec::new().into(),
            at: blend,
        }))
    }

    fn seen(run: Option<u8>) -> Seen<'static, u8> {
        Seen {
            run,
            wants: true,
            reachable: true,
            playing: Some("row"),
            drawing: false,
        }
    }

    #[test]
    fn a_queue_is_mixed_into_only_when_everything_allows_it() {
        assert!(MIXES.mixes());
        for standing in [
            Standing {
                collection: false,
                ..MIXES
            },
            Standing {
                radio: false,
                ..MIXES
            },
            Standing {
                together: true,
                ..MIXES
            },
            Standing {
                elsewhere: true,
                ..MIXES
            },
        ] {
            assert!(!standing.mixes(), "{standing:?}");
        }
    }

    #[test]
    fn the_button_cycles_through_smart_shuffle_only_where_it_mixes() {
        assert_eq!(MIXES.after(Shuffle::Off), Shuffle::On);
        assert_eq!(MIXES.after(Shuffle::On), Shuffle::Smart);
        assert_eq!(MIXES.after(Shuffle::Smart), Shuffle::Off);
        let session = Standing {
            together: true,
            ..MIXES
        };
        assert_eq!(session.after(Shuffle::Off), Shuffle::On);
        assert_eq!(session.after(Shuffle::On), Shuffle::Off);
    }

    #[test]
    fn smart_shuffle_left_on_shows_as_plain_shuffle_where_it_cannot_mix() {
        let album = Standing {
            collection: false,
            ..MIXES
        };
        assert_eq!(album.shown(Shuffle::Smart), Shuffle::On);
        assert_eq!(album.shown(Shuffle::On), Shuffle::On);
        assert_eq!(album.shown(Shuffle::Off), Shuffle::Off);
        assert_eq!(MIXES.shown(Shuffle::Smart), Shuffle::Smart);
        // a press on what shows as plain shuffle then goes to off, never on to smart shuffle
        assert_eq!(album.after(album.shown(Shuffle::Smart)), Shuffle::Off);
    }

    #[test]
    fn a_supply_that_ran_out_starts_over_once_it_brought_something() {
        let mut supply = Supply::default();
        supply.landed(5, Some(on(0)));
        supply.landed(0, None);
        assert_eq!(supply.next(None), Some(&Source::default()));
        supply.landed(0, None);
        assert_eq!(supply.next(None), None);
    }

    #[test]
    fn a_supply_that_keeps_bringing_nothing_is_let_go() {
        let mut supply = Supply::default();
        for _ in 0..DRY_LIMIT {
            assert!(supply.next(None).is_some());
            supply.landed(0, Some(on(0)));
        }
        assert_eq!(supply.next(None), None);
    }

    #[test]
    fn a_failed_draw_waits_for_another_song_and_goes_on_where_it_was() {
        let mut supply = Supply::default();
        supply.landed(2, Some(on(3)));
        supply.failed(Some("first"));
        assert_eq!(supply.next(Some("first")), None);
        assert_eq!(supply.next(Some("second")), Some(&on(3)));
        // a draw that lands ends the count of failures, and goes on from where it got to
        supply.started(Some("second"));
        supply.landed(1, Some(on(6)));
        assert_eq!(supply.next(Some("second")), Some(&on(6)));
    }

    #[test]
    fn a_row_gets_only_so_many_draws_however_long_it_plays() {
        let mut feed = Feed::default();
        let mut asked = 0;
        // a queue restored and left paused changes again and again while one row waits
        for _ in 0..20 {
            if let Step::Draw(_) = feed.follow(seen(Some(1))) {
                asked += 1;
                feed.landed(&1, 1, Some(on(asked)));
            }
        }
        assert_eq!(asked, usize::from(ROW_DRAWS));

        // the next row gets its own
        let next = Seen {
            playing: Some("next"),
            ..seen(Some(1))
        };
        assert!(matches!(feed.follow(next), Step::Draw(_)));
    }

    #[test]
    fn a_draw_that_lands_offline_starts_no_other() {
        let mut feed = Feed::default();
        assert_eq!(feed.follow(seen(Some(1))), Step::Draw(Source::default()));
        feed.landed(&1, 1, Some(on(3)));
        let offline = Seen {
            reachable: false,
            ..seen(Some(1))
        };
        assert_eq!(feed.follow(offline), Step::Hold);
        assert_eq!(feed.follow(seen(Some(1))), Step::Draw(on(3)));
    }

    #[test]
    fn a_supply_whose_draws_keep_failing_is_let_go() {
        let mut supply = Supply::default();
        for row in 0..FAILED_LIMIT {
            let row = row.to_string();
            assert!(supply.next(Some(&row)).is_some());
            supply.failed(Some(&row));
        }
        assert_eq!(supply.next(Some("later")), None);
    }

    #[test]
    fn nothing_is_drawn_without_a_run_and_a_draw_out_is_called_off() {
        let mut feed = Feed::default();
        assert_eq!(feed.follow(seen(Some(1))), Step::Draw(Source::default()));
        assert_eq!(
            feed.follow(Seen {
                drawing: true,
                ..seen(None)
            }),
            Step::Stop
        );
        assert_eq!(feed.run(), None);
    }

    #[test]
    fn one_draw_is_out_at_a_time() {
        let mut feed = Feed::default();
        assert_eq!(feed.follow(seen(Some(1))), Step::Draw(Source::default()));
        let out = Seen {
            drawing: true,
            ..seen(Some(1))
        };
        assert_eq!(feed.follow(out.clone()), Step::Hold);
        assert_eq!(feed.follow(out), Step::Hold);
    }

    #[test]
    fn nothing_is_drawn_while_nothing_is_wanted_or_the_provider_is_out_of_reach() {
        let mut feed = Feed::default();
        let full = Seen {
            wants: false,
            ..seen(Some(1))
        };
        assert_eq!(feed.follow(full), Step::Stop);
        let offline = Seen {
            reachable: false,
            ..seen(Some(1))
        };
        assert_eq!(feed.follow(offline), Step::Hold);
        assert_eq!(feed.follow(seen(Some(1))), Step::Draw(Source::default()));
    }

    #[test]
    fn a_new_run_starts_its_own_supply_and_calls_off_the_draw_of_the_last() {
        let mut feed = Feed::default();
        feed.follow(seen(Some(1)));
        feed.landed(&1, 4, Some(on(3)));
        assert_eq!(feed.follow(seen(Some(1))), Step::Draw(on(3)));
        // the draw for the first run is still out when the second begins
        let out = Seen {
            drawing: true,
            ..seen(Some(2))
        };
        assert_eq!(feed.follow(out), Step::Draw(Source::default()));
        // and with nothing wanted it is called off all the same
        let mut feed = Feed::default();
        feed.follow(seen(Some(1)));
        let full = Seen {
            drawing: true,
            wants: false,
            ..seen(Some(2))
        };
        assert_eq!(feed.follow(full), Step::Stop);
    }

    #[test]
    fn an_answer_for_another_run_is_not_counted() {
        let mut feed = Feed::default();
        feed.follow(seen(Some(2)));
        feed.landed(&1, 4, Some(on(3)));
        feed.failed(&1, Some("row"));
        assert_eq!(feed.follow(seen(Some(2))), Step::Draw(Source::default()));
    }

    #[test]
    fn a_failing_radio_is_asked_once_a_song_and_then_no_more() {
        let mut feed = Feed::default();
        let mut asked = 0;
        for row in 0..10 {
            let row = row.to_string();
            // the queue changes several times while one song plays
            for _ in 0..4 {
                let now = Seen {
                    playing: Some(&row),
                    ..seen(Some(1))
                };
                if let Step::Draw(_) = feed.follow(now) {
                    asked += 1;
                    feed.failed(&1, Some(&row));
                }
            }
        }
        assert_eq!(asked, usize::from(FAILED_LIMIT));
    }

    #[test]
    fn a_radio_that_brings_nothing_new_stops_being_asked() {
        let mut feed = Feed::default();
        let mut asked = 0;
        while let Step::Draw(_) = feed.follow(seen(Some(1))) {
            asked += 1;
            feed.landed(&1, 0, Some(on(asked)));
            assert!(asked <= usize::from(DRY_LIMIT), "asked without end");
        }
        assert_eq!(asked, usize::from(DRY_LIMIT));
    }

    #[test]
    fn a_draw_in_flight_is_called_off_when_the_queue_stops_wanting_recommendations() {
        let mut feed = Feed::default();
        assert_eq!(feed.follow(seen(Some(1))), Step::Draw(Source::default()));
        // a clear or an Undo offer makes wants false while the draw is still out
        assert_eq!(
            feed.follow(Seen {
                wants: false,
                drawing: true,
                ..seen(Some(1))
            }),
            Step::Stop
        );
        assert_eq!(feed.run(), Some(&1));
        // once the queue wants recommendations again, as after Undo, it draws again
        assert_eq!(feed.follow(seen(Some(1))), Step::Draw(Source::default()));
    }
}
