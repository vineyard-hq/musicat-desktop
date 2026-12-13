use std::rc::Rc;

use gpui::accesskit::{Role, Toggled};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Div, ElementId, Hsla, PathBuilder, Pixels, SharedString, Window, canvas, div,
    point, px,
};
use i18n::t;
use ui::{ActiveTheme as _, Button, Label, OptionCard, Picker, Room, SpokenLabel, Switch, TabBar};

use super::SettingsView;

/// How long the dashes of a dashed outline run, how far apart they stand, and how thick its
/// line is.
const DASH: Pixels = px(6.);
const DASH_GAP: Pixels = px(4.);
const DASH_WIDTH: Pixels = px(1.);

/// A setting label and control with optional hints, warning and live status. The label wraps
/// rather than cuts, and where the column is too narrow for both on one line the control stands
/// under the label, all but a switch, which always stays at the end of the line.
/// The caller names and disables the control separately from the label.
#[derive(IntoElement)]
pub(crate) struct Row {
    title: SharedString,
    detail: Option<SharedString>,
    warning: Option<SharedString>,
    status: Option<SharedString>,
    control: AnyElement,
    disabled: bool,
    yielding: bool,
    /// How the control keeps to the label's line as the column narrows.
    fit: Fit,
}

/// How a row's control keeps to the label's line as the column narrows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fit {
    /// Always beside the label, as a switch.
    Inline,
    /// Beside the label while both fit on one line.
    Usual,
    /// Beside the label only in a roomy column, for a control as wide as a few buttons.
    Wide,
}

impl Row {
    pub(crate) fn new(title: SharedString, control: impl IntoElement) -> Self {
        Self {
            title,
            detail: None,
            warning: None,
            status: None,
            control: control.into_any_element(),
            disabled: false,
            yielding: false,
            fit: Fit::Usual,
        }
    }

    /// A row that turns its setting on and off with `switch`, which screen readers hear by the
    /// row's title. The switch stays beside the label however narrow the column.
    pub(crate) fn switch(title: SharedString, switch: Switch) -> Self {
        let switch = switch.name(title.clone());
        Self::new(title, switch).inline()
    }

    /// A picker named for the setting it changes.
    pub(crate) fn picker(title: SharedString, picker: Picker) -> Self {
        Self::new(title.clone(), picker.name(title))
    }

    /// A segmented choice named for the setting it changes, which stands under the label once
    /// the column is no longer roomy.
    pub(crate) fn tabs(title: SharedString, tabs: TabBar) -> Self {
        Self::new(title.clone(), tabs.name(title).max_w_full()).wide()
    }

    /// Keeps the control beside the label however narrow the column, for one as small as a
    /// switch.
    pub(crate) fn inline(mut self) -> Self {
        self.fit = Fit::Inline;
        self
    }

    /// Puts the control under the label once the column is no longer roomy, for one as wide as
    /// a few buttons or chips side by side.
    pub(crate) fn wide(mut self) -> Self {
        self.fit = Fit::Wide;
        self
    }

    /// Lets the control give up width before the label does, for a text field that still works
    /// narrowed while a cut label says nothing.
    pub(crate) fn yielding(mut self) -> Self {
        self.yielding = true;
        self
    }

    /// Puts an explanation of the setting behind an info mark after the label.
    pub(crate) fn detail(mut self, detail: SharedString) -> Self {
        self.detail = Some(detail);
        self
    }

    /// Puts a warning about the setting behind a red mark before the control, for a setting
    /// something else takes out of use.
    pub(crate) fn warning(mut self, warning: SharedString) -> Self {
        self.warning = Some(warning);
        self
    }

    /// Writes a live status in muted text under the label, for what the listener reads at a
    /// glance rather than looks up.
    pub(crate) fn status(mut self, status: SharedString) -> Self {
        self.status = Some(status);
        self
    }

    /// Mutes an unavailable setting's label. The caller also disables its control.
    pub(crate) fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Mutes a setting Soloist takes out of use while `unavailable`, with the reason behind a
    /// red mark before its control. The caller disables the control.
    pub(crate) fn taken_by_soloist(self, unavailable: bool) -> Self {
        match unavailable {
            true => self
                .disabled(true)
                .warning(t!("settings-soloist-unavailable")),
            false => self,
        }
    }
}

impl RenderOnce for Row {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            title,
            detail,
            warning,
            status,
            control,
            disabled,
            yielding,
            fit,
        } = self;
        let theme = *cx.theme();
        let room = super::Layout::of(window, cx).room();
        let stacked = match fit {
            Fit::Inline => false,
            Fit::Usual => yielding && !room.fits(Room::Snug),
            Fit::Wide => !room.fits(Room::Roomy),
        };
        let wrap = fit == Fit::Usual && !yielding;
        let info = detail.map(|detail| {
            ui::Hint::new(
                SharedString::from(format!("settings-row-detail-{title}")),
                detail,
            )
        });
        let warning = warning.map(|warning| {
            ui::Hint::new(
                SharedString::from(format!("settings-row-warning-{title}")),
                warning,
            )
            .warning()
        });

        div()
            .flex()
            .map(|row| match stacked {
                true => row.flex_col().items_start().gap_2(),
                false => row.items_center().justify_between().gap_4(),
            })
            .when(wrap, |row| row.flex_wrap().gap_y_1())
            .min_h(theme.metrics.row)
            .py(theme.metrics.pad * 0.75)
            .when(disabled, |this| this.text_color(theme.muted_foreground))
            .child(
                div()
                    .map(|this| match (yielding, stacked) {
                        (_, true) => this.w_full(),
                        (true, false) => this.flex_none(),
                        (false, false) => this.flex_1().min_w_0(),
                    })
                    .when(wrap, |label| label.min_w(theme.metrics.cover))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .min_w_0()
                            .child(
                                Label::new(title.clone())
                                    .spoken(SharedString::from(format!("settings-row-{title}")))
                                    .min_w_0(),
                            )
                            .children(info),
                    )
                    .children(status.map(|status| {
                        div()
                            .id(SharedString::from(format!("settings-row-status-{title}")))
                            .role(Role::Paragraph)
                            .aria_label(status.clone())
                            .text_size(theme.text(ui::Text::Small))
                            .text_color(theme.muted_foreground)
                            .child(status)
                    })),
            )
            .child(
                div()
                    .map(|this| match (yielding, stacked) {
                        (true, true) => this.w_full(),
                        (true, false) => this.flex_1().min_w_0().justify_end(),
                        (false, true) => this.max_w_full(),
                        (false, false) => this.flex_none().max_w_full(),
                    })
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .children(warning)
                    .child(control),
            )
    }
}

/// What a stepper does with the value a button steps to.
type OnStep<V> = Rc<dyn Fn(&V, &mut Window, &mut App) + 'static>;

/// A value between two step buttons. A missing next value disables its button.
#[derive(IntoElement)]
pub(super) struct Stepper<V: Copy + 'static> {
    value: SpokenLabel,
    group: Option<(ElementId, SharedString)>,
    steps: [(ElementId, SharedString, Option<V>); 2],
    on_step: Option<OnStep<V>>,
}

impl<V: Copy + 'static> Stepper<V> {
    /// Takes the lower button first and the higher button second, each as id, name and next value.
    pub(super) fn new(
        value: SpokenLabel,
        steps: [(impl Into<ElementId>, SharedString, Option<V>); 2],
    ) -> Self {
        Self {
            value,
            group: None,
            steps: steps.map(|(id, name, next)| (id.into(), name, next)),
            on_step: None,
        }
    }

    /// Gathers the buttons and the value into a group that screen readers hear as `name`.
    pub(super) fn group(mut self, id: impl Into<ElementId>, name: SharedString) -> Self {
        self.group = Some((id.into(), name));
        self
    }

    /// Runs `on_step` with the value a button steps to.
    pub(super) fn on_step(mut self, on_step: impl Fn(&V, &mut Window, &mut App) + 'static) -> Self {
        self.on_step = Some(Rc::new(on_step));
        self
    }
}

impl<V: Copy + 'static> RenderOnce for Stepper<V> {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let Self {
            value,
            group,
            steps: [lower, higher],
            on_step,
        } = self;
        let button = |(id, name, next): (_, _, Option<V>), label: &'static str| {
            let handler = next.zip(on_step.clone());
            Button::new(id)
                .label(label)
                .name(name)
                .small()
                .outline()
                .disabled(next.is_none())
                .when_some(handler, |button, (next, on_step)| {
                    button.on_click(move |_, window, cx| on_step(&next, window, cx))
                })
        };
        let steps = div()
            .flex()
            .items_center()
            .gap_2()
            .child(button(lower, "\u{2212}"))
            .child(value)
            .child(button(higher, "+"));

        match group {
            Some((id, name)) => steps
                .id(id)
                .role(Role::Group)
                .aria_label(name)
                .into_any_element(),
            None => steps.into_any_element(),
        }
    }
}

impl SettingsView {
    /// Whether Soloist plays Spotify right now, which takes some settings out of use.
    pub(super) fn soloist_plays(&self, cx: &App) -> bool {
        self.soloist.read(cx).plays(cx)
    }

    /// The note under a setting of Sonora's own sound path, which Soloist goes around. While
    /// Soloist plays Spotify such a setting still reaches local files, so it stays in use and
    /// says so. `None` while Soloist does not play.
    pub(super) fn local_only(&self, cx: &App) -> Option<SharedString> {
        self.soloist_plays(cx)
            .then(|| t!("settings-soloist-local-only"))
    }
}

/// What an option card says to screen readers. The card draws its name but puts nothing in the
/// accessibility tree by itself, so each settings page announces its cards through this.
pub(super) trait Announced: StatefulInteractiveElement + Sized {
    /// Announces the card as the radio button at `place` among `count` options, named `name`
    /// and checked while `chosen`.
    fn choice(self, name: SharedString, chosen: bool, place: usize, count: usize) -> Self {
        self.role(Role::RadioButton)
            .aria_label(name)
            .aria_toggled(Toggled::from(chosen))
            .aria_position_in_set(place + 1)
            .aria_size_of_set(count)
    }
}

impl Announced for OptionCard {}

/// Draws long dashes over a positioned parent's transparent border without moving its content.
/// GPUI scales border dashes by width, making thin borders look dotted.
#[derive(IntoElement)]
pub(super) struct DashedOutline {
    color: Hsla,
    radius: Pixels,
}

impl DashedOutline {
    pub(super) fn new(color: Hsla, radius: Pixels) -> Self {
        Self { color, radius }
    }
}

impl RenderOnce for DashedOutline {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let Self { color, radius } = self;
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let half = DASH_WIDTH / 2.;
                let (left, top) = (bounds.left() + half, bounds.top() + half);
                let (right, bottom) = (bounds.right() - half, bounds.bottom() - half);
                if right <= left || bottom <= top {
                    return;
                }
                let round = (radius - half)
                    .min((right - left) / 2.)
                    .min((bottom - top) / 2.)
                    .max(Pixels::ZERO);
                let corner = point(round, round);
                let mut path = PathBuilder::stroke(DASH_WIDTH).dash_array(&[DASH, DASH_GAP]);
                path.move_to(point(left + round, top));
                path.line_to(point(right - round, top));
                path.arc_to(corner, Pixels::ZERO, false, true, point(right, top + round));
                path.line_to(point(right, bottom - round));
                path.arc_to(
                    corner,
                    Pixels::ZERO,
                    false,
                    true,
                    point(right - round, bottom),
                );
                path.line_to(point(left + round, bottom));
                path.arc_to(
                    corner,
                    Pixels::ZERO,
                    false,
                    true,
                    point(left, bottom - round),
                );
                path.line_to(point(left, top + round));
                path.arc_to(corner, Pixels::ZERO, false, true, point(left + round, top));
                if let Ok(path) = path.build() {
                    window.paint_path(path, color);
                }
            },
        )
        // a positioned child stands inside its parent's border, so the outline reaches back over
        // the border's width to trace the edge a border would
        .absolute()
        .top(-DASH_WIDTH)
        .right(-DASH_WIDTH)
        .bottom(-DASH_WIDTH)
        .left(-DASH_WIDTH)
    }
}

/// The grid `count` option cards stand in: all across where the page is wide, fewer as it
/// narrows, avoiding a single card on the last line where possible.
pub(super) fn grid(count: u16, window: &Window, cx: &App) -> Div {
    let most = match super::Layout::of(window, cx).room() {
        Room::Tight => 2,
        Room::Snug => 3,
        Room::Roomy => 4,
        Room::Wide | Room::Vast | Room::Grand => count,
    };
    div().grid().grid_cols(balanced(count, most)).gap_3()
}

/// How many of `count` cards stand across when at most `most` fit: as many as fit, less as
/// many as it takes for the last line to hold more than one, down to two across.
fn balanced(count: u16, most: u16) -> u16 {
    let mut across = most.min(count).max(1);
    while across > 2 && count % across == 1 {
        across -= 1;
    }
    across
}

#[cfg(test)]
mod tests {
    use super::balanced;

    #[test]
    fn four_cards_split_evenly_when_only_three_fit() {
        assert_eq!(balanced(4, 3), 2);
        assert_eq!(balanced(4, 4), 4);
    }
}
