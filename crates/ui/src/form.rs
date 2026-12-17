use std::rc::Rc;
use std::sync::Arc;

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{
    AnyElement, AnyView, App, Div, ElementId, Entity, FocusHandle, Focusable, FontWeight,
    SharedString, StyleRefinement, Window, actions, div,
};

use crate::metrics::Text;
use crate::theme::ActiveTheme as _;
use crate::tooltip::ClippedText;

actions!(form, [Submit, NextField, PreviousField]);

pub const FORM_CONTEXT: &str = "Form";

/// What a form does when it is submitted or dismissed.
type Handler = Rc<dyn Fn(&(), &mut Window, &mut App)>;

/// A form: its fields one under another, or side by side in a row, with the keys a form is
/// expected to answer. Enter submits it, Escape dismisses it, and Tab and Shift-Tab move
/// between its fields in the order they were added, wrapping round at either end.
///
/// The keys only reach the form while one of its fields has the focus. A form with no submit
/// or dismiss handler lets that key go on to whatever holds it, such as a dialog that also
/// answers it while none of its fields has the focus.
#[derive(IntoElement)]
pub struct Form {
    base: Div,
    id: ElementId,
    /// What screen readers call the form, when it needs a name of its own.
    name: Option<SharedString>,
    items: Vec<Item>,
    /// Fields the caller lays out among the children, which Tab visits after the form's own.
    placed: Vec<FocusHandle>,
    /// Controls above the form that Tab visits before its fields, see [`Form::leading`].
    leading: Vec<FocusHandle>,
    submit: Option<Handler>,
    dismiss: Option<Handler>,
    /// Whether Tab leaves the form at either end rather than wrapping, see [`Form::flows`].
    flows: bool,
}

/// One line of a form.
enum Item {
    Field(Box<Field>),
    Row(Vec<Field>),
    Other(AnyElement),
}

impl Form {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            base: div(),
            id: id.into(),
            name: None,
            items: Vec::new(),
            placed: Vec::new(),
            leading: Vec::new(),
            submit: None,
            dismiss: None,
            flows: false,
        }
    }

    /// Names the form for screen readers.
    pub fn name(mut self, name: impl Into<SharedString>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Adds a field on a line of its own.
    pub fn field(mut self, field: Field) -> Self {
        self.items.push(Item::Field(Box::new(field)));
        self
    }

    /// Adds every one of `fields`, each on a line of its own.
    pub fn fields(mut self, fields: impl IntoIterator<Item = Field>) -> Self {
        self.items
            .extend(fields.into_iter().map(|field| Item::Field(Box::new(field))));
        self
    }

    /// Adds `fields` side by side on one line, sharing its width. Tab visits them left to right.
    pub fn row(mut self, fields: impl IntoIterator<Item = Field>) -> Self {
        self.items.push(Item::Row(fields.into_iter().collect()));
        self
    }

    /// Adds something that is not a field, such as a note, on a line of its own.
    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.items.push(Item::Other(child.into_any_element()));
        self
    }

    /// Adds controls the caller lays out itself above the form to the start of the order Tab
    /// visits them in, before the fields the form lays out, such as a choice made first.
    pub fn leading(mut self, fields: impl IntoIterator<Item = FocusHandle>) -> Self {
        self.leading.extend(fields);
        self
    }

    /// Adds fields the caller lays out itself, inside a child, to the order Tab visits them in,
    /// after the fields the form lays out. For a form whose fields sit in a table or a grid.
    pub fn placed(mut self, fields: impl IntoIterator<Item = FocusHandle>) -> Self {
        self.placed.extend(fields);
        self
    }

    /// Runs `handler` when Enter is pressed in one of the form's fields.
    pub fn on_submit(mut self, handler: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.submit = Some(Rc::new(handler));
        self
    }

    /// Runs `handler` when Escape is pressed in one of the form's fields.
    /// Lets Tab go on past the form's last field and Shift-Tab back past its first, for a form
    /// that stands among a page's other controls rather than in a dialog of its own.
    pub fn flows(mut self) -> Self {
        self.flows = true;
        self
    }

    pub fn on_dismiss(mut self, handler: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.dismiss = Some(Rc::new(handler));
        self
    }
}

impl Styled for Form {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for Form {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            mut base,
            id,
            name,
            items,
            placed,
            leading,
            submit,
            dismiss,
            flows,
        } = self;
        let theme = cx.theme();
        let overrides = std::mem::take(base.style());
        let order: Rc<Vec<FocusHandle>> = Rc::new(
            leading
                .into_iter()
                .chain(items.iter().flat_map(|item| match item {
                    Item::Field(field) => vec![field.focus.clone()],
                    Item::Row(fields) => fields.iter().map(|field| field.focus.clone()).collect(),
                    Item::Other(_) => Vec::new(),
                }))
                .chain(placed)
                .collect(),
        );
        let forward = order.clone();
        // fields stand a little further apart side by side than one under another
        let gap = theme.metrics.pad * 1.5;
        let across = theme.metrics.pad * 2.;

        let lines = items.into_iter().map(|item| match item {
            Item::Field(field) => (*field).into_any_element(),
            Item::Row(fields) => div()
                .flex()
                .items_start()
                .gap(across)
                .children(
                    fields
                        .into_iter()
                        .map(|field| div().flex_1().min_w_0().child(field)),
                )
                .into_any_element(),
            Item::Other(element) => element,
        });

        let mut form = base
            .id(id)
            .role(Role::Form)
            .when_some(name, |form, name| form.aria_label(name))
            .key_context(FORM_CONTEXT)
            .flex()
            .flex_col()
            .gap(gap)
            .on_action(move |_: &NextField, window, cx| match flows {
                true => step_or_leave(&forward, 1, window, cx),
                false => step_focus(&forward, 1, window, cx),
            })
            .on_action(move |_: &PreviousField, window, cx| match flows {
                true => step_or_leave(&order, -1, window, cx),
                false => step_focus(&order, -1, window, cx),
            })
            .on_action(move |_: &Submit, window, cx| match &submit {
                Some(submit) => {
                    cx.stop_propagation();
                    submit(&(), window, cx);
                }
                None => cx.propagate(),
            })
            .on_action(move |_: &crate::Dismiss, window, cx| match &dismiss {
                Some(dismiss) => {
                    cx.stop_propagation();
                    dismiss(&(), window, cx);
                }
                None => cx.propagate(),
            })
            .children(lines);
        form.style().refine(&overrides);
        form
    }
}

/// One field of a form: its label above the control, an optional element at the end of the
/// label's line, and a muted note or an error under the control. The error replaces the note
/// and is announced to screen readers as it appears.
///
/// A labelled field reaches screen readers as a group named for its label. The control inside
/// still speaks its own name, so a control whose hint says something other than the label takes
/// the label as its name where it is built.
#[derive(IntoElement)]
pub struct Field {
    base: Div,
    control: AnyView,
    focus: FocusHandle,
    label: Option<SharedString>,
    aside: Option<AnyElement>,
    end: Option<AnyElement>,
    note: Option<SharedString>,
    error: Option<SharedString>,
}

impl Field {
    /// A field around `control`, which Tab moves the focus into.
    pub fn new<V: Render + Focusable>(control: &Entity<V>, cx: &App) -> Self {
        Self {
            base: div(),
            control: control.clone().into(),
            focus: control.read(cx).focus_handle(cx),
            label: None,
            aside: None,
            end: None,
            note: None,
            error: None,
        }
    }

    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Draws `element` at the end of the label's line, as a button that adds another field.
    pub fn aside(mut self, element: impl IntoElement) -> Self {
        self.aside = Some(element.into_any_element());
        self
    }

    /// Draws `element` after the control on its line, as a button that removes the field.
    pub fn end(mut self, element: impl IntoElement) -> Self {
        self.end = Some(element.into_any_element());
        self
    }

    /// A muted line under the control that says what goes in it.
    pub fn note(mut self, note: impl Into<SharedString>) -> Self {
        self.note = Some(note.into());
        self
    }

    /// What is wrong with the field's value, drawn in the danger colour under the control in
    /// place of the note. `None` shows the note again.
    pub fn error(mut self, error: Option<SharedString>) -> Self {
        self.error = error;
        self
    }
}

impl Styled for Field {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for Field {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            mut base,
            control,
            focus,
            label,
            aside,
            end,
            note,
            error,
        } = self;
        let theme = cx.theme();
        let overrides = std::mem::take(base.style());
        let owner = Arc::new(ElementId::from(&focus));
        let body = theme.text(Text::Body);
        let muted = theme.muted_foreground;
        let danger = theme.danger;
        let foreground = theme.foreground;

        let named = label.clone();
        let whole = ElementId::NamedChild(owner.clone(), "field".into());
        let heading = (label.is_some() || aside.is_some()).then(|| {
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .children(label.map(|label| {
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(body)
                        .line_height(body)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(foreground)
                        .child(ClippedText::new("label", label))
                }))
                .children(aside)
        });
        let under = match error {
            Some(error) => Some(
                div()
                    .id(ElementId::NamedChild(owner, "field-error".into()))
                    .role(Role::Alert)
                    .aria_label(error.clone())
                    .text_size(body)
                    .text_color(danger)
                    .child(error)
                    .into_any_element(),
            ),
            None => note.map(|note| {
                div()
                    .id(ElementId::NamedChild(owner, "field-note".into()))
                    .role(Role::Paragraph)
                    .aria_label(note.clone())
                    .text_size(body)
                    .text_color(muted)
                    .child(note)
                    .into_any_element()
            }),
        };

        let mut field = base
            .id(whole)
            .when_some(named, |field, label| {
                field.role(Role::Group).aria_label(label)
            })
            .flex()
            .flex_col()
            .gap_1p5()
            .min_w_0()
            .children(heading)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(control))
                    .children(end),
            )
            .children(under);
        field.style().refine(&overrides);
        field
    }
}

/// Lets Tab and Shift-Tab walk every tab stop of the window, in the order they were drawn, from
/// anywhere inside the element: the page's controls, then a list or grid as one stop, then on.
/// A form, a menu or a review nearer the focus answers Tab first. While a dialog, a menu or a
/// popover is open the walk waits, since the page under it must not take the focus.
pub trait TabThroughWindow: InteractiveElement + Sized {
    fn tabs_through_window(self) -> Self {
        self.on_action(|_: &NextField, window, cx| walk_window(true, window, cx))
            .on_action(|_: &PreviousField, window, cx| walk_window(false, window, cx))
    }
}

impl<E: InteractiveElement> TabThroughWindow for E {}

/// Lets Tab and Shift-Tab walk the tab stops inside the element tracking `focus` and nothing else,
/// in the order they are drawn and wrapping round at either end, for a dialog that lays out its
/// own controls, such as settings. A form, a menu or a dialog nearer the focus answers Tab first.
pub trait TabsWithin: InteractiveElement + Sized {
    fn tabs_within(self, focus: &FocusHandle) -> Self {
        let (ahead, back) = (focus.clone(), focus.clone());
        self.on_action(move |_: &NextField, window, cx| walk_within(&ahead, true, window, cx))
            .on_action(move |_: &PreviousField, window, cx| walk_within(&back, false, window, cx))
    }
}

impl<E: InteractiveElement> TabsWithin for E {}

/// Moves the focus to the next or previous tab stop of the window that lies inside the element
/// tracking `within`, passing over every stop outside it. With none inside, the focus stays.
fn walk_within(within: &FocusHandle, forward: bool, window: &mut Window, cx: &mut App) {
    let held = window.focused(cx);
    let mut seen: Vec<FocusHandle> = Vec::new();
    loop {
        match forward {
            true => window.focus_next(cx),
            false => window.focus_prev(cx),
        }
        let Some(focused) = window.focused(cx) else {
            break;
        };
        if within.contains_focused(window, cx) && Some(&focused) != held.as_ref() {
            return;
        }
        // round the whole order without finding another stop inside
        if seen.contains(&focused) || Some(&focused) == held.as_ref() {
            break;
        }
        seen.push(focused);
    }
    match held {
        Some(held) => window.focus(&held, cx),
        None => window.focus(within, cx),
    }
}

/// Moves the focus `by` places along `order`, wrapping round at either end, for a form that
/// answers Tab itself. With nothing in `order` focused it starts at the first or the last field,
/// and an empty `order` lets the key go on.
pub fn step_focus(order: &[FocusHandle], by: isize, window: &mut Window, cx: &mut App) {
    let count = order.len() as isize;
    if count == 0 {
        cx.propagate();
        return;
    }
    let next = match order
        .iter()
        .position(|focus| focus.contains_focused(window, cx))
    {
        Some(at) => (at as isize + by).rem_euclid(count),
        None if by < 0 => count - 1,
        None => 0,
    };
    window.focus(&order[next as usize], cx);
}

/// Moves the focus `by` places along `order` as [`step_focus`] does, but lets the key go on to
/// whatever walks round the form once it would step past either end.
fn step_or_leave(order: &[FocusHandle], by: isize, window: &mut Window, cx: &mut App) {
    let at = order
        .iter()
        .position(|focus| focus.contains_focused(window, cx));
    match at.map(|at| at as isize + by) {
        Some(next) if (0..order.len() as isize).contains(&next) => {
            window.focus(&order[next as usize], cx)
        }
        _ => cx.propagate(),
    }
}

/// Moves the focus to the window's next or previous tab stop, unless a dialog, a menu or a
/// popover is open, so the page under it never takes the focus.
fn walk_window(forward: bool, window: &mut Window, cx: &mut App) {
    if crate::Modal::any_open(window, cx) || crate::menu::menu_open(cx) {
        return;
    }
    match forward {
        true => window.focus_next(cx),
        false => window.focus_prev(cx),
    }
}

#[cfg(test)]
mod tests {
    use gpui::{FocusHandle, KeyBinding, TestAppContext, VisualTestContext};

    use super::*;

    /// A page focused on its own, with a button, a grid and a control after it as tab stops.
    struct Page {
        main: FocusHandle,
        button: FocusHandle,
        grid: FocusHandle,
        after: FocusHandle,
        /// Draws a context menu over the page while set.
        menu: bool,
    }

    impl Render for Page {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .key_context("Page")
                .track_focus(&self.main)
                .tabs_through_window()
                .child(div().track_focus(&self.button))
                .child(div().track_focus(&self.grid))
                .child(div().track_focus(&self.after))
                .when(self.menu, |page| {
                    page.child(
                        crate::Menu::new("page-menu")
                            .on_dismiss(|_, _, _| {})
                            .item(crate::MenuItem::new("page-item", "Item")),
                    )
                })
        }
    }

    /// Binds Tab and Shift-Tab to the window walk inside the page.
    fn bind_tab(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.bind_keys([
                KeyBinding::new("tab", NextField, Some("Page")),
                KeyBinding::new("shift-tab", PreviousField, Some("Page")),
            ])
        });
    }

    /// A page with a button, a grid and a control after it as tab stops.
    fn page(cx: &mut Context<Page>, menu: bool) -> Page {
        Page {
            main: cx.focus_handle(),
            button: cx.focus_handle().tab_stop(true),
            grid: cx.focus_handle().tab_stop(true),
            after: cx.focus_handle().tab_stop(true),
            menu,
        }
    }

    #[gpui::test]
    fn tab_from_a_focused_page_walks_its_stops_and_leaves_the_grid(cx: &mut TestAppContext) {
        bind_tab(cx);
        let (page, cx) = cx.add_window_view(|_, cx| page(cx, false));
        let cx: &mut VisualTestContext = cx;
        let focused = |cx: &mut VisualTestContext, pick: fn(&Page) -> &FocusHandle| {
            let handle = page.read_with(cx, |page, _| pick(page).clone());
            cx.update(|window, _| handle.is_focused(window))
        };
        let main = page.read_with(cx, |page, _| page.main.clone());
        cx.update(|window, cx| window.focus(&main, cx));
        cx.run_until_parked();

        cx.simulate_keystrokes("tab");
        assert!(focused(cx, |page| &page.button));
        cx.simulate_keystrokes("tab");
        assert!(focused(cx, |page| &page.grid));
        // the grid is one stop: the next Tab leaves it
        cx.simulate_keystrokes("tab");
        assert!(focused(cx, |page| &page.after));
        cx.simulate_keystrokes("shift-tab");
        assert!(focused(cx, |page| &page.grid));
        cx.simulate_keystrokes("shift-tab");
        assert!(focused(cx, |page| &page.button));
    }

    #[gpui::test]
    fn tab_under_an_open_menu_leaves_the_page_alone(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_global(crate::Theme::dark()));
        bind_tab(cx);
        let (page, cx) = cx.add_window_view(|_, cx| page(cx, true));
        let cx: &mut VisualTestContext = cx;
        let main = page.read_with(cx, |page, _| page.main.clone());
        cx.update(|window, cx| window.focus(&main, cx));
        cx.run_until_parked();
        assert!(cx.update(|_, cx| crate::menu::menu_open(cx)));

        cx.simulate_keystrokes("tab");
        assert!(cx.update(|window, _| main.is_focused(window)));
        cx.simulate_keystrokes("shift-tab");
        assert!(cx.update(|window, _| main.is_focused(window)));

        // once the menu is put away Tab walks the page again
        page.update(cx, |page, cx| {
            page.menu = false;
            cx.notify();
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("tab");
        let button = page.read_with(cx, |page, _| page.button.clone());
        assert!(cx.update(|window, _| button.is_focused(window)));
    }

    /// A page button outside a dialog that holds two stops and walks Tab within itself.
    struct Dialog {
        main: FocusHandle,
        outside: FocusHandle,
        area: FocusHandle,
        first: FocusHandle,
        second: FocusHandle,
    }

    impl Render for Dialog {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .key_context("Page")
                .track_focus(&self.main)
                .tabs_through_window()
                .child(div().track_focus(&self.outside))
                .child(
                    div()
                        .track_focus(&self.area)
                        .tabs_within(&self.area)
                        .child(div().track_focus(&self.first))
                        .child(div().track_focus(&self.second)),
                )
        }
    }

    #[gpui::test]
    fn tab_inside_a_dialog_wraps_round_its_own_stops(cx: &mut TestAppContext) {
        bind_tab(cx);
        let (dialog, cx) = cx.add_window_view(|_, cx| Dialog {
            main: cx.focus_handle(),
            outside: cx.focus_handle().tab_stop(true),
            area: cx.focus_handle(),
            first: cx.focus_handle().tab_stop(true),
            second: cx.focus_handle().tab_stop(true),
        });
        let (area, first, second) = dialog.read_with(cx, |dialog, _| {
            (
                dialog.area.clone(),
                dialog.first.clone(),
                dialog.second.clone(),
            )
        });
        cx.update(|window, cx| window.focus(&area, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("tab");
        assert!(cx.update(|window, _| first.is_focused(window)));
        cx.simulate_keystrokes("tab");
        assert!(cx.update(|window, _| second.is_focused(window)));
        // round the end, past the page's own stop
        cx.simulate_keystrokes("tab");
        assert!(cx.update(|window, _| first.is_focused(window)));
        cx.simulate_keystrokes("shift-tab");
        assert!(cx.update(|window, _| second.is_focused(window)));
    }
}
