//! The listener's own profile, the page the account button opens: who they are, then cards of
//! what they listen to. Customize lets them drag the cards to a new place, hide them and bring
//! them back, and Edit profile opens a dialog for the name, handle, bio and picture.
//!
//! What Musicat can answer is real: the account's name, the library, the history kept on this
//! computer and the song playing. What it cannot store yet stays on this computer for the
//! account it was made under, until Musicat quits: the edited identity, the cards' order, their
//! ranges and the pinned playlists.

mod arrange;
mod cards;
mod edit;

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, FontWeight, Pixels, ScrollHandle, SharedString, Task, Window,
    div, svg,
};
use i18n::t;
use logic::profile::{CardKind, Draft, Layout, Range, plays_since};
use music::{ItemId, Track, UserProfile};
use state::{Musicat, Playback, PlaybackState, Session, SessionState};
use ui::{
    ActiveTheme as _, Button, Input, Label, ModalFocus, Popovers, Room, Scrollbar, Text, Vacancy,
    corners,
};

use crate::chrome::Chrome;
use crate::shared::hero::{ACTION_GAP, HeroMetaStrip, PageHero};
use crate::shared::page::Page;
use crate::shared::tracks::{PlaybackStatus, playback_status};

/// The glyph a profile without a picture shows in its place.
const FALLBACK: &str = "icons/user.svg";
/// How much of the selection colour edges the bar that says the cards are being arranged.
const BAR_EDGE: f32 = 0.5;
/// How much room the page leaves under its cards for the Hidden tray standing over its foot, in
/// list rows.
const TRAY_ROOM: f32 = 1.5;

/// The listener's own profile page. What each account arranged stays while Musicat runs, and
/// every opening starts with nothing open in it.
pub(crate) struct ProfileView {
    /// What playback showed when this page last redrew for it, so a notify that changes none
    /// of it, such as a volume step, leaves the page alone.
    playback_status: PlaybackStatus,
    /// Whether the hero last drew the mark for something playing, which follows the player's
    /// actual state rather than the press the status above tracks.
    listening: bool,
    /// The song the Now Playing card last drew. Playback can swap in a newer copy of the same
    /// song, with its cover or corrected tags, which changes neither of the above.
    now_playing: Option<Track>,
    session: Entity<Session>,
    /// The menus of the cards.
    popovers: Popovers,
    scrollbar: Entity<Scrollbar>,
    /// Whether the cards can be dragged, hidden and brought back.
    customizing: bool,
    /// The editor while its dialog is open, with the picture it holds.
    editing: Option<Editing>,
    focus: ModalFocus,
    /// Whether the pinned playlists card lists the library's playlists to choose from.
    choosing: bool,
    /// What each account kept on this computer, by account id, so one account never shows what
    /// another arranged.
    kept: HashMap<String, Kept>,
    name: Entity<Input>,
    handle: Entity<Input>,
    bio: Entity<Input>,
    picking: Option<Task<()>>,
    /// The id of the account the page last showed, which a switch of account starts afresh from.
    owner: Option<String>,
    /// The card the owner is dragging to a new place, while they do.
    dragging: Option<arrange::Dragging>,
    /// How the cards glide and the Hidden tray lights up.
    motion: arrange::Motion,
}

/// The editor's picture, which the fields do not hold.
struct Editing {
    picture: Option<String>,
}

/// What one account kept on this computer for its profile, until Musicat quits.
#[derive(Clone, Default)]
struct Kept {
    saved: Option<Draft>,
    layout: Layout,
    ranges: HashMap<CardKind, Range>,
    pinned: Option<Vec<ItemId>>,
}

/// The identity the hero draws.
struct Identity {
    name: SharedString,
    handle: Option<SharedString>,
    bio: Option<SharedString>,
    picture: Option<String>,
}

/// How the cards stand at the page's width.
#[derive(Clone, Copy)]
struct Frame {
    /// How wide the cards stand together.
    width: Pixels,
    /// Whether the cards stand in two columns.
    columns: bool,
}

impl ProfileView {
    pub(crate) fn new(cx: &mut Context<Self>) -> Self {
        let me = cx.entity_id();
        let musicat = Musicat::global(cx);
        let (session, library, history, playback) = (
            musicat.session.clone(),
            musicat.library.clone(),
            musicat.history.clone(),
            musicat.playback.clone(),
        );
        // a switch to another account starts afresh, so a draft, a picture still being chosen
        // or a card in hand never lands on the account that came after. Going offline or
        // signing back in to the same account keeps what is open.
        cx.observe(&session, |this: &mut Self, _, cx| {
            let account = this.account(cx).map(|account| account.id);
            if account.is_some() && account != this.owner {
                this.owner = account;
                this.reset(cx);
                this.focus.clear();
                this.scrollbar.update(cx, |bar, _| bar.place(Pixels::ZERO));
            }
            cx.notify();
        })
        .detach();
        cx.observe(&library, |_, _, cx| cx.notify()).detach();
        cx.observe(&history, |_, _, cx| cx.notify()).detach();
        let current_playback = playback_status(&playback, cx);
        let listening = playing(&playback, cx);
        let now_playing = playback.read(cx).track().cloned();
        cx.observe(&playback, |this, playback, cx| {
            let listening = playing(&playback, cx);
            let moved = this.listening != listening;
            this.listening = listening;
            let track = playback.read(cx).track();
            let refreshed = this.now_playing.as_ref() != track;
            if refreshed {
                this.now_playing = track.cloned();
            }
            if this.playback_status.changed(&playback, cx) || moved || refreshed {
                cx.notify();
            }
        })
        .detach();
        // the cards take one column or two by the room the sidebars leave
        let chrome = Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
        let name = cx.new(|cx| Input::new("profile-edit-name-placeholder", cx));
        let handle = cx.new(|cx| Input::new("profile-edit-handle-placeholder", cx));
        let bio = cx.new(|cx| Input::new("profile-edit-bio-placeholder", cx));
        // the counts and what is wrong with a field follow what is typed
        for input in [&name, &handle, &bio] {
            cx.observe(input, |_, _, cx| cx.notify()).detach();
        }
        Self {
            playback_status: current_playback,
            listening,
            now_playing,
            session,
            popovers: Popovers::default(),
            scrollbar: cx.new(|_| Scrollbar::new(ScrollHandle::new()).watching(me)),
            customizing: false,
            editing: None,
            focus: ModalFocus::new(cx),
            choosing: false,
            kept: HashMap::new(),
            name,
            handle,
            bio,
            picking: None,
            owner: None,
            dragging: None,
            motion: arrange::Motion::default(),
        }
    }

    /// Readies the page for a visit, asking for the history again so its plays are current. A
    /// visit from another page, `arrived`, also starts with no editor, chooser, menu or Customize
    /// left open from before and resets scroll. Refreshing the page in place preserves all of them.
    pub(crate) fn open(&mut self, arrived: bool, cx: &mut Context<Self>) {
        let history = Musicat::global(cx).history.clone();
        history.update(cx, |history, cx| history.refresh(cx));
        if arrived {
            self.reset(cx);
            self.focus.clear();
            self.scrollbar.update(cx, |bar, _| bar.place(Pixels::ZERO));
        }
        if let Some(account) = self.account(cx) {
            self.owner = Some(account.id);
        }
        cx.notify();
    }

    /// Puts the page back to how every visit starts. What the account kept stays.
    fn reset(&mut self, _: &mut App) {
        self.customizing = false;
        self.editing = None;
        self.choosing = false;
        self.picking = None;
        self.dragging = None;
        self.popovers.close();
    }

    /// Steps out of the topmost thing open on the page for an Escape nothing else took: a card
    /// in the owner's hand, a menu, the playlist chooser, then Customize.
    pub(crate) fn escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dragging() {
            self.cancel_drag(window, cx);
            return;
        }
        if self.popovers.any() {
            self.popovers.close();
        } else if self.choosing {
            self.choosing = false;
        } else {
            self.customizing = false;
        }
        cx.notify();
    }

    /// The handle the page's scroll region tracks.
    fn scroll(&self, cx: &App) -> ScrollHandle {
        self.scrollbar.read(cx).scroll().clone()
    }

    /// The signed-in account, whose profile the page shows.
    fn account(&self, cx: &App) -> Option<UserProfile> {
        match self.session.read(cx).state() {
            SessionState::SignedIn(profile) => Some(profile.clone()),
            _ => None,
        }
    }

    /// What the signed-in account kept, or the defaults when it kept nothing.
    fn kept(&self, cx: &App) -> Kept {
        self.account(cx)
            .and_then(|account| self.kept.get(&account.id).cloned())
            .unwrap_or_default()
    }

    /// Changes what the signed-in account keeps.
    fn keep(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Kept)) {
        let Some(account) = self.account(cx) else {
            return;
        };
        change(self.kept.entry(account.id).or_default());
        cx.notify();
    }

    /// The identity the hero shows: what the account kept on this computer, or the account's
    /// own name and picture until it kept any.
    fn identity(&self, cx: &App) -> Option<Identity> {
        let account = self.account(cx)?;
        let text = |text: String| Some(SharedString::from(text)).filter(|text| !text.is_empty());
        Some(match self.kept(cx).saved {
            Some(draft) => Identity {
                name: text(draft.name).unwrap_or_else(|| account.display_name.clone().into()),
                handle: text(draft.handle),
                bio: text(draft.bio),
                picture: draft.picture,
            },
            None => Identity {
                name: account.display_name.clone().into(),
                handle: None,
                bio: None,
                picture: account.avatar,
            },
        })
    }

    /// Turns Customize on or off, with nothing left open in the cards either way.
    fn customize(&mut self, on: bool, cx: &mut Context<Self>) {
        self.customizing = on;
        self.choosing = false;
        self.dragging = None;
        self.popovers.close();
        cx.notify();
    }

    /// The hero every profile leads with: the picture, the name, the bio, then the handle, a
    /// mark while something plays and how much was played lately. Edit profile and Customize
    /// stand under them, and step away while the cards are being arranged.
    fn hero(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(identity) = self.identity(cx) else {
            return div().into_any_element();
        };
        let theme = *cx.theme();
        let musicat = Musicat::global(cx);
        let listening = playing(&musicat.playback, cx);
        let plays = plays_since(musicat.history.read(cx).tracks(), Range::Month.since(now()));

        let mut strip = HeroMetaStrip::new();
        let mut told = false;
        if let Some(handle) = identity.handle {
            strip = strip.text(t!("profile-handle", handle = handle.to_string()));
            told = true;
        }
        if listening {
            strip = strip.item(
                div()
                    .flex()
                    .items_center()
                    .gap(theme.metrics.pad * 0.75)
                    .child(
                        div()
                            .flex_none()
                            .size(theme.metrics.pad * 0.75)
                            .rounded_full()
                            .bg(theme.status_success),
                    )
                    .child(
                        Label::new(t!("profile-listening"))
                            .spoken("profile-listening")
                            .text_color(theme.status_success),
                    ),
            );
            told = true;
        }
        if plays > 0 {
            strip = strip.text(t!("profile-plays-month", count = plays));
            told = true;
        }

        let actions = div()
            .flex()
            .items_center()
            .gap(ACTION_GAP)
            .child(
                Button::new("profile-edit")
                    .reachable()
                    .secondary()
                    .icon("icons/pencil.svg")
                    .label(t!("profile-edit"))
                    .on_click(cx.listener(|this, _, window, cx| this.start_edit(window, cx))),
            )
            .child(
                Button::new("profile-customize")
                    .reachable()
                    .ghost()
                    .icon("icons/sliders-horizontal.svg")
                    .label(t!("profile-customize"))
                    .on_click(cx.listener(|this, _, _, cx| this.customize(true, cx))),
            );

        PageHero::new("profile-hero", identity.name)
            .cover(identity.picture)
            .circle()
            .fallback(FALLBACK)
            .eyebrow(t!("account-profile"))
            .when_some(identity.bio, PageHero::description)
            .when(told, |hero| hero.meta(strip))
            .when(!self.customizing, |hero| hero.actions(actions))
            .into_any_element()
    }

    /// The bar that stands over the cards while they are being arranged: what the mode does,
    /// and Done to leave it.
    fn customizing_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        div()
            .id("profile-customizing")
            .role(Role::Group)
            .aria_label(t!("profile-customizing"))
            .flex()
            .items_center()
            .gap(theme.metrics.pad * 1.5)
            .p(theme.metrics.pad * 1.5)
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.table_active_border.opacity(BAR_EDGE))
            .bg(theme.table_active)
            .child(
                svg()
                    .path(icons::path("icons/sliders-horizontal.svg"))
                    .flex_none()
                    .size(theme.text(Text::Heading))
                    .text_color(theme.foreground),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        Label::new(t!("profile-customizing"))
                            .spoken("profile-customizing-title")
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        Label::new(t!("profile-customizing-detail"))
                            .spoken("profile-customizing-detail")
                            .text_color(theme.muted_foreground)
                            .text_size(theme.text(Text::Small)),
                    ),
            )
            .child(
                Button::new("profile-customize-done")
                    .reachable()
                    .primary()
                    .small()
                    .icon("icons/check.svg")
                    .label(t!("profile-customize-done"))
                    .on_click(cx.listener(|this, _, _, cx| this.customize(false, cx))),
            )
            .into_any_element()
    }
}

impl Render for ProfileView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.theme();
        // the page belongs to the account that is signed in, which an offline session cannot
        // name, so it says why it is empty rather than showing nothing
        if self.account(cx).is_none() {
            return div()
                .flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(
                    Vacancy::new(t!("profile-unavailable"))
                        .icon(FALLBACK)
                        .detail(t!("profile-unavailable-detail"))
                        .spoken("profile-unavailable"),
                )
                .into_any_element();
        }
        let pad = theme.metrics.inset;
        let width = Page::content_width(window, pad * 2., cx);
        let frame = Frame {
            width,
            columns: Room::of(width).fits(Room::Wide),
        };
        let customizing = self.customizing;

        let hero = self.hero(cx);
        let bar = customizing.then(|| self.customizing_bar(cx));
        let cards = self.arrangement(frame, window, cx);
        // the tray stands over the page's foot, clear of the player bar, so the place to drop a
        // card is in reach wherever the page is scrolled to. The page's own colour fills the band
        // under it, so no card shows between the tray and the player bar.
        let tray = customizing.then(|| {
            let tray = self.tray(window, cx);
            Chrome::sides(pad, window, cx)
                .pad(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom(Chrome::bottom(cx))
                        .pt(theme.metrics.pad)
                        .pb(theme.metrics.pad * 2.)
                        .bg(theme.background)
                        // the band hides the cards under it, so it takes their clicks too
                        .block_mouse_except_scroll(),
                )
                .child(tray)
        });
        let editor = self.editor(window, cx);

        let content = div()
            .flex()
            .flex_col()
            .gap(pad)
            .child(hero)
            .children(bar)
            .child(cards)
            .map(|this| match customizing {
                // the last cards scroll clear of the tray
                true => this.child(div().h(theme.metrics.list_row * TRAY_ROOM)),
                false => this.child(
                    div().flex().justify_center().child(
                        Label::new(t!("profile-top-source"))
                            .spoken("profile-top-source")
                            .text_color(theme.muted_foreground)
                            .text_size(theme.text(Text::Small)),
                    ),
                ),
            });

        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .child(
                Page::new("profile-page", &self.scrollbar)
                    .hold()
                    .side(pad)
                    .py(pad)
                    .child(content),
            )
            .children(tray)
            .child(editor)
            .into_any_element()
    }
}

/// The corner radius of the Hidden tray, a floating surface rounded as dialogs and toasts are.
fn tray_corners(cx: &App) -> Pixels {
    corners(cx.theme().radius)
}

/// Now, in Unix seconds, which the ranges of the top lists count back from.
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs() as i64)
        .unwrap_or_default()
}

/// Whether the player is playing now, which the hero marks.
fn playing(playback: &Entity<Playback>, cx: &App) -> bool {
    matches!(playback.read(cx).state(), PlaybackState::Playing)
}
