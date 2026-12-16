use gpui::prelude::*;
use gpui::{
    App, Context, Div, Entity, FocusHandle, Focusable as _, Global, PathPromptOptions, Pixels,
    Render, SharedString, Task, Window, div,
};
use i18n::t;
use music::features::{
    FolderEdits, ManagedPlaylistCovers, OutsideInPlaylists, PlaylistCovers, PlaylistPatch,
};
use music::{CoverOrigin, Filed, ItemId, Playlist, Track, TrackId};
use state::{
    Addition, CoverEdit, ImportStart, Leaving, Musicat, Network, Outcome, QueuePlan, Recognition,
    Shelf, Toasts, cover_problem,
};
use ui::{
    ActiveTheme as _, AnnouncedArea, Announcement, Artwork, Button, Field, Form, Input, Label,
    Modal, ModalFocus, Pasted, PinKind, Separator, TabBar, Text, single_line, tabular,
};

use router::{Destination, navigate};

use crate::shared::import::{ImportCard, ImportCardLoading, ImportTrouble};
use crate::shared::overlay::Overlay;

#[derive(Clone)]
pub(crate) enum Edit {
    Create {
        addition: Addition,
        shelf: Shelf,
    },
    /// A new playlist on the account from the queue's songs, in their order. Each is whole, so
    /// an outside song goes in with what the listener sees of it.
    SaveQueue(Vec<Track>),
    /// The name and the cover of an owned playlist.
    Details(Playlist),
    Delete(Playlist),
    Again {
        playlist: Playlist,
        track: TrackId,
        song: Option<Box<Track>>,
        leaving: Option<Leaving>,
    },
    /// A new playlist folder on `shelf`, inside `parent` or at the top level, with `filing`
    /// moved into it once it is made.
    CreateFolder {
        shelf: Shelf,
        parent: Option<ItemId>,
        filing: Option<Filed>,
    },
    RenameFolder {
        id: ItemId,
        name: String,
    },
    DeleteFolder {
        id: ItemId,
        name: String,
    },
}

impl Edit {
    fn title(&self) -> SharedString {
        match self {
            Self::Create { .. } | Self::SaveQueue(_) => t!("playlist-create-title"),
            Self::Details(_) => t!("playlist-edit-title"),
            Self::Delete(_) => t!("playlist-delete-title"),
            Self::Again { .. } => t!("playlist-again-title"),
            Self::CreateFolder { .. } => t!("folder-create-title"),
            Self::RenameFolder { .. } => t!("folder-rename-title"),
            Self::DeleteFolder { .. } => t!("folder-delete-title"),
        }
    }

    /// The question under the title of a dialog that only asks to go ahead.
    fn detail(&self) -> Option<SharedString> {
        match self {
            Self::Delete(playlist) => Some(t!("confirm-delete-named", name = &playlist.name)),
            Self::Again { playlist, .. } => {
                Some(t!("playlist-again-confirm", name = &playlist.name))
            }
            Self::DeleteFolder { name, .. } => Some(t!("folder-delete-confirm", name = name)),
            _ => None,
        }
    }

    /// The name the field starts with and the Fluent key of its hint.
    fn name(&self) -> (String, &'static str) {
        match self {
            Self::Details(playlist) => (playlist.name.clone(), "playlist-name-placeholder"),
            Self::CreateFolder { .. } => (String::new(), "folder-name-placeholder"),
            Self::RenameFolder { name, .. } => (name.clone(), "folder-name-placeholder"),
            _ => (String::new(), "playlist-name-placeholder"),
        }
    }

    /// Whether the dialog only asks to go ahead, with no field to fill.
    fn plain(&self) -> bool {
        matches!(
            self,
            Self::Delete(_) | Self::Again { .. } | Self::DeleteFolder { .. }
        )
    }

    fn deletes(&self) -> bool {
        matches!(self, Self::Delete(_) | Self::DeleteFolder { .. })
    }

    fn confirm(&self) -> SharedString {
        match self {
            Self::Again { .. } => t!("playlist-again-add"),
            _ if self.deletes() => t!("common-delete"),
            _ => t!("common-save"),
        }
    }
}

pub(crate) struct PlaylistEditor {
    edit: Option<Edit>,
    name: Entity<Input>,
    description: Entity<Input>,
    /// The link to a playlist to import, offered in the dialog for a blank streaming playlist.
    link: Entity<Input>,
    /// The single-line copy of the playlist's description placed into `description` when the
    /// modal opened, so leaving the field untouched never overwrites a multiline description.
    initial_description: String,
    /// What saving does to the cover, which the preview already shows.
    cover: CoverEdit,
    picking: Option<Task<()>>,
    focus: ModalFocus,
    /// The name the dialog filled in from a found list, which another list replaces for as long
    /// as the listener has not changed it.
    filled_name: Option<String>,
    /// The dialog's buttons, which Tab reaches after its fields.
    buttons: Buttons,
    /// Set when a link moved over from the name field, so the next frame moves the focus with it.
    focus_link: bool,
}

/// The focus of each button of the dialog, so Tab walks from the fields on to them in order.
struct Buttons {
    choose: FocusHandle,
    cancel: FocusHandle,
    other: FocusHandle,
    apply: FocusHandle,
    /// The import card's button that puts a chosen file away.
    clear: FocusHandle,
    /// The two sides of the choice of shelf, the streaming account and the local files.
    shelves: [FocusHandle; 2],
    /// Import a playlist file, a playlist from a folder, and a new folder.
    offers: [FocusHandle; 3],
    /// Choose a cover and remove it.
    covers: [FocusHandle; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NameProblem {
    Empty,
    TooLong,
}

/// Live validation of the name and description fields when editing a managed playlist.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DetailsValidation {
    name_problem: Option<NameProblem>,
    name_limit: usize,
    description_units: usize,
    description_limit: usize,
    description_too_long: bool,
}

impl DetailsValidation {
    fn has_error(self) -> bool {
        self.name_problem.is_some() || self.description_too_long
    }
}

struct Installed(Entity<PlaylistEditor>);

impl Global for Installed {}

impl PlaylistEditor {
    pub fn entity(cx: &mut App) -> Entity<Self> {
        if cx.try_global::<Installed>().is_none() {
            let editor = cx.new(|cx| {
                let name = cx.new(|cx| Input::new("playlist-name-placeholder", cx));
                let description = cx.new(|cx| {
                    Input::new("playlist-description-placeholder", cx)
                        .name("playlist-description-label")
                });
                // every edit goes through the rule, and the field says which ones were pastes
                cx.observe(&name, |this: &mut Self, name, cx| {
                    // a name changed from the one the dialog filled in is the listener's, even
                    // once retyped to the same words
                    let typed = name.read(cx).text().trim().to_owned();
                    if !filled_by_dialog(&typed, this.filled_name.as_deref()) {
                        this.filled_name = None;
                    }
                    this.link_from_name(&name, NameEdit::Typed, cx);
                    this.sync_validity(cx);
                    cx.notify();
                })
                .detach();
                cx.subscribe(&name, |this: &mut Self, name, _: &Pasted, cx| {
                    this.link_from_name(&name, NameEdit::Pasted, cx);
                    cx.notify();
                })
                .detach();
                cx.observe(&description, |this: &mut Self, _, cx| {
                    this.sync_validity(cx);
                    cx.notify();
                })
                .detach();
                let link = cx.new(|cx| {
                    Input::new("playlist-import-placeholder", cx).name("playlist-import-link-name")
                });
                cx.observe(&link, |this: &mut Self, link, cx| {
                    if this.links(cx) {
                        let text = link.read(cx).text().to_owned();
                        let imports = Musicat::global(cx).imports.clone();
                        imports.update(cx, |imports, cx| imports.recognise(&text, cx));
                    }
                    cx.notify();
                })
                .detach();
                let imports = Musicat::global(cx).imports.clone();
                cx.observe(&imports, |this: &mut Self, imports, cx| {
                    this.name_from_link(&imports, cx);
                    cx.notify();
                })
                .detach();
                Self {
                    edit: None,
                    name,
                    description,
                    link,
                    initial_description: String::new(),
                    cover: CoverEdit::Keep,
                    picking: None,
                    focus: ModalFocus::new(cx),
                    filled_name: None,
                    buttons: Buttons {
                        choose: cx.focus_handle(),
                        cancel: cx.focus_handle(),
                        other: cx.focus_handle(),
                        apply: cx.focus_handle(),
                        clear: cx.focus_handle(),
                        shelves: [cx.focus_handle(), cx.focus_handle()],
                        offers: [cx.focus_handle(), cx.focus_handle(), cx.focus_handle()],
                        covers: [cx.focus_handle(), cx.focus_handle()],
                    },
                    focus_link: false,
                }
            });
            cx.set_global(Installed(editor));
        }
        cx.global::<Installed>().0.clone()
    }

    pub fn open(edit: Edit, window: &mut Window, cx: &mut App) {
        let editor = Self::entity(cx);
        editor.update(cx, |this, cx| this.show(edit, window, cx));
    }

    fn show(&mut self, edit: Edit, window: &mut Window, cx: &mut Context<Self>) {
        let (name, hint) = edit.name();
        let initial_description = match &edit {
            Edit::Details(playlist) => {
                single_line(playlist.description.as_deref().unwrap_or_default())
            }
            _ => String::new(),
        };
        self.initial_description = initial_description.clone();
        self.cover = CoverEdit::Keep;
        self.filled_name = None;
        self.focus_link = false;
        self.picking = None;
        self.name.update(cx, |input, cx| {
            input.set_text(name, cx);
            input.set_hint(hint, cx);
            input.set_invalid(false, cx);
        });
        self.description.update(cx, |input, cx| {
            input.set_text(initial_description, cx);
            input.set_invalid(false, cx);
        });
        self.link.update(cx, |input, cx| input.set_text("", cx));
        Musicat::global(cx)
            .imports
            .clone()
            .update(cx, |imports, cx| imports.clear(cx));
        self.edit = Some(edit);
        // the name comes first, as the dialog reads, and a link pasted there finds its own field
        match self.edit.as_ref().is_some_and(Edit::plain) {
            true => self.focus.take_own(window, cx),
            false => {
                let target = self.name.read(cx).focus_handle(cx);
                self.focus.take(&target, window, cx);
            }
        }
        self.sync_validity(cx);
        cx.notify();
    }

    /// Validation state for `Edit::Details` when the playlist's provider supports
    /// `PlaylistManagement`, or `None` for every other dialog and provider.
    fn details_validation(&self, cx: &App) -> Option<DetailsValidation> {
        let Edit::Details(playlist) = self.edit.as_ref()? else {
            return None;
        };
        let management = Musicat::global(cx)
            .session
            .read(cx)
            .playlist_management(playlist)?;
        Some(validate_details(
            self.name.read(cx).text(),
            self.description.read(cx).text(),
            management.name_limit(),
            management.description_limit(),
        ))
    }

    /// Keeps each input's invalid border in sync with the live validation state.
    fn sync_validity(&mut self, cx: &mut Context<Self>) {
        let (name_invalid, description_invalid) =
            self.details_validation(cx)
                .map_or((false, false), |validation| {
                    (
                        validation.name_problem.is_some(),
                        validation.description_too_long,
                    )
                });
        self.name
            .update(cx, |input, cx| input.set_invalid(name_invalid, cx));
        self.description
            .update(cx, |input, cx| input.set_invalid(description_invalid, cx));
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.edit = None;
        self.picking = None;
        Musicat::global(cx)
            .imports
            .clone()
            .update(cx, |imports, cx| imports.clear(cx));
        self.focus.release(window, cx);
        cx.notify();
    }

    /// Asks for a picture and shows it in the preview once it passes a quick check. A file
    /// that fails says why in a toast and leaves the cover as it was. Choose cover is still
    /// while the picker is up, so the focus comes back to it once the picker closes, whatever
    /// it answered.
    fn choose_cover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            ..Default::default()
        });
        self.picking = Some(cx.spawn_in(window, async move |this, cx| {
            // a dialog cancelled, failed or left empty gives Choose cover back at once
            let Some(path) = picked(receiver.await) else {
                this.update_in(cx, |this, window, cx| this.picked_cover(window, cx))
                    .ok();
                return;
            };
            let checked = cx
                .background_spawn({
                    let path = path.clone();
                    async move { music::cover::check_file(&path) }
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                match checked {
                    Ok(()) => this.cover = CoverEdit::Replace(path),
                    Err(unusable) => Toasts::show(Outcome::Failed, cover_problem(unusable), cx),
                }
                this.picked_cover(window, cx);
            })
            .ok();
        }));
    }

    /// Gives Choose cover back once the picker closed, with the focus on it.
    fn picked_cover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picking = None;
        if self.edit.is_some() {
            window.focus(&self.buttons.covers[0], cx);
        }
        cx.notify();
    }

    fn choose_shelf(&mut self, chosen: Shelf, cx: &mut Context<Self>) {
        if let Some(Edit::Create { shelf, .. }) = &mut self.edit {
            *shelf = chosen;
            cx.notify();
        }
    }

    /// Takes the cover off on saving, or only drops the picked picture when the playlist shows
    /// the provider's own cover, since there is nothing of the listener's to take off then.
    fn remove_cover(&mut self, origin: &CoverOrigin, cx: &mut Context<Self>) {
        self.cover = cover_after_remove(origin);
        cx.notify();
    }

    /// The cover the preview shows for `playlist` as the library knows it now: the picked file,
    /// the cover the playlist falls back to once its own is removed, and otherwise its current
    /// cover. A fallback the provider only reveals on saving shows as no cover.
    fn preview(&self, playlist: &Playlist) -> Option<SharedString> {
        cover_preview(&self.cover, playlist)
    }

    /// Whether the dialog offers a link to import: a blank new playlist on the streaming shelf
    /// of an account that takes imports.
    fn links(&self, cx: &App) -> bool {
        let Some(Edit::Create { addition, shelf }) = &self.edit else {
            return false;
        };
        addition.is_empty() && !shelf.local() && Musicat::global(cx).imports.read(cx).available(cx)
    }

    /// Whether the link field holds anything or a file was chosen, which turns the dialog's
    /// button into Import.
    fn importing(&self, cx: &App) -> bool {
        self.links(cx)
            && (!self.link.read(cx).text().trim().is_empty()
                || Musicat::global(cx).imports.read(cx).file_chosen())
    }

    /// Moves a link pasted into the name field over to the link field, which looks the list up
    /// and fills the name in from it, so pasting a link and pressing Import works from the field
    /// the dialog starts in. A link typed there a character at a time stays where it is typed.
    /// `edit` is how the field's latest text came in.
    fn link_from_name(&mut self, name: &Entity<Input>, edit: NameEdit, cx: &mut Context<Self>) {
        let text = name.read(cx).text().to_owned();
        if !self.links(cx) || !link_arrived(edit, &text) {
            return;
        }
        let text = text.trim().to_owned();
        self.filled_name = None;
        name.update(cx, |input, cx| input.set_text("", cx));
        self.link.update(cx, |input, cx| input.set_text(text, cx));
        // whatever is typed next goes on with the link
        self.focus_link = true;
    }

    /// Fills the name with the name of the list the link names, once it is found: a blank name,
    /// or one filled in from an earlier link that the listener has not changed since. Once the
    /// link is cleared or names nothing to import, a name the dialog filled in goes with it.
    fn name_from_link(&mut self, imports: &Entity<state::Imports>, cx: &mut Context<Self>) {
        let typed = self.name.read(cx).text().trim().to_owned();
        let found = match imports.read(cx).recognition() {
            Some(Recognition::Found(found)) => found,
            Some(Recognition::Reading) => return,
            None | Some(Recognition::Problem(_)) => {
                if filled_by_dialog(&typed, self.filled_name.as_deref()) {
                    self.name.update(cx, |input, cx| input.set_text("", cx));
                }
                self.filled_name = None;
                return;
            }
        };
        if !self.importing(cx) {
            return;
        }
        if !replaceable(&typed, self.filled_name.as_deref()) || typed == found.preview.name {
            return;
        }
        let name = found.preview.name.clone();
        self.filled_name = Some(name.clone());
        self.name.update(cx, |input, cx| input.set_text(name, cx));
    }

    /// Starts importing the list the link names and closes the dialog at once.
    fn import(&mut self, how: ImportStart, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.name.read(cx).text().trim().to_owned();
        let imports = Musicat::global(cx).imports.clone();
        // a name the dialog filled in that a playlist already has gets a number, so a list
        // imported as new again stands apart from the first; a name the listener typed is theirs
        let name = match how == ImportStart::New
            && filled_by_dialog(&typed, self.filled_name.as_deref())
        {
            true => {
                let library = Musicat::global(cx).library.read(cx);
                let arriving = imports.read(cx).arriving(cx);
                unused_name(&typed, |name| {
                    library
                        .state(Shelf::Streaming)
                        .playlists()
                        .iter()
                        .any(|playlist| playlist.name.trim() == name)
                        || arriving.iter().any(|arriving| arriving.name.trim() == name)
                })
            }
            false => typed,
        };
        if imports.update(cx, |imports, cx| imports.start(&name, how, cx)) {
            self.close(window, cx);
        }
    }

    /// Opens the playlist an import of the same list is filling now, once the library lists
    /// it, and closes the dialog. Answers whether the list is being imported now, in which case
    /// nothing else starts.
    fn open_running(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let running = match Musicat::global(cx).imports.read(cx).recognition() {
            Some(Recognition::Found(found)) => found.running.clone(),
            _ => None,
        };
        let Some(playlist) = running else {
            return false;
        };
        if Musicat::global(cx)
            .library
            .read(cx)
            .playlist(&playlist)
            .is_some()
        {
            self.close(window, cx);
            navigate(Destination::Playlist(playlist.text().into()), cx);
        }
        true
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.importing(cx) {
            // Enter starts nothing while the button stands disabled: offline, with a field
            // wrong, or with no list ready to import
            let ready = matches!(
                Musicat::global(cx).imports.read(cx).recognition(),
                Some(Recognition::Found(_))
            );
            let invalid = self
                .details_validation(cx)
                .is_some_and(DetailsValidation::has_error);
            if !ready || invalid || Network::lost(cx) {
                return;
            }
            if self.open_running(window, cx) {
                return;
            }
            // an earlier import of the same list is brought up to date unless asked otherwise
            let how = match Musicat::global(cx).imports.read(cx).recognition() {
                Some(Recognition::Found(found)) if found.earlier.is_some() => ImportStart::Update,
                _ => ImportStart::New,
            };
            self.import(how, window, cx);
            return;
        }
        // Save stands disabled while a field is wrong, and the field says why, so Enter does
        // nothing more.
        if self
            .details_validation(cx)
            .is_some_and(DetailsValidation::has_error)
        {
            return;
        }
        let Some(edit) = self.edit.take() else {
            return;
        };
        self.picking = None;
        self.focus.release(window, cx);
        let name = self.name.read(cx).text().trim().to_owned();
        let raw_description = self.description.read(cx).text().to_owned();
        let library = Musicat::global(cx).library.clone();

        match edit {
            Edit::Create { addition, shelf } if !name.is_empty() => {
                library.update(cx, |library, cx| {
                    library.create_playlist(name, addition, shelf, cx);
                })
            }
            Edit::SaveQueue(tracks) if !name.is_empty() => {
                library.update(cx, |library, cx| library.save_queue(name, tracks, cx))
            }
            Edit::Details(playlist) => {
                let (managed, managed_covers) = {
                    let session = Musicat::global(cx).session.read(cx);
                    let managed = session.playlist_management(&playlist).is_some();
                    let features = session.features_of(Shelf::of(&playlist.id));
                    let covers = offers_cover_controls(
                        playlist.owned,
                        managed,
                        features.has::<dyn ManagedPlaylistCovers>(),
                        features.has::<dyn PlaylistCovers>(),
                    );
                    (managed, managed && covers)
                };
                let cover = std::mem::replace(&mut self.cover, CoverEdit::Keep);
                match managed {
                    true => {
                        let patch = details_patch(
                            &playlist,
                            &name,
                            &self.initial_description,
                            &raw_description,
                        );
                        let cover = match managed_covers {
                            true => cover,
                            false => CoverEdit::Keep,
                        };
                        if !patch.is_empty() || cover != CoverEdit::Keep {
                            library.update(cx, |library, cx| {
                                library.edit_managed_playlist(
                                    playlist.id,
                                    playlist.revision,
                                    patch,
                                    cover,
                                    cx,
                                );
                            });
                        }
                    }
                    false => {
                        let renamed = (!name.is_empty() && name != playlist.name).then_some(name);
                        library.update(cx, |library, cx| {
                            library.edit_playlist(playlist.id, renamed, cover, cx);
                        });
                    }
                }
            }
            Edit::Delete(playlist) => library.update(cx, |library, cx| {
                library.delete_playlist_at(playlist.id, playlist.revision, cx);
            }),
            Edit::Again {
                playlist,
                track,
                song,
                leaving,
            } => library.update(cx, |library, cx| match (leaving, song) {
                (Some(leaving), _) => library.move_to_playlist(playlist.id, track, leaving, cx),
                (None, Some(song)) => {
                    library.add_tracks_to_playlist(playlist.id, Addition::Songs(vec![*song]), cx)
                }
                (None, None) => library.add_to_playlist(playlist.id, track, cx),
            }),
            Edit::CreateFolder {
                shelf,
                parent,
                filing,
            } if !name.is_empty() => library.update(cx, |library, cx| {
                library.create_folder(shelf, name, parent, filing, cx);
            }),
            Edit::RenameFolder { id, name: was } if !name.is_empty() && name != was => {
                library.update(cx, |library, cx| library.rename_folder(id, name, cx))
            }
            Edit::DeleteFolder { id, .. } => {
                library.update(cx, |library, cx| library.delete_folder(id, cx))
            }
            _ => {}
        }
        cx.notify();
    }
}

/// How the queue's songs would go into a new playlist of the account, worked out as the save
/// works it out, so the dialog warns about exactly what the save leaves out. `None` while
/// signed out.
fn queue_plan(songs: &[Track], cx: &App) -> Option<QueuePlan> {
    let session = Musicat::global(cx).session.read(cx);
    let client = session.client()?;
    let outside = session
        .features_of(Shelf::Streaming)
        .get::<dyn OutsideInPlaylists>();
    Some(QueuePlan::of(
        songs.to_vec(),
        |service| outside.as_ref().is_some_and(|it| it.takes(service)),
        client.playlist_repeats(),
    ))
}

impl PlaylistEditor {
    /// The playlist's name as a form. Where the dialog offers a link to import, the form holds
    /// the name under its label, a rule, and the link field with Choose file beside it, so Tab
    /// walks from one to the next and on to the dialog's buttons in `buttons`. Enter and Escape
    /// go on to the dialog around it.
    fn name_form(
        &self,
        leading: Vec<FocusHandle>,
        buttons: Vec<FocusHandle>,
        cx: &mut Context<Self>,
    ) -> Form {
        match self.links(cx) {
            true => Form::new("playlist-create-form")
                .leading(leading)
                .field(Field::new(&self.name, cx).label(t!("playlist-name-label")))
                .child(Separator::horizontal())
                .field(self.link_field(cx))
                .placed(buttons),
            false => Form::new("playlist-name-form")
                .leading(leading)
                .field(Field::new(&self.name, cx))
                .placed(buttons),
        }
    }

    /// The link field of a blank streaming playlist, with Choose file at its end as tall as the
    /// field.
    fn link_field(&self, cx: &mut Context<Self>) -> Field {
        let offline = Network::lost(cx);
        let choose = Button::new("import-choose-file")
            .outline()
            .large()
            .reachable()
            .focus(&self.buttons.choose)
            .icon("icons/file-music.svg")
            .label(t!("playlist-import-choose"))
            .disabled(offline)
            .flex_none()
            .on_click(cx.listener(|this, _, window, cx| this.choose_file(window, cx)));
        Field::new(&self.link, cx)
            .label(t!("playlist-import-label"))
            .end(choose)
            .error(offline.then(|| t!("playlist-import-offline")))
    }

    /// What goes under the link field of a blank streaming playlist: the card of the list the
    /// link or file names, its stand-in while it is looked up, or the reason it cannot be
    /// imported. A guest is told to sign in instead.
    /// The card of what the link or the chosen file holds, and whether it offers to put a chosen
    /// file away, a stop for Tab.
    fn link_section(&self, edit: &Edit, cx: &mut Context<Self>) -> Option<(Div, bool)> {
        let Edit::Create { addition, shelf } = edit else {
            return None;
        };
        if !addition.is_empty() || shelf.local() {
            return None;
        }
        let theme = cx.theme();
        let session = Musicat::global(cx).session.read(cx);
        if session.guest() {
            return Some((
                div().child(
                    Label::new(t!("playlist-import-sign-in"))
                        .text_size(theme.text(Text::Small))
                        .text_color(theme.muted_foreground),
                ),
                false,
            ));
        }
        if !self.importing(cx) || Network::lost(cx) {
            return None;
        }
        let imports = Musicat::global(cx).imports.clone();
        let shown = imports.read(cx).recognition().cloned()?;
        let looks_up = match &shown {
            Recognition::Found(found) => imports.read(cx).looks_up(found),
            _ => false,
        };
        let chosen = imports.read(cx).file_chosen();
        let editor = cx.entity().downgrade();
        let clear = self.buttons.clear.clone();
        let clears = chosen && !matches!(shown, Recognition::Reading);
        // the words of the card, measured as it is laid out, which the announcement speaks for
        let words = AnnouncedArea::new();
        let (card, said) = match shown {
            Recognition::Reading => (
                ImportCardLoading::new()
                    .words(words.clone())
                    .into_any_element(),
                ImportCardLoading::said(),
            ),
            Recognition::Found(found) => {
                let card = ImportCard::new(*found)
                    .words(words.clone())
                    // titles and artists of a list searched for may go to the enrichment catalogs
                    .when(looks_up, |card| card.looks_up())
                    .when(chosen, |card| {
                        card.on_clear(&clear, move |window, cx| {
                            editor
                                .update(cx, |this, cx| this.clear_file(window, cx))
                                .ok();
                        })
                    });
                let said = card.said();
                (card.into_any_element(), said)
            }
            Recognition::Problem(problem) => {
                let trouble =
                    ImportTrouble::new(problem)
                        .words(words.clone())
                        .when(chosen, |trouble| {
                            trouble.on_clear(&clear, move |window, cx| {
                                editor
                                    .update(cx, |this, cx| this.clear_file(window, cx))
                                    .ok();
                            })
                        });
                let said = trouble.said();
                (trouble.into_any_element(), said)
            }
        };
        // One node announces whatever the section says, under one id from the first frame the
        // list is read to the card or the problem that takes its place, so a change of what it
        // says is heard once rather than as a node leaving and another arriving. It lies over
        // the cards, which draw the same words without announcing them, and a screen reader
        // finds it over those words alone, so the buttons and notes beside them stay within
        // reach as themselves. It takes no focus, so the Tab order is the cards' own.
        Some((
            div().relative().child(card).child(
                Announcement::new("import-said", said)
                    .over(words)
                    .absolute()
                    .inset_0(),
            ),
            clears,
        ))
    }

    /// Asks for a playlist file to import in place of a link. Once the picker closes, whatever
    /// it answered, the focus comes back to Choose file while the dialog is open, so a press
    /// with the pointer, which leaves the focus where it was, ends the same as one from the
    /// keyboard rather than on the page behind the dialog.
    fn choose_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let imports = Musicat::global(cx).imports.clone();
        let link = self.link.clone();
        let (editor, at) = (cx.entity().downgrade(), window.window_handle());
        crate::shared::local::pick_path(
            false,
            Some(t!("playlist-import-choose-prompt")),
            crate::shared::local::import_filters(),
            "imports",
            move |path, cx| {
                if let Some(path) = path {
                    // the file takes the place of any link typed before it
                    link.update(cx, |input, cx| input.set_text("", cx));
                    imports.update(cx, |imports, cx| imports.choose_file(path, cx));
                }
                at.update(cx, |_, window, cx| {
                    editor.update(cx, |this, cx| this.picked_file(window, cx))
                })
                .ok();
            },
            cx,
        );
    }

    /// Gives the focus back once the file picker closed, while the dialog is still open.
    fn picked_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.edit.is_none() {
            return;
        }
        let next = self.file_stop(cx);
        window.focus(&next, cx);
        cx.notify();
    }

    /// Where the focus goes when it comes back from a file: Choose file, or the link field while
    /// Choose file is off for want of a network.
    fn file_stop(&self, cx: &App) -> FocusHandle {
        match FileStop::of(Network::lost(cx)) {
            FileStop::Choose => self.buttons.choose.clone(),
            FileStop::Link => self.link.read(cx).focus_handle(cx),
        }
    }

    /// Puts a chosen file away, which leaves the dialog making a blank playlist again. The
    /// button that did it goes with the file, so the focus moves first to Choose file, or to the
    /// link field while Choose file is off for want of a network.
    fn clear_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = self.file_stop(cx);
        window.focus(&next, cx);
        self.link.update(cx, |input, cx| input.set_text("", cx));
        Musicat::global(cx)
            .imports
            .clone()
            .update(cx, |imports, cx| imports.clear(cx));
        cx.notify();
    }

    /// Where a blank new playlist goes, the streaming account or the local files. It shows only
    /// while both are there to take one, since songs already picked decide it for themselves.
    fn shelves(&self, edit: &Edit, cx: &mut Context<Self>) -> Option<Div> {
        let Edit::Create { addition, shelf } = edit else {
            return None;
        };
        let session = Musicat::global(cx).session.read(cx);
        let provider = session
            .provider_name()
            .filter(|_| session.authenticated())?;
        if !addition.is_empty() || session.local_paths().is_empty() {
            return None;
        }
        let chosen = *shelf;
        let options = [
            (SharedString::from(provider), Shelf::Streaming),
            (t!("common-local-files"), Shelf::Local),
        ];
        // each side is a stop for Tab, ahead of the name, as a segmented bar draws it
        let sides = options
            .into_iter()
            .zip(&self.buttons.shelves)
            .enumerate()
            .map(|(index, ((label, option), focus))| {
                Button::new(("playlist-shelf", index))
                    .label(label)
                    .small()
                    .ghost()
                    .reachable()
                    .focus(focus)
                    .selected(option == chosen)
                    .on_click(cx.listener(move |this, _, _, cx| this.choose_shelf(option, cx)))
            });
        let bar = TabBar::new("playlist-shelf")
            .items(sides)
            .name(t!("playlist-create-shelf"))
            .flex_none();
        // The modal sets each child in a block that would stretch the bar to its full width.
        Some(div().flex().child(bar))
    }

    /// What else the dialog for a blank new playlist offers. The local shelf takes a playlist
    /// from a playlist file or from a folder of music, once a music folder is there and, when the
    /// dialog offers a choice of shelf, only while the local one is chosen. A streaming shelf
    /// whose provider files playlists into folders takes a new folder instead. The buttons take a
    /// row of their own that wraps, so a long translation never squeezes the title.
    fn imports(
        &self,
        edit: &Edit,
        choosing: bool,
        cx: &mut Context<Self>,
    ) -> Option<(Div, Vec<FocusHandle>)> {
        let Edit::Create { addition, shelf } = edit else {
            return None;
        };
        if !addition.is_empty() {
            return None;
        }
        let shelf = *shelf;
        let session = Musicat::global(cx).session.read(cx);
        let importable = !session.local_paths().is_empty() && (!choosing || shelf.local());
        let filing = session.features_of(shelf).has::<dyn FolderEdits>();
        let [import_file, from_folder, new_folder] = &self.buttons.offers;
        let button = |id, icon, label, focus: &FocusHandle| {
            Button::new(id)
                .outline()
                .small()
                .reachable()
                .focus(focus)
                .icon(icon)
                .label(label)
        };
        let import = |id, icon, label, focus: &FocusHandle, run: fn(&mut App)| {
            button(id, icon, label, focus).on_click(cx.listener(move |this, _, window, cx| {
                this.close(window, cx);
                run(cx);
            }))
        };
        let (offered, stops) = match (importable, filing) {
            (true, _) => (
                vec![
                    import(
                        "import-playlist",
                        "icons/file-music.svg",
                        t!("menu-import-playlist"),
                        import_file,
                        crate::shared::local::import_playlist,
                    ),
                    import(
                        "playlist-from-folder",
                        "icons/folder-open.svg",
                        t!("menu-playlist-from-folder"),
                        from_folder,
                        crate::shared::local::playlist_from_folder,
                    ),
                ],
                vec![import_file.clone(), from_folder.clone()],
            ),
            (false, true) => (
                vec![
                    button(
                        "create-folder",
                        "icons/folder-plus.svg",
                        t!("menu-new-folder"),
                        new_folder,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let edit = Edit::CreateFolder {
                            shelf,
                            parent: None,
                            filing: None,
                        };
                        this.show(edit, window, cx);
                    })),
                ],
                vec![new_folder.clone()],
            ),
            (false, false) => return None,
        };
        Some((div().flex().flex_wrap().gap_2().children(offered), stops))
    }

    /// Whether the details of `playlist` offer to choose a cover, and to remove the one it has,
    /// when its fields are `validated`.
    fn cover_offers(&self, playlist: &Playlist, validated: bool, cx: &App) -> (bool, bool) {
        let session = Musicat::global(cx).session.read(cx);
        let features = session.features_of(Shelf::of(&playlist.id));
        let covers = offers_cover_controls(
            playlist.owned,
            validated,
            features.has::<dyn ManagedPlaylistCovers>(),
            features.has::<dyn PlaylistCovers>(),
        );
        let library = Musicat::global(cx).library.read(cx);
        let current = library.playlist(&playlist.id).unwrap_or(playlist);
        (
            covers,
            covers && cover_removable(&self.cover, &current.cover_origin),
        )
    }

    /// The cover buttons of `playlist` that Tab stops on, in the order they stand.
    fn cover_stops(&self, playlist: &Playlist, validated: bool, cx: &App) -> Vec<FocusHandle> {
        let (covers, removable) = self.cover_offers(playlist, validated, cx);
        let [choose, remove] = &self.buttons.covers;
        // a cover being picked holds Choose still, and a still button is no stop
        let choosable = covers && self.picking.is_none();
        [
            choosable.then(|| choose.clone()),
            removable.then(|| remove.clone()),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    fn details(
        &self,
        playlist: &Playlist,
        validation: Option<DetailsValidation>,
        buttons: Vec<FocusHandle>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = *cx.theme();
        let (covers, removable) = self.cover_offers(playlist, validation.is_some(), cx);
        let library = Musicat::global(cx).library.read(cx);
        let current = library.playlist(&playlist.id).unwrap_or(playlist);
        let preview = self.preview(current);
        let origin = current.cover_origin.clone();
        let [choose_focus, remove_focus] = &self.buttons.covers;
        let form = match validation {
            Some(validation) => {
                let name_error = match validation.name_problem {
                    Some(NameProblem::Empty) => Some(t!("playlist-name-empty")),
                    Some(NameProblem::TooLong) => {
                        Some(t!("playlist-name-too-long", max = validation.name_limit))
                    }
                    None => None,
                };
                let description_error = validation.description_too_long.then(|| {
                    t!(
                        "playlist-description-too-long",
                        max = validation.description_limit
                    )
                });
                let count_color = match validation.description_too_long {
                    true => theme.danger,
                    false => theme.muted_foreground,
                };
                let counter = Label::new(t!(
                    "playlist-description-count",
                    count = validation.description_units,
                    max = validation.description_limit
                ))
                .text_size(theme.text(Text::Small))
                .text_color(count_color)
                .font_features(tabular());
                Form::new("playlist-details-form")
                    .name(t!("playlist-edit-title"))
                    .gap(theme.metrics.pad * 1.5)
                    .field(
                        Field::new(&self.name, cx)
                            .label(t!("playlist-name-label"))
                            .error(name_error),
                    )
                    .field(
                        Field::new(&self.description, cx)
                            .label(t!("playlist-description-label"))
                            .aside(counter)
                            .error(description_error),
                    )
                    .placed(buttons)
            }
            None => self.name_form(Vec::new(), buttons, cx),
        };
        div()
            .flex()
            .items_start()
            .gap(theme.metrics.pad)
            .child(
                Artwork::new(preview)
                    .size(theme.metrics.cover)
                    .corner_radius(theme.radius)
                    .fallback(PinKind::Playlist.icon())
                    .flex_none(),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(form)
                    .when(covers, |column| {
                        column.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_2()
                                .child(
                                    Button::new("choose-playlist-cover")
                                        .outline()
                                        .small()
                                        .reachable()
                                        .focus(choose_focus)
                                        .icon("icons/image.svg")
                                        .label(t!("playlist-cover-choose"))
                                        .disabled(self.picking.is_some())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.choose_cover(window, cx)
                                        })),
                                )
                                .when(removable, |row| {
                                    row.child(
                                        Button::new("remove-playlist-cover")
                                            .ghost()
                                            .small()
                                            .reachable()
                                            .focus(remove_focus)
                                            .icon("icons/image-off.svg")
                                            .label(t!("playlist-cover-remove"))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                // the button goes with the cover, so the focus
                                                // moves to Choose cover first
                                                window.focus(&this.buttons.covers[0], cx);
                                                this.remove_cover(&origin, cx)
                                            })),
                                    )
                                }),
                        )
                    }),
            )
    }
}

impl Overlay for PlaylistEditor {
    fn open(&self, _: &Window, _: &App) -> bool {
        self.edit.is_some()
    }
}

impl Render for PlaylistEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(edit) = self.edit.clone() else {
            return div().into_any_element();
        };
        if std::mem::take(&mut self.focus_link) {
            let link = self.link.read(cx).focus_handle(cx);
            window.on_next_frame(move |window, cx| window.focus(&link, cx));
        }
        let theme = *cx.theme();
        let shelves = self.shelves(&edit, cx);
        let imports = self.imports(&edit, shelves.is_some(), cx);
        let (imports, offers) = match imports {
            Some((imports, offers)) => (Some(imports), offers),
            None => (None, Vec::new()),
        };
        let link = self.link_section(&edit, cx);
        let clears = link.as_ref().is_some_and(|(_, clears)| *clears);
        let link = link.map(|(link, _)| link);
        let importing = self.importing(cx);
        let (found, running) = match Musicat::global(cx).imports.read(cx).recognition() {
            Some(Recognition::Found(found)) if importing && !Network::lost(cx) => {
                (Some(found.earlier.is_some()), found.running.clone())
            }
            _ => (None, None),
        };
        // a list being imported now offers its playlist, which opens once the library lists it
        let opens = running.as_ref().map(|playlist| {
            Musicat::global(cx)
                .library
                .read(cx)
                .playlist(playlist)
                .is_some()
        });
        // Import as new stays beside Update and beside opening the playlist being filled
        let other = found == Some(true) || running.is_some();
        let detail = match &edit {
            Edit::SaveQueue(songs) => {
                let plan = queue_plan(songs, cx);
                let (folded, unsupported) = plan
                    .as_ref()
                    .map_or((0, 0), |plan| (plan.folded(), plan.unsupported));
                let repeats = (folded > 0).then(|| t!("playlist-queue-repeats", count = folded));
                let outside =
                    (unsupported > 0).then(|| t!("playlist-queue-outside", count = unsupported));
                match (repeats, outside) {
                    (Some(repeats), Some(outside)) => Some(format!("{repeats} {outside}").into()),
                    (repeats, outside) => repeats.or(outside),
                }
            }
            _ => edit.detail(),
        };

        let validation = self.details_validation(cx);
        let invalid = validation.is_some_and(DetailsValidation::has_error);
        let links = self.links(cx);
        let width = editor_width(
            matches!(&edit, Edit::Details(_)),
            links,
            theme.metrics.cover,
            theme.metrics.pad,
        );
        let blocked = invalid || (importing && found.is_none()) || opens == Some(false);
        // Tab walks the choice of shelf, the fields, then the buttons the dialog draws and can
        // press in the order they stand: Choose file, the card's clear, the other ways to make a
        // playlist or the cover's, and the answers
        let leading: Vec<FocusHandle> = match shelves.is_some() {
            true => self.buttons.shelves.to_vec(),
            false => Vec::new(),
        };
        let covers = match &edit {
            Edit::Details(playlist) => self.cover_stops(playlist, validation.is_some(), cx),
            _ => Vec::new(),
        };
        let buttons: Vec<FocusHandle> = [
            (links && !Network::lost(cx)).then(|| self.buttons.choose.clone()),
            clears.then(|| self.buttons.clear.clone()),
        ]
        .into_iter()
        .flatten()
        .chain(covers)
        .chain(offers)
        .chain(
            [
                Some(self.buttons.cancel.clone()),
                other.then(|| self.buttons.other.clone()),
                (!blocked).then(|| self.buttons.apply.clone()),
            ]
            .into_iter()
            .flatten(),
        )
        .collect();
        let fields: Vec<FocusHandle> = match &edit {
            _ if edit.plain() => Vec::new(),
            Edit::Details(_) if validation.is_some() => vec![
                self.name.read(cx).focus_handle(cx),
                self.description.read(cx).focus_handle(cx),
            ],
            _ if links => vec![
                self.name.read(cx).focus_handle(cx),
                self.link.read(cx).focus_handle(cx),
            ],
            _ => vec![self.name.read(cx).focus_handle(cx)],
        };
        let order = leading.iter().cloned().chain(fields).chain(buttons.clone());

        // the card of a pasted link comes and goes under the field, so the dialog grows down
        let grows = self.links(cx);
        Modal::new("playlist-editor", edit.title())
            .when(grows, Modal::grows)
            .focus(self.focus.handle())
            .tab_order(order)
            .w(width)
            .when_some(detail, Modal::detail)
            .when_some(shelves, Modal::child)
            .map(|modal| match &edit {
                Edit::Details(playlist) => {
                    modal.child(self.details(playlist, validation, buttons.clone(), cx))
                }
                _ if edit.plain() => modal,
                _ => modal.child(self.name_form(leading.clone(), buttons.clone(), cx)),
            })
            .when_some(link, Modal::child)
            .when_some(imports, Modal::child)
            .action(
                Button::new("cancel-playlist-edit")
                    .ghost()
                    .reachable()
                    .focus(&self.buttons.cancel)
                    .label(t!("common-cancel"))
                    .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
            )
            .when(other, |modal| {
                modal.action(
                    Button::new("import-as-new")
                        .outline()
                        .reachable()
                        .focus(&self.buttons.other)
                        .label(t!("playlist-import-new"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.import(ImportStart::New, window, cx)
                        })),
                )
            })
            .action(
                Button::new("apply-playlist-edit")
                    .when_else(
                        edit.deletes(),
                        |button| button.destructive(),
                        |button| button.primary(),
                    )
                    .reachable()
                    .focus(&self.buttons.apply)
                    .disabled(blocked)
                    .label(match (importing, opens.is_some(), found) {
                        (true, true, _) => t!("playlist-import-open"),
                        (true, false, Some(true)) => t!("playlist-import-update"),
                        (true, false, _) => t!("playlist-import-start"),
                        (false, ..) => edit.confirm(),
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.apply(window, cx))),
            )
            .on_dismiss(cx.listener(|this, _, window, cx| this.close(window, cx)))
            .on_submit(cx.listener(|this, _, window, cx| {
                // Enter on another button presses that button instead
                let buttons = &this.buttons;
                let elsewhere = [
                    &buttons.choose,
                    &buttons.cancel,
                    &buttons.other,
                    &buttons.clear,
                ]
                .into_iter()
                .chain(&buttons.shelves)
                .chain(&buttons.offers)
                .chain(&buttons.covers)
                .any(|handle| handle.is_focused(window));
                if !elsewhere {
                    this.apply(window, cx);
                }
            }))
            .into_any_element()
    }
}

/// Validates the edited name and description against UTF-16 unit limits.
fn validate_details(
    name: &str,
    description: &str,
    name_limit: usize,
    description_limit: usize,
) -> DetailsValidation {
    let trimmed_name = name.trim();
    let name_units = trimmed_name.encode_utf16().count();
    let name_problem = if trimmed_name.is_empty() {
        Some(NameProblem::Empty)
    } else if name_units > name_limit {
        Some(NameProblem::TooLong)
    } else {
        None
    };
    let description_units = description.trim().encode_utf16().count();
    DetailsValidation {
        name_problem,
        name_limit,
        description_units,
        description_limit,
        description_too_long: description_units > description_limit,
    }
}

/// Builds a [`PlaylistPatch`] containing only the fields the listener changed, omitting untouched
/// fields and using `Some(None)` to clear an existing description.
fn details_patch(
    playlist: &Playlist,
    trimmed_name: &str,
    initial_description: &str,
    raw_description: &str,
) -> PlaylistPatch {
    let name = (!trimmed_name.is_empty() && trimmed_name != playlist.name)
        .then(|| trimmed_name.to_owned());
    let description = match raw_description == initial_description {
        true => None,
        false => {
            let trimmed = raw_description.trim();
            let wanted = (!trimmed.is_empty()).then(|| trimmed.to_owned());
            (wanted != playlist.description).then_some(wanted)
        }
    };
    PlaylistPatch { name, description }
}

/// Whether the playlist editor shows cover choose/remove controls for a playlist. Managed owned
/// playlists require [`ManagedPlaylistCovers`]; other providers use [`PlaylistCovers`].
fn offers_cover_controls(
    owned: bool,
    managed: bool,
    has_managed_covers: bool,
    has_playlist_covers: bool,
) -> bool {
    match managed {
        true => owned && has_managed_covers,
        false => has_playlist_covers,
    }
}

/// The preferred width of the playlist editor dialog. When the cover preview sits beside the form,
/// the dialog widens by the preview and its gap so the form keeps the create dialog's width while
/// [`Modal`] clamps it to the viewport. A dialog that offers a link to import is wider too, so the
/// link field, Choose file, the list's card and three answers have room side by side.
fn editor_width(shows_preview: bool, links: bool, cover: Pixels, pad: Pixels) -> Pixels {
    let base = match links {
        true => cover * 3.3,
        false => cover * 2.8,
    };
    match shows_preview {
        true => base + cover + pad,
        false => base,
    }
}

/// What clicking the remove-cover button sets the pending edit to: [`CoverEdit::Remove`] when the
/// playlist may hold a custom cover, or [`CoverEdit::Keep`] to discard a newly picked file without
/// deleting a provider cover or mosaic.
/// The picture a file dialog's `answer` picked: none when it was cancelled, failed or came back
/// empty.
fn picked<E, F>(
    answer: Result<Result<Option<Vec<std::path::PathBuf>>, E>, F>,
) -> Option<std::path::PathBuf> {
    answer.ok()?.ok()??.into_iter().next()
}

fn cover_after_remove(origin: &CoverOrigin) -> CoverEdit {
    match origin.removable() {
        true => CoverEdit::Remove,
        false => CoverEdit::Keep,
    }
}

/// Whether the remove-cover button is offered for the current pending cover edit and origin.
fn cover_removable(edit: &CoverEdit, origin: &CoverOrigin) -> bool {
    match edit {
        CoverEdit::Keep => origin.removable(),
        CoverEdit::Replace(_) => true,
        CoverEdit::Remove => false,
    }
}

/// The cover image shown in the editor preview for `playlist` under the pending `edit`.
fn cover_preview(edit: &CoverEdit, playlist: &Playlist) -> Option<SharedString> {
    match (edit, &playlist.cover_origin) {
        (CoverEdit::Replace(path), _) => Some(format!("file://{}", path.display()).into()),
        (CoverEdit::Remove, CoverOrigin::Own { fallback }) => fallback.clone().map(Into::into),
        (CoverEdit::Remove, _) => None,
        (CoverEdit::Keep, _) => playlist.cover.clone().map(Into::into),
    }
}

/// Whether a found list's name may take the place of `typed`, the name field's text: it may
/// while the field is blank or still holds `filled`, the name the dialog put there itself.
fn replaceable(typed: &str, filled: Option<&str>) -> bool {
    typed.is_empty() || filled.is_some_and(|filled| filled.trim() == typed)
}

/// Whether `typed`, the name field's text, is still the name the dialog filled in itself, which
/// it may take away again. A name the listener typed or changed is theirs and stays.
fn filled_by_dialog(typed: &str, filled: Option<&str>) -> bool {
    !typed.is_empty() && filled.is_some_and(|filled| filled.trim() == typed)
}

/// `name`, or the first of "name (2)", "name (3)" and so on that no playlist has yet.
fn unused_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_owned();
    }
    (2..)
        .map(|number| format!("{name} ({number})"))
        .find(|numbered| !taken(numbered))
        .unwrap_or_else(|| name.to_owned())
}

/// Whether text in the name field is a link to import rather than a name: the whole text is one
/// link an import knows, of a service Musicat reads or one it can say it cannot read yet.
fn link_in_name(text: &str) -> bool {
    let text = text.trim();
    !text.is_empty()
        && !text.contains(char::is_whitespace)
        && music::link::pasted(text).is_some_and(|url| music::import::links::read(&url).is_some())
}

/// How one edit of the name field came in, as the field reported it.
/// The control the focus comes back to from a file chosen, cancelled or put away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileStop {
    /// Choose file, which a file picked or put away leaves in place.
    Choose,
    /// The link field, while Choose file is off for want of a network and is no stop.
    Link,
}

impl FileStop {
    fn of(offline: bool) -> Self {
        match offline {
            true => Self::Link,
            false => Self::Choose,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NameEdit {
    Typed,
    Pasted,
}

/// Whether an edit of the name field that left `after` in it brought in a link to import: a
/// paste after which the field holds nothing but the link, also one pasted over a selected
/// part of it. A link typed a character at a time stays a name, however much of it is typed.
fn link_arrived(edit: NameEdit, after: &str) -> bool {
    edit == NameEdit::Pasted && link_in_name(after)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gpui::px;

    use super::*;

    fn managed_playlist(name: &str, description: Option<&str>, revision: u32) -> Playlist {
        Playlist {
            id: ItemId::provider("2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11"),
            name: name.to_owned(),
            description: description.map(str::to_owned),
            owned: true,
            revision: Some(revision.to_be_bytes().to_vec()),
            ..Playlist::default()
        }
    }

    #[test]
    fn details_patch_emits_only_changed_fields_and_null_to_clear() {
        let playlist = managed_playlist("Night", Some("Synth & rain"), 5);
        assert!(
            details_patch(&playlist, "Night", "Synth & rain", "Synth & rain").is_empty(),
            "unchanged fields must not send a patch"
        );
        assert_eq!(
            details_patch(&playlist, "Day", "Synth & rain", "Synth & rain"),
            PlaylistPatch {
                name: Some("Day".to_owned()),
                description: None,
            }
        );
        assert_eq!(
            details_patch(&playlist, "Night", "Synth & rain", "   "),
            PlaylistPatch {
                name: None,
                description: Some(None),
            }
        );
        assert_eq!(
            details_patch(&playlist, "Day", "Synth & rain", "  Chill  "),
            PlaylistPatch {
                name: Some("Day".to_owned()),
                description: Some(Some("Chill".to_owned())),
            }
        );

        // Leaving an existing multiline description untouched keeps it omitted from the patch.
        let multiline = managed_playlist("Mix", Some("Line 1\nLine 2"), 9);
        let initial = single_line(multiline.description.as_deref().unwrap_or_default());
        assert_eq!(
            details_patch(&multiline, "Renamed", &initial, &initial),
            PlaylistPatch {
                name: Some("Renamed".to_owned()),
                description: None,
            }
        );
        assert_eq!(multiline.revision, Some(9u32.to_be_bytes().to_vec()));
    }

    #[test]
    fn details_validation_counts_utf16_units_for_name_and_description() {
        let ok = validate_details("Mix", &"😀".repeat(250), 200, 500);
        assert!(!ok.has_error());
        assert_eq!(ok.description_units, 500);

        let over_desc = validate_details("Mix", &"😀".repeat(251), 200, 500);
        assert!(over_desc.has_error());
        assert!(over_desc.description_too_long);
        assert_eq!(over_desc.description_units, 502);

        let empty_name = validate_details("   ", "", 200, 500);
        assert_eq!(empty_name.name_problem, Some(NameProblem::Empty));
        assert!(empty_name.has_error());

        let long_name = validate_details(&"a".repeat(201), "", 200, 500);
        assert_eq!(long_name.name_problem, Some(NameProblem::TooLong));
        assert!(long_name.has_error());
    }

    #[test]
    fn cover_controls_require_managed_covers_for_managed_playlists_and_keep_legacy_path() {
        assert!(offers_cover_controls(true, true, true, false));
        assert!(!offers_cover_controls(true, true, false, true));
        assert!(!offers_cover_controls(false, true, true, true));
        assert!(offers_cover_controls(true, false, false, true));
        assert!(!offers_cover_controls(true, false, true, false));
    }

    #[test]
    fn cover_remove_and_preview_respect_cover_origin_and_preserve_fallbacks() {
        let picked = CoverEdit::Replace(PathBuf::from("/tmp/new-cover.png"));
        let mosaic = Playlist {
            cover: Some("file:///mosaics/mix-4.png".to_owned()),
            cover_origin: CoverOrigin::Provider,
            ..managed_playlist("Mix", None, 1)
        };
        assert!(!cover_removable(&CoverEdit::Keep, &mosaic.cover_origin));
        assert!(cover_removable(&picked, &mosaic.cover_origin));
        assert_eq!(
            cover_preview(&picked, &mosaic).as_deref(),
            Some("file:///tmp/new-cover.png")
        );
        let discarded = cover_after_remove(&mosaic.cover_origin);
        assert_eq!(discarded, CoverEdit::Keep);
        assert_eq!(
            cover_preview(&discarded, &mosaic).as_deref(),
            Some("file:///mosaics/mix-4.png")
        );

        let local_own = Playlist {
            cover: Some("file:///covers/local.jpg".to_owned()),
            cover_origin: CoverOrigin::Own {
                fallback: Some("file:///art/first.jpg".to_owned()),
            },
            ..Playlist::default()
        };
        assert!(cover_removable(&CoverEdit::Keep, &local_own.cover_origin));
        let removed = cover_after_remove(&local_own.cover_origin);
        assert_eq!(removed, CoverEdit::Remove);
        assert!(!cover_removable(&removed, &local_own.cover_origin));
        assert_eq!(
            cover_preview(&removed, &local_own).as_deref(),
            Some("file:///art/first.jpg")
        );

        let musicat_failed_download = Playlist {
            cover: None,
            cover_origin: CoverOrigin::Own { fallback: None },
            ..managed_playlist("Mix", None, 2)
        };
        assert!(cover_removable(
            &CoverEdit::Keep,
            &musicat_failed_download.cover_origin
        ));
        assert_eq!(
            cover_after_remove(&musicat_failed_download.cover_origin),
            CoverEdit::Remove
        );
        assert_eq!(
            cover_preview(&CoverEdit::Remove, &musicat_failed_download),
            None
        );

        let legacy = managed_playlist("Legacy", None, 1);
        assert_eq!(legacy.cover_origin, CoverOrigin::Unknown);
        assert_eq!(cover_preview(&CoverEdit::Keep, &legacy), None);
        assert!(cover_removable(&CoverEdit::Keep, &legacy.cover_origin));
        assert_eq!(cover_after_remove(&legacy.cover_origin), CoverEdit::Remove);
        assert!(!cover_removable(&CoverEdit::Remove, &legacy.cover_origin));
    }

    #[test]
    fn editor_width_adds_preview_and_gap_for_details_at_any_scale() {
        for (cover, pad) in [(px(110.), px(12.)), (px(160.), px(18.))] {
            let create = editor_width(false, false, cover, pad);
            let details = editor_width(true, false, cover, pad);
            let import = editor_width(false, true, cover, pad);
            assert_eq!(create, cover * 2.8);
            assert_eq!(details, create + cover + pad);
            assert!(details > cover * 3.4);
            assert!(import > create);
        }
    }

    #[test]
    fn only_a_name_the_dialog_filled_in_goes_when_the_link_does() {
        assert!(filled_by_dialog("Road trip", Some("Road trip")));
        assert!(filled_by_dialog("Road trip", Some(" Road trip ")));
        // the listener typed their own, changed the filled one, or there is nothing to take
        assert!(!filled_by_dialog("Mine", None));
        assert!(!filled_by_dialog("Road trip 2", Some("Road trip")));
        assert!(!filled_by_dialog("", Some("Road trip")));
    }

    #[test]
    fn only_a_link_pasted_whole_moves_over() {
        let link = "https://music.youtube.com/playlist?list=PL4fGSI1pDJn6puJdseH2Rt9sMvt9E2M4i";
        // pasted into an empty field, over a name that was selected, or over the start of the
        // same link the listener had selected
        assert!(link_arrived(NameEdit::Pasted, link));
        assert!(link_arrived(NameEdit::Pasted, &format!("  {link} ")));
        // typed a character at a time, or in chunks as a key repeat delivers it, nothing moves,
        // even once the text reads as a link
        for (end, _) in link.char_indices().skip(1).chain([(link.len(), ' ')]) {
            let after = &link[..end];
            assert!(
                !link_arrived(NameEdit::Typed, after),
                "{after} moved while typed"
            );
        }
        // a name stays a name, pasted or typed, and so does a link pasted beside a name
        assert!(!link_arrived(NameEdit::Pasted, "Road trip"));
        assert!(!link_arrived(NameEdit::Typed, "Road trip"));
        assert!(!link_arrived(
            NameEdit::Pasted,
            &format!("Road trip {link}")
        ));
    }

    #[test]
    fn a_link_in_the_name_field_moves_over_but_a_name_stays() {
        for link in [
            "https://music.youtube.com/playlist?list=PL4fGSI1pDJn6puJdseH2Rt9sMvt9E2M4i",
            "  https://www.youtube.com/playlist?list=PLx0sYbCqOb8TBPRdmBHs5Iftvv9TPboYG ",
            "https://soundcloud.com/someone/sets/road-trip",
            "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M",
            "music.youtube.com/playlist?list=PL4fGSI1pDJn6puJdseH2Rt9sMvt9E2M4i",
        ] {
            assert!(link_in_name(link), "{link} should move to the link field");
        }
        for name in [
            "",
            "Road trip",
            "Songs from https://music.youtube.com/playlist?list=PL4fGSI1pDJn6puJdseH2Rt9sMvt9E2M4i",
            "https://example.com/my-playlist",
            "hello.world",
        ] {
            assert!(!link_in_name(name), "{name:?} should stay a name");
        }
    }

    #[test]
    fn a_name_filled_from_one_link_gives_way_to_the_next_until_the_listener_edits_it() {
        assert!(replaceable("", None));
        assert!(replaceable("Road trip", Some("Road trip")));
        // the listener typed their own name, or changed the one filled in
        assert!(!replaceable("Mine", None));
        assert!(!replaceable("Road trip 2", Some("Road trip")));
    }

    #[test]
    fn a_filled_name_a_playlist_already_has_gets_the_next_number() {
        let taken = ["Chart", "Chart (2)"];
        let has = |name: &str| taken.contains(&name);
        assert_eq!(unused_name("Road trip", has), "Road trip");
        assert_eq!(unused_name("Chart", has), "Chart (3)");
    }

    #[test]
    fn a_cover_dialog_cancelled_failed_or_empty_picks_nothing() {
        let pick = |answer: Result<Result<Option<Vec<PathBuf>>, ()>, ()>| picked(answer);
        assert_eq!(pick(Ok(Ok(None))), None);
        assert_eq!(pick(Ok(Ok(Some(Vec::new())))), None);
        assert_eq!(pick(Ok(Err(()))), None);
        assert_eq!(pick(Err(())), None);
        let cover = PathBuf::from("/tmp/cover.png");
        assert_eq!(pick(Ok(Ok(Some(vec![cover.clone()])))), Some(cover));
    }

    #[test]
    fn the_focus_comes_back_from_a_file_to_choose_file_or_the_link_while_offline() {
        assert_eq!(FileStop::of(false), FileStop::Choose);
        assert_eq!(FileStop::of(true), FileStop::Link);
    }
}
