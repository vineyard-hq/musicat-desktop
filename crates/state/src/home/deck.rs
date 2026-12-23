//! Quick picks after the recent items: which rows are on the page, which wait for the page to
//! go out of sight, and which the next run starts from. Nothing here draws, fetches or writes.
//! `Home` tells the deck what happened and does what it answers.
//!
//! Two things are kept apart on purpose. What is shown changes only while the page is out of
//! sight, or where no picks were, so nothing moves under the listener's eyes. What is kept for
//! the next run follows what the deck is heading for at once, so quitting from the page loses
//! nothing.

use std::collections::HashSet;
use std::rc::Rc;

use logic::home::mixable;
use music::{Album, GenreItem, ItemId, Track, TrackId};
use serde::{Deserialize, Serialize};

/// One row of Quick picks after the recent ones.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Pick {
    pub(super) item: GenreItem,
    /// Whether the library held the row itself when a mix took it: one of its songs, or one of
    /// its saved albums. A later run checks such a row against the library. Any other row, a
    /// song the radio brought or an album one of the mix's songs is on, stands until that run's
    /// own mix takes its place.
    #[serde(default)]
    pub(super) own: bool,
}

impl Pick {
    /// A song the library does not vouch for: one the provider picked, one off its shelves or
    /// one a radio brought.
    pub(super) fn beyond(track: Track) -> Self {
        Self {
            item: GenreItem::Track(track),
            own: false,
        }
    }
}

/// Where a list of picks came from, which decides what may take its place.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Source {
    /// No picks at all.
    #[default]
    Nothing,
    /// The provider's own picks, from its feed or from the feed kept for it. No mix replaces
    /// them, and that holds for the ones a kept feed brought too: they stand for the page load
    /// even when this run's feed then comes without picks.
    Provider,
    /// A mix an earlier run kept, and whether this run's library was checked against it. It
    /// stands unchecked until the library is listed, and checked until this run's mix is made.
    Kept { checked: bool },
    /// Songs off the feed's shelves, standing in until the library has songs to mix.
    Shelves,
    /// The mix this run made, which stays for the run.
    Mixed,
}

/// What the library holds, as far as checking a kept mix and making a new one need to know.
pub(super) struct Shelved<'a> {
    pub(super) songs: &'a [Track],
    pub(super) albums: &'a [Album],
    /// Whether this run's provider listed the songs whole, so a song missing from them is gone.
    pub(super) songs_listed: bool,
    /// The same for the saved albums.
    pub(super) albums_listed: bool,
    /// Whether the saved albums are still on their way, neither come nor failed.
    pub(super) albums_awaited: bool,
    /// Whether no song or album is still arriving page by page, so a mix made now is made from
    /// all of them.
    pub(super) whole: bool,
}

impl Shelved<'_> {
    /// Whether the library has a song a mix could hold.
    fn has_songs(&self) -> bool {
        self.songs
            .iter()
            .any(|song| song.playable && song.id.is_some())
    }
}

/// The picks of one page load. See the module for the two things it keeps apart.
#[derive(Default)]
pub(super) struct Deck {
    /// The rows on the page.
    shown: Rc<Vec<Pick>>,
    source: Source,
    /// What takes the place of the rows on the page once it is out of sight.
    held: Option<(Rc<Vec<Pick>>, Source)>,
    visible: bool,
    /// Whether the newest lot of this run's feed carries picks of the provider's own, on the
    /// page already or waiting to land, so no mix is made that they would throw away.
    promised: bool,
    /// Whether this run made its mix, which it does once.
    mixed: bool,
    /// Whether this page load settled what the next run starts from where it has no mix to
    /// keep: a kept mix was checked against the library, or the library was listed whole and
    /// has nothing to mix. Until then whatever mix is kept already stays kept.
    settled: bool,
}

impl Deck {
    /// The rows on the page.
    pub(super) fn shown(&self) -> &Rc<Vec<Pick>> {
        &self.shown
    }

    /// Forgets the picks of the page load that ended. Whether the page is in view stays.
    pub(super) fn clear(&mut self) {
        *self = Self {
            visible: self.visible,
            ..Self::default()
        };
    }

    /// Tells the deck whether the page is on screen. Out of sight, what was held back lands.
    pub(super) fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
        if !visible && let Some((picks, source)) = self.held.take() {
            self.show(picks, source);
        }
    }

    /// Puts up the picks of a kept feed: the provider's, or else the mix kept with it. Picks
    /// this run already put up stay, since they are newer than anything kept. The provider's
    /// then stand for the page load, whatever this run's feed brings, see [`Source::Provider`].
    pub(super) fn restore(&mut self, picks: Option<Vec<Track>>, mix: Option<Vec<Pick>>) {
        if !self.shown.is_empty() || self.held.is_some() {
            return;
        }
        match (sent(picks), mix) {
            (Some(picks), _) => self.show(Rc::new(beyond(picks)), Source::Provider),
            (None, Some(mix)) => self.show(Rc::new(mix), Source::Kept { checked: false }),
            (None, None) => {}
        }
    }

    /// Notes whether the newest lot of this run's feed carries the provider's own `picks`, and
    /// says so. While it does, nothing waits to take the place of the rows on the page but
    /// those picks. A list with no picks in it promises nothing, see [`sent`].
    pub(super) fn promise(&mut self, picks: Option<&[Track]>) -> bool {
        self.promised = picks.is_some_and(|picks| !picks.is_empty());
        if self.promised {
            self.held = None;
        }
        self.promised
    }

    /// Puts the provider's own picks on the page. `Home` lets them land in view only where they
    /// go on from the rows already there. A list with no picks in it changes nothing, and
    /// leaves the library free to fill in.
    pub(super) fn provide(&mut self, picks: Vec<Track>) {
        let Some(picks) = sent(Some(picks)) else {
            self.promised = false;
            return;
        };
        self.promised = true;
        self.held = None;
        self.show(Rc::new(beyond(picks)), Source::Provider);
    }

    /// Checks a kept mix against the library, once, when the songs are listed whole and the
    /// saved albums have come or failed. A song or saved album the library held and no longer
    /// holds leaves the mix, see [`standing`], and so does what the radio brought once the
    /// library has no song left for it to be like, see [`rooted`]. What is kept follows at
    /// once. The rows in view stay until the page is out of sight.
    pub(super) fn check(&mut self, library: &Shelved) {
        let (picks, source) = self.heading();
        if source != (Source::Kept { checked: false })
            || !library.songs_listed
            || library.albums_awaited
        {
            return;
        }
        let albums = library.albums_listed.then_some(library.albums);
        let mut standing = standing(picks, library.songs, albums);
        if !library.has_songs() {
            standing = rooted(&standing);
        }
        self.settled = true;
        self.replace(Rc::new(standing), Source::Kept { checked: true });
    }

    /// Decides what follows for picks no provider sent, and says whether a mix of the library
    /// is to be made now. `flying` says one is on its way already, and `shelves` gives the
    /// playable songs on the feed's shelves of a provider whose picks may be taken from them.
    ///
    /// A mix is made once per page load, from a library that is all in, in place of no picks,
    /// of a kept mix that was checked or of picks off the shelves. A library without a song
    /// makes no mix of songs: where there are no picks, the songs off the shelves stand in, and
    /// only where there are none of those either do its saved albums make a mix alone.
    ///
    /// Whether the library has anything a mix would hold is asked of the library handed in, each
    /// time, see [`mixable`]: nothing is remembered about an earlier one, so a library that
    /// changes is mixed as soon as it has something. One that was listed whole this run and has
    /// nothing settles that the next run starts without a mix, see [`Deck::undecided`]. One
    /// still on its way, or one that failed to list, settles nothing.
    pub(super) fn plan(
        &mut self,
        library: &Shelved,
        flying: bool,
        shelves: impl FnOnce() -> Vec<Track>,
    ) -> bool {
        let (_, source) = self.heading();
        let open = matches!(
            source,
            Source::Nothing | Source::Kept { checked: true } | Source::Shelves
        );
        if self.promised || self.mixed || flying || !open || !library.whole {
            return false;
        }
        if !library.has_songs() {
            if source == Source::Shelves {
                return false;
            }
            if source == Source::Nothing {
                let shelves = shelves();
                if !shelves.is_empty() {
                    self.replace(Rc::new(beyond(shelves)), Source::Shelves);
                    return false;
                }
            }
        }
        // no song, and no saved album but singles: a mix would come out empty
        if !mixable(library.songs, library.albums) {
            self.settled |= library.songs_listed && library.albums_listed;
            return false;
        }
        true
    }

    /// Takes the mix this run made. It goes on the page at once where no picks are and when the
    /// page is out of sight, and waits for that otherwise. Picks the provider sent meanwhile
    /// stay for good.
    ///
    /// [`Deck::plan`] asks for a mix only of a library that has something to mix, so an empty
    /// one is not expected. Should one come all the same, it counts as this page load's mix and
    /// is not asked for again, whatever the library holds: the same library would give the same.
    pub(super) fn mixed(&mut self, mix: Vec<Pick>) {
        if mix.is_empty() {
            self.mixed = true;
            return;
        }
        if self.promised || self.heading().1 == Source::Provider {
            return;
        }
        self.mixed = true;
        self.replace(Rc::new(mix), Source::Mixed);
    }

    /// Takes the songs off the feed's shelves again, for shelves that changed, where such songs
    /// are the picks and the page is out of sight.
    pub(super) fn reshelve(&mut self, shelves: impl FnOnce() -> Vec<Track>) {
        if !self.visible && self.heading().1 == Source::Shelves {
            self.held = None;
            self.show(Rc::new(beyond(shelves())), Source::Shelves);
        }
    }

    /// The mix the next run starts from: the one this run made, even while it still waits for
    /// the page to go out of sight, or else the one an earlier run kept, without what left it.
    /// `None` where the picks are the provider's, which its feed keeps, or songs off the
    /// shelves, which the kept shelves bring back.
    pub(super) fn kept(&self) -> Option<&Rc<Vec<Pick>>> {
        let (picks, source) = self.heading();
        let mix = matches!(source, Source::Kept { .. } | Source::Mixed);
        (mix && !self.promised && !picks.is_empty()).then_some(picks)
    }

    /// Whether this page load has not come to its picks yet: none were put up, none are
    /// promised, no kept mix was checked and the library has not been listed whole with nothing
    /// to mix. Whatever mix is kept already then stays kept, so a page that is reloaded and left
    /// before its mix is made loses nothing. Once the library is listed whole and empty it is
    /// decided: no mix, so the songs a listener removed do not come back on the next run.
    pub(super) fn undecided(&self) -> bool {
        let (_, source) = self.heading();
        source == Source::Nothing && !self.promised && !self.settled
    }

    /// The picks the deck is heading for: what waits for the page to go out of sight, or else
    /// what is on it.
    fn heading(&self) -> (&Rc<Vec<Pick>>, Source) {
        match &self.held {
            Some((picks, source)) => (picks, *source),
            None => (&self.shown, self.source),
        }
    }

    /// Has `picks` take the place of what the deck was heading for: at once where the page is
    /// out of sight or shows no picks, and once it is out of sight otherwise. The same rows
    /// under another source change nothing on the page.
    fn replace(&mut self, picks: Rc<Vec<Pick>>, source: Source) {
        let source = sourced(&picks, source);
        match self.visible && !self.shown.is_empty() && *picks != *self.shown {
            true => self.held = Some((picks, source)),
            false => {
                self.held = None;
                self.show(picks, source);
            }
        }
    }

    /// Puts `picks` on the page as they are.
    fn show(&mut self, picks: Rc<Vec<Pick>>, source: Source) {
        self.source = sourced(&picks, source);
        // rows that are the same stay the list they were, so nothing is drawn again for them
        if *picks != *self.shown {
            self.shown = picks;
        }
    }
}

/// The source of `picks`: none at all for an empty list, wherever it came from.
fn sourced(picks: &[Pick], source: Source) -> Source {
    match picks.is_empty() {
        true => Source::Nothing,
        false => source,
    }
}

/// The provider's own picks, where it sent any. A provider that names the shelf and puts no
/// song on it has sent none, so an empty list is the same as no list wherever picks are taken,
/// promised or kept, and the library fills in as it does for a provider with no such shelf.
pub(super) fn sent(picks: Option<Vec<Track>>) -> Option<Vec<Track>> {
    picks.filter(|picks| !picks.is_empty())
}

/// Songs as picks the library does not vouch for.
pub(super) fn beyond(tracks: Vec<Track>) -> Vec<Pick> {
    tracks.into_iter().map(Pick::beyond).collect()
}

/// Whether the provider's `tracks` go on from the `picks` on the page, so putting them there
/// only adds rows at the end.
pub(super) fn continues(tracks: &[Track], picks: &[Pick]) -> bool {
    tracks.len() >= picks.len()
        && picks
            .iter()
            .zip(tracks)
            .all(|(pick, track)| matches!(&pick.item, GenreItem::Track(shown) if shown == track))
}

/// The rows of a `mix`, each marked with whether the library it was mixed from holds it: one of
/// its `songs`, or one of its saved `albums`.
pub(super) fn marked(mix: Vec<GenreItem>, songs: &[Track], albums: &[Album]) -> Vec<Pick> {
    let songs: HashSet<&TrackId> = songs.iter().filter_map(|song| song.id.as_ref()).collect();
    let albums: HashSet<&ItemId> = albums.iter().map(|album| &album.id).collect();
    mix.into_iter()
        .map(|item| {
            let own = match &item {
                GenreItem::Track(track) => track.id.as_ref().is_some_and(|id| songs.contains(id)),
                GenreItem::Album(album) => albums.contains(&album.id),
                _ => false,
            };
            Pick { item, own }
        })
        .collect()
}

/// The rows of a kept mix that still stand now that the library is in. A row the library held
/// when the mix was made leaves once the library no longer holds it: a song against `songs`, a
/// saved album against `albums`, which is `None` when this run did not list them whole and so
/// cannot tell. Every other row stands until this run's mix takes the place of the kept one:
/// the radio brought it, and the library never held it to drop it.
fn standing(picks: &[Pick], songs: &[Track], albums: Option<&[Album]>) -> Vec<Pick> {
    let songs: HashSet<&TrackId> = songs.iter().filter_map(|song| song.id.as_ref()).collect();
    let albums: Option<HashSet<&ItemId>> =
        albums.map(|albums| albums.iter().map(|album| &album.id).collect());
    picks
        .iter()
        .filter(|pick| match (&pick.item, pick.own) {
            (_, false) => true,
            (GenreItem::Track(track), true) => {
                track.id.as_ref().is_some_and(|id| songs.contains(id))
            }
            (GenreItem::Album(album), true) => albums
                .as_ref()
                .is_none_or(|albums| albums.contains(&album.id)),
            (_, true) => true,
        })
        .cloned()
        .collect()
}

/// What stays of a kept mix once the library has no song left: the rows the library held
/// itself, its saved albums, while what the radio brought has nothing left to be like.
fn rooted(picks: &[Pick]) -> Vec<Pick> {
    picks.iter().filter(|pick| pick.own).cloned().collect()
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;
    use std::time::Duration;

    use music::{Album, GenreItem, ItemId, ReleaseType, Track, TrackId};

    use super::{Deck, Pick, Shelved, Source, beyond, continues, marked, rooted, sent, standing};

    fn track(index: usize) -> Track {
        Track {
            id: Some(TrackId::from(format!("track-{index}"))),
            name: format!("Track {index}"),
            playable: true,
            duration: Duration::from_secs(180),
            ..Default::default()
        }
    }

    fn album(index: usize) -> Album {
        Album {
            id: ItemId::provider(format!("album-{index}")),
            name: format!("Album {index}"),
            ..Album::default()
        }
    }

    /// A saved single, which no mix takes.
    fn single(index: usize) -> Album {
        Album {
            release_type: ReleaseType::Single,
            ..album(index)
        }
    }

    fn own(item: GenreItem) -> Pick {
        Pick { item, own: true }
    }

    /// A kept mix of a library song, a saved album, a song the radio brought and the album
    /// that one is on.
    fn kept_mix() -> Vec<Pick> {
        vec![
            own(GenreItem::Track(track(1))),
            own(GenreItem::Album(album(1))),
            Pick::beyond(track(50)),
            Pick {
                item: GenreItem::Album(album(60)),
                own: false,
            },
        ]
    }

    fn names(picks: &[Pick]) -> Vec<String> {
        picks
            .iter()
            .map(|pick| match &pick.item {
                GenreItem::Track(track) => track.name.clone(),
                GenreItem::Album(album) => album.name.clone(),
                _ => String::new(),
            })
            .collect()
    }

    /// A library listed whole this run.
    fn listed<'a>(songs: &'a [Track], albums: &'a [Album]) -> Shelved<'a> {
        Shelved {
            songs,
            albums,
            songs_listed: true,
            albums_listed: true,
            albums_awaited: false,
            whole: true,
        }
    }

    /// The last run's library, shown while this run's is read behind it.
    fn snapshot<'a>(songs: &'a [Track], albums: &'a [Album]) -> Shelved<'a> {
        Shelved {
            songs_listed: false,
            albums_listed: false,
            albums_awaited: true,
            ..listed(songs, albums)
        }
    }

    fn none() -> Vec<Track> {
        Vec::new()
    }

    /// A mix of `count` library songs, as `marked` hands it over.
    fn mix(count: usize) -> Vec<Pick> {
        (100..100 + count)
            .map(|index| own(GenreItem::Track(track(index))))
            .collect()
    }

    #[test]
    fn a_library_with_no_picks_gets_one_mix_which_lands_at_once() {
        let songs = [track(1), track(2)];
        let library = snapshot(&songs, &[]);
        let mut deck = Deck::default();
        deck.set_visible(true);

        assert!(deck.plan(&library, false, none));
        assert!(!deck.plan(&library, true, none), "one is on its way");
        deck.mixed(mix(3));
        assert_eq!(deck.shown().len(), 3, "rows appear where there were none");
        assert_eq!(deck.kept().map(|kept| kept.len()), Some(3));
        assert!(!deck.plan(&library, false, none), "one mix per page load");
    }

    #[test]
    fn a_library_still_arriving_page_by_page_is_not_mixed() {
        let songs = [track(1)];
        let arriving = Shelved {
            whole: false,
            ..snapshot(&songs, &[])
        };
        let mut deck = Deck::default();
        assert!(!deck.plan(&arriving, false, none));
        assert!(deck.plan(&snapshot(&songs, &[]), false, none));
    }

    #[test]
    fn a_kept_mix_stands_unchecked_until_the_library_is_listed() {
        let songs = [track(1)];
        let saved = [album(1)];
        let mut deck = Deck::default();
        deck.restore(None, Some(kept_mix()));
        deck.set_visible(true);

        // the last run's library says nothing about what was dropped since
        let stale = snapshot(&songs, &saved);
        deck.check(&stale);
        assert!(!deck.plan(&stale, false, none));
        assert_eq!(deck.shown().len(), 4);
        // it is kept on with the feed all the same, so a run that never lists loses nothing
        assert_eq!(deck.kept().map(|kept| kept.len()), Some(4));

        // songs listed, albums still on their way: not yet
        let half = Shelved {
            songs_listed: true,
            ..snapshot(&songs, &saved)
        };
        deck.check(&half);
        assert!(!deck.plan(&half, false, none));

        let whole = listed(&songs, &saved);
        deck.check(&whole);
        assert!(deck.plan(&whole, false, none), "checked, so this run mixes");
    }

    #[test]
    fn the_check_changes_what_is_kept_at_once_and_what_is_in_view_only_out_of_sight() {
        let mut deck = Deck::default();
        deck.restore(None, Some(kept_mix()));
        deck.set_visible(true);
        let before = deck.shown().clone();

        // the song was unliked and the album unsaved since the mix was made
        let songs = [track(2)];
        deck.check(&listed(&songs, &[]));

        assert!(Rc::ptr_eq(deck.shown(), &before), "nothing leaves in view");
        assert_eq!(
            names(deck.kept().unwrap()),
            ["Track 50", "Album 60"],
            "the next run starts without them, whatever the page is doing"
        );

        deck.set_visible(false);
        assert_eq!(names(deck.shown()), ["Track 50", "Album 60"]);
    }

    #[test]
    fn a_check_that_drops_nothing_holds_nothing_back() {
        let songs = [track(1)];
        let saved = [album(1)];
        let mut deck = Deck::default();
        deck.restore(None, Some(kept_mix()));
        deck.set_visible(true);
        let before = deck.shown().clone();

        deck.check(&listed(&songs, &saved));
        assert!(Rc::ptr_eq(deck.shown(), &before));
        assert!(Rc::ptr_eq(deck.kept().unwrap(), &before));
    }

    #[test]
    fn saved_albums_outlast_an_emptied_song_list_in_view_and_between_runs() {
        let mut deck = Deck::default();
        deck.restore(None, Some(kept_mix()));
        deck.set_visible(true);
        let before = deck.shown().clone();

        // the songs came whole and there are none, and the albums could not be listed
        let library = Shelved {
            albums_listed: false,
            ..listed(&[], &[])
        };
        deck.check(&library);
        assert!(!deck.plan(&library, false, none), "nothing to mix from");

        assert!(Rc::ptr_eq(deck.shown(), &before), "nothing leaves in view");
        // quitting from the page now, the next run still has the saved album, and not what
        // the radio brought to a library that has no song left
        assert_eq!(names(deck.kept().unwrap()), ["Album 1"]);

        deck.set_visible(false);
        assert_eq!(names(deck.shown()), ["Album 1"]);
        assert_eq!(names(deck.kept().unwrap()), ["Album 1"]);
    }

    #[test]
    fn saved_albums_alone_are_mixed_again_and_swapped_out_of_sight() {
        let saved = [album(1), album(2)];
        let mut deck = Deck::default();
        deck.restore(None, Some(vec![own(GenreItem::Album(album(1)))]));
        deck.set_visible(true);

        let library = listed(&[], &saved);
        deck.check(&library);
        assert!(deck.plan(&library, false, none));
        let again = vec![
            own(GenreItem::Album(album(2))),
            own(GenreItem::Album(album(1))),
        ];
        deck.mixed(again);

        assert_eq!(names(deck.shown()), ["Album 1"], "the deck in view stays");
        assert_eq!(names(deck.kept().unwrap()), ["Album 2", "Album 1"]);
        deck.set_visible(false);
        assert_eq!(names(deck.shown()), ["Album 2", "Album 1"]);
    }

    #[test]
    fn this_runs_mix_waits_behind_a_kept_one_in_view_and_is_kept_meanwhile() {
        let songs = [track(1)];
        let saved = [album(1)];
        let library = listed(&songs, &saved);
        let mut deck = Deck::default();
        deck.restore(None, Some(kept_mix()));
        deck.set_visible(true);
        let before = deck.shown().clone();

        deck.check(&library);
        assert!(deck.plan(&library, false, none));
        deck.mixed(mix(5));

        assert!(Rc::ptr_eq(deck.shown(), &before));
        assert_eq!(deck.kept().map(|kept| kept.len()), Some(5));
        assert!(
            !deck.plan(&library, false, none),
            "and it is not made again"
        );

        deck.set_visible(false);
        assert_eq!(deck.shown().len(), 5);
        // coming back to the page changes nothing
        deck.set_visible(true);
        assert_eq!(deck.shown().len(), 5);
    }

    #[test]
    fn out_of_sight_a_mix_lands_as_soon_as_it_is_made() {
        let songs = [track(1)];
        let library = listed(&songs, &[]);
        let mut deck = Deck::default();
        deck.restore(None, Some(kept_mix()));

        deck.check(&library);
        assert_eq!(names(deck.shown()), ["Track 1", "Track 50", "Album 60"]);
        assert!(deck.plan(&library, false, none));
        deck.mixed(mix(5));
        assert_eq!(deck.shown().len(), 5);
    }

    #[test]
    fn no_mix_is_made_while_the_providers_own_picks_wait_to_land() {
        let songs = [track(1)];
        let saved = [album(1)];
        let library = listed(&songs, &saved);
        let mut deck = Deck::default();
        deck.restore(None, Some(kept_mix()));
        deck.set_visible(true);
        deck.check(&library);

        // the feed brought picks that cannot land over the deck in view
        assert!(deck.promise(Some(&[track(7)])));
        assert!(!deck.plan(&library, false, none));
        assert!(deck.kept().is_none(), "the feed keeps the provider's picks");
        // a mix that was on its way is of no use any more
        deck.mixed(mix(5));
        assert_eq!(deck.shown().len(), 4);

        deck.set_visible(false);
        deck.provide(vec![track(7), track(8)]);
        assert_eq!(names(deck.shown()), ["Track 7", "Track 8"]);
        assert!(!deck.plan(&library, false, none));
        assert!(deck.kept().is_none());
    }

    #[test]
    fn a_promise_a_later_lot_takes_back_frees_the_mix_where_no_picks_landed() {
        let songs = [track(1)];
        let library = snapshot(&songs, &[]);
        let mut deck = Deck::default();
        assert!(deck.promise(Some(&[track(7)])));
        assert!(!deck.plan(&library, false, none));
        assert!(!deck.promise(None));
        assert!(deck.plan(&library, false, none));
    }

    #[test]
    fn an_empty_list_of_provider_picks_is_no_picks() {
        let songs = [track(1)];
        let library = snapshot(&songs, &[]);
        assert_eq!(sent(Some(Vec::new())), None);
        assert_eq!(sent(Some(vec![track(7)])), Some(vec![track(7)]));

        // the provider named the shelf and put no song on it: the library fills in
        let mut deck = Deck::default();
        assert!(!deck.promise(Some(&[])));
        deck.provide(Vec::new());
        assert!(deck.undecided());
        assert!(deck.plan(&library, false, none));
        deck.mixed(mix(3));
        assert_eq!(deck.shown().len(), 3);
        assert_eq!(deck.kept().map(|kept| kept.len()), Some(3));

        // and so do the songs off the shelves of a library without songs
        let mut deck = Deck::default();
        deck.promise(Some(&[]));
        deck.provide(Vec::new());
        assert!(!deck.plan(&listed(&[], &[]), false, || vec![track(8)]));
        assert_eq!(names(deck.shown()), ["Track 8"]);

        // an empty list takes no rows off the page and withdraws an earlier promise
        let mut deck = Deck::default();
        deck.restore(None, Some(kept_mix()));
        deck.promise(Some(&[track(7)]));
        deck.provide(Vec::new());
        assert_eq!(deck.shown().len(), 4);
        let saved = [album(1)];
        let whole = listed(&songs, &saved);
        deck.check(&whole);
        assert!(deck.plan(&whole, false, none));

        // a kept feed that carries one is read as having none, so its mix goes up
        let mut deck = Deck::default();
        deck.restore(Some(Vec::new()), Some(kept_mix()));
        assert_eq!(deck.shown().len(), 4);
        assert_eq!(deck.source, Source::Kept { checked: false });
    }

    #[test]
    fn the_providers_kept_picks_are_no_mix_to_check_or_replace() {
        let songs = [track(1)];
        let library = listed(&songs, &[]);
        let mut deck = Deck::default();
        deck.restore(Some(vec![track(7)]), Some(kept_mix()));

        deck.check(&library);
        assert!(!deck.plan(&library, false, none));
        assert_eq!(names(deck.shown()), ["Track 7"]);
        assert!(deck.kept().is_none());

        // they stand for the page load, even once this run's feed came without picks and the
        // page was left
        assert!(!deck.promise(None));
        deck.set_visible(true);
        deck.set_visible(false);
        assert!(!deck.plan(&library, false, none));
        assert_eq!(names(deck.shown()), ["Track 7"]);
    }

    #[test]
    fn a_kept_feed_read_late_leaves_this_runs_picks_alone() {
        let songs = [track(1)];
        let library = snapshot(&songs, &[]);
        let mut deck = Deck::default();
        deck.set_visible(true);
        assert!(deck.plan(&library, false, none));
        deck.mixed(mix(3));

        deck.restore(None, Some(kept_mix()));
        assert_eq!(deck.shown().len(), 3);
        deck.restore(Some(vec![track(7)]), None);
        assert_eq!(deck.shown().len(), 3);
    }

    #[test]
    fn a_mix_started_before_the_kept_one_was_read_waits_behind_it() {
        let songs = [track(1)];
        let library = snapshot(&songs, &[]);
        let mut deck = Deck::default();
        deck.set_visible(true);
        assert!(deck.plan(&library, false, none));

        deck.restore(None, Some(kept_mix()));
        deck.mixed(mix(3));
        assert_eq!(deck.shown().len(), 4, "the kept mix stays in view");
        assert_eq!(deck.kept().map(|kept| kept.len()), Some(3));
        deck.set_visible(false);
        assert_eq!(deck.shown().len(), 3);
    }

    #[test]
    fn songs_off_the_shelves_stand_in_for_a_library_without_songs() {
        let saved = [album(1)];
        let empty = listed(&[], &saved);
        let shelves = || vec![track(7), track(8)];
        let mut deck = Deck::default();
        deck.set_visible(true);

        assert!(!deck.plan(&empty, false, shelves));
        assert_eq!(names(deck.shown()), ["Track 7", "Track 8"]);
        assert!(deck.kept().is_none(), "the kept shelves bring them back");
        assert!(
            !deck.plan(&empty, false, shelves),
            "albums do not replace them"
        );

        // new shelves change them only out of sight
        deck.reshelve(|| vec![track(9)]);
        assert_eq!(names(deck.shown()), ["Track 7", "Track 8"]);

        // saved songs arrive: a mix of them takes their place, out of sight
        let songs = [track(1)];
        let library = listed(&songs, &saved);
        assert!(deck.plan(&library, false, shelves));
        deck.mixed(mix(4));
        assert_eq!(names(deck.shown()), ["Track 7", "Track 8"]);
        deck.set_visible(false);
        assert_eq!(deck.shown().len(), 4);
        deck.reshelve(|| vec![track(9)]);
        assert_eq!(deck.shown().len(), 4, "a mix is not songs off the shelves");
    }

    #[test]
    fn shelves_that_changed_out_of_sight_bring_their_songs() {
        let empty = listed(&[], &[]);
        let mut deck = Deck::default();
        assert!(!deck.plan(&empty, false, || vec![track(7)]));
        deck.reshelve(|| vec![track(9)]);
        assert_eq!(names(deck.shown()), ["Track 9"]);
    }

    #[test]
    fn saved_albums_make_a_mix_alone_only_without_songs_on_the_shelves() {
        let saved = [album(1)];
        let library = listed(&[], &saved);
        assert!(Deck::default().plan(&library, false, none));
        assert!(!Deck::default().plan(&library, false, || vec![track(7)]));

        // singles only: a mix would come out empty, so none is asked for
        let singles = [single(1), single(2)];
        assert!(!Deck::default().plan(&listed(&[], &singles), false, none));
        assert!(!Deck::default().plan(&listed(&[], &[]), false, none));
    }

    #[test]
    fn a_kept_mix_the_library_left_nothing_of_gives_way_to_the_shelves_out_of_sight() {
        let mut deck = Deck::default();
        deck.restore(None, Some(vec![own(GenreItem::Track(track(1)))]));
        deck.set_visible(true);
        let before = deck.shown().clone();

        let empty = listed(&[], &[]);
        deck.check(&empty);
        assert!(!deck.plan(&empty, false, || vec![track(7)]));
        assert!(Rc::ptr_eq(deck.shown(), &before), "the song stays in view");
        assert!(deck.kept().is_none(), "and is not kept for the next run");

        deck.set_visible(false);
        assert_eq!(names(deck.shown()), ["Track 7"]);
    }

    #[test]
    fn clearing_starts_over_and_remembers_whether_the_page_is_in_view() {
        let songs = [track(1)];
        let library = snapshot(&songs, &[]);
        let mut deck = Deck::default();
        deck.set_visible(true);
        assert!(deck.plan(&library, false, none));
        deck.mixed(mix(3));
        deck.promise(Some(&[track(7)]));

        deck.clear();
        assert!(deck.shown().is_empty());
        assert!(deck.kept().is_none());
        assert!(
            deck.plan(&library, false, none),
            "a new page load mixes again"
        );
        // still in view: a kept mix restored now holds this run's mix back
        deck.restore(None, Some(kept_mix()));
        deck.mixed(mix(3));
        assert_eq!(deck.shown().len(), 4);
    }

    #[test]
    fn a_mix_marks_what_the_library_holds() {
        let songs = [track(1), track(2)];
        let saved = [album(1)];
        let mix = vec![
            GenreItem::Track(track(1)),
            GenreItem::Track(track(50)),
            GenreItem::Album(album(1)),
            GenreItem::Album(album(60)),
        ];

        let own: Vec<bool> = marked(mix, &songs, &saved)
            .into_iter()
            .map(|pick| pick.own)
            .collect();
        assert_eq!(own, [true, false, true, false]);
    }

    #[test]
    fn a_kept_mix_loses_what_the_library_dropped_and_keeps_what_the_radio_brought() {
        let mut kept = kept_mix();
        kept.insert(1, own(GenreItem::Track(track(2))));
        kept.insert(3, own(GenreItem::Album(album(2))));
        // song 2 was unliked and album 2 unsaved since the mix was made
        let songs = [track(1), track(3)];
        let saved = [album(1)];

        let checked = standing(&kept, &songs, Some(&saved));
        assert_eq!(
            names(&checked),
            ["Track 1", "Album 1", "Track 50", "Album 60"]
        );

        // albums that were not listed whole this run cannot tell which were unsaved
        let unlisted = standing(&kept, &songs, None);
        assert_eq!(
            names(&unlisted),
            ["Track 1", "Album 1", "Album 2", "Track 50", "Album 60"]
        );

        // an emptied library leaves only what it never held, which then goes with its songs
        let emptied = standing(&kept, &[], Some(&[]));
        assert_eq!(names(&emptied), ["Track 50", "Album 60"]);
        assert!(rooted(&emptied).is_empty());
        assert_eq!(names(&rooted(&unlisted)), ["Track 1", "Album 1", "Album 2"]);
    }

    #[test]
    fn the_provider_picks_only_grow_what_is_on_the_page() {
        let shown = beyond(vec![track(1), track(2)]);
        let longer = [track(1), track(2), track(3)];
        let other = [track(2), track(1), track(3)];

        assert!(continues(&longer, &shown));
        assert!(continues(&longer, &[]));
        assert!(!continues(&other, &shown));
        assert!(!continues(&longer[..1], &shown));
        // a mix with an album in it is never what the provider sent
        let mixed = [Pick::beyond(track(1)), own(GenreItem::Album(album(1)))];
        assert!(!continues(&longer, &mixed));
    }

    #[test]
    fn a_page_load_that_has_not_come_to_its_picks_leaves_the_kept_mix_as_it_was() {
        let songs = [track(1)];
        let library = snapshot(&songs, &[]);
        let mut deck = Deck::default();
        assert!(deck.undecided());
        // a mix on its way decides nothing yet
        assert!(deck.plan(&library, false, none));
        assert!(deck.undecided() && deck.kept().is_none());
        deck.mixed(mix(3));
        assert!(!deck.undecided() && deck.kept().is_some());

        // a reload starts over, and the mix kept before it stays kept until the next is made
        deck.clear();
        assert!(deck.undecided());

        // picks of the provider's own, songs off the shelves and a kept mix the library left
        // nothing of each settle that no mix is kept
        deck.promise(Some(&[track(7)]));
        assert!(!deck.undecided());
        deck.clear();
        assert!(!deck.plan(&listed(&[], &[]), false, || vec![track(7)]));
        assert!(!deck.undecided());
        deck.clear();
        deck.restore(None, Some(vec![own(GenreItem::Track(track(1)))]));
        assert!(!deck.undecided());
        deck.check(&listed(&[], &[]));
        assert!(deck.shown().is_empty());
        assert!(!deck.undecided() && deck.kept().is_none());
    }

    #[test]
    fn a_reload_over_a_library_listed_empty_settles_on_no_mix() {
        let songs = [track(1)];
        let mut deck = Deck::default();
        assert!(deck.plan(&snapshot(&songs, &[]), false, none));
        deck.mixed(mix(3));
        assert!(deck.kept().is_some());

        // the listener removes their last songs and albums and refreshes the page, so the mix
        // kept before is never put up again to be checked
        deck.clear();
        assert!(deck.undecided());

        // the last run's library, or one still on its way, says nothing yet
        assert!(!deck.plan(&snapshot(&[], &[]), false, none));
        assert!(deck.undecided());
        // nor does one whose songs or albums failed to list
        let failed = Shelved {
            albums_listed: false,
            ..listed(&[], &[])
        };
        assert!(!deck.plan(&failed, false, none));
        let failed = Shelved {
            songs_listed: false,
            ..listed(&[], &[])
        };
        assert!(!deck.plan(&failed, false, none));
        assert!(deck.undecided());

        // both listed whole and both empty, no picks of the provider's and no songs on the
        // shelves: no mix, and the one kept before is not carried on
        assert!(!deck.plan(&listed(&[], &[]), false, none));
        assert!(!deck.undecided());
        assert!(deck.kept().is_none());

        // songs saved later in the same page load are still mixed and kept
        assert!(deck.plan(&listed(&songs, &[]), false, none));
        deck.mixed(mix(2));
        assert_eq!(deck.kept().map(|kept| kept.len()), Some(2));
    }

    #[test]
    fn a_kept_mix_restored_over_a_library_listed_empty_settles_on_no_mix() {
        let mut deck = Deck::default();
        deck.restore(None, Some(kept_mix()));
        deck.set_visible(true);

        let empty = listed(&[], &[]);
        deck.check(&empty);
        assert!(!deck.plan(&empty, false, none));
        assert_eq!(
            deck.shown().len(),
            4,
            "the rows in view stay until it is left"
        );
        assert!(!deck.undecided());
        assert!(deck.kept().is_none());

        deck.set_visible(false);
        assert!(deck.shown().is_empty());
        assert!(!deck.undecided());
        assert!(deck.kept().is_none());
    }

    #[test]
    fn a_library_of_singles_settles_on_no_mix_once_it_is_listed() {
        // saved albums that are all singles: the rule would give an empty mix, so none is made
        let saved = [single(1)];
        let stale = snapshot(&[], &saved);
        let mut deck = Deck::default();

        // the last run's library decides nothing
        assert!(!deck.plan(&stale, false, none));
        assert!(deck.undecided());

        // this run lists the same library whole: no mix, and none is carried on
        assert!(!deck.plan(&listed(&[], &saved), false, none));
        assert!(!deck.undecided());
        assert!(deck.kept().is_none());
    }

    #[test]
    fn an_album_in_place_of_a_single_is_mixed_though_the_counts_are_the_same() {
        let mut deck = Deck::default();
        deck.set_visible(true);

        // the last run's library: no song and one single, nothing to mix
        let before = [single(1)];
        assert!(!deck.plan(&snapshot(&[], &before), false, none));
        assert!(deck.undecided());

        // this run lists no song and one album a mix takes: as many of each as before
        let after = [album(2)];
        let library = listed(&[], &after);
        assert!(deck.plan(&library, false, none));
        deck.mixed(vec![own(GenreItem::Album(album(2)))]);
        assert_eq!(
            names(deck.shown()),
            ["Album 2"],
            "it shows where no picks were"
        );
        assert_eq!(names(deck.kept().unwrap()), ["Album 2"]);
        assert!(!deck.undecided());

        // the same the other way round within one page load: listed with only the single, the
        // deck settles on no mix, and the album saved after that is mixed all the same
        let mut deck = Deck::default();
        assert!(!deck.plan(&listed(&[], &before), false, none));
        assert!(!deck.undecided());
        assert!(deck.plan(&library, false, none));
        deck.mixed(vec![own(GenreItem::Album(album(2)))]);
        assert_eq!(names(deck.kept().unwrap()), ["Album 2"]);

        // behind a kept mix in view it waits as any mix does, and is kept meanwhile
        let mut deck = Deck::default();
        deck.restore(None, Some(vec![own(GenreItem::Album(album(2)))]));
        deck.set_visible(true);
        let more = [album(2), album(3)];
        let library = listed(&[], &more);
        deck.check(&library);
        assert!(deck.plan(&library, false, none));
        deck.mixed(vec![
            own(GenreItem::Album(album(3))),
            own(GenreItem::Album(album(2))),
        ]);
        assert_eq!(names(deck.shown()), ["Album 2"]);
        assert_eq!(names(deck.kept().unwrap()), ["Album 3", "Album 2"]);
    }

    #[test]
    fn an_empty_mix_is_this_page_loads_mix_and_is_not_asked_for_again() {
        let songs = [track(1)];
        let library = listed(&songs, &[]);
        let mut deck = Deck::default();
        assert!(deck.plan(&library, false, none));
        deck.mixed(Vec::new());
        assert!(deck.shown().is_empty());
        assert!(!deck.plan(&library, false, none));
        // nothing was decided about the mix kept before
        assert!(deck.undecided() && deck.kept().is_none());

        deck.clear();
        assert!(deck.plan(&library, false, none));
    }

    #[test]
    fn a_source_is_told_by_its_rows() {
        let mut deck = Deck::default();
        deck.restore(None, Some(Vec::new()));
        assert_eq!(deck.source, Source::Nothing);
        deck.restore(None, Some(kept_mix()));
        assert_eq!(deck.source, Source::Kept { checked: false });
    }
}
