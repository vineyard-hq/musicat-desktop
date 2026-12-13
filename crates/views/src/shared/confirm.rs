use std::io;
use std::path::Path;

use gpui::prelude::*;
use gpui::{App, AsyncApp, Context, Entity, Global, Render, SharedString, Window, div};
use i18n::t;
use music::TrackId;
use music::features::FileDeletion;
use state::{
    Io, Library, Outcome, Playback, Shelf, Sonora, Toast, Toasts, equalizer_profile_label,
};
use ui::{Button, Modal, ModalFocus};

/// An action that asks first, either because it cannot be taken back or because it leaves the
/// app for the browser. A removal that its toast can undo runs straight away and never comes
/// through here.
#[derive(Clone)]
pub(crate) enum Kind {
    DeleteTrackFiles(usize),
    Widevine,
    Soloist,
    /// Every download, of every provider.
    Downloads,
    /// Every download of the signed-in Musicat account.
    AccountDownloads,
    /// Signing out of the Musicat account, deleting its local downloads, cached audio and saved
    /// pages.
    SignOut,
    /// An equalizer profile, by its stored name.
    EqualizerProfile(SharedString),
    /// A web page that opens in the browser, by its address.
    Website(SharedString),
}

impl Kind {
    fn title(&self) -> gpui::SharedString {
        match self {
            Self::DeleteTrackFiles(_) => t!("confirm-delete-track-files-title"),
            Self::Widevine => t!("confirm-uninstall-widevine-title"),
            Self::Soloist => t!("confirm-remove-soloist-title"),
            Self::Downloads | Self::AccountDownloads => t!("confirm-remove-downloads-title"),
            Self::SignOut => t!("confirm-sign-out-title"),
            Self::EqualizerProfile(_) => t!("equalizer-delete"),
            Self::Website(_) => t!("confirm-open-website-title"),
        }
    }

    fn detail(&self) -> gpui::SharedString {
        match *self {
            Self::DeleteTrackFiles(count) => t!("confirm-delete-track-files", count = count),
            Self::Widevine => t!("confirm-uninstall-widevine"),
            Self::Soloist => t!("confirm-remove-soloist"),
            Self::Downloads => t!("confirm-remove-downloads"),
            Self::AccountDownloads => t!("confirm-remove-account-downloads"),
            Self::SignOut => t!("confirm-sign-out"),
            Self::EqualizerProfile(ref name) => {
                let name = equalizer_profile_label(name);
                t!("confirm-delete-named", name = &name)
            }
            Self::Website(ref url) => t!("confirm-open-website", url = url.as_ref()),
        }
    }

    /// Whether the action destroys something, which paints its button red.
    fn destructive(&self) -> bool {
        !matches!(self, Self::Website(_))
    }

    fn action(&self) -> gpui::SharedString {
        match self {
            Self::Widevine => t!("settings-widevine-uninstall"),
            Self::Soloist => t!("settings-soloist-remove"),
            Self::Downloads | Self::AccountDownloads => t!("settings-downloads-remove"),
            Self::SignOut => t!("account-log-out"),
            Self::DeleteTrackFiles(_) | Self::EqualizerProfile(_) => t!("common-delete"),
            Self::Website(_) => t!("confirm-continue"),
        }
    }
}

type Apply = Box<dyn FnOnce(&mut App)>;

struct Pending {
    kind: Kind,
    apply: Apply,
}

/// The one confirmation dialog of the app, drawn over every screen while an action waits for an
/// answer.
pub(crate) struct Confirm {
    pending: Option<Pending>,
    focus: ModalFocus,
}

struct Installed(Entity<Confirm>);

impl Global for Installed {}

impl Confirm {
    pub fn entity(cx: &mut App) -> Entity<Self> {
        if cx.try_global::<Installed>().is_none() {
            let confirm = cx.new(|cx| Self {
                pending: None,
                focus: ModalFocus::new(cx),
            });
            cx.set_global(Installed(confirm));
        }
        cx.global::<Installed>().0.clone()
    }

    pub fn ask(kind: Kind, apply: impl FnOnce(&mut App) + 'static, cx: &mut App) {
        let confirm = Self::entity(cx);
        confirm.update(cx, |this, cx| {
            this.pending = Some(Pending {
                kind,
                apply: Box::new(apply),
            });
            cx.notify();
        });
    }

    /// Asks before opening `url` in the browser, so a click never leaves the app unannounced.
    pub fn website(url: impl Into<SharedString>, cx: &mut App) {
        let url = url.into();
        let open = url.clone();
        Self::ask(Kind::Website(url), move |cx| cx.open_url(&open), cx);
    }

    /// Signs out of the active session, asking first on a Musicat account because signing out
    /// deletes that account's downloads, cached audio and saved pages from this computer.
    pub fn sign_out(cx: &mut App) {
        let session = Sonora::global(cx).session.clone();
        if !session.read(cx).on_musicat() {
            session.update(cx, |session, cx| session.sign_out(cx));
            return;
        }
        Self::ask(
            Kind::SignOut,
            move |cx| session.update(cx, |session, cx| session.sign_out(cx)),
            cx,
        );
    }

    pub fn delete_track_files(ids: Vec<TrackId>, cx: &mut App) {
        if ids.is_empty() {
            return;
        }
        Self::ask(
            Kind::DeleteTrackFiles(ids.len()),
            move |cx| {
                let sonora = Sonora::global(cx);
                let Some(files) = sonora
                    .session
                    .read(cx)
                    .features_of(Shelf::Local)
                    .get::<dyn FileDeletion>()
                else {
                    return;
                };
                let library = sonora.library.clone();
                let epoch = library.read(cx).shelf_epoch(Shelf::Local);
                let playback = sonora.playback.clone();
                let io = Io::global(cx);
                cx.spawn(async move |cx| {
                    let result = io
                        .spawn(async move {
                            let mut failed = 0;
                            let mut deleted = Vec::new();
                            for id in ids {
                                match files.delete_track_file(&id.to_string()).await {
                                    Ok(()) => deleted.push(id),
                                    Err(error) => {
                                        failed += 1;
                                        log::warn!(
                                            "local: cannot delete track file {id}: {error:#}"
                                        );
                                    }
                                }
                            }
                            (failed, deleted)
                        })
                        .await;

                    match result {
                        Ok((failed, deleted)) => {
                            if !deleted.is_empty()
                                && let Some(current) = cx.update(|cx| {
                                    try_apply_deleted(&library, &playback, epoch, &deleted, cx)
                                })
                            {
                                reconcile_deleted(deleted, current, library, playback, io, cx)
                                    .await;
                            }
                            if failed > 0 {
                                cx.update(|cx| {
                                    Toasts::show(Outcome::Failed, "toast-local-delete-failed", cx);
                                });
                            }
                        }
                        Err(error) => {
                            log::warn!("local: deletion task failed: {error}");
                            cx.update(|cx| {
                                Toasts::show(Outcome::Failed, "toast-local-delete-failed", cx);
                            });
                        }
                    }
                })
                .detach();
            },
            cx,
        );
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending = None;
        self.focus.release(window, cx);
        cx.notify();
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        self.focus.release(window, cx);
        (pending.apply)(cx);
        cx.notify();
    }
}

impl Render for Confirm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(pending) = self.pending.as_ref() else {
            return div().into_any_element();
        };
        self.focus.enter(window, cx);

        let title = pending.kind.title();
        let detail = pending.kind.detail();
        let action = pending.kind.action();
        let destructive = pending.kind.destructive();

        Modal::new("confirm-remove", title)
            .focus(self.focus.handle())
            .detail(detail)
            .action(
                Button::new("cancel-confirm")
                    .ghost()
                    .label(t!("common-cancel"))
                    .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
            )
            .action(
                Button::new("apply-confirm")
                    .map(|button| match destructive {
                        true => button.destructive(),
                        false => button.primary(),
                    })
                    .label(action)
                    .on_click(cx.listener(|this, _, window, cx| this.apply(window, cx))),
            )
            .on_dismiss(cx.listener(|this, _, window, cx| this.close(window, cx)))
            .on_submit(cx.listener(|this, _, window, cx| this.apply(window, cx)))
            .into_any_element()
    }
}

/// What an on-disk existence check learned about a previously deleted local track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PathState {
    /// Confirmed absent on disk, so it is safe to hide and drop from the queue.
    Missing,
    /// Present on disk (or not a local track), so leave it alone.
    Keep,
    /// Existence could not be checked, so leave it alone and offer to retry.
    Unresolved,
}

/// Applies deleted local track removals when the local shelf epoch still matches `expected`,
/// returning the newer epoch otherwise.
fn try_apply_deleted(
    library: &Entity<Library>,
    playback: &Entity<Playback>,
    expected: u64,
    ids: &[TrackId],
    cx: &mut App,
) -> Option<u64> {
    let current = library.read(cx).shelf_epoch(Shelf::Local);
    if current != expected {
        return Some(current);
    }
    library.update(cx, |library, cx| library.hide_local_tracks(ids, cx));
    playback.update(cx, |playback, cx| playback.remove_from_queue(ids, cx));
    None
}

/// Rechecks deleted local track paths off-thread against the current local epoch, applying
/// confirmed-missing IDs to both library and queue and surfacing a retry toast for any that
/// could not be verified.
async fn reconcile_deleted(
    ids: Vec<TrackId>,
    mut current: u64,
    library: Entity<Library>,
    playback: Entity<Playback>,
    io: Io,
    cx: &mut AsyncApp,
) {
    // A new scan may have seen a replacement at the same path. Apply each check before
    // inspecting the next file in the batch.
    let mut unresolved = Vec::new();
    for id in ids {
        loop {
            let candidate = id.clone();
            match io
                .spawn_blocking(move || {
                    check_deleted_path(&candidate, |path| {
                        Path::try_exists(path).inspect_err(|error| {
                            log::warn!(
                                "local: cannot verify deleted track file {candidate}: {error}"
                            );
                        })
                    })
                })
                .await
            {
                Ok(PathState::Missing) => {}
                Ok(PathState::Keep) => break,
                Ok(PathState::Unresolved) => {
                    unresolved.push(id);
                    break;
                }
                Err(error) => {
                    log::warn!("local: deletion reconciliation failed: {error}");
                    unresolved.push(id);
                    break;
                }
            }
            let Some(next) = cx.update(|cx| {
                try_apply_deleted(&library, &playback, current, std::slice::from_ref(&id), cx)
            }) else {
                break;
            };
            current = next;
        }
    }
    if !unresolved.is_empty() {
        cx.update(|cx| show_reconcile_failed(unresolved, library, playback, io, cx));
    }
}

/// Posts a failure toast whose retry action rechecks only the unresolved deleted paths against
/// the current local epoch without deleting any files.
fn show_reconcile_failed(
    unresolved: Vec<TrackId>,
    library: Entity<Library>,
    playback: Entity<Playback>,
    io: Io,
    cx: &mut App,
) {
    let count = unresolved.len();
    Toasts::post(
        Toast::new(Outcome::Failed, "toast-local-delete-cleanup-failed")
            .count(count)
            .action("trouble-retry", move |cx| {
                let current = library.read(cx).shelf_epoch(Shelf::Local);
                let ids = unresolved.clone();
                let library = library.clone();
                let playback = playback.clone();
                let io = io.clone();
                cx.spawn(async move |cx| {
                    reconcile_deleted(ids, current, library, playback, io, cx).await;
                })
                .detach();
            })
            .separate()
            .lasting(),
        cx,
    );
}

/// Classifies a deleted track path so absent files are cleaned up, live replacements are kept,
/// and unreadable paths are surfaced for retry.
fn check_deleted_path(id: &TrackId, exists: impl FnOnce(&Path) -> io::Result<bool>) -> PathState {
    let Some(path) = id.local() else {
        return PathState::Keep;
    };
    match exists(path) {
        Ok(false) => PathState::Missing,
        Ok(true) => PathState::Keep,
        Err(_) => PathState::Unresolved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_deleted_path_distinguishes_missing_present_and_unresolved() {
        let id = TrackId::Local("/music/song.flac".into());
        assert_eq!(check_deleted_path(&id, |_| Ok(false)), PathState::Missing);
        assert_eq!(check_deleted_path(&id, |_| Ok(true)), PathState::Keep);
        assert_eq!(
            check_deleted_path(&id, |_| Err(io::ErrorKind::PermissionDenied.into())),
            PathState::Unresolved
        );
        assert_eq!(
            check_deleted_path(&TrackId::Provider("song".into()), |_| Ok(false)),
            PathState::Keep
        );
    }
}
