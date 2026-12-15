use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Div, Hsla, PathPromptOptions, Pixels, SharedString, Stateful, div,
    px, svg,
};
use i18n::t;
use router::{Destination, SettingsPage, navigate};
use state::{Decision, Halt, Match, Musicat, Step, UploadFailure, UploadItem, Uploads, Verdict};
use ui::{ActiveTheme as _, Artwork, Button, Label, Perch, TabBar, Text, Tipped as _};

use super::{Group, SettingsView, Slot};
use crate::shared::row_button::RowButton as _;

/// How tall the bar of the file being sent stands. It does not scale with the text.
const BAR: Pixels = px(3.);
/// The width of the track number column, in list rows.
const NUMBER: f32 = 0.6;
/// How much a line saying what a file matched adds to its row, in list rows, for the height an
/// album off screen is given before it is first built.
const FOUND_LINES: f32 = 0.8;
/// How tall a disc's heading stands, in list rows, for the same estimate.
const DISC_HEADING: f32 = 0.5;

/// One album of the queue: the files sharing an album artist and album, in disc order.
struct Album<'a> {
    key: String,
    items: Vec<&'a UploadItem>,
}

/// Where an album's files sit in the queue, so its block can build it again from the queue as
/// it stands when the block comes on screen.
struct Placed {
    key: String,
    block: SharedString,
    places: Vec<usize>,
}

/// The queue's albums as last worked out, each with the height its block holds until it is
/// built. Kept until files join or leave the queue or rows change size, so a frame of a long
/// queue does not group every file again.
pub(super) struct UploadAlbums {
    shape: u64,
    row: Pixels,
    albums: Rc<[(Placed, Pixels)]>,
}

impl SettingsView {
    /// Studio's library section: the row that opens the uploads, for an account that may upload.
    pub(super) fn manage_library_groups(&self, cx: &App) -> Vec<Group> {
        match uploads_open(cx) {
            true => vec![Group::new("settings-group-library").rows([Slot::UploadsLink])],
            false => Vec::new(),
        }
    }

    pub(super) fn uploads_groups(&self, cx: &App) -> Vec<Group> {
        match uploads_open(cx) {
            true => vec![Group::untitled().rows([Slot::Uploads])],
            false => Vec::new(),
        }
    }

    /// The row that opens the uploads page, saying what is waiting there.
    pub(super) fn uploads_link_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let uploads = Musicat::global(cx).uploads.read(cx);
        let waiting = uploads
            .items()
            .iter()
            .filter(|item| !matches!(item.step, Step::Done { .. } | Step::Skipped { .. }))
            .count();
        let value = match waiting {
            0 => t!("settings-uploads-none"),
            count => t!("count-uploads-waiting", count = count),
        };
        Button::new("settings-uploads")
            .drill_with_status(t!("settings-uploads"), value, cx)
            .on_click(|_, _, cx| navigate(Destination::Settings(SettingsPage::Uploads), cx))
            .into_any_element()
    }

    /// The uploads page: what is queued, grouped by album and disc, with the choices and the
    /// progress of each file, under the buttons that add files and start or pause the queue.
    pub(super) fn uploads(&self, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.entity();
        let cx: &App = cx;
        let theme = *cx.theme();
        let entity = Musicat::global(cx).uploads.clone();
        let uploads = entity.read(cx);
        let items = uploads.items();

        let review = items.iter().filter(|item| item.step == Step::Review);
        let ready = review
            .clone()
            .filter(|item| item.decision == Some(Decision::Upload))
            .count();
        let undecided = review
            .clone()
            .filter(|item| matches!(item.verdict, Verdict::Possible(_)) && item.decision.is_none())
            .count();
        let exact = review
            .clone()
            .filter(|item| matches!(item.verdict, Verdict::ExactCopy(_)))
            .count();
        let unreadable = review
            .clone()
            .filter(|item| item.verdict == Verdict::Unreadable)
            .count();
        let finished = items
            .iter()
            .filter(|item| matches!(item.step, Step::Done { .. } | Step::Skipped { .. }))
            .count();
        let waiting = items
            .iter()
            .filter(|item| matches!(item.step, Step::Waiting | Step::Sending | Step::Stored))
            .count();
        let bytes: u64 = review
            .clone()
            .filter(|item| item.decision == Some(Decision::Upload))
            .map(|item| item.file.size)
            .sum();

        let mut notes: Vec<AnyElement> = Vec::new();
        if let Some(halt) = uploads.halt() {
            let (title, message) = match halt {
                Halt::Offline => (
                    t!("uploads-halt-offline"),
                    t!("uploads-halt-offline-detail"),
                ),
                Halt::SignIn => (
                    t!("uploads-halt-sign-in"),
                    t!("uploads-halt-sign-in-detail"),
                ),
                Halt::Library => (
                    t!("uploads-halt-library"),
                    t!("uploads-halt-library-detail"),
                ),
                Halt::NotOwner => (t!("uploads-halt-owner"), t!("uploads-halt-owner-detail")),
                Halt::CannotResume => (t!("uploads-halt-resume"), t!("uploads-halt-resume-detail")),
            };
            notes.push(
                ui::Notice::new(title, message)
                    .failed()
                    .spoken("uploads-halt")
                    .into_any_element(),
            );
        } else if uploads.restored() {
            notes.push(
                ui::Notice::new(
                    t!("uploads-restored"),
                    t!("uploads-restored-detail", count = waiting),
                )
                .icon("icons/rotate-ccw-clock.svg")
                .spoken("uploads-restored")
                .into_any_element(),
            );
        }
        if uploads.stopping() {
            notes.push(status_line("uploads-stopping", t!("uploads-stopping"), cx));
        }
        if uploads.reading() > 0 {
            notes.push(status_line(
                "uploads-reading",
                t!("uploads-reading", count = uploads.reading()),
                cx,
            ));
        } else if let Some(picked) = uploads.picked() {
            let mut said = t!("uploads-picked", count = picked.added).to_string();
            if picked.queued > 0 {
                said.push(' ');
                said.push_str(&t!("uploads-picked-queued", count = picked.queued));
            }
            if picked.unsupported > 0 {
                said.push(' ');
                said.push_str(&t!(
                    "uploads-picked-unsupported",
                    count = picked.unsupported
                ));
            }
            notes.push(status_line("uploads-picked", said.into(), cx));
        }

        let summary = (!items.is_empty()).then(|| {
            let mut parts = vec![t!("count-uploads-ready", count = ready).to_string()];
            if bytes > 0 {
                parts.push(size_text(bytes).to_string());
            }
            if undecided > 0 {
                parts.push(t!("count-uploads-possible", count = undecided).to_string());
            }
            if exact > 0 {
                parts.push(t!("count-uploads-exact", count = exact).to_string());
            }
            if unreadable > 0 {
                parts.push(t!("count-uploads-unreadable", count = unreadable).to_string());
            }
            if waiting > 0 {
                parts.push(t!("count-uploads-waiting", count = waiting).to_string());
            }
            if finished > 0 {
                parts.push(t!("count-uploads-finished", count = finished).to_string());
            }
            status_line("uploads-summary", parts.join(" · ").into(), cx)
        });

        let active = uploads.active();
        let paused = uploads.paused();
        let stopping = uploads.stopping();
        let busy = uploads.reading() > 0;
        let actions = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap_2()
            .min_h(theme.metrics.list_row)
            .child(
                Button::new("uploads-add-files")
                    .label(t!("uploads-add-files"))
                    .icon("icons/file-music.svg")
                    .small()
                    .outline()
                    .disabled(busy)
                    .on_click(|_, _, cx| choose(false, cx)),
            )
            .child(
                Button::new("uploads-add-folder")
                    .label(t!("uploads-add-folder"))
                    .icon("icons/folder-plus.svg")
                    .small()
                    .outline()
                    .disabled(busy)
                    .on_click(|_, _, cx| choose(true, cx)),
            )
            .when(ready > 0, |row| {
                let entity = entity.clone();
                row.child(
                    Button::new("uploads-start")
                        .label(t!("uploads-start", count = ready))
                        .icon("icons/upload.svg")
                        .small()
                        .primary()
                        .disabled(stopping)
                        .on_click(move |_, _, cx| entity.update(cx, Uploads::start)),
                )
            })
            .when(active && !paused, |row| {
                let entity = entity.clone();
                row.child(
                    Button::new("uploads-pause")
                        .label(t!("uploads-pause"))
                        .icon("icons/pause.svg")
                        .small()
                        .outline()
                        .on_click(move |_, _, cx| entity.update(cx, Uploads::pause)),
                )
            })
            .when(!active && !stopping && paused && waiting > 0, |row| {
                let entity = entity.clone();
                row.child(
                    Button::new("uploads-resume")
                        .label(t!("uploads-resume"))
                        .icon("icons/play.svg")
                        .small()
                        .primary()
                        .on_click(move |_, _, cx| entity.update(cx, Uploads::resume)),
                )
            })
            .when(undecided > 0, |row| {
                let (skip, keep) = (entity.clone(), entity.clone());
                row.child(
                    Button::new("uploads-skip-possible")
                        .label(t!("uploads-skip-possible"))
                        .small()
                        .ghost()
                        .on_click(move |_, _, cx| {
                            skip.update(cx, |uploads, cx| {
                                uploads.decide_possible(Decision::Skip, cx)
                            })
                        }),
                )
                .child(
                    Button::new("uploads-keep-possible")
                        .label(t!("uploads-keep-possible"))
                        .small()
                        .ghost()
                        .on_click(move |_, _, cx| {
                            keep.update(cx, |uploads, cx| {
                                uploads.decide_possible(Decision::Upload, cx)
                            })
                        }),
                )
            })
            .when(finished > 0, |row| {
                let entity = entity.clone();
                row.child(
                    Button::new("uploads-clear-finished")
                        .label(t!("uploads-clear-finished"))
                        .small()
                        .ghost()
                        .on_click(move |_, _, cx| entity.update(cx, Uploads::clear_finished)),
                )
            });

        // only the albums on screen are built: the others hold their height, so a queue of
        // thousands of files lays out, scrolls and redraws as a short one does
        let albums = self.upload_albums(uploads.shape(), items, cx);
        let count = albums.len();
        let list = albums
            .iter()
            .enumerate()
            .map(|(index, (placed, estimate))| {
                let albums = albums.clone();
                let view = view.clone();
                ui::Lazy::new(placed.block.clone(), move |_, cx| {
                    let placed = &albums[index].0;
                    let items = Musicat::global(cx).uploads.read(cx).items();
                    let album = Album {
                        key: placed.key.clone(),
                        items: placed
                            .places
                            .iter()
                            .filter_map(|place| items.get(*place))
                            .collect(),
                    };
                    if album.items.is_empty() {
                        return div().into_any_element();
                    }
                    view.read(cx).album(album, (index, count), cx)
                })
                .estimated(*estimate)
                .into_any_element()
            })
            .collect::<Vec<_>>();
        let empty = items.is_empty().then(|| {
            Label::new(t!("uploads-empty"))
                .spoken("uploads-empty")
                .flex()
                .items_center()
                .min_h(theme.metrics.list_row)
                .text_color(theme.muted_foreground)
        });

        div()
            .flex()
            .flex_col()
            .gap_3()
            // who an upload is shared with, said before anything can be added
            .child(status_line(
                "settings-uploads-detail",
                t!("settings-uploads-detail"),
                cx,
            ))
            .children(notes)
            .child(actions)
            .children(summary)
            .children(empty)
            .child(
                div()
                    .id("uploads-albums")
                    .role(Role::List)
                    .aria_label(t!("settings-uploads"))
                    .flex()
                    .flex_col()
                    .gap_4()
                    .children(list),
            )
            .into_any_element()
    }

    /// The queue's albums and their blocks' heights, worked out again only when files joined
    /// or left the queue or rows changed size since the last time.
    fn upload_albums(&self, shape: u64, items: &[UploadItem], cx: &App) -> Rc<[(Placed, Pixels)]> {
        let row = cx.theme().metrics.list_row;
        let mut held = self.upload_albums.borrow_mut();
        if let Some(held) = held
            .as_ref()
            .filter(|held| held.shape == shape && held.row == row)
        {
            return held.albums.clone();
        }
        let albums: Rc<[(Placed, Pixels)]> = albums(items)
            .into_iter()
            .map(|placed| {
                let estimate = album_estimate(&placed, items, cx);
                (placed, estimate)
            })
            .collect();
        *held = Some(UploadAlbums {
            shape,
            row,
            albums: albums.clone(),
        });
        albums
    }

    /// One album: its cover, name, artist and counts, then its files by disc.
    fn album(&self, album: Album<'_>, (index, count): (usize, usize), cx: &App) -> AnyElement {
        let theme = *cx.theme();
        let first = album.items[0];
        let cover = album
            .items
            .iter()
            .find_map(|item| item.file.cover.as_ref())
            .map(|cover| format!("file://{}", cover.path.display()));
        let discs = {
            let mut discs: Vec<u32> = album
                .items
                .iter()
                .map(|item| item.file.disc_no.unwrap_or(1))
                .collect();
            discs.dedup();
            discs
        };
        let several = discs.len() > 1;
        let year = first.file.year.map(|year| year.to_string());
        let byline = [Some(first.file.album_artist.clone()), year]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        let total = album.items.len();
        let mut rows: Vec<AnyElement> = Vec::new();
        let mut shown_disc = None;
        for (place, item) in album.items.iter().enumerate() {
            let disc = item.file.disc_no.unwrap_or(1);
            if several && shown_disc != Some(disc) {
                shown_disc = Some(disc);
                rows.push(
                    Label::new(t!("uploads-disc", number = disc))
                        .spoken(SharedString::from(format!(
                            "uploads-disc-{}-{disc}",
                            album.key
                        )))
                        .pt_2()
                        .text_size(theme.text(Text::Small))
                        .text_color(theme.muted_foreground)
                        .into_any_element(),
                );
            }
            rows.push(self.upload_row(item, (place, total), cx));
        }

        div()
            .id(SharedString::from(format!("uploads-album-{}", album.key)))
            .role(Role::ListItem)
            .aria_label(SharedString::from(first.file.album.clone()))
            .aria_position_in_set(index + 1)
            .aria_size_of_set(count)
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        Artwork::new(cover)
                            .size(theme.metrics.thumb)
                            .corner_radius(theme.radius)
                            .fallback("icons/disc-3.svg")
                            .flex_none(),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(theme.text(Text::Label))
                                    .child(SharedString::from(first.file.album.clone())),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(theme.text(Text::Small))
                                    .text_color(theme.muted_foreground)
                                    .child(SharedString::from(byline)),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(theme.text(Text::Small))
                                    .text_color(theme.muted_foreground)
                                    .child(album_counts(&album, discs.len())),
                            ),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!("uploads-files-{}", album.key)))
                    .role(Role::List)
                    .aria_label(SharedString::from(first.file.album.clone()))
                    .flex()
                    .flex_col()
                    .children(rows),
            )
            .into_any_element()
    }

    /// One file: number, title, sound and size, what the checks found, and its choice or
    /// progress at the end.
    fn upload_row(
        &self,
        item: &UploadItem,
        (index, count): (usize, usize),
        cx: &App,
    ) -> AnyElement {
        let theme = *cx.theme();
        let uploads = Musicat::global(cx).uploads.clone();
        let running = uploads
            .read(cx)
            .running(&item.id)
            .map(|running| running.sent.load(std::sync::atomic::Ordering::Relaxed));
        let file = &item.file;
        let number = file
            .track_no
            .map(|number| number.to_string())
            .unwrap_or_default();
        let mut facts = vec![duration_text(file.duration), quality_text(file)];
        if file.size > 0 {
            facts.push(size_text(file.size));
        }
        if file.artist != file.album_artist {
            facts.insert(0, file.artist.clone().into());
        }
        let facts = facts
            .into_iter()
            .filter(|fact| !fact.is_empty())
            .map(|fact| fact.to_string())
            .collect::<Vec<_>>()
            .join(" · ");

        let found = match &item.verdict {
            Verdict::ExactCopy(found) => Some((t!("uploads-exact"), found)),
            Verdict::Possible(found) => Some((t!("uploads-possible"), found)),
            Verdict::New | Verdict::Unreadable => None,
        };
        let found = found.map(|(what, found)| {
            div()
                .text_size(theme.text(Text::Small))
                .text_color(theme.status_warning)
                .child(SharedString::from(format!("{what} {}", match_text(found))))
        });
        let notes = (!file.notes.is_empty() && item.step == Step::Review).then(|| {
            let said = file
                .notes
                .iter()
                .map(|note| note_text(*note).to_string())
                .collect::<Vec<_>>()
                .join(", ");
            mark(
                SharedString::from(format!("uploads-notes-{}", item.id)),
                "icons/triangle-alert.svg",
                theme.status_warning,
                said.into(),
                cx,
            )
        });

        let id = item.id.clone();
        let end: AnyElement = match (&item.step, &item.verdict) {
            (Step::Review, Verdict::Unreadable) => {
                state_text(t!("uploads-unreadable"), theme.status_error, cx)
            }
            (Step::Review, Verdict::ExactCopy(_)) => {
                state_text(t!("uploads-will-skip"), theme.muted_foreground, cx)
            }
            (Step::Review, Verdict::Possible(_)) => {
                let chosen = item.decision;
                TabBar::segmented(
                    "uploads-decision",
                    [
                        (Some(Decision::Skip), t!("uploads-skip")),
                        (Some(Decision::Upload), t!("uploads-keep-both")),
                    ],
                    chosen,
                    move |choice, _, cx| {
                        let Some(choice) = *choice else {
                            return;
                        };
                        let id = id.clone();
                        uploads.update(cx, |uploads, cx| uploads.decide(&id, choice, cx));
                    },
                )
                .flex_none()
                .into_any_element()
            }
            (Step::Review, Verdict::New) => {
                state_text(t!("uploads-ready"), theme.muted_foreground, cx)
            }
            (Step::Waiting, _) => state_text(t!("uploads-waiting"), theme.muted_foreground, cx),
            (Step::Sending, _) => {
                let sent = running.unwrap_or(0);
                let share = match file.size {
                    0 => 0.,
                    size => (sent as f32 / size as f32).clamp(0., 1.),
                };
                div()
                    .flex()
                    .flex_col()
                    .items_end()
                    .gap_1()
                    .w(theme.metrics.cover)
                    .child(
                        div()
                            .text_size(theme.text(Text::Small))
                            .text_color(theme.muted_foreground)
                            .child(t!(
                                "uploads-sending",
                                percent = (share * 100.).round() as u32
                            )),
                    )
                    .child(
                        div().w_full().h(BAR).rounded_full().bg(theme.muted).child(
                            div()
                                .h_full()
                                .rounded_full()
                                .bg(theme.progress_bar)
                                .w(gpui::relative(share)),
                        ),
                    )
                    .into_any_element()
            }
            (Step::Stored, _) => state_text(t!("uploads-saving"), theme.muted_foreground, cx),
            (Step::Done { .. }, _) => state_text(t!("uploads-done"), theme.status_success, cx),
            (Step::Skipped { copy_of: Some(_) }, _) => {
                state_text(t!("uploads-skipped-copy"), theme.muted_foreground, cx)
            }
            (Step::Skipped { copy_of: None }, _) => {
                state_text(t!("uploads-skipped"), theme.muted_foreground, cx)
            }
            (Step::Failed(failure), _) => {
                let retry = item.id.clone();
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(state_text(failure_text(*failure), theme.status_error, cx))
                    .child(
                        Button::new(SharedString::from(format!("uploads-retry-{}", item.id)))
                            .label(t!("uploads-retry"))
                            .icon("icons/refresh-cw.svg")
                            .small()
                            .outline()
                            .on_click(move |_, _, cx| {
                                let retry = retry.clone();
                                uploads.update(cx, |uploads, cx| uploads.retry(&retry, cx));
                            }),
                    )
                    .into_any_element()
            }
        };
        let removable = matches!(item.step, Step::Review | Step::Failed(_));
        let remove = removable.then(|| {
            let id = item.id.clone();
            let uploads = Musicat::global(cx).uploads.clone();
            Button::new(SharedString::from(format!("uploads-remove-{}", item.id)))
                .ghost()
                .icon("icons/x.svg")
                .size_8()
                .px_0()
                .flex_none()
                .tooltip("uploads-remove")
                .tint(theme.muted_foreground)
                .on_click(move |_, _, cx| {
                    let id = id.clone();
                    uploads.update(cx, |uploads, cx| uploads.remove(&id, cx));
                })
        });

        div()
            .id(SharedString::from(format!("uploads-file-{}", item.id)))
            .role(Role::ListItem)
            .aria_label(SharedString::from(file.title.clone()))
            .aria_position_in_set(index + 1)
            .aria_size_of_set(count)
            .flex()
            .items_center()
            .gap_3()
            .min_h(theme.metrics.list_row)
            .child(
                div()
                    .flex_none()
                    .w(theme.metrics.list_row * NUMBER)
                    .text_right()
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(number)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .min_w_0()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .child(SharedString::from(file.title.clone())),
                            )
                            .children(notes),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(theme.text(Text::Small))
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(facts)),
                    )
                    .children(found),
            )
            .child(div().flex_none().child(end))
            .children(remove)
            .into_any_element()
    }
}

/// Whether the signed-in account may upload, which is what puts Studio in settings.
pub(super) fn uploads_open(cx: &App) -> bool {
    Musicat::global(cx).uploads.read(cx).available(cx)
}

/// Asks for FLAC files, or for folders when `folders` is set, and queues what is picked. The
/// two take separate dialogs, since Windows picks only folders once folders are allowed.
fn choose(folders: bool, cx: &mut App) {
    let receiver = cx.prompt_for_paths(PathPromptOptions {
        files: !folders,
        directories: folders,
        multiple: true,
        prompt: None,
    });
    let uploads = Musicat::global(cx).uploads.clone();
    cx.spawn(async move |cx| {
        let paths = match receiver.await {
            Ok(Ok(Some(paths))) => paths,
            Ok(Err(error)) => {
                log::warn!("uploads: cannot open the file dialog: {error:#}");
                cx.update(|cx| {
                    state::Toasts::show(state::Outcome::Failed, "toast-file-dialog-failed", cx)
                });
                return;
            }
            _ => return,
        };
        if paths.is_empty() {
            return;
        }
        uploads.update(cx, |uploads, cx| uploads.pick(paths, cx));
    })
    .detach();
}

/// The queue's files grouped by album artist and album, in the order the albums first appear,
/// each in disc and track order.
fn albums(items: &[UploadItem]) -> Vec<Placed> {
    let mut albums: Vec<Placed> = Vec::new();
    let mut found: HashMap<String, usize> = HashMap::new();
    for (place, item) in items.iter().enumerate() {
        let key = album_key(item);
        match found.get(&key) {
            Some(at) => albums[*at].places.push(place),
            None => {
                found.insert(key.clone(), albums.len());
                albums.push(Placed {
                    block: SharedString::from(format!("uploads-album-block-{key}")),
                    key,
                    places: vec![place],
                });
            }
        }
    }
    for album in &mut albums {
        album.places.sort_by_key(|place| {
            let file = &items[*place].file;
            (file.disc_no.unwrap_or(1), file.track_no.unwrap_or(u32::MAX))
        });
    }
    albums
}

/// About how tall an album stands, for the block holding its place until it is first built:
/// its heading, a row for each file with a line more where a match is told, and a heading for
/// each disc when there are several.
fn album_estimate(album: &Placed, items: &[UploadItem], cx: &App) -> Pixels {
    let metrics = cx.theme().metrics;
    let files = album.places.iter().filter_map(|place| items.get(*place));
    let found = files
        .clone()
        .filter(|item| matches!(item.verdict, Verdict::ExactCopy(_) | Verdict::Possible(_)))
        .count();
    let mut discs: Vec<u32> = files.map(|item| item.file.disc_no.unwrap_or(1)).collect();
    discs.dedup();
    let headings = match discs.len() {
        0 | 1 => 0,
        several => several,
    };
    metrics.thumb.max(metrics.list_row)
        + metrics.list_row * album.places.len() as f32
        + metrics.list_row * (FOUND_LINES * found as f32)
        + metrics.list_row * (DISC_HEADING * headings as f32)
}

/// An id for an album that stays the same across frames and keeps apart albums whose names
/// differ only in case.
fn album_key(item: &UploadItem) -> String {
    let name = format!("{}\u{1f}{}", item.file.album_artist, item.file.album);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn album_counts(album: &Album<'_>, discs: usize) -> SharedString {
    let files = t!("count-uploads-files", count = album.items.len());
    match discs {
        0 | 1 => files,
        discs => format!("{files} · {}", t!("count-uploads-discs", count = discs)).into(),
    }
}

/// A line of muted text, read out as it is.
fn status_line(id: &'static str, text: SharedString, cx: &App) -> AnyElement {
    let theme = cx.theme();
    Label::new(text)
        .spoken(id)
        .text_size(theme.text(Text::Small))
        .text_color(theme.muted_foreground)
        .into_any_element()
}

fn state_text(text: SharedString, color: gpui::Hsla, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let line: Div = div()
        .whitespace_nowrap()
        .text_size(theme.text(Text::Small))
        .text_color(color);
    line.child(text).into_any_element()
}

fn failure_text(failure: UploadFailure) -> SharedString {
    match failure {
        UploadFailure::Changed => t!("uploads-failed-changed"),
        UploadFailure::Missing => t!("uploads-failed-missing"),
        UploadFailure::Storage => t!("uploads-failed-storage"),
        UploadFailure::Library => t!("uploads-failed-library"),
    }
}

fn note_text(note: music::uploads::UploadNote) -> SharedString {
    use music::uploads::UploadNote;
    match note {
        UploadNote::NoTitle => t!("uploads-note-title"),
        UploadNote::NoArtist => t!("uploads-note-artist"),
        UploadNote::NoAlbum => t!("uploads-note-album"),
        UploadNote::NoTrackNumber => t!("uploads-note-track"),
        UploadNote::NoCover => t!("uploads-note-cover"),
    }
}

/// The song a file matched, told apart by album, sound and length.
fn match_text(found: &Match) -> String {
    let place = match found.track_id {
        Some(_) => t!("uploads-in-library"),
        None => t!("uploads-in-queue"),
    };
    let sound = match (found.bit_depth, found.sample_rate) {
        (Some(depth), Some(rate)) => format!("{} {depth}/{}", found.format, khz(rate)),
        _ => found.format.clone(),
    };
    format!(
        "“{}” · {} · {} · {} ({place})",
        found.title,
        found.album,
        sound,
        duration_text(found.duration)
    )
}

fn quality_text(file: &music::uploads::UploadFile) -> SharedString {
    match (file.bit_depth, file.sample_rate) {
        (Some(depth), Some(rate)) => format!("FLAC {depth}/{}", khz(rate)).into(),
        _ => SharedString::new_static("FLAC"),
    }
}

/// A sample rate in kilohertz, as 44.1 or 96.
fn khz(rate: u32) -> String {
    let khz = rate as f64 / 1000.;
    match khz.fract() == 0. {
        true => format!("{khz:.0}"),
        false => format!("{khz:.1}"),
    }
}

fn duration_text(seconds: f64) -> SharedString {
    if seconds <= 0. {
        return SharedString::default();
    }
    let total = seconds.round() as u64;
    format!("{}:{:02}", total / 60, total % 60).into()
}

fn size_text(bytes: u64) -> SharedString {
    let mb = bytes as f64 / 1_000_000.;
    if mb >= 1000. {
        t!("unit-gb", value = format!("{:.1}", mb / 1000.))
    } else if mb >= 10. {
        t!("unit-mb", value = format!("{mb:.0}"))
    } else {
        t!("unit-mb", value = format!("{mb:.1}"))
    }
}

/// A small mark of `icon` in `color` that shows `words` the moment the pointer reaches it, for a
/// note that would crowd the row written out. Screen readers hear it as an image named by its
/// words.
fn mark(
    id: SharedString,
    icon: &'static str,
    color: Hsla,
    words: SharedString,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();

    div()
        .id(id)
        .role(Role::Image)
        .aria_label(words.clone())
        .flex_none()
        .flex()
        .items_center()
        .child(
            svg()
                .path(icons::path(icon))
                .size(theme.text(Text::Label))
                .text_color(color),
        )
        .tip_label(words, Perch::Below)
        .tooltip_show_delay(Duration::ZERO)
}
