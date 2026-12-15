use gpui::{Pixels, px};

pub const ALWAYS: Pixels = Pixels::ZERO;
pub const SNUG: Pixels = px(420.);
pub const ROOMY: Pixels = px(620.);
pub const WIDE: Pixels = px(740.);
pub const VAST: Pixels = px(1180.);
pub const GRAND: Pixels = px(1440.);

pub const MIN_CONTENT: Pixels = px(200.);

/// How far a width has to move before a [`Steady`] follows it.
const STEADY: Pixels = px(0.5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Room {
    Tight,
    Snug,
    Roomy,
    Wide,
    Vast,
    Grand,
}

/// A width that follows the page but ignores moves under half a pixel, so layout measured from
/// it holds still while the window's float maths jitters from frame to frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Steady {
    width: Pixels,
    /// Whether the width was gliding on the last frame.
    gliding: bool,
}

impl Room {
    pub fn of(width: Pixels) -> Self {
        match width {
            width if width >= GRAND => Self::Grand,
            width if width >= VAST => Self::Vast,
            width if width >= WIDE => Self::Wide,
            width if width >= ROOMY => Self::Roomy,
            width if width >= SNUG => Self::Snug,
            _ => Self::Tight,
        }
    }

    pub fn fits(self, step: Room) -> bool {
        self >= step
    }

    /// The narrowest width that counts as this step, for an element that has to be as wide as a
    /// window of this room.
    pub fn least(self) -> Pixels {
        match self {
            Self::Tight => ALWAYS,
            Self::Snug => SNUG,
            Self::Roomy => ROOMY,
            Self::Wide => WIDE,
            Self::Vast => VAST,
            Self::Grand => GRAND,
        }
    }
}

impl Steady {
    pub fn new(width: Pixels) -> Self {
        Self {
            width,
            gliding: false,
        }
    }

    /// Follows `width` when it moved by half a pixel or more, and says whether it did.
    pub fn follow(&mut self, width: Pixels) -> bool {
        self.gliding = false;
        let moved = (width - self.width).abs() >= STEADY;
        if moved {
            self.width = width;
        }
        moved
    }

    /// Follows `width` exactly while `gliding` and on the first frame after, so a width a
    /// sidebar slides comes to rest exactly where the slide lands; otherwise as
    /// [`follow`](Self::follow). Says whether the width moved.
    pub fn glide(&mut self, width: Pixels, gliding: bool) -> bool {
        if !gliding && !self.gliding {
            return self.follow(width);
        }
        self.gliding = gliding;
        let moved = width != self.width;
        self.width = width;
        moved
    }

    pub fn get(self) -> Pixels {
        self.width
    }
}

#[cfg(test)]
mod tests {
    use gpui::px;

    use super::Steady;

    #[test]
    fn a_steady_width_ignores_jitter_at_rest() {
        let mut steady = Steady::new(px(800.));
        assert!(!steady.follow(px(800.3)));
        assert!(!steady.glide(px(799.8), false));
        assert_eq!(steady.get(), px(800.));
        assert!(steady.glide(px(801.), false));
        assert_eq!(steady.get(), px(801.));
    }

    #[test]
    fn a_gliding_width_lands_exactly_where_the_slide_ends() {
        let mut steady = Steady::new(px(800.));
        for width in [810., 810.2, 810.35] {
            steady.glide(px(width), true);
            assert_eq!(steady.get(), px(width));
        }
        // The frame the slide lands on is the first at rest, and still taken exactly.
        assert!(steady.glide(px(810.4), false));
        assert_eq!(steady.get(), px(810.4));
        assert!(!steady.glide(px(810.6), false));
        assert_eq!(steady.get(), px(810.4));
    }
}
