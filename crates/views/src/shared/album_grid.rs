use std::collections::HashMap;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, Pixels, Render, RenderOnce, SharedString, StyleRefinement,
    Window, div, px,
};
use music::Album;
use music::ItemId;
use state::Playback;

use crate::shared::cards;
use crate::shared::page::Span;

pub(crate) const CARD_MIN: Pixels = px(130.);
pub(crate) const CARD_MAX: Pixels = px(190.);
/// The least room between two cards in a row. The gap grows past it to spread the room a row
/// of cards leaves.
const CARD_GAP: Pixels = px(16.);

/// How a row of cards fills its width. At rest every length is a whole number of device pixels,
/// since gpui rounds authored lengths to them before layout and a row cut finer would round past
/// its width. While a sidebar slides the lengths keep their fractions, which gpui leaves off the
/// grid for as long as they move.
#[derive(Clone, Copy)]
pub(crate) struct CardLayout {
    pub(crate) columns: usize,
    pub(crate) card: Pixels,
    /// The room between two cards. The first `wide` gaps of a row are one device pixel wider,
    /// so a full row ends on the right edge.
    pub(crate) gap: Pixels,
    wide: usize,
    /// One device pixel, scaled with the row while it stretches.
    pixel: Pixels,
}

impl CardLayout {
    fn new(available: Pixels, scale: f32) -> Self {
        let room = (available.max(CARD_MIN) / px(1.) * scale).floor();
        let least = (CARD_GAP / px(1.) * scale).ceil();
        let narrowest = (CARD_MIN / px(1.) * scale).ceil();
        let widest = (CARD_MAX / px(1.) * scale).floor();

        let columns = ((room + least) / (narrowest + least)).floor().max(1.) as usize;
        let count = columns as f32;
        let card = ((room - least * (count - 1.)) / count).floor().min(widest);
        let (gap, wide) = match columns > 1 {
            true => {
                let slack = room - card * count;
                let gap = (slack / (count - 1.)).floor();
                (gap, (slack - gap * (count - 1.)) as usize)
            }
            false => (0., 0),
        };

        Self {
            columns,
            card: px(card / scale),
            gap: px(gap / scale),
            wide,
            pixel: px(1. / scale),
        }
    }

    /// How cards fill `span` at `scale` device pixels to a pixel: packed for where the span
    /// lands and stretched across where it stands now.
    fn spanning(span: Span, scale: f32) -> Self {
        let landed = Self::new(span.landing(), scale);
        match span.sliding() {
            true => landed.stretched(span.now(), span.landing()),
            false => landed,
        }
    }

    /// This packing, made for `landing`, stretched across `available` while the page slides
    /// towards `landing`. The columns stay and every card and gap, the wider ones included,
    /// scales with the page, keeping its fractions, which gpui glides until the slide lands on
    /// the packing itself.
    fn stretched(self, available: Pixels, landing: Pixels) -> Self {
        let scale = available.max(CARD_MIN) / landing.max(CARD_MIN);
        Self {
            card: self.card * scale,
            gap: self.gap * scale,
            pixel: self.pixel * scale,
            ..self
        }
    }

    /// The room left of the card in `column`, which is nothing for the first one.
    pub(crate) fn lead(&self, column: usize) -> Pixels {
        match column {
            0 => Pixels::ZERO,
            column if column <= self.wide => self.gap + self.pixel,
            _ => self.gap,
        }
    }
}

#[derive(IntoElement)]
pub(crate) struct CardGrid {
    layout: CardLayout,
    cards: Vec<AnyElement>,
}

impl CardGrid {
    pub(crate) fn new(layout: CardLayout) -> Self {
        Self {
            layout,
            cards: Vec::new(),
        }
    }

    /// How cards fill `span` on the window's device pixels. While a sidebar slides, the grid
    /// packs the width it lands on and stretches that across the page, so its columns change
    /// once as the slide starts rather than at every step the page crosses.
    pub(crate) fn layout(span: Span, window: &Window) -> CardLayout {
        CardLayout::spanning(span, window.scale_factor())
    }

    pub(crate) fn children(mut self, cards: impl IntoIterator<Item = AnyElement>) -> Self {
        self.cards.extend(cards);
        self
    }
}

impl RenderOnce for CardGrid {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let layout = self.layout;
        div().flex().w_full().children(
            self.cards
                .into_iter()
                .enumerate()
                .map(move |(column, card)| div().flex_none().ml(layout.lead(column)).child(card)),
        )
    }
}

/// What an album tile shows. The grid that owns the tile sets all of it, so the tile reads
/// no entity while it renders.
#[derive(Clone, PartialEq)]
pub(crate) struct TileLook {
    pub(crate) album: Album,
    pub(crate) playing: bool,
    /// Whether the card carries the local file badge.
    pub(crate) local: bool,
    pub(crate) width: Pixels,
    /// Where the card sits in its list, from 0, and how many the list holds, for screen readers.
    pub(crate) position: usize,
    pub(crate) count: usize,
    /// Whether the keys reached this tile in a grid that holds the focus, see `Card::caret`.
    pub(crate) caret: bool,
}

/// An album card drawn as a view of its own through `cached`, so its hover fade, its press and
/// its cover landing redraw it alone while the cards around it replay, and a scroll moves the
/// cards it drew before instead of drawing them again. It renders from the look its grid gave
/// it and reads no other entity, `Playback` least of all.
pub(crate) struct AlbumTile {
    /// What the card's element id starts with, the album id following it.
    prefix: &'static str,
    look: TileLook,
    /// Handed to the card's play, warm and menu handlers, and never read while rendering.
    playback: Entity<Playback>,
}

impl AlbumTile {
    /// Shows `look` from the next render, answering whether it differs from what the tile
    /// showed. The grid sets it while it draws, when a notify would only land a frame late, so
    /// the grid draws a changed tile without its cache instead.
    fn show(&mut self, look: TileLook) -> bool {
        if self.look == look {
            return false;
        }
        self.look = look;
        true
    }
}

impl Render for AlbumTile {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = &self.look;
        let id = SharedString::from(format!("{}-{}", self.prefix, look.album.id));

        cards::told_album_card(id, &look.album, look.playing, &self.playback, cx)
            .aria_position_in_set(look.position + 1)
            .aria_size_of_set(look.count)
            .caret(look.caret)
            .tile(look.width)
            .flat()
            .map(|card| cards::marked_local(card, look.local))
    }
}

/// The album tiles of one grid by album id, kept for as long as the grid draws them. A tile
/// the grid left out since the last `sweep` is dropped by the next one.
pub(crate) struct AlbumTiles {
    prefix: &'static str,
    tiles: HashMap<ItemId, Kept>,
    /// Counts the sweeps, so a tile knows whether the grid drew it since the last one.
    turn: u64,
}

/// A tile and the sweep turn the grid last drew it on.
struct Kept {
    tile: Entity<AlbumTile>,
    turn: u64,
}

impl AlbumTiles {
    pub(crate) fn new(prefix: &'static str) -> Self {
        Self {
            prefix,
            tiles: HashMap::new(),
            turn: 0,
        }
    }

    /// Drops the tiles the grid did not draw since the last sweep, which are the ones that
    /// left the rows on screen and the row prefetched past them. The owner sweeps each time it
    /// renders, before its grid draws again.
    pub(crate) fn sweep(&mut self) {
        let turn = self.turn;
        self.tiles.retain(|_, kept| kept.turn == turn);
        self.turn += 1;
    }

    /// A row of cards showing `looks` laid out by `layout`, each one `height` tall, from the
    /// tiles kept for those albums or new ones for the albums without.
    pub(crate) fn row(
        &mut self,
        layout: CardLayout,
        height: Pixels,
        looks: Vec<TileLook>,
        playback: &Entity<Playback>,
        cx: &mut App,
    ) -> AlbumGrid {
        let prefix = self.prefix;
        let turn = self.turn;
        let tiles = looks
            .into_iter()
            .map(|look| {
                // the keyboard's tile claims the focus a screen reader reports as it draws, which
                // a tile replayed from its cache would not do
                let caret = look.caret;
                let made = |look: TileLook, cx: &mut App| {
                    cx.new(|_| AlbumTile {
                        prefix,
                        look,
                        playback: playback.clone(),
                    })
                };
                let (tile, changed) = match self.tiles.get_mut(&look.album.id) {
                    // An album listed twice gets a tile of its own each time, since one view
                    // cannot be drawn in two places.
                    Some(kept) if kept.turn == turn => (made(look, cx), false),
                    Some(kept) => {
                        kept.turn = turn;
                        let changed = kept.tile.update(cx, |tile, _| tile.show(look));
                        (kept.tile.clone(), changed)
                    }
                    None => {
                        let id = look.album.id.clone();
                        let tile = made(look, cx);
                        self.tiles.insert(
                            id,
                            Kept {
                                tile: tile.clone(),
                                turn,
                            },
                        );
                        (tile, false)
                    }
                };
                (tile, changed || caret)
            })
            .collect();

        AlbumGrid {
            layout,
            height,
            tiles,
        }
    }
}

/// One row of album tiles, each drawn through its view's cache unless it just changed. A tile
/// that only moved, as a scroll moves them, replays moved.
#[derive(IntoElement)]
pub(crate) struct AlbumGrid {
    layout: CardLayout,
    height: Pixels,
    /// The tiles in order, each with whether its look changed this frame.
    tiles: Vec<(Entity<AlbumTile>, bool)>,
}

impl RenderOnce for AlbumGrid {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let Self {
            layout,
            height,
            tiles,
        } = self;
        // A cached view is laid out without rendering, which would load no covers for a row
        // that is only prefetched, and would replay a changed tile's last frame.
        let plain = ui::prefetching();
        let cards = tiles
            .into_iter()
            .enumerate()
            .map(|(column, (tile, changed))| match plain || changed {
                true => div()
                    .flex_none()
                    .ml(layout.lead(column))
                    .w(layout.card)
                    .h(height)
                    .child(tile)
                    .into_any_element(),
                false => tile
                    .cached(
                        StyleRefinement::default()
                            .flex_none()
                            .ml(layout.lead(column))
                            .w(layout.card)
                            .h(height),
                    )
                    .movable()
                    .into_any_element(),
            });

        div().flex().w_full().children(cards)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCALES: [f32; 4] = [1., 1.25, 1.5, 2.];

    /// Every layout from 160 to 2400 pixels wide, in tenths of a pixel, at each scale.
    fn layouts() -> impl Iterator<Item = (Pixels, f32, CardLayout)> {
        SCALES.into_iter().flat_map(|scale| {
            (1600..24000).step_by(7).map(move |tenths| {
                let available = px(tenths as f32 / 10.);
                (available, scale, CardLayout::new(available, scale))
            })
        })
    }

    /// `length` in device pixels, rounded the way gpui rounds an authored length.
    fn device(length: Pixels, scale: f32) -> f32 {
        let scaled = length / px(1.) * scale;
        match scaled - scaled.floor() > 0.5 {
            true => scaled.ceil(),
            false => scaled.floor(),
        }
    }

    #[test]
    fn a_card_stays_within_its_bounds() {
        for (available, scale, layout) in layouts() {
            assert!(
                layout.card <= CARD_MAX,
                "{available:?} at {scale} yielded {:?}",
                layout.card
            );
            assert!(
                layout.card >= CARD_MIN,
                "{available:?} at {scale} yielded {:?}",
                layout.card
            );
        }
    }

    #[test]
    fn a_full_row_ends_on_the_right_edge_once_rounded() {
        for (available, scale, layout) in layouts() {
            let used: f32 = (0..layout.columns)
                .map(|column| device(layout.lead(column), scale) + device(layout.card, scale))
                .sum();
            let room = (available / px(1.) * scale).floor();
            match layout.columns > 1 {
                true => assert_eq!(used, room, "{available:?} at {scale} packed {used}"),
                false => assert!(used <= room, "{available:?} at {scale} packed {used}"),
            }
        }
    }

    #[test]
    fn cards_never_touch() {
        for (available, scale, layout) in layouts() {
            if layout.columns > 1 {
                assert!(
                    layout.gap >= CARD_GAP,
                    "{available:?} at {scale} yielded {:?}",
                    layout.gap
                );
            }
        }
    }

    #[test]
    fn slack_goes_to_the_gaps_once_the_cards_are_capped() {
        let layout = CardLayout::new(CARD_MAX * 2. + CARD_GAP * 2., 1.);

        assert_eq!(layout.card, CARD_MAX);
        assert!(layout.gap > CARD_GAP);
    }

    #[test]
    fn a_single_column_has_no_gap() {
        let layout = CardLayout::new(CARD_MIN, 1.);
        assert_eq!(layout.gap, Pixels::ZERO);
    }

    /// Where each card of a row starts.
    fn starts(layout: CardLayout) -> Vec<Pixels> {
        let mut at = Pixels::ZERO;
        (0..layout.columns)
            .map(|column| {
                at += layout.lead(column);
                let start = at;
                at += layout.card;
                start
            })
            .collect()
    }

    #[test]
    fn a_stretched_row_keeps_its_columns_and_stays_within_the_page() {
        for (landing, scale, landed) in layouts() {
            for available in [landing * 0.7, landing * 1.3] {
                let stretched = landed.stretched(available, landing);
                let end = starts(stretched).last().copied().unwrap_or_default() + stretched.card;
                assert_eq!(stretched.columns, landed.columns);
                assert!(stretched.gap >= Pixels::ZERO, "{landing:?} at {scale}");
                assert!(
                    end <= available.max(CARD_MIN) + px(0.01),
                    "{landing:?} at {scale} stretched to {available:?} ends at {end:?}"
                );
            }
        }
    }

    #[test]
    fn a_stretched_row_lands_on_its_packing_without_a_jump() {
        // Six cards across 1000 pixels leave two of the five gaps a pixel wider, so the third
        // card starts at 340 rather than where evenly spread gaps would put it.
        let landed = CardLayout::new(px(1000.), 1.);
        assert_eq!(starts(landed)[2], px(340.));
        let near = landed.stretched(px(999.99), px(1000.));
        assert!((starts(near)[2] - px(340.)).abs() < px(0.01));

        for (landing, scale, landed) in layouts() {
            let near = landed.stretched(landing * 1.0001, landing);
            for (glided, packed) in starts(near).into_iter().zip(starts(landed)) {
                assert!(
                    (glided - packed).abs() < px(0.5),
                    "{landing:?} at {scale} glides to {glided:?} and lands at {packed:?}"
                );
            }
        }
    }

    #[test]
    fn a_slide_packs_once_for_the_floored_width_it_lands_on() {
        // A right sidebar closes over a 740px window with the left one shut. The framed grid
        // starts at the content floor and lands 50px inside the window, and keeps the columns
        // of that landing on every frame between.
        let floor = ui::MIN_CONTENT;
        let landing = px(690.);
        let packed = CardLayout::new(landing, 1.).columns;
        for step in 0..=20 {
            let now = floor + (landing - floor) * (step as f32 / 20.);
            let layout = CardLayout::spanning(Span::between(now, landing), 1.);
            assert_eq!(layout.columns, packed, "{now:?}");
        }
    }
}
