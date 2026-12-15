//! Where settings put things inside their dialog. The dialog stands centred over the window,
//! with the search and the categories in a sidebar flush beside the pages, or the search across
//! the top and a rail of category icons where that sidebar would crowd the pages. The search,
//! each page's title and the close button share one line along the top. One content column
//! centred under the title scrolls on its own. The dialog, the pages and the equalizer all work
//! the places out here from the same numbers.

use gpui::prelude::*;
use gpui::{AnyElement, App, Div, Entity, Pixels, SharedString, Size, Window, div, px, size};
use router::{Destination, SettingsPage};
use ui::{ActiveTheme as _, Button, Label, Metrics, Room, Scrollbar, Scroller};

use crate::chrome::Chrome;

/// How wide the content column grows at most.
const COLUMN: Pixels = px(760.);
/// How far the rows dissolve as they scroll under the title row, which is also how far below it
/// a revealed setting stops.
const FADE_TAIL: Pixels = px(16.);
/// How wide the dialog grows at most, in covers.
const DIALOG_WIDTH: f32 = 8.9;
/// How tall the dialog grows at most, in covers.
const DIALOG_HEIGHT: f32 = 5.7;
/// How wide the dialog's own border is, which its inside stands within.
const FRAME_EDGE: Pixels = px(1.);
/// How wide the line is that parts the categories from the pages, the pane's one-pixel border.
const EDGE: Pixels = px(1.);
/// How wide the sidebar of categories stands beside the pages, in list rows.
const NAV_COLUMN: f32 = 4.6;
/// The narrowest named sidebar before switching to the icon rail, in list rows.
const NAV_MINIMUM: f32 = 3.75;

/// How the dialog shows its categories.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Nav {
    /// A sidebar beside the pages, with the search above the categories' names.
    Column,
    /// The search across the top and a rail of category icons, named by tooltips, for a dialog
    /// whose sidebar would leave the pages less than a roomy column.
    Rail,
}

/// The places of the settings parts in their dialog.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Layout {
    /// The dialog's own size, which stops short of the window's edges on a small window.
    pub(crate) dialog: Size<Pixels>,
    /// How the dialog shows its categories.
    pub(crate) nav: Nav,
    /// How wide the categories stand beside the pages, up to the line that parts them.
    pub(crate) side: Pixels,
    /// How far the search, the categories, the title line and the close button keep from the
    /// dialog's edges.
    pub(crate) gutter: Pixels,
    /// How far the content column and the title keep from the pane's sides.
    pub(crate) margin: Pixels,
    /// How wide the content column is.
    pub(crate) width: Pixels,
}

impl Layout {
    /// Keeps the larger settings dialog clear of the window edges.
    pub(crate) fn window_inset(metrics: &Metrics) -> Pixels {
        metrics.pad * 1.75
    }

    /// The places for the dialog over the window as it is now.
    pub(crate) fn of(window: &Window, cx: &App) -> Self {
        let viewport = size(Chrome::window_width(window), window.viewport_size().height);
        Self::fit(viewport, &cx.theme().metrics)
    }

    /// The places for the dialog over a window of `viewport`. The dialog keeps the window's
    /// inset all round and the title bar clear above it, as every dialog does, and grows no
    /// larger than `DIALOG_WIDTH` by `DIALOG_HEIGHT` covers. The categories take a sidebar while
    /// the pages beside it keep a roomy column, and a rail of icons otherwise. The content
    /// column is as wide as the pane leaves after its margins, up to `COLUMN`.
    pub(crate) fn fit(viewport: Size<Pixels>, metrics: &Metrics) -> Self {
        let inset = Self::window_inset(metrics);
        let width = (viewport.width - inset * 2.)
            .min(metrics.cover * DIALOG_WIDTH)
            .max(Pixels::ZERO);
        // Leave an extra pad above and below the dialog, clear of the title bar.
        let height = (viewport.height - metrics.title_bar - (inset + metrics.pad) * 2.)
            .min(metrics.cover * DIALOG_HEIGHT)
            .max(Pixels::ZERO);
        let dialog = size(width, height);
        let available = width - FRAME_EDGE * 2. - EDGE - metrics.inset * 2. - Room::Roomy.least();
        if available >= metrics.list_row * NAV_MINIMUM {
            return Self::with(
                dialog,
                Nav::Column,
                available.min(metrics.list_row * NAV_COLUMN),
                metrics,
            );
        }
        Self::with(
            dialog,
            Nav::Rail,
            metrics.control + metrics.pad * 2.,
            metrics,
        )
    }

    /// The places once the categories take `side` of the dialog's inside.
    fn with(dialog: Size<Pixels>, nav: Nav, side: Pixels, metrics: &Metrics) -> Self {
        let inside = (dialog.width - FRAME_EDGE * 2.).max(Pixels::ZERO);
        let pane = (inside - side - EDGE).max(Pixels::ZERO);
        let margin = match Room::of(pane) {
            Room::Tight | Room::Snug => metrics.pad * 2.,
            Room::Roomy | Room::Wide | Room::Vast | Room::Grand => metrics.inset,
        };

        Self {
            dialog,
            nav,
            side,
            gutter: metrics.pad * super::GUTTER,
            margin,
            width: (pane - margin * 2.).clamp(Pixels::ZERO, COLUMN),
        }
    }

    /// The ladder step of the content column, which the pages lay their rows and cards out by.
    pub(crate) fn room(&self) -> Room {
        Room::of(self.width)
    }

    /// How far below the top of the scrolling page content stands clear of the fade, which is
    /// where a revealed setting or section is put.
    pub(crate) fn clear(&self) -> Pixels {
        FADE_TAIL
    }
}

/// The top of a page on the line it shares with the search and the close button: the way back
/// to the tab a drill-in opened from, as an icon named by that tab, and the title, which is
/// `named` when given and otherwise the tab's name or the drill-in's own.
fn title(destination: &Destination, named: Option<SharedString>, cx: &App) -> Div {
    let theme = cx.theme();
    let (parent, key) = match destination {
        Destination::Equalizer => (Some(SettingsPage::Sound), "settings-equalizer"),
        Destination::Settings(page) => match page.parent() {
            Some(parent) => (Some(parent), page.key()),
            None => (None, page.tab().key()),
        },
        _ => (None, "nav-settings"),
    };
    let label = named.unwrap_or_else(|| i18n::lookup(key, None));

    div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap_1()
        .h(theme.metrics.field)
        .children(parent.map(|parent| {
            Button::new("settings-back")
                .ghost()
                .small()
                .icon("icons/chevron-left.svg")
                .tooltip(parent.tab().key())
                .tint(theme.muted_foreground)
                .ml(-theme.metrics.pad * 0.75)
                .on_click(move |_, _, cx| router::up(Destination::Settings(parent), cx))
        }))
        .child(
            Label::new(label)
                .title()
                .flex_1()
                .min_w_0()
                .truncate()
                .heading("settings-title", 1),
        )
}

/// The title of one section of a tab, a step under the page's title and over the section's
/// group names, with `trailing` at its end, as the switch that turns the section's feature on.
pub(crate) fn section_title(page: SettingsPage, trailing: Option<AnyElement>, cx: &App) -> Div {
    let theme = cx.theme();
    let label = i18n::lookup(page.key(), None);
    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .min_h(theme.metrics.control)
        .child(
            Label::new(label)
                .text_size(theme.text(ui::Text::Large))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .flex_1()
                .min_w_0()
                .heading(
                    SharedString::from(format!("settings-section-{}", page.id())),
                    2,
                ),
        )
        .children(trailing.map(|trailing| div().flex_none().child(trailing)))
}

/// A settings page laid out in its pane of the dialog: the title on the line the search and the
/// close button share, and the children in a column centred under it, scrolling on their own
/// and dissolving as they pass under the title. The title is the tab's name unless `named` gives
/// another.
#[derive(IntoElement)]
pub(crate) struct SettingsFrame {
    id: &'static str,
    scrollbar: Entity<Scrollbar>,
    destination: Destination,
    named: Option<SharedString>,
    children: Vec<AnyElement>,
}

impl SettingsFrame {
    pub(crate) fn new(
        id: &'static str,
        scrollbar: &Entity<Scrollbar>,
        destination: Destination,
    ) -> Self {
        Self {
            id,
            scrollbar: scrollbar.clone(),
            destination,
            named: None,
            children: Vec::new(),
        }
    }

    /// Titles the page `named` in place of its own name, as while a search shows its results.
    pub(crate) fn named(mut self, named: SharedString) -> Self {
        self.named = Some(named);
        self
    }
}

impl ParentElement for SettingsFrame {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for SettingsFrame {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let layout = Layout::of(window, cx);
        let theme = *cx.theme();
        // the title keeps clear of the dialog's close button at the far end of its line
        let header = div()
            .flex_none()
            .flex()
            .justify_center()
            .px(layout.margin)
            .pt(layout.gutter)
            .pb(theme.metrics.pad)
            .child(
                div()
                    .w(layout.width)
                    .pr(theme.metrics.control_small)
                    .child(title(&self.destination, self.named, cx)),
            );

        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div().relative().flex_1().min_h_0().child(
                    Scroller::new(self.id, &self.scrollbar)
                        .fade_scrolled(layout.clear())
                        .fade_remaining(layout.clear())
                        .flex()
                        .flex_col()
                        .items_center()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_none()
                                .w(layout.width)
                                .pt(theme.metrics.pad)
                                .pb(layout.margin)
                                .children(self.children),
                        ),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Pixels, Size, px, size};
    use ui::{Metrics, Room, RowSize};

    use super::{COLUMN, EDGE, FRAME_EDGE, Layout, Nav};

    // Match the first and minimum window sizes in the desktop shell.
    const FIRST: Size<Pixels> = size(px(920.), px(640.));
    const MINIMUM: Size<Pixels> = size(px(480.), px(400.));
    const LARGE_TEXT: Pixels = px(20.);
    const TOLERANCE: Pixels = px(0.01);

    /// Whether the categories, the line beside them, the margins and the column fit inside the
    /// dialog's border.
    fn fits(layout: &Layout) -> bool {
        let used = FRAME_EDGE * 2. + layout.side + EDGE + layout.margin * 2. + layout.width;
        used <= layout.dialog.width + TOLERANCE
    }

    #[test]
    fn the_first_window_keeps_named_categories_beside_a_roomy_column() {
        let metrics = Metrics::default();
        let layout = Layout::fit(FIRST, &metrics);
        assert_eq!(layout.nav, Nav::Column);
        let search = layout.side - layout.gutter * 2.;
        assert!(search >= metrics.list_row * 3.75);
        assert!(layout.dialog.height > FIRST.height - metrics.title_bar - metrics.inset * 2.);
        assert!(layout.room().fits(Room::Roomy), "{layout:?}");
        assert!(fits(&layout), "{layout:?}");
    }

    #[test]
    fn the_smallest_window_falls_back_to_the_rail() {
        let layout = Layout::fit(MINIMUM, &Metrics::default());
        assert_eq!(layout.nav, Nav::Rail);
        assert!(layout.width > Pixels::ZERO && layout.dialog.height > Pixels::ZERO);
        assert!(fits(&layout), "{layout:?}");
    }

    #[test]
    fn larger_text_takes_the_rail_rather_than_crowd_the_column() {
        let metrics = Metrics::new(LARGE_TEXT, RowSize::default());
        let layout = Layout::fit(FIRST, &metrics);
        assert_eq!(layout.nav, Nav::Rail);
        assert!(layout.room().fits(Room::Roomy), "{layout:?}");
        assert!(fits(&layout), "{layout:?}");
    }

    #[test]
    fn a_sidebar_never_leaves_less_than_a_roomy_column() {
        for text in [12., 15., 18., 22.] {
            let metrics = Metrics::new(px(text), RowSize::default());
            for width in (480..=2560).step_by(8) {
                let layout = Layout::fit(size(px(width as f32), FIRST.height), &metrics);
                assert!(fits(&layout), "{text} {width}: {layout:?}");
                assert!(layout.width <= COLUMN);
                if layout.nav == Nav::Column {
                    assert!(
                        layout.room().fits(Room::Roomy),
                        "{text} {width}: {layout:?}"
                    );
                }
            }
        }
    }
}
