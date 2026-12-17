use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable as _, Pixels, Render, SharedString,
    Window, div, px, rems,
};
use input::FILTER_CONTEXT;
use ui::{Activate, Dismiss, Input, Listing, PageDown, PageUp, SelectNext, SelectPrevious};
use ui::{Button, Slots};

const WIDEST: Pixels = px(280.);
/// The room between two tools, in rems.
const GAP: f32 = 0.25;
/// The key of the search field's slot, which opens and closes like a tool.
const FIELD: &str = "search-field";

type Apply = Box<dyn Fn(&str, &mut App)>;
type Tools = Box<dyn Fn(&App) -> Vec<Tool>>;

pub(crate) trait Searchable: 'static {
    fn search(&mut self, query: &str, cx: &mut Context<Self>)
    where
        Self: Sized;

    fn hint() -> SharedString
    where
        Self: Sized,
    {
        "common-search".into()
    }
}

pub(crate) trait Tooled: 'static {
    fn toolbar(&self) -> Entity<Toolbar>;

    fn tools(&self, cx: &App) -> Vec<Tool>;
}

/// One control of a page's toolbar, under a key that stays the same across frames. A page
/// hands over every tool it may show, hidden ones included, so one that goes away can still
/// be drawn while it fades and folds up.
pub(crate) struct Tool {
    key: &'static str,
    element: AnyElement,
    shown: bool,
}

impl Tool {
    pub(crate) fn new(key: &'static str, element: impl IntoElement) -> Self {
        Self {
            key,
            element: element.into_any_element(),
            shown: true,
        }
    }

    /// Whether the tool belongs in the toolbar now. A hidden one folds away and stops drawing.
    pub(crate) fn shown(mut self, shown: bool) -> Self {
        self.shown = shown;
        self
    }
}

pub(crate) struct Toolbar {
    input: Entity<Input>,
    apply: Option<Apply>,
    /// The text last handed to the page, so a caret move or a click in the field, which also
    /// notifies, does not filter the page again.
    query: String,
    tools: Option<Tools>,
    open: bool,
    /// Where focus was before the field took it, handed back when the field closes.
    restore: Option<FocusHandle>,
    /// The focus of the button that opens and closes the field. The tools move into a row of
    /// their own as the field opens, so the button keeps one focus wherever it stands, and the
    /// field closing hands the keyboard to it.
    toggle_focus: FocusHandle,
    /// The places of the tools and the search field, which grow and fold as they come and go.
    slots: Slots,
}

impl Toolbar {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            Input::new("common-search", cx)
                .icon("icons/search.svg")
                .compact()
        });

        cx.observe(&input, |this, input, cx| {
            let query = input.read(cx).text();
            if query == this.query {
                return;
            }
            this.query = query.to_owned();
            if let Some(apply) = &this.apply {
                apply(&this.query, cx);
            }
            cx.notify();
        })
        .detach();

        Self {
            input,
            apply: None,
            query: String::new(),
            tools: None,
            open: false,
            restore: None,
            toggle_focus: cx.focus_handle().tab_stop(true),
            slots: Slots::new(rems(GAP)),
        }
    }

    pub fn searchable<V: Searchable + Tooled>(
        view: &Entity<V>,
        cx: &mut Context<V>,
    ) -> Entity<Self> {
        let view = view.clone();
        cx.new(|cx| {
            let mut toolbar = Self::new(cx);
            toolbar.bind(&view, cx);
            toolbar.wire(&view, cx);
            toolbar
        })
    }

    pub fn tooled<V: Tooled>(view: &Entity<V>, cx: &mut Context<V>) -> Entity<Self> {
        let view = view.clone();
        cx.new(|cx| {
            let mut toolbar = Self::new(cx);
            toolbar.wire(&view, cx);
            toolbar
        })
    }

    pub fn bind<V: Searchable>(&mut self, view: &Entity<V>, cx: &mut Context<Self>) {
        let target = view.downgrade();
        self.apply = Some(Box::new(move |query, cx| {
            let query = query.to_owned();
            target.update(cx, |view, cx| view.search(&query, cx)).ok();
        }));
        self.input
            .update(cx, |input, cx| input.set_hint(V::hint(), cx));
        cx.notify();
    }

    pub fn wire<V: Tooled>(&mut self, view: &Entity<V>, cx: &mut Context<Self>) {
        let source = view.downgrade();
        self.tools = Some(Box::new(move |cx| {
            source
                .upgrade()
                .map(|view| view.read(cx).tools(cx))
                .unwrap_or_default()
        }));

        cx.observe(view, |_, _, cx| {
            if !ui::scrolling(cx) {
                cx.notify();
            }
        })
        .detach();
        cx.notify();
    }

    /// Shows the tools straight where they belong on the next frame, for a page that comes
    /// back into view, so tools it gained or lost while away do not slide.
    pub fn rest(&mut self, cx: &mut Context<Self>) {
        self.slots.rest();
        cx.notify();
    }

    pub(crate) fn filtering(&self) -> bool {
        self.open
    }

    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.apply.is_none() {
            return;
        }

        self.open = true;
        let own = self.input.read(cx).focus_handle(cx);
        if !own.is_focused(window) {
            self.restore = window.focused(cx);
        }
        window.focus(&own, cx);
        cx.notify();
    }

    /// Empties the field for a page that now shows something else and has already cleared its
    /// own query, so the page is not filtered again.
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.query.clear();
        self.input.update(cx, |input, cx| input.set_text("", cx));
    }

    fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.open {
            true => self.close(window, cx),
            false => self.focus(window, cx),
        }
    }

    /// Empties and hides the field, and hands focus back to the stop it came from while that is
    /// still drawn, and otherwise to the button that opens the field, never to the window's
    /// fallback, which shows no ring. Focus left on a field that is no longer drawn reaches no
    /// handler, shortcuts included.
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open = false;
        self.input.update(cx, |input, cx| input.set_text("", cx));
        let fallback = ui::FocusFallback::get(cx);
        let restore = self
            .restore
            .take()
            .filter(|focus| focus.is_rendered(window) && Some(focus) != fallback.as_ref());
        if self.input.read(cx).focus_handle(cx).is_focused(window) {
            let to = match (restore, self.apply.is_some()) {
                (Some(focus), _) => Some(focus),
                (None, true) => Some(self.toggle_focus.clone()),
                (None, false) => None,
            };
            log::debug!(target: "focus", "focus: the page filter closes onto {to:?}");
            match to {
                Some(focus) => window.focus(&focus, cx),
                None if ui::enter_region(ui::Region::Page, false, window, cx) => {}
                None => ui::FocusFallback::release(window, cx),
            }
        }
        cx.notify();
    }
}

impl Render for Toolbar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tools = match self.tools.as_ref() {
            Some(tools) => tools(cx),
            None => Vec::new(),
        };
        let tools = tools
            .into_iter()
            .filter_map(|tool| {
                self.slots
                    .slot(tool.key, tool.shown, tool.element, window, cx)
            })
            .collect::<Vec<_>>();
        let field = self.apply.is_some().then(|| {
            let field = div()
                .flex()
                .relative()
                .flex_1()
                .min_w_0()
                .child(self.input.clone())
                // A closing field takes no click, which would hand it focus as it goes.
                .when(!self.open, |this| {
                    this.child(div().absolute().inset_0().occlude())
                });
            self.slots
                .sized(FIELD, self.open, WIDEST, field, window, cx)
        });
        self.slots.settle();

        div()
            .id("toolbar")
            .role(Role::Toolbar)
            // the page's own tools, named apart from the page they work on
            .aria_label(i18n::lookup("region-page-tools", None))
            .flex()
            .min_w_0()
            .items_center()
            .justify_end()
            .gap(rems(GAP))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| this.close(window, cx)))
            // The field answers the keys it has no use for by walking the page's list, and
            // keeps them from reaching the page, which would take the focus off the query.
            .when(self.open, |this| {
                this.key_context(FILTER_CONTEXT)
                    .on_action(|_: &SelectNext, window, cx| {
                        walk(window, cx, |list, window, cx| list.select_next(window, cx));
                    })
                    .on_action(|_: &SelectPrevious, window, cx| {
                        walk(window, cx, |list, window, cx| {
                            list.select_previous(window, cx)
                        });
                    })
                    .on_action(|_: &PageDown, window, cx| {
                        walk(window, cx, |list, window, cx| list.page_down(window, cx));
                    })
                    .on_action(|_: &PageUp, window, cx| {
                        walk(window, cx, |list, window, cx| list.page_up(window, cx));
                    })
                    .on_action(|_: &Activate, window, cx| {
                        walk(window, cx, |list, _, cx| list.activate(cx));
                    })
            })
            .children(tools)
            .when(self.apply.is_some(), |this| {
                this.children(field.flatten()).child(
                    Button::new("search-toggle")
                        .icon(match self.open {
                            true => "icons/x.svg",
                            false => "icons/search.svg",
                        })
                        .tooltip(match self.open {
                            true => "common-dismiss",
                            false => "common-search",
                        })
                        .small()
                        .ghost()
                        .reachable()
                        .focus(&self.toggle_focus)
                        .reveals(self.open)
                        .on_click(cx.listener(|this, _, window, cx| this.toggle(window, cx))),
                )
            })
    }
}

/// Hands a key the filter field has no use for to the list the page shows, and stops it there,
/// since the page would answer the same key by taking the focus for its rows.
fn walk(window: &mut Window, cx: &mut App, step: impl FnOnce(&dyn Listing, &mut Window, &mut App)) {
    let Some(list) = ui::shown_listing(cx) else {
        return;
    };

    step(list.as_ref(), window, cx);
    cx.stop_propagation();
}
