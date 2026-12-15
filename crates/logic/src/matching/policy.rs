//! Every band, weight and limit the matcher can be tuned by, in one place.

use std::time::Duration;

/// The tunable bands and limits of the matcher. The rules that never move, such as which
/// evidence vetoes a candidate, live in the decision itself.
///
/// [`Policy::default`] started conservative, so a doubtful match ends up ambiguous rather than
/// confident, and no value comes from another project. The gap and the video tier were then set
/// by the matching benchmark in `tests/replay.rs`, as the strategy with no incorrect automatic
/// match and the fewest reviews. Any change to them bumps [`super::MATCHER`].
#[derive(Clone, Debug, PartialEq)]
pub struct Policy {
    /// The largest edit distance between two core title keys that still reads as near, as a
    /// share of the longer key's length.
    pub near: f32,
    /// The shortest core title key, in characters, that may be near another rather than equal.
    pub near_shortest: usize,
    /// Lengths within this of each other are tight.
    pub tight: Duration,
    /// Lengths within this of each other are close.
    pub close: Duration,
    /// Lengths within this of each other are loose, and any further apart are far, which vetoes.
    pub loose: Duration,
    /// How far apart two lengths may be for an equal ISRC to count.
    pub isrc_length: Duration,
    /// How far ahead of every candidate of a different recording the best must score to be
    /// confident.
    pub gap: f32,
    /// The most catalog requests one recording may make.
    pub budget: u32,
    /// The most catalog requests one recording may make when the catalog also searches
    /// SoundCloud.
    pub budget_with_soundcloud: u32,
    /// How many albums of an album search have their track lists read.
    pub album_hits: usize,
    /// Whether the ladder searches videos when no song was found. Off by default: a video is
    /// never confident, and on the benchmark its proposals were seldom right.
    pub videos: bool,
    pub weights: Weights,
}

/// What each kind of evidence adds to a candidate's internal score, which only ranks candidates
/// and measures the gap. A negative weight counts against.
#[derive(Clone, Debug, PartialEq)]
pub struct Weights {
    pub title_equal: f32,
    pub title_near: f32,
    pub artist_equal: f32,
    pub artist_romanised: f32,
    pub featured_agree: f32,
    pub featured_conflict: f32,
    pub length_tight: f32,
    pub length_close: f32,
    pub length_loose: f32,
    pub album_equal: f32,
    /// A candidate that is explicit or clean as the source prefers.
    pub explicit_preferred: f32,
    /// A clean candidate for an explicit source.
    pub clean_for_explicit: f32,
    pub song: f32,
    pub official_video: f32,
    pub fan_video: f32,
    pub soundcloud: f32,
    pub isrc_equal: f32,
    pub isrc_differ: f32,
    pub year_agree: f32,
    /// A candidate on a compilation rather than an artist's own release.
    pub compilation: f32,
    /// A candidate whose title says something about the recording the source's does not, or
    /// the other way round, in words the matcher cannot read.
    pub qualifier_differ: f32,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            near: 0.1,
            near_shortest: 8,
            tight: Duration::from_secs(2),
            close: Duration::from_secs(5),
            loose: Duration::from_secs(10),
            isrc_length: Duration::from_secs(3),
            gap: 1.5,
            budget: 6,
            budget_with_soundcloud: 8,
            album_hits: 2,
            videos: false,
            weights: Weights::default(),
        }
    }
}

impl Default for Weights {
    fn default() -> Self {
        Self {
            title_equal: 4.0,
            title_near: 2.0,
            artist_equal: 4.0,
            artist_romanised: 2.0,
            featured_agree: 1.0,
            featured_conflict: -2.0,
            length_tight: 3.0,
            length_close: 1.5,
            length_loose: 0.0,
            album_equal: 2.0,
            explicit_preferred: 1.0,
            clean_for_explicit: -2.0,
            song: 1.0,
            official_video: 0.0,
            fan_video: -1.0,
            soundcloud: 0.0,
            isrc_equal: 3.0,
            isrc_differ: -2.0,
            year_agree: 0.5,
            compilation: -0.5,
            qualifier_differ: -2.0,
        }
    }
}
