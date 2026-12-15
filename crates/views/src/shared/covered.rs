use std::any::TypeId;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, DispatchPhase, Element, ElementId, Global, GlobalElementId,
    InspectorElementId, LayoutId, Pixels, Window,
};
use input::{
    CycleRepeat, DecreaseFontSize, IncreaseFontSize, NavigateBack, NavigateForward, OpenFilter,
    Redo, ResetFontSize, SeekBack, SeekForward, ShowMembers, SongNext, SongPrevious,
    TogglePlayback, TogglePowerbar, ToggleRepeat, ToggleShuffle, ToggleWindowFullscreen, Undo,
    VolumeDown, VolumeUp,
};
use ui::Modal;

use crate::screens::settings;
use crate::shared::powerbar;

/// The window's shortcuts that act on the app rather than inside one dialog, beyond those a
/// user can rebind: equalizer undo and redo, and the members panel a session link opens.
const UNLISTED: [fn() -> TypeId; 3] = [
    TypeId::of::<Undo>,
    TypeId::of::<Redo>,
    TypeId::of::<ShowMembers>,
];

/// When a window shortcut may act while a dialog or an overlay is open. A shortcut not named in
/// [`Reach::of`] acts only with none open, so a new one keeps off the page behind by default.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Reach {
    /// Only with no dialog or overlay open.
    Bare,
    /// Also while settings is the dialog on top, for its own back, forward, search and the
    /// equalizer page it holds.
    Settings,
    /// Also while quick search is on top, so its key closes it again.
    QuickSearch,
    /// Whatever is open: the player and the window itself, never the page.
    Always,
}

/// Holds back every window shortcut that would act behind an open dialog or overlay. It wraps the
/// window's root and listens before anything inside it, so a page, a shell or an app-wide handler
/// never hears a shortcut the topmost dialog does not allow. Keys the dialog binds for itself,
/// such as Tab, Enter and Escape, are not shortcuts and pass untouched.
pub(crate) struct Covered {
    child: AnyElement,
}

/// The shortcuts [`Covered`] decides on, read once from the shortcut table.
struct Guarded(Rc<[(TypeId, Reach)]>);
impl Global for Guarded {}

impl Reach {
    /// How far the shortcut dispatching `action` reaches past an open dialog.
    pub(crate) fn of(action: TypeId) -> Self {
        let any = |types: &[TypeId]| types.contains(&action);
        if any(&[
            TypeId::of::<TogglePlayback>(),
            TypeId::of::<SongPrevious>(),
            TypeId::of::<SongNext>(),
            TypeId::of::<VolumeUp>(),
            TypeId::of::<VolumeDown>(),
            TypeId::of::<SeekBack>(),
            TypeId::of::<SeekForward>(),
            TypeId::of::<ToggleShuffle>(),
            TypeId::of::<ToggleRepeat>(),
            TypeId::of::<CycleRepeat>(),
            TypeId::of::<ToggleWindowFullscreen>(),
            TypeId::of::<IncreaseFontSize>(),
            TypeId::of::<DecreaseFontSize>(),
            TypeId::of::<ResetFontSize>(),
        ]) {
            return Self::Always;
        }
        if any(&[
            TypeId::of::<NavigateBack>(),
            TypeId::of::<NavigateForward>(),
            TypeId::of::<OpenFilter>(),
            TypeId::of::<Undo>(),
            TypeId::of::<Redo>(),
        ]) {
            return Self::Settings;
        }
        if action == TypeId::of::<TogglePowerbar>() {
            return Self::QuickSearch;
        }
        Self::Bare
    }

    /// Whether the shortcut may act in `window` as it stands.
    fn allows(self, window: &Window, cx: &App) -> bool {
        if self == Self::Always || !Modal::any_open(window, cx) {
            return true;
        }
        match self {
            Self::Settings => Modal::is_on_top(settings::DIALOG_ID, window, cx),
            Self::QuickSearch => Modal::is_on_top(powerbar::OVERLAY_ID, window, cx),
            Self::Bare | Self::Always => false,
        }
    }
}

impl Covered {
    pub(crate) fn new(child: impl IntoElement) -> Self {
        Self {
            child: child.into_any_element(),
        }
    }
}

impl Element for Covered {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _prepaint: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        for &(action, reach) in guarded(cx).iter() {
            window.on_action(action, move |_, phase, window, cx| {
                if phase == DispatchPhase::Capture && !reach.allows(window, cx) {
                    cx.stop_propagation();
                }
            });
        }
        self.child.paint(window, cx);
    }
}

/// Every rebindable shortcut and the unlisted ones, each with how far it reaches.
fn guarded(cx: &mut App) -> Rc<[(TypeId, Reach)]> {
    if let Some(guarded) = cx.try_global::<Guarded>() {
        return guarded.0.clone();
    }
    let guarded: Rc<[(TypeId, Reach)]> = input::shortcuts()
        .map(|shortcut| shortcut.action(cx))
        .chain(UNLISTED.iter().map(|action| action()))
        .map(|action| (action, Reach::of(action)))
        .collect();
    cx.set_global(Guarded(guarded.clone()));
    guarded
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gpui::{Context, FocusHandle, TestAppContext, VisualTestContext, div};
    use input::{Refresh, ToggleQueue};

    use super::*;

    /// A window root wrapped as the app wraps it, with one handler per kind of shortcut and an
    /// overlay that holds the keyboard while `over` names it.
    struct Host {
        page: FocusHandle,
        scope: FocusHandle,
        over: Option<&'static str>,
        heard: Rc<RefCell<Vec<&'static str>>>,
    }

    impl Render for Host {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            if let Some(id) = self.over {
                Modal::hold_keyboard(id, &self.scope, window, cx);
            }
            let hear = |name: &'static str| {
                let heard = self.heard.clone();
                move || heard.borrow_mut().push(name)
            };
            let (refresh, queue, back, play) =
                (hear("refresh"), hear("queue"), hear("back"), hear("play"));
            Covered::new(
                div()
                    .size_full()
                    .track_focus(&self.page)
                    .on_action(move |_: &Refresh, _, _| refresh())
                    .on_action(move |_: &ToggleQueue, _, _| queue())
                    .on_action(move |_: &NavigateBack, _, _| back())
                    .on_action(move |_: &TogglePlayback, _, _| play())
                    .child(div().track_focus(&self.scope)),
            )
        }
    }

    /// Dispatches one shortcut of each kind from the page behind and returns what acted.
    fn press_all(cx: &mut VisualTestContext, host: &gpui::Entity<Host>) -> Vec<&'static str> {
        let heard = host.read_with(cx, |host, _| host.heard.clone());
        heard.borrow_mut().clear();
        cx.dispatch_action(Refresh);
        cx.dispatch_action(ToggleQueue);
        cx.dispatch_action(NavigateBack);
        cx.dispatch_action(TogglePlayback);
        cx.run_until_parked();
        heard.borrow().clone()
    }

    fn cover(cx: &mut VisualTestContext, host: &gpui::Entity<Host>, over: Option<&'static str>) {
        host.update(cx, |host, cx| {
            host.over = over;
            cx.notify();
        });
        cx.run_until_parked();
        cx.update(|_, _| {});
    }

    #[gpui::test]
    async fn shortcuts_keep_off_the_page_behind_an_open_overlay(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_global(ui::Theme::dark()));
        let (host, cx) = cx.add_window_view(|_, cx| Host {
            page: cx.focus_handle(),
            scope: cx.focus_handle(),
            over: None,
            heard: Rc::default(),
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let page = host.read(cx).page.clone();
            page.focus(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(press_all(cx, &host), ["refresh", "queue", "back", "play"]);

        // the cover viewer, as any dialog: the player still answers, the page does not
        cover(cx, &host, Some("cover-viewer"));
        assert_eq!(press_all(cx, &host), ["play"]);

        // settings on top keeps its own back, but no panel or reload behind it
        cover(cx, &host, Some(settings::DIALOG_ID));
        assert_eq!(press_all(cx, &host), ["back", "play"]);

        cover(cx, &host, None);
        assert_eq!(press_all(cx, &host), ["refresh", "queue", "back", "play"]);
    }

    #[gpui::test]
    fn only_the_player_and_the_window_reach_past_a_dialog(cx: &mut TestAppContext) {
        cx.update(|cx| {
            for shortcut in input::shortcuts() {
                let reach = Reach::of(shortcut.action(cx));
                let expected = match shortcut.id {
                    "toggle-playback"
                    | "song-previous"
                    | "song-next"
                    | "volume-up"
                    | "volume-down"
                    | "seek-back"
                    | "seek-forward"
                    | "toggle-shuffle"
                    | "toggle-repeat"
                    | "toggle-window-fullscreen"
                    | "increase-font-size"
                    | "decrease-font-size"
                    | "reset-font-size" => Reach::Always,
                    "navigate-back" | "navigate-forward" | "open-filter" => Reach::Settings,
                    "toggle-powerbar" => Reach::QuickSearch,
                    _ => Reach::Bare,
                };
                assert_eq!(reach, expected, "{}", shortcut.id);
            }
        });
    }
}
