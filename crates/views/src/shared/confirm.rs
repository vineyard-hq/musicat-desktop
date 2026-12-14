use std::future::Future;
use std::io;
use std::path::Path;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{App, AsyncApp, Context, Entity, Global, Render, SharedString, Window, div};
use i18n::t;
use music::TrackId;
use music::features::FileDeletion;
use state::{
    DeletionOwner, Io, Library, Outcome, Playback, Shelf, Sonora, Toast, Toasts,
    equalizer_profile_label,
};
use ui::{Button, Modal, ModalFocus};

use crate::shared::overlay::Overlay;

/// An action that asks first, either because it cannot be taken back or because it leaves the
/// app for the browser. A removal that its toast can undo runs straight away and never comes
/// through here.
#[derive(Clone)]
pub(crate) enum Kind {
    DeleteTrackFiles(usize),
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
            Self::Downloads | Self::AccountDownloads => t!("confirm-remove-downloads-title"),
            Self::SignOut => t!("confirm-sign-out-title"),
            Self::EqualizerProfile(_) => t!("equalizer-delete"),
            Self::Website(_) => t!("confirm-open-website-title"),
        }
    }

    fn detail(&self) -> gpui::SharedString {
        match *self {
            Self::DeleteTrackFiles(count) => t!("confirm-delete-track-files", count = count),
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
                let playback = sonora.playback.clone();
                let owner = playback.read(cx).deletion_owner(cx);
                let io = Io::global(cx);
                cx.spawn(async move |cx| {
                    let result = io
                        .spawn(async move {
                            let mut failed = 0;
                            let mut deleted = Vec::new();
                            for id in ids {
                                match files.delete_track_file(&id.to_string()).await {
                                    Ok(()) => deleted.push(id),
                                    Err(_) => failed += 1,
                                }
                            }
                            (failed, deleted)
                        })
                        .await;

                    match result {
                        Ok((failed, deleted)) => {
                            if failed > 0 {
                                log::warn!("local: some track files could not be deleted");
                                cx.update(|cx| {
                                    Toasts::show(Outcome::Failed, "toast-local-delete-failed", cx);
                                });
                            }
                            if !deleted.is_empty() {
                                reconcile_deleted(deleted, owner, library, playback, io, cx).await;
                            }
                        }
                        Err(_) => {
                            log::warn!("local: deletion task failed");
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

impl Overlay for Confirm {
    fn open(&self, _: &Window, _: &App) -> bool {
        self.pending.is_some()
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
    /// The check did not answer in time and may still hold a blocking thread, so the rest of
    /// the pass is left unchecked and offered for retry.
    Stalled,
}

/// Tracks both the local shelf epoch and its scan publication revision so a root change or a
/// same-root rescan invalidates any in-flight deletion verification pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LocalRevision {
    epoch: u64,
    publication: u64,
    opened_files: u64,
}

impl LocalRevision {
    /// Captures the local shelf's current epoch and scan publication revision.
    fn current(library: &Entity<Library>, playback: &Entity<Playback>, cx: &App) -> Self {
        let library = library.read(cx);
        Self {
            epoch: library.shelf_epoch(Shelf::Local),
            publication: library.local_scan(),
            opened_files: playback.read(cx).opened_files_revision(),
        }
    }
}

/// Runs `apply` when `current` still matches `expected`, returning the newer revision otherwise
/// so the caller can restart its pass.
fn apply_if_current(
    expected: LocalRevision,
    current: LocalRevision,
    apply: impl FnOnce(),
) -> Option<LocalRevision> {
    if current != expected {
        return Some(current);
    }
    apply();
    None
}

/// Runs `apply` when the local shelf epoch and publication revision still match `expected`,
/// returning the newer revision otherwise.
fn with_local_revision(
    library: &Entity<Library>,
    playback: &Entity<Playback>,
    expected: LocalRevision,
    cx: &mut App,
    apply: impl FnOnce(&mut App),
) -> Option<LocalRevision> {
    let current = LocalRevision::current(library, playback, cx);
    apply_if_current(expected, current, || apply(cx))
}

/// Apply the whole batch at one scan revision. Even hiding a single row can close
/// playlist Undo, so no side effects may escape a superseded pass.
///
/// Checks run one at a time, in order. A stalled check ends the pass: the ids it did not reach
/// come back unresolved without being checked, so a dead drive costs one blocking thread and
/// one timeout per pass rather than one of each per file. A stalled pass that a rescan
/// superseded does not restart; every id comes back unresolved for the listener to retry.
async fn run_reconcile<Check, CheckFut, Apply>(
    ids: &[TrackId],
    mut current: LocalRevision,
    mut check: Check,
    mut apply: Apply,
) -> Vec<TrackId>
where
    Check: FnMut(TrackId) -> CheckFut,
    CheckFut: Future<Output = PathState>,
    Apply: FnMut(LocalRevision, &[TrackId]) -> Option<LocalRevision>,
{
    loop {
        let mut missing = Vec::new();
        let mut unresolved = Vec::new();
        let mut stalled = false;
        for (index, id) in ids.iter().enumerate() {
            match check(id.clone()).await {
                PathState::Missing => missing.push(id.clone()),
                PathState::Unresolved => unresolved.push(id.clone()),
                PathState::Keep => {}
                PathState::Stalled => {
                    unresolved.extend_from_slice(&ids[index..]);
                    stalled = true;
                    break;
                }
            }
        }
        let Some(next) = apply(current, &missing) else {
            return unresolved;
        };
        if stalled {
            return ids.to_vec();
        }
        current = next;
    }
}

/// An inaccessible drive must not keep every file in a deletion batch blocked.
async fn bounded_check(
    check: impl Future<Output = PathState>,
    timeout: impl Future<Output = ()>,
) -> PathState {
    let mut check = std::pin::pin!(check);
    let mut timeout = std::pin::pin!(timeout);
    std::future::poll_fn(|cx| {
        if let std::task::Poll::Ready(state) = check.as_mut().poll(cx) {
            return std::task::Poll::Ready(state);
        }
        timeout.as_mut().poll(cx).map(|_| PathState::Stalled)
    })
    .await
}

/// Rechecks deleted local track paths off-thread against the current local epoch and publication
/// revision, removing confirmed-missing IDs from the library, queue
/// and saved resume in one batch, and surfacing a retry toast for any that could not be verified.
async fn reconcile_deleted(
    ids: Vec<TrackId>,
    owner: DeletionOwner,
    library: Entity<Library>,
    playback: Entity<Playback>,
    io: Io,
    cx: &mut AsyncApp,
) {
    let current = cx.update(|cx| {
        playback.update(cx, |playback, cx| {
            playback.begin_deletion_check(&owner, &ids, cx);
        });
        LocalRevision::current(&library, &playback, cx)
    });
    let executor = cx.background_executor().clone();
    let mut released = false;
    let unresolved = run_reconcile(
        &ids,
        current,
        |candidate| {
            let check = io.spawn_blocking(move || check_deleted_path(&candidate, Path::try_exists));
            bounded_check(
                async move { check.await.unwrap_or(PathState::Unresolved) },
                executor.timer(Duration::from_secs(5)),
            )
        },
        |expected, missing| {
            cx.update(|cx| {
                with_local_revision(&library, &playback, expected, cx, |cx| {
                    library.update(cx, |library, cx| library.hide_local_tracks(missing, cx));
                    playback.update(cx, |playback, cx| {
                        playback.finish_deletion_check(&owner, &ids, missing, cx);
                    });
                    released = true;
                })
            })
        },
    )
    .await;
    if !released {
        // A superseded stalled pass applied nothing, but its shield still has to come off.
        cx.update(|cx| {
            playback.update(cx, |playback, cx| {
                playback.finish_deletion_check(&owner, &ids, &[], cx);
            });
        });
    }
    if !unresolved.is_empty() {
        log::warn!("local: could not verify some deleted track files");
        cx.update(|cx| show_reconcile_failed(unresolved, owner, library, playback, io, cx));
    }
}

/// Posts a failure toast whose retry action rechecks only the unresolved deleted paths against
/// the current local revision without deleting any files.
fn show_reconcile_failed(
    unresolved: Vec<TrackId>,
    owner: DeletionOwner,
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
                let ids = unresolved.clone();
                let owner = owner.clone();
                let library = library.clone();
                let playback = playback.clone();
                let io = io.clone();
                cx.spawn(async move |cx| {
                    reconcile_deleted(ids, owner, library, playback, io, cx).await;
                })
                .detach();
            })
            .device_retry()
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
    use std::cell::Cell;
    use std::future::ready;
    use std::pin::pin;
    use std::task::{Context as TaskContext, Poll, Waker};

    use super::*;

    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = pin!(future);
        let mut cx = TaskContext::from_waker(Waker::noop());
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("test future should resolve immediately"),
        }
    }

    #[test]
    fn stalled_path_check_returns_stalled() {
        assert_eq!(
            block_on(bounded_check(std::future::pending(), ready(()))),
            PathState::Stalled
        );
    }

    #[test]
    fn reconcile_stops_checking_after_a_stall() {
        let first = TrackId::Local("/music/first.flac".into());
        let stuck = TrackId::Local("/music/stuck.flac".into());
        let after = TrackId::Local("/music/after.flac".into());
        let ids = [first.clone(), stuck.clone(), after.clone()];
        let initial = LocalRevision {
            epoch: 1,
            publication: 1,
            opened_files: 0,
        };
        for superseded in [false, true] {
            let live = Cell::new(initial);
            let mut checked = Vec::new();
            let mut committed = Vec::new();
            let unresolved = block_on(run_reconcile(
                &ids,
                initial,
                |id| {
                    checked.push(id.clone());
                    ready(if id == stuck {
                        if superseded {
                            live.set(LocalRevision {
                                publication: 2,
                                ..initial
                            });
                        }
                        PathState::Stalled
                    } else {
                        PathState::Missing
                    })
                },
                |expected, missing| {
                    apply_if_current(expected, live.get(), || committed.push(missing.to_vec()))
                },
            ));
            assert_eq!(checked, [first.clone(), stuck.clone()]);
            match superseded {
                false => {
                    assert_eq!(committed, [vec![first.clone()]]);
                    assert_eq!(unresolved, [stuck.clone(), after.clone()]);
                }
                true => {
                    assert!(committed.is_empty());
                    assert_eq!(unresolved, ids);
                }
            }
        }
    }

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

    #[test]
    fn reconcile_restarts_when_same_root_rescan_publishes_replacement_mid_pass() {
        let first = TrackId::Local("/music/first.flac".into());
        let second = TrackId::Local("/music/second.flac".into());
        let unknown = TrackId::Local("/music/unknown.flac".into());
        let ids = [first.clone(), second.clone(), unknown.clone()];
        let initial = LocalRevision {
            epoch: 1,
            publication: 1,
            opened_files: 0,
        };
        for replacement in [
            LocalRevision {
                publication: 2,
                ..initial
            },
            LocalRevision {
                opened_files: 1,
                ..initial
            },
        ] {
            let live = Cell::new(initial);
            let mut committed = Vec::new();
            let unresolved = block_on(run_reconcile(
                &ids,
                live.get(),
                |id| {
                    ready(if id == first {
                        if live.get() == initial {
                            PathState::Missing
                        } else {
                            PathState::Keep
                        }
                    } else if id == second {
                        live.set(replacement);
                        PathState::Missing
                    } else {
                        PathState::Unresolved
                    })
                },
                |expected, missing| {
                    apply_if_current(expected, live.get(), || committed.push(missing.to_vec()))
                },
            ));
            assert_eq!(committed, [vec![second.clone()]]);
            assert_eq!(unresolved, std::slice::from_ref(&unknown));
        }
    }
}
