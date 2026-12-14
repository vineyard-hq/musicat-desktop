//! What a listener's profile holds and how its cards are arranged: the cards in two columns and a
//! hidden shelf, the time range of a top list, who a card is meant for, a draft of the identity,
//! and the top tracks and artists counted from the plays a device kept. Nothing here knows where
//! a profile is stored, so a desktop prototype and a future account-backed profile share it.

use std::collections::HashMap;
use std::sync::Arc;

use music::Track;

/// The longest display name a profile takes.
pub const NAME_MAX: usize = 64;
/// The longest bio a profile takes.
pub const BIO_MAX: usize = 300;
/// The shortest and longest handle a profile takes.
pub const HANDLE_LEN: std::ops::RangeInclusive<usize> = 3..=30;

const DAY: i64 = 24 * 60 * 60;

/// One card a profile can show. A profile holds each kind once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CardKind {
    NowPlaying,
    TopTracks,
    TopArtists,
    Recent,
    PinnedPlaylists,
    SavedAlbums,
}

impl CardKind {
    pub const ALL: [CardKind; 6] = [
        CardKind::NowPlaying,
        CardKind::TopTracks,
        CardKind::TopArtists,
        CardKind::Recent,
        CardKind::PinnedPlaylists,
        CardKind::SavedAlbums,
    ];

    /// Whether the card lists the most played over a time range the owner picks.
    pub fn ranged(self) -> bool {
        matches!(self, CardKind::TopTracks | CardKind::TopArtists)
    }
}

/// The span of plays a top list counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Range {
    Week,
    #[default]
    Month,
    All,
}

impl Range {
    pub const ALL: [Range; 3] = [Range::Week, Range::Month, Range::All];

    /// The earliest play, in Unix seconds, the range counts at `now`, or `None` for every play.
    pub fn since(self, now: i64) -> Option<i64> {
        match self {
            Range::Week => Some(now - 7 * DAY),
            Range::Month => Some(now - 30 * DAY),
            Range::All => None,
        }
    }
}

/// Who a card is meant for once profiles can be seen by others.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Visibility {
    #[default]
    Everyone,
    Friends,
}

/// A step the owner moves a card by, from its menu: the keyboard's way to do what a drag does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Move {
    Up,
    Down,
    Across,
}

/// One of the four columns a card can stand in: the two shown, or the two of the hidden section
/// only the owner sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Column {
    pub hidden: bool,
    /// The left column is 0 and the right one 1.
    pub index: usize,
}

impl Column {
    pub const fn shown(index: usize) -> Self {
        Self {
            hidden: false,
            index,
        }
    }

    pub const fn hidden(index: usize) -> Self {
        Self {
            hidden: true,
            index,
        }
    }
}

/// Where the cards sit: two columns shown top to bottom, and the two columns of the hidden
/// section only the owner sees. Every kind is in exactly one place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    pub columns: [Vec<CardKind>; 2],
    pub hidden: [Vec<CardKind>; 2],
}

impl Default for Layout {
    /// Every card starts shown, in the usual order, so a new profile opens on what its owner
    /// listens to and they hide what they would rather keep to themselves.
    fn default() -> Self {
        Self::all_shown()
    }
}

impl Layout {
    /// Every card shown in the usual order.
    pub fn all_shown() -> Self {
        Self {
            columns: arranged(),
            hidden: [Vec::new(), Vec::new()],
        }
    }

    pub fn column(&self, column: Column) -> &[CardKind] {
        match column.hidden {
            true => &self.hidden[column.index],
            false => &self.columns[column.index],
        }
    }

    fn column_mut(&mut self, column: Column) -> &mut Vec<CardKind> {
        match column.hidden {
            true => &mut self.hidden[column.index],
            false => &mut self.columns[column.index],
        }
    }

    /// The column and row of a card, shown or hidden.
    pub fn locate(&self, kind: CardKind) -> Option<(Column, usize)> {
        [
            Column::shown(0),
            Column::shown(1),
            Column::hidden(0),
            Column::hidden(1),
        ]
        .into_iter()
        .find_map(|column| {
            self.column(column)
                .iter()
                .position(|card| *card == kind)
                .map(|row| (column, row))
        })
    }

    /// The column and row of a shown card, or `None` for a hidden one.
    pub fn place(&self, kind: CardKind) -> Option<(usize, usize)> {
        self.locate(kind)
            .filter(|(column, _)| !column.hidden)
            .map(|(column, row)| (column.index, row))
    }

    pub fn is_hidden(&self, kind: CardKind) -> bool {
        self.locate(kind).is_some_and(|(column, _)| column.hidden)
    }

    /// Whether no card is shown, which leaves the owner a place to drag one back to.
    pub fn nothing_shown(&self) -> bool {
        self.columns.iter().all(Vec::is_empty)
    }

    /// Whether `step` would move `kind` anywhere, so a menu can leave out a step that would not.
    pub fn can_move(&self, kind: CardKind, step: Move) -> bool {
        let Some((column, row)) = self.place(kind) else {
            return false;
        };
        match step {
            Move::Up => row > 0,
            Move::Down => row + 1 < self.columns[column].len(),
            Move::Across => true,
        }
    }

    /// Moves a shown card one row up or down its column, or to the end of the other column.
    pub fn moved(&self, kind: CardKind, step: Move) -> Self {
        let mut next = self.clone();
        let Some((column, row)) = self.place(kind) else {
            return next;
        };
        match step {
            Move::Up if row > 0 => next.columns[column].swap(row, row - 1),
            Move::Down if row + 1 < self.columns[column].len() => {
                next.columns[column].swap(row, row + 1)
            }
            Move::Across => {
                next.columns[column].remove(row);
                next.columns[1 - column].push(kind);
            }
            _ => {}
        }
        next
    }

    /// Puts a shown card at the end of the shorter hidden column.
    pub fn hide(&self, kind: CardKind) -> Self {
        match self.is_hidden(kind) {
            true => self.clone(),
            false => self.at_column_end(kind, Column::hidden(shorter(&self.hidden))),
        }
    }

    /// Brings a hidden card back, at the end of the shorter shown column.
    pub fn show(&self, kind: CardKind) -> Self {
        match self.is_hidden(kind) {
            true => self.at_column_end(kind, Column::shown(shorter(&self.columns))),
            false => self.clone(),
        }
    }

    /// Trades the places of two cards.
    pub fn swapped(&self, a: CardKind, b: CardKind) -> Self {
        let mut next = self.clone();
        let (Some((from, row)), Some((to, other))) = (self.locate(a), self.locate(b)) else {
            return next;
        };
        next.column_mut(from)[row] = b;
        next.column_mut(to)[other] = a;
        next
    }

    /// Takes `kind` out and puts it just before `target`.
    pub fn inserted_before(&self, kind: CardKind, target: CardKind) -> Self {
        if kind == target || self.locate(kind).is_none() {
            return self.clone();
        }
        let mut next = self.without(kind);
        let Some((column, row)) = next.locate(target) else {
            return self.clone();
        };
        next.column_mut(column).insert(row, kind);
        next
    }

    /// Takes `kind` out and puts it last in `column`.
    pub fn at_column_end(&self, kind: CardKind, column: Column) -> Self {
        if self.locate(kind).is_none() {
            return self.clone();
        }
        let mut next = self.without(kind);
        next.column_mut(column).push(kind);
        next
    }

    fn without(&self, kind: CardKind) -> Self {
        let mut next = self.clone();
        for cards in next.columns.iter_mut().chain(next.hidden.iter_mut()) {
            cards.retain(|card| *card != kind);
        }
        next
    }

    /// The shown cards in one column for a narrow profile, read across the rows of the two.
    pub fn single(&self) -> Vec<CardKind> {
        interleaved(&self.columns)
    }

    /// The hidden cards in one column for a narrow profile, read across the rows of the two.
    pub fn single_hidden(&self) -> Vec<CardKind> {
        interleaved(&self.hidden)
    }
}

/// What the pointer is over while a card is dragged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Over {
    /// The dragged card's own place, or nothing a card can land on.
    Nothing,
    /// Another card.
    Card(CardKind),
    /// The room under the last card of a column.
    ColumnEnd(Column),
    /// Anywhere in or near the hidden section, away from its cards and the room under them.
    Hidden,
}

/// A card the owner drags to a new place. Every place it is shown at is worked out from the
/// layout the drag started with, so passing over cards on the way never shuffles the others.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Drag {
    pub card: CardKind,
    pub start: Layout,
    /// The card it last traded places with, which takes its place back when passed over again.
    pub swapped: Option<CardKind>,
}

impl Drag {
    pub fn new(card: CardKind, start: Layout) -> Self {
        Self {
            card,
            start,
            swapped: None,
        }
    }

    /// The layout to show while the pointer is `over`, or `None` to leave it as it is. Over a card
    /// on the same side of the hidden line the two trade places, and the same card again puts
    /// them back. Over a card across the line the dragged one goes just before it, under a
    /// column it goes last in that column, and anywhere else in the hidden section a card that
    /// was shown goes last in the shorter hidden column while a hidden one goes back to its place.
    pub fn target(&self, over: Over) -> Option<Layout> {
        match over {
            Over::Nothing => None,
            Over::Hidden => Some(match self.start.is_hidden(self.card) {
                true => self.start.clone(),
                false => self.start.hide(self.card),
            }),
            Over::Card(card) if card == self.card => None,
            Over::Card(card) if self.start.is_hidden(card) != self.start.is_hidden(self.card) => {
                Some(self.start.inserted_before(self.card, card))
            }
            Over::Card(card) if self.swapped == Some(card) => Some(self.start.clone()),
            Over::Card(card) => Some(self.start.swapped(self.card, card)),
            Over::ColumnEnd(column) => Some(self.start.at_column_end(self.card, column)),
        }
    }

    /// Moves the drag `over`, returning the layout it now shows, or `None` when it stays.
    pub fn enter(&mut self, over: Over) -> Option<Layout> {
        let layout = self.target(over)?;
        self.swapped = match over {
            Over::Card(card)
                if self.start.is_hidden(card) == self.start.is_hidden(self.card)
                    && self.swapped != Some(card) =>
            {
                Some(card)
            }
            _ => None,
        };
        Some(layout)
    }
}

/// What the profile editor changes: the name, the handle without its `@`, the bio, and the
/// picture as an address or a file on this computer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Draft {
    pub name: String,
    pub handle: String,
    pub bio: String,
    pub picture: Option<String>,
}

/// What is wrong with a draft, each a reason Save stays off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DraftError {
    NameEmpty,
    NameLong,
    HandleInvalid,
    BioLong,
}

impl Draft {
    /// The draft as it will be kept: trimmed, with the handle in lower case.
    pub fn tidied(&self) -> Self {
        Self {
            name: self.name.trim().to_owned(),
            handle: self.handle.trim().trim_start_matches('@').to_lowercase(),
            bio: self.bio.trim().to_owned(),
            picture: self.picture.clone(),
        }
    }

    /// Every rule the draft breaks. A handle may be left empty; one that is given takes 3 to 30
    /// lower-case letters, digits and underscores.
    pub fn errors(&self) -> Vec<DraftError> {
        let draft = self.tidied();
        let mut errors = Vec::new();
        match draft.name.chars().count() {
            0 => errors.push(DraftError::NameEmpty),
            length if length > NAME_MAX => errors.push(DraftError::NameLong),
            _ => {}
        }
        let handle_ok = draft.handle.is_empty()
            || (HANDLE_LEN.contains(&draft.handle.len())
                && draft
                    .handle
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'));
        if !handle_ok {
            errors.push(DraftError::HandleInvalid);
        }
        if draft.bio.chars().count() > BIO_MAX {
            errors.push(DraftError::BioLong);
        }
        errors
    }
}

/// One artist of a top list: the name, how often they were played and a cover to show for them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopArtist {
    pub name: Arc<str>,
    pub plays: usize,
    pub cover: Option<Arc<str>>,
}

/// The most played tracks among `plays` since `since`, most played first and the latest played
/// first among equals, with how often each was played. `plays` is newest first, as a history.
pub fn top_tracks(plays: &[Track], since: Option<i64>, limit: usize) -> Vec<(Track, usize)> {
    let mut counted: Vec<(Track, usize)> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    for track in counted_plays(plays, since) {
        let key = match &track.id {
            Some(id) => id.to_string(),
            None => format!("{}\u{1f}{}", track.name, track.artists),
        };
        match at.get(&key) {
            Some(index) => counted[*index].1 += 1,
            None => {
                at.insert(key, counted.len());
                counted.push((track.clone(), 1));
            }
        }
    }
    // a stable sort keeps the newest first among tracks played as often
    counted.sort_by_key(|(_, plays)| std::cmp::Reverse(*plays));
    counted.truncate(limit);
    counted
}

/// The most played artists among `plays` since `since`, counted by the artist line of each
/// play, with the cover of their latest play.
pub fn top_artists(plays: &[Track], since: Option<i64>, limit: usize) -> Vec<TopArtist> {
    let mut counted: Vec<TopArtist> = Vec::new();
    let mut at: HashMap<Arc<str>, usize> = HashMap::new();
    for track in counted_plays(plays, since) {
        let name = match track.artist_refs.first() {
            Some(artist) => Arc::from(artist.name.as_str()),
            None => track.artists.clone(),
        };
        if name.trim().is_empty() {
            continue;
        }
        match at.get(&name) {
            Some(index) => counted[*index].plays += 1,
            None => {
                at.insert(name.clone(), counted.len());
                counted.push(TopArtist {
                    name,
                    plays: 1,
                    cover: track.cover.clone(),
                });
            }
        }
    }
    counted.sort_by_key(|artist| std::cmp::Reverse(artist.plays));
    counted.truncate(limit);
    counted
}

/// How many of `plays` were played at or after `since`, every one when it is `None`. It counts
/// the plays the top lists count, so the number a profile leads with agrees with them.
pub fn plays_since(plays: &[Track], since: Option<i64>) -> usize {
    counted_plays(plays, since).count()
}

/// The plays a top list counts: those played at or after `since`, every one when it is `None`.
fn counted_plays(plays: &[Track], since: Option<i64>) -> impl Iterator<Item = &Track> {
    plays.iter().filter(move |track| match since {
        Some(since) => track.added_at.is_some_and(|played| played >= since),
        None => true,
    })
}

/// The usual order of the cards in two columns: what is playing and the top tracks lead the
/// left, what was played last and the top artists the right, and the playlists and albums follow.
fn arranged() -> [Vec<CardKind>; 2] {
    [
        vec![
            CardKind::NowPlaying,
            CardKind::TopTracks,
            CardKind::PinnedPlaylists,
        ],
        vec![
            CardKind::Recent,
            CardKind::TopArtists,
            CardKind::SavedAlbums,
        ],
    ]
}

/// The shorter of two columns, the left one when they are as long.
fn shorter(columns: &[Vec<CardKind>; 2]) -> usize {
    match columns[0].len() <= columns[1].len() {
        true => 0,
        false => 1,
    }
}

/// Two columns as one, read across their rows.
fn interleaved(columns: &[Vec<CardKind>; 2]) -> Vec<CardKind> {
    let rows = columns[0].len().max(columns[1].len());
    (0..rows)
        .flat_map(|row| {
            columns
                .iter()
                .filter_map(move |column| column.get(row).copied())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    use CardKind::*;

    /// A drag works from the layout it started with: trading with a card and coming back over it
    /// puts both back, crossing the hidden line inserts rather than trades, the room under a
    /// column takes the card last, and the hidden section at large takes a shown card last in
    /// its shorter column and a hidden one back to its place.
    #[test]
    fn a_drag_follows_the_places_it_started_from() {
        let start = Layout::all_shown().hide(SavedAlbums);
        let mut drag = Drag::new(NowPlaying, start.clone());

        let traded = drag.enter(Over::Card(TopArtists)).unwrap();
        assert_eq!(traded.columns[1], vec![Recent, NowPlaying]);
        assert_eq!(
            traded.columns[0],
            vec![TopArtists, TopTracks, PinnedPlaylists]
        );

        // passing over another card trades with it from the start, not from the last trade
        let other = drag.enter(Over::Card(Recent)).unwrap();
        assert_eq!(other.columns[0][0], Recent);
        assert_eq!(other.columns[1], vec![NowPlaying, TopArtists]);

        // the same card twice puts the start back
        assert_eq!(drag.enter(Over::Card(Recent)), Some(start.clone()));
        assert_eq!(drag.swapped, None);

        let hidden = drag.enter(Over::Card(SavedAlbums)).unwrap();
        assert_eq!(hidden.hidden[0], vec![NowPlaying, SavedAlbums]);
        assert!(hidden.is_hidden(NowPlaying));

        let tail = drag.enter(Over::ColumnEnd(Column::hidden(1))).unwrap();
        assert_eq!(tail.hidden[1], vec![NowPlaying]);
        let caught = drag.enter(Over::Hidden).unwrap();
        assert_eq!(caught.hidden, [vec![SavedAlbums], vec![NowPlaying]]);
        assert_eq!(drag.enter(Over::Nothing), None);
        assert_eq!(drag.enter(Over::Card(NowPlaying)), None);

        // a hidden card dragged onto a shown one goes before it and is shown
        let mut back = Drag::new(SavedAlbums, start.clone());
        let shown = back.enter(Over::Card(TopTracks)).unwrap();
        assert_eq!(
            shown.columns[0],
            vec![NowPlaying, SavedAlbums, TopTracks, PinnedPlaylists]
        );
        assert!(shown.hidden.iter().all(Vec::is_empty));
        // a hidden card brought back over the section at large returns to its own place
        assert_eq!(back.target(Over::Hidden), Some(start));
    }

    /// A new profile shows every card, each exactly once, with nothing set aside.
    #[test]
    fn a_new_profile_starts_with_every_card_shown() {
        let layout = Layout::default();
        assert!(
            CardKind::ALL
                .iter()
                .all(|kind| layout.place(*kind).is_some())
        );
        assert_eq!(layout.single().len(), CardKind::ALL.len());
        assert!(layout.hidden.iter().all(Vec::is_empty));
    }
}
