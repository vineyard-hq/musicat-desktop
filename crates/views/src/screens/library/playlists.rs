use std::cmp::Ordering;
use ui::{ActiveTheme as _, Filter, FilterChange, FlagAxis, RangeAxis, Unit};

use gpui::prelude::*;
use gpui::{AnyElement, App, Entity, SharedString, TextAlign};
use i18n::t;
use music::ItemId;
use music::Playlist;
use router::Destination;
use state::{
    Collection, Folder, ImportArriving, Library, LibraryPart, LibraryState, Musicat, Network,
    Origin, Playback, Shelf, Whence,
};
use ui::rank::{ESSENTIAL, HANDY, NICE, SPARE};
use ui::{Cell, ColumnSpec, Menu, Pin, PinKind, Playing, Sort, TableSource, Width};

use crate::shared::blend::{self, Joined, Reach};
use crate::shared::cards::{folder_pin, holding, playlist_cover};
use crate::shared::cells::{
    ArtworkCell, DATE, IndexCell, LinkCell, Mark, NUMBER, TRAILING, TextCell,
};
use crate::shared::format;
use crate::shared::import::ImportLine;
use crate::shared::menus::{Item, ItemMenu};
use crate::shared::pins::Pinned as _;
use crate::shared::text::{folded, holds};

use super::albums::stops;
use super::{sort_folded, sort_folded_by, trailing};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PlaylistField {
    Index,
    Cover,
    Name,
    Owner,
    TrackCount,
    Modified,
}

const COLUMN: ColumnSpec<PlaylistField> = ColumnSpec::filling(PlaylistField::Index);

const INDEX: ColumnSpec<PlaylistField> = ColumnSpec::numbering(PlaylistField::Index, NUMBER);

const COVER: ColumnSpec<PlaylistField> = ColumnSpec::artwork(PlaylistField::Cover);

const NAME: ColumnSpec<PlaylistField> = ColumnSpec {
    field: PlaylistField::Name,
    key: "name",
    header: "column-name",
    width: Width::Fill(0.55),
    rank: ESSENTIAL,
    ..COLUMN
};

const OWNER: ColumnSpec<PlaylistField> = ColumnSpec {
    field: PlaylistField::Owner,
    key: "owner",
    header: "column-owner",
    width: Width::Fill(0.45),
    rank: NICE,
    ..COLUMN
};

const TRACK_COUNT: ColumnSpec<PlaylistField> = ColumnSpec {
    field: PlaylistField::TrackCount,
    key: "tracks",
    header: "column-tracks",
    align: TextAlign::Right,
    width: Width::Fixed(TRAILING),
    rank: SPARE,
    ..COLUMN
};

const MODIFIED: ColumnSpec<PlaylistField> = ColumnSpec {
    field: PlaylistField::Modified,
    key: "modified",
    header: "column-modified",
    width: Width::Fixed(DATE),
    rank: HANDY,
    ..COLUMN
};

pub(super) const COLUMNS: &[ColumnSpec<PlaylistField>] =
    &[INDEX, COVER, NAME, OWNER, MODIFIED, TRACK_COUNT];

pub(super) struct PlaylistSource {
    library: Entity<Library>,
    playback: Entity<Playback>,
    owned: bool,
    /// The span of track counts the Tracks filter keeps, or every playlist while it is unset.
    tracks_span: Option<(f32, f32)>,
    /// Keep only playlists that were downloaded whole.
    downloaded: bool,
    /// The shelf the Local only or Streaming only filter keeps the playlists to.
    reach: Reach,
    /// The state of the row menu's Move to folder submenu.
    menu: ItemMenu,
}

impl PlaylistSource {
    pub(super) fn shelved(
        library: Entity<Library>,
        playback: Entity<Playback>,
        menu: ItemMenu,
    ) -> Self {
        Self {
            library,
            playback,
            menu,
            owned: false,
            tracks_span: None,
            downloaded: false,
            reach: Reach::default(),
        }
    }

    /// Whether the page badges its local playlists, see `Reach::marks_local`.
    pub(super) fn marks_local(&self, cx: &App) -> bool {
        self.reach.marks_local(self.playlists(cx).mixed())
    }

    pub(super) fn at(&self, row: usize, cx: &App) -> Option<Playlist> {
        self.playlist(row, cx).cloned()
    }

    /// The playlist arriving from an import at `row`, when the row is one.
    pub(super) fn arriving_at(&self, row: usize, cx: &App) -> Option<ImportArriving> {
        let at = row.checked_sub(self.playlists(cx).len())?;
        self.arrivals(cx).into_iter().nth(at)
    }

    /// The playlists imports are filling that the page does not list yet, oldest first. Their
    /// rows come after the playlists and before the folders.
    pub(super) fn arrivals(&self, cx: &App) -> Vec<ImportArriving> {
        let library = self.library.read(cx);
        unlisted(
            Musicat::global(cx).imports.read(cx).arriving(cx),
            |id: &ItemId| library.playlist(id).is_some(),
        )
    }

    /// The folder at `row`, when the row is one.
    pub(super) fn folder_at(&self, row: usize, cx: &App) -> Option<Folder> {
        self.folder(row, cx).cloned()
    }

    /// The playlists of both shelves, the streaming ones first, with the playlists of the
    /// YouTube account connected beside the Musicat account after the listener's own streaming
    /// ones, the one of its liked songs first.
    fn playlists<'a>(&self, cx: &'a App) -> Joined<'a, Playlist> {
        blend::joined(self.library.read(cx), LibraryState::playlists)
            .with_extra(Musicat::global(cx).linked.read(cx).playlists())
    }

    /// The badge the playlist at `row` carries for where it comes from, if any.
    pub(super) fn mark(&self, row: usize, cx: &App) -> Option<Mark> {
        let playlist = self.playlist(row, cx)?;
        if playlist.id.is_linked() {
            return Some(Mark::Linked);
        }
        (Shelf::of(&playlist.id).local() && self.marks_local(cx)).then_some(Mark::Local)
    }

    /// The top-level folders of both shelves, the streaming ones first. They take the rows after
    /// the playlists and the arriving ones, so a playlist keeps its row, and a selection with
    /// it, when folders arrive.
    fn tops<'a>(&self, cx: &'a App) -> Joined<'a, ItemId> {
        let library = self.library.read(cx);
        Joined::new(
            library.outline(Shelf::Streaming).top(),
            library.outline(Shelf::Local).top(),
        )
    }

    fn folder<'a>(&self, row: usize, cx: &'a App) -> Option<&'a Folder> {
        // a playlist row is answered before the arrivals are gathered, which a search asks of
        // every row
        let playlists = self.playlists(cx).len();
        if row < playlists {
            return None;
        }
        let before = playlists + self.arrivals(cx).len();
        let id = self.tops(cx).get(row.checked_sub(before)?)?;
        self.library.read(cx).outline(Shelf::of(id)).folder(id)
    }

    fn playlist<'a>(&self, row: usize, cx: &'a App) -> Option<&'a Playlist> {
        self.playlists(cx).get(row)
    }

    /// Whether `playlist` stays on the page under the filters and the `query`.
    fn keeps(&self, playlist: &Playlist, query: &str, cx: &App) -> bool {
        (!self.owned || playlist.owned)
            && self.reach.keeps(&playlist.id)
            && self.tracks_span.is_none_or(|(low, high)| {
                let count = playlist.track_count as f32;
                playlist.track_count > 0 && count >= low - 0.5 && count <= high + 0.5
            })
            && (!(self.downloaded || Network::downloads_only(Shelf::of(&playlist.id), cx))
                || downloaded(&playlist.id, cx))
            && (holds(&playlist.name, query) || holds(&playlist.owner, query))
    }

    /// Whether a playlist arriving from an import stays on the page: it has no songs counted or
    /// downloaded yet, so only the shelf filter and the query can keep it.
    fn keeps_arriving(&self, arriving: &ImportArriving, query: &str) -> bool {
        self.reach.keeps(&arriving.playlist)
            && self.tracks_span.is_none()
            && !self.downloaded
            && holds(&arriving.name, query)
    }

    /// A playlist arriving from an import, drawn from its card until the library lists it, with
    /// the import's progress where the owner stands.
    fn arriving_cell(
        &self,
        cell: Cell<PlaylistField>,
        arriving: &ImportArriving,
        cx: &App,
    ) -> AnyElement {
        let theme = *cx.theme();
        match cell.field {
            PlaylistField::Cover => {
                ArtworkCell::new(&cell, arriving.artwork.clone()).into_any_element()
            }
            PlaylistField::Name => TextCell::new(&cell, arriving.name.clone())
                .text_color(theme.foreground)
                .into_any_element(),
            PlaylistField::Owner => cell
                .frame()
                .child(
                    ImportLine::new(arriving.playlist.clone())
                        .at(arriving.progress)
                        .quiet()
                        .min_w_0()
                        .overflow_hidden(),
                )
                .into_any_element(),
            PlaylistField::Index | PlaylistField::TrackCount | PlaylistField::Modified => {
                cell.frame().into_any_element()
            }
        }
    }

    /// A folder stays while a playlist inside it does, however deep, or while the query names
    /// the folder and either no filter is on or the filters keep something inside. A search then
    /// never hides a match behind a folder whose name it does not mention.
    fn keeps_folder(&self, folder: &Folder, query: &str, cx: &App) -> bool {
        let library = self.library.read(cx);
        let inside: Vec<&Playlist> = library
            .outline(Shelf::of(&folder.id))
            .playlists_in(&folder.id)
            .into_iter()
            .filter_map(|id| library.playlist(id))
            .collect();
        match holds(&folder.name, query) {
            true if !self.filtered(cx) => true,
            true => inside.iter().any(|playlist| self.keeps(playlist, "", cx)),
            false => inside
                .iter()
                .any(|playlist| self.keeps(playlist, query, cx)),
        }
    }

    /// Orders two playlists, by their index among both shelves' playlists, on a column that
    /// is not text.
    fn compare_playlists(&self, field: PlaylistField, a: usize, b: usize, cx: &App) -> Ordering {
        let playlists = self.playlists(cx);
        let text = |index: usize, pick: fn(&Playlist) -> &str| {
            playlists.get(index).map(pick).unwrap_or_default()
        };

        match field {
            PlaylistField::Name => folded(
                text(a, |playlist| &playlist.name),
                text(b, |playlist| &playlist.name),
            ),
            PlaylistField::Owner => folded(
                text(a, |playlist| &playlist.owner),
                text(b, |playlist| &playlist.owner),
            ),
            PlaylistField::TrackCount => playlists
                .get(a)
                .map(|playlist| playlist.track_count)
                .cmp(&playlists.get(b).map(|playlist| playlist.track_count)),
            PlaylistField::Modified => playlists
                .get(a)
                .map(|playlist| playlist.modified_at)
                .cmp(&playlists.get(b).map(|playlist| playlist.modified_at)),
            PlaylistField::Index | PlaylistField::Cover => a.cmp(&b),
        }
    }

    /// A folder's row: its picture, its name and what it holds, and nothing in the columns
    /// only a playlist can answer.
    fn folder_cell(&self, cell: Cell<PlaylistField>, folder: &Folder, cx: &App) -> AnyElement {
        let theme = *cx.theme();
        match cell.field {
            PlaylistField::Cover => {
                let cover = self.library.read(cx).folder_cover(&folder.id);
                ArtworkCell::new(&cell, cover)
                    .fallback(PinKind::Folder.icon())
                    .into_any_element()
            }
            PlaylistField::Name => TextCell::new(&cell, folder.name.clone())
                .text_color(theme.foreground)
                .into_any_element(),
            PlaylistField::Owner => TextCell::new(&cell, holding(folder))
                .text_color(theme.muted_foreground)
                .into_any_element(),
            PlaylistField::Index | PlaylistField::TrackCount | PlaylistField::Modified => {
                cell.frame().into_any_element()
            }
        }
    }

    /// Every track count the playlists have, in order and without repeats. A playlist that
    /// reports no tracks is left out, since most providers report zero when they do not know.
    fn counts(&self, cx: &App) -> Vec<f32> {
        stops(
            self.playlists(cx)
                .iter()
                .map(|playlist| playlist.track_count as f32),
        )
    }

    /// Whether offline mode keeps every playlist to its downloads, which holds only while there
    /// are no local ones.
    fn downloads_only(&self, cx: &App) -> bool {
        Network::downloads_only(Shelf::Streaming, cx)
            && self
                .library
                .read(cx)
                .state(Shelf::Local)
                .playlists()
                .is_empty()
    }
}

impl TableSource for PlaylistSource {
    type Field = PlaylistField;

    fn columns(&self) -> &'static [ColumnSpec<PlaylistField>] {
        COLUMNS
    }

    fn rows(&self, cx: &App) -> usize {
        self.tops(cx).len() + self.playlists(cx).len() + self.arrivals(cx).len()
    }

    /// The playlist's or folder's name, with how far an import filling the playlist has got.
    fn name(&self, row: usize, cx: &App) -> Option<SharedString> {
        if let Some(folder) = self.folder(row, cx) {
            return Some(SharedString::from(folder.name.clone()));
        }
        if let Some(arriving) = self.arriving_at(row, cx) {
            let given = Some(arriving.progress);
            return Some(ImportLine::named(
                &arriving.name,
                &arriving.playlist,
                given,
                cx,
            ));
        }
        let playlist = self.playlist(row, cx)?;
        Some(ImportLine::named(&playlist.name, &playlist.id, None, cx))
    }

    /// A playlist inside a folder is listed on that folder's page instead.
    fn listed(&self, row: usize, cx: &App) -> bool {
        self.playlist(row, cx).is_none_or(|playlist| {
            !self
                .library
                .read(cx)
                .outline(Shelf::of(&playlist.id))
                .is_filed(&playlist.id)
        })
    }

    /// The playlists arriving from an import lead, ahead of the folders, so a new import shows
    /// at the top of the page the moment it starts.
    fn leads(&self, row: usize, cx: &App) -> bool {
        self.playlist(row, cx).is_none()
    }

    fn numbered(&self, row: usize, cx: &App) -> bool {
        self.playlist(row, cx).is_some()
    }

    fn matches(&self, row: usize, query: &str, cx: &App) -> bool {
        if let Some(folder) = self.folder(row, cx) {
            return self.keeps_folder(folder, query, cx);
        }
        if let Some(arriving) = self.arriving_at(row, cx) {
            return self.keeps_arriving(&arriving, query);
        }
        self.playlist(row, cx)
            .is_some_and(|playlist| self.keeps(playlist, query, cx))
    }

    /// Only a name sort orders the folders among themselves, since they have no owner, count or
    /// date of their own. The playlists arriving from an import keep the order they started in,
    /// ahead of the folders. The table puts both ahead of the playlists through `leads`.
    fn sort(&self, field: PlaylistField, direction: Sort, rows: &mut [usize], cx: &App) {
        // The connected account's playlists come last and keep the service's order, the one of
        // its liked songs first, whatever the page is sorted by.
        let rows = trailing(rows, self.playlists(cx));
        let listed = self.playlists(cx).len();
        let arriving = self.arrivals(cx).len();
        let group = |row: usize| match row {
            row if row < listed => 1,
            row if row < listed + arriving => 0,
            _ => 2,
        };
        rows.sort_by_key(|&row| group(row));
        let start = rows.partition_point(|&row| group(row) == 0);
        let rest = &mut rows[start..];
        let (playlists, folders) = rest.split_at_mut(rest.partition_point(|&row| group(row) == 1));
        if field == PlaylistField::Name {
            let name = |row: &usize| self.folder(*row, cx).map(|folder| folder.name.as_str());
            sort_folded_by(folders, direction, name);
        }
        match field {
            PlaylistField::Name => {
                sort_folded(playlists, direction, self.playlists(cx), |p| &p.name)
            }
            PlaylistField::Owner => {
                sort_folded(playlists, direction, self.playlists(cx), |p| &p.owner)
            }
            _ => match direction {
                Sort::Ascending => {
                    playlists.sort_by(|&a, &b| self.compare_playlists(field, a, b, cx))
                }
                Sort::Descending => {
                    playlists.sort_by(|&a, &b| self.compare_playlists(field, b, a, cx))
                }
            },
        }
    }

    fn filter_axes(&self, cx: &App) -> Vec<Filter> {
        let mut axes = Vec::new();
        let counts = self.counts(cx);
        if let (Some(first), Some(last)) = (counts.first(), counts.last()) {
            let bounds = (*first, *last);
            let value = self.tracks_span.unwrap_or(bounds);
            axes.push(Filter::Range(
                RangeAxis {
                    key: "filter-tracks",
                    label: t!("filter-tracks"),
                    bounds,
                    value,
                    unit: Unit::Plain,
                    values: Some(counts),
                }
                .clamped(),
            ));
        }
        axes.push(Filter::Flag(FlagAxis {
            key: "filter-owned",
            label: t!("filter-owned"),
            on: self.owned,
        }));
        // Offline mode already keeps the shelf to its downloads, so the filter would do nothing.
        let offered = self.downloaded || !Musicat::global(cx).downloads.read(cx).is_empty();
        if offered && !self.downloads_only(cx) {
            axes.push(Filter::Flag(FlagAxis {
                key: "filter-downloaded",
                label: t!("filter-downloaded"),
                on: self.downloaded,
            }));
        }
        axes.extend(self.reach.axes(self.playlists(cx).mixed()));
        axes
    }

    fn filter(&mut self, change: FilterChange, _cx: &App) -> bool {
        if self.reach.filter(&change) {
            return true;
        }
        match change {
            FilterChange::Range("filter-tracks", value) => {
                self.tracks_span = Some(value);
                true
            }
            FilterChange::Flag("filter-owned", value) => {
                self.owned = value;
                true
            }
            FilterChange::Flag("filter-downloaded", value) => {
                self.downloaded = value;
                true
            }
            FilterChange::Reset => {
                self.owned = false;
                self.tracks_span = None;
                self.downloaded = false;
                self.reach = Reach::default();
                true
            }
            _ => false,
        }
    }

    fn filtered(&self, _cx: &App) -> bool {
        self.owned || self.tracks_span.is_some() || self.downloaded || self.reach.active()
    }

    fn playing(&self, row: usize, cx: &App) -> bool {
        self.playlist(row, cx).is_some_and(|playlist| {
            let origin = Origin::playlist(playlist.id.clone());
            self.playback.read(cx).playing_from(&origin, cx).is_some()
        })
    }

    fn playing_rows(&self, cx: &App) -> Playing {
        super::playing_row(
            &self.playback,
            Whence::Playlist,
            self.playlists(cx).iter().map(|playlist| &playlist.id),
            cx,
        )
    }

    fn is_loading(&self, cx: &App) -> bool {
        blend::waiting(self.library.read(cx), LibraryPart::Playlists, cx)
    }

    fn pin(&self, row: usize, cx: &App) -> Option<Pin> {
        match self.folder(row, cx) {
            Some(folder) => Some(folder_pin(folder, cx)),
            None => self.playlist(row, cx)?.pin(),
        }
    }

    fn picking(&self) -> bool {
        true
    }

    fn context_menu(&self, rows: &[usize], _visible: &[PlaylistField], cx: &App) -> Option<Menu> {
        let row = *rows.first()?;
        let item = match self.folder(row, cx) {
            Some(folder) => Item::Folder(folder_pin(folder, cx)),
            None => Item::Playlist(self.at(row, cx)?),
        };
        Some(item.menu(&self.menu, self.playback.clone(), false, cx))
    }

    fn context_menu_will_open(&self, _rows: &[usize], cx: &App) {
        self.menu.reset(cx);
    }

    fn cell(&self, cell: Cell<PlaylistField>, cx: &mut App) -> AnyElement {
        let theme = *cx.theme();
        let muted = theme.muted_foreground;

        if let Some(folder) = self.folder(cell.row, cx) {
            return self.folder_cell(cell, folder, cx);
        }
        if let Some(arriving) = self.arriving_at(cell.row, cx) {
            return self.arriving_cell(cell, &arriving, cx);
        }
        let Some(playlist) = self.playlist(cell.row, cx) else {
            return cell.frame().into_any_element();
        };

        if cell.field == PlaylistField::Index {
            return IndexCell::new(&cell)
                .origin(
                    Origin::playlist(playlist.id.clone()).named(playlist.name.clone()),
                    &self.playback,
                    cx,
                )
                .into_any_element();
        }

        match cell.field {
            PlaylistField::Cover => {
                ArtworkCell::new(&cell, playlist_cover(playlist, cx)).into_any_element()
            }
            PlaylistField::Name => TextCell::new(&cell, playlist.name.clone())
                .text_color(theme.foreground)
                .mark(self.mark(cell.row, cx))
                .into_any_element(),
            // the progress line takes the owner's place, the widest of the row's quiet columns
            PlaylistField::Owner if importing(&playlist.id, cx) => cell
                .frame()
                .child(
                    ImportLine::new(playlist.id.clone())
                        .min_w_0()
                        .overflow_hidden(),
                )
                .into_any_element(),
            PlaylistField::Owner => match playlist.owner_id.is_empty() {
                true => TextCell::new(&cell, playlist.owner.clone())
                    .text_color(muted)
                    .into_any_element(),
                false => LinkCell::new(
                    &cell,
                    "playlist-owner",
                    playlist.owner.clone(),
                    Destination::User(playlist.owner_id.clone().into()),
                )
                .text_color(muted)
                .into_any_element(),
            },
            PlaylistField::TrackCount => match playlist.track_count == 0 && !playlist.owned {
                true => cell.frame().into_any_element(),
                false => TextCell::new(&cell, format!("{}", playlist.track_count))
                    .text_color(muted)
                    .into_any_element(),
            },
            PlaylistField::Modified => TextCell::new(&cell, format::stamp(playlist.modified_at))
                .text_color(muted)
                .into_any_element(),
            PlaylistField::Index => cell.frame().into_any_element(),
        }
    }
}

/// The playlists arriving from imports that the page does not list yet, in the order given. A
/// playlist the library lists already is drawn as itself, never also as an arriving one.
fn unlisted(
    arriving: Vec<ImportArriving>,
    listed: impl Fn(&ItemId) -> bool,
) -> Vec<ImportArriving> {
    arriving
        .into_iter()
        .filter(|arriving| !listed(&arriving.playlist))
        .collect()
}

/// What a press on the tile of a playlist arriving from an import comes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Awaited {
    /// The library lists the playlist, so its page opens.
    Open,
    /// The import has not made the playlist yet, so the page opens once it has.
    Wait,
    /// No import brings the playlist any longer, so there is nothing to open.
    Forget,
}

impl Awaited {
    /// What the press comes to, told whether the library lists the playlist and whether an
    /// import still brings it.
    pub(super) fn of(listed: bool, arriving: bool) -> Self {
        match (listed, arriving) {
            (true, _) => Self::Open,
            (false, true) => Self::Wait,
            (false, false) => Self::Forget,
        }
    }
}

/// Whether an import is filling the playlist now.
fn importing(id: &ItemId, cx: &App) -> bool {
    Musicat::global(cx).imports.read(cx).progress(id).is_some()
}

/// Whether a playlist was downloaded whole, or is on its way.
fn downloaded(id: &ItemId, cx: &App) -> bool {
    Musicat::global(cx)
        .downloads
        .read(cx)
        .set(Collection::Playlist, id)
        .is_some()
}

#[cfg(test)]
mod tests {
    use state::ImportProgress;

    use super::*;

    fn arriving(id: &str) -> ImportArriving {
        ImportArriving {
            playlist: ItemId::provider(id),
            name: id.to_owned(),
            artwork: None,
            progress: ImportProgress {
                written: 0,
                total: 0,
                waiting: false,
                stopping: false,
            },
        }
    }

    #[test]
    fn an_arriving_playlist_gives_way_once_the_library_lists_it() {
        let listed = ItemId::provider("b");
        let shown = unlisted(vec![arriving("a"), arriving("b"), arriving("c")], |id| {
            *id == listed
        });
        let names: Vec<&str> = shown.iter().map(|it| it.name.as_str()).collect();
        assert_eq!(names, ["a", "c"]);
        assert!(unlisted(vec![arriving("a")], |_| true).is_empty());
        assert_eq!(unlisted(vec![arriving("a")], |_| false).len(), 1);
    }

    #[test]
    fn a_pressed_arriving_tile_opens_its_playlist_once_the_library_lists_it() {
        assert_eq!(Awaited::of(false, true), Awaited::Wait);
        assert_eq!(Awaited::of(true, false), Awaited::Open);
        assert_eq!(Awaited::of(true, true), Awaited::Open);
        assert_eq!(Awaited::of(false, false), Awaited::Forget);
    }
}
