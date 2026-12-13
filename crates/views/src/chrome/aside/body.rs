//! Layout and content for a lyrics sheet.
use super::sheet::Touch;
use gpui::{Pixels, SharedString};
use std::time::Duration;

/// How the scroller of a sheet is set up around its rows.
pub(super) struct ScrollerLook {
    /// Whether the sheet holds synced lines, which it scrolls itself.
    pub(super) synced: bool,
    /// Whether the sheet has anything on show, which lines its rows up at the start.
    pub(super) shown: bool,
    /// The room above the first row and below the last.
    pub(super) over: Pixels,
    pub(super) under: Pixels,
    /// The row the scroller holds in place as the rows reflow, if any.
    pub(super) kept: Option<usize>,
    /// Whether the scroller holds its place at all as the rows reflow.
    pub(super) hold: bool,
    /// Whether the rows were wrapped again this frame.
    pub(super) rewrapped: bool,
    pub(super) bottom_inset: Pixels,
    pub(super) bar_clearance: Pixels,
    pub(super) gap: Pixels,
    pub(super) padding: Pixels,
    /// The verse size, which the faded edges and the resolve are measured by.
    pub(super) verse: Pixels,
    /// The take of the answer the sheet is coming in on, while it does.
    pub(super) resolving: Option<u64>,
}

/// The melody break before the line `index`, standing at `row` of the sheet.
pub(super) struct BreakItem {
    pub(super) index: usize,
    pub(super) row: usize,
    /// Where the break starts in the song, which a click on it seeks to.
    pub(super) at: Duration,
    /// How far the break has played, from 0 to 1.
    pub(super) progress: f32,
    /// Whether the line after it has started.
    pub(super) past: bool,
    pub(super) touch: Touch,
    /// Whether the break is the one playing.
    pub(super) breaking: bool,
    pub(super) softness: f32,
    pub(super) translation: Pixels,
}

/// The credit under the lines of a sheet.
pub(super) struct CreditItem {
    pub(super) from: SharedString,
    pub(super) link: Option<&'static str>,
    pub(super) by: Option<SharedString>,
    pub(super) translation: Pixels,
}
