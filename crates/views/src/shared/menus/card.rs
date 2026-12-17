use gpui::prelude::*;
use gpui::{App, Context, Entity, Global, MouseDownEvent, Pixels, Point, Window, div};
use state::{Musicat, Playback};
use ui::{Popup, Scrollbar};

use crate::shared::menus::{Item, ItemMenu};
use crate::shared::overlay::Overlay;

/// The one context menu every album, playlist, artist and track card opens, drawn once at the
/// root of the window over whichever shell shows. A card factory attaches it, so no screen has to keep menu state of
/// its own for a card to have one.
pub(crate) struct CardMenu {
    menus: ItemMenu,
    open: Option<Opened>,
}

/// The item a menu is open on, the playback its entries act through, where it was asked for and
/// whether a key asked, so no press is waiting to pick a row on its release.
struct Opened {
    item: Item,
    playback: Entity<Playback>,
    at: Point<Pixels>,
    by_keys: bool,
}

struct Installed(Entity<CardMenu>);

impl Global for Installed {}

impl CardMenu {
    pub fn entity(cx: &mut App) -> Entity<Self> {
        if cx.try_global::<Installed>().is_none() {
            let menu = cx.new(|cx: &mut Context<Self>| {
                let library = Musicat::global(cx).library.clone();
                cx.observe(&library, |this, _, cx| {
                    if this.open.is_some() {
                        cx.notify();
                    }
                })
                .detach();
                let host = cx.entity_id();
                let scrollbar = cx.new(|_| Scrollbar::inset().watching(host));
                Self {
                    menus: ItemMenu::new(scrollbar, cx),
                    open: None,
                }
            });
            cx.set_global(Installed(menu));
        }
        cx.global::<Installed>().0.clone()
    }

    /// Whether a menu is showing, without installing the menu when nothing opened one yet.
    pub fn open(cx: &App) -> bool {
        cx.try_global::<Installed>()
            .is_some_and(|installed| installed.0.read(cx).open.is_some())
    }

    /// The right-click handler a card takes, which opens the menu of `item` where the pointer is.
    /// The card also calls it for the Menu key and Shift-F10, with a press made up at the card,
    /// and the menu then opens as a key opens one.
    pub(crate) fn opener(
        item: Item,
        playback: Entity<Playback>,
    ) -> impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static {
        move |event, window, cx| {
            let opened = Opened {
                item: item.clone(),
                playback: playback.clone(),
                at: event.position,
                by_keys: window.last_input_was_keyboard(),
            };
            Self::entity(cx).update(cx, |this, cx| {
                this.menus.reset(cx);
                this.open = Some(opened);
                cx.notify();
            });
        }
    }
}

impl Overlay for CardMenu {
    fn open(&self, _: &Window, _: &App) -> bool {
        self.open.is_some()
    }
}

impl Render for CardMenu {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(open) = &self.open else {
            return div();
        };
        let menu = open
            .item
            .menu(&self.menus, open.playback.clone(), false, cx);

        let popup = Popup::new(open.at, menu);
        div().child(
            match open.by_keys {
                true => popup.by_keys(),
                false => popup,
            }
            .on_close(cx.listener(|this, _, _, cx| {
                this.open = None;
                cx.notify();
            })),
        )
    }
}
