//! The named observations made about one candidate for one source recording. Only evidence
//! present on both sides counts: a missing album or length neither helps nor hurts.

use std::time::Duration;

use music::import::{Explicit, SourceRecording};

use super::artists::{self, Agreement};
use super::catalog::{Candidate, Upload};
use super::form::Form;
use super::normalise::numbers;
use super::policy::Policy;
use super::script;

/// How the core titles compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TitleMatch {
    Equal,
    /// A small edit apart for their length, with the same numbers.
    Near,
    Different,
}

/// How the recording-changing versions compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VersionMatch {
    Equal,
    /// The same kinds named in different words on different albums, such as two remixes by
    /// different people or two live recordings.
    SameKind,
    Differ,
}

/// How the main artists compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArtistMatch {
    Equal,
    /// Equal only once both are romanised.
    Romanised,
    Differ,
    /// The source names no artist, or the candidate none.
    Unknown,
}

/// How the guests compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Featured {
    /// Both credit a guest in common, or neither credits any.
    Agree,
    /// Only one side credits guests.
    OneSided,
    /// Both credit guests and none is in common.
    Conflict,
}

/// How far apart the lengths are, in the bands of [`Policy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Length {
    Tight,
    Close,
    Loose,
    Far,
    Unknown,
}

/// How the albums compare, with editions such as Deluxe folded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlbumMatch {
    Equal,
    Differ,
    Unknown,
}

/// How the explicit flags compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplicitMatch {
    Same,
    /// The source is explicit and the candidate clean.
    CleanForExplicit,
    /// The source is clean and the candidate explicit.
    ExplicitForClean,
    /// Either side does not say.
    Unknown,
}

/// How the ISRCs compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsrcMatch {
    /// Equal, with the title near and the lengths within [`Policy::isrc_length`].
    Equal,
    /// Equal, but the title or the length disagrees, so the code proves nothing.
    Unchecked,
    Differ,
    Unknown,
}

/// How the release years compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum YearMatch {
    /// The same year or one apart.
    Agree,
    Differ,
    Unknown,
}

/// Everything observed about one candidate for one source recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Evidence {
    pub title: TitleMatch,
    /// Whether the titles compare only once romanised.
    pub title_romanised: bool,
    pub versions: VersionMatch,
    pub primary: ArtistMatch,
    pub featured: Featured,
    pub length: Length,
    /// The two lengths, when both are known.
    pub lengths: Option<(Duration, Duration)>,
    pub album: AlbumMatch,
    pub explicit: ExplicitMatch,
    /// Whether the candidate is as explicit as the source prefers: explicit for an explicit
    /// source or one that does not say, clean for a clean source.
    pub explicit_preferred: bool,
    pub upload: Upload,
    pub isrc: IsrcMatch,
    pub year: YearMatch,
    /// Whether the candidate is an imitation the source is not.
    pub imitation: bool,
    /// Whether the candidate's album is a compilation.
    pub compilation: bool,
}

/// What is observed about `candidate` as a match for `source`.
pub fn observe(source: &SourceRecording, candidate: &Candidate, policy: &Policy) -> Evidence {
    let source = Form::source(source);
    let found = Form::candidate(candidate, &source);
    gather(&source, &found, candidate.upload, policy)
}

/// What is observed about the candidate read as `found` for the source read as `source`.
pub(crate) fn gather(source: &Form, found: &Form, upload: Upload, policy: &Policy) -> Evidence {
    let (title, title_romanised) = titles(source, found, policy);
    let album = match (&source.album, &found.album) {
        (Some(one), Some(other)) if one == other => AlbumMatch::Equal,
        (Some(_), Some(_)) => AlbumMatch::Differ,
        _ => AlbumMatch::Unknown,
    };
    let lengths = source.duration.zip(found.duration);
    let length = match lengths {
        None => Length::Unknown,
        Some((one, other)) => {
            let apart = one.abs_diff(other);
            match apart {
                _ if apart <= policy.tight => Length::Tight,
                _ if apart <= policy.close => Length::Close,
                _ if apart <= policy.loose => Length::Loose,
                _ => Length::Far,
            }
        }
    };
    let primary = match source.artists.is_empty() || found.artists.is_empty() {
        true => ArtistMatch::Unknown,
        false => match artists::agree(&source.artists, &found.artists) {
            Agreement::Native => ArtistMatch::Equal,
            Agreement::Romanised => ArtistMatch::Romanised,
            Agreement::None => ArtistMatch::Differ,
        },
    };
    let isrc = match (&source.isrc, &found.isrc) {
        (Some(one), Some(other)) if one == other => {
            let near = matches!(title, TitleMatch::Equal | TitleMatch::Near);
            let short =
                lengths.is_some_and(|(one, other)| one.abs_diff(other) <= policy.isrc_length);
            match near && short {
                true => IsrcMatch::Equal,
                false => IsrcMatch::Unchecked,
            }
        }
        (Some(_), Some(_)) => IsrcMatch::Differ,
        _ => IsrcMatch::Unknown,
    };
    let year = match (source.year, found.year) {
        (Some(one), Some(other)) if one.abs_diff(other) <= 1 => YearMatch::Agree,
        (Some(_), Some(_)) => YearMatch::Differ,
        _ => YearMatch::Unknown,
    };
    Evidence {
        title,
        title_romanised,
        versions: versions(source, found, album),
        primary,
        featured: featured(source, found),
        length,
        lengths,
        album,
        explicit: explicit(source.explicit, found.explicit),
        explicit_preferred: match source.explicit {
            Explicit::No => found.explicit == Explicit::No,
            Explicit::Yes | Explicit::Unknown => found.explicit == Explicit::Yes,
        },
        upload,
        isrc,
        year,
        imitation: found.imitates && !source.imitates,
        compilation: found.compilation,
    }
}

/// How the core titles compare, and whether only once romanised.
fn titles(source: &Form, found: &Form, policy: &Policy) -> (TitleMatch, bool) {
    let native = compare(&source.title.core, &found.title.core, policy);
    if native != TitleMatch::Different || !script::crosses(&source.title.text, &found.title.text) {
        return (native, false);
    }
    let one = super::normalise::core_key(&script::latin(&source.title.text));
    let other = super::normalise::core_key(&script::latin(&found.title.text));
    let romanised = compare(&one, &other, policy);
    (romanised, romanised != TitleMatch::Different)
}

/// How two core title keys compare.
fn compare(one: &str, other: &str, policy: &Policy) -> TitleMatch {
    if one.is_empty() || other.is_empty() {
        return TitleMatch::Different;
    }
    if one == other || one.replace(' ', "") == other.replace(' ', "") {
        return TitleMatch::Equal;
    }
    let longer = one.chars().count().max(other.chars().count());
    if longer < policy.near_shortest || numbers(one) != numbers(other) {
        return TitleMatch::Different;
    }
    let allowed = ((longer as f32) * policy.near).floor().max(1.0) as usize;
    match edits(one, other) <= allowed {
        true => TitleMatch::Near,
        false => TitleMatch::Different,
    }
}

/// How the recording-changing versions compare. The same kinds agree when they are named in the
/// same words, or come from the same album.
fn versions(source: &Form, found: &Form, album: AlbumMatch) -> VersionMatch {
    if source.versions() != found.versions() {
        return VersionMatch::Differ;
    }
    if source.versions().is_empty() || source.title.marks == found.title.marks {
        return VersionMatch::Equal;
    }
    match album {
        AlbumMatch::Equal => VersionMatch::Equal,
        AlbumMatch::Differ | AlbumMatch::Unknown => VersionMatch::SameKind,
    }
}

/// How the guests compare. A candidate's artists that are not the source's main artists count
/// as its guests, since a catalog lists every artist of a song together.
fn featured(source: &Form, found: &Form) -> Featured {
    let theirs: Vec<_> = found
        .artists
        .iter()
        .filter(|(_, name)| !source.artists.iter().any(|(_, own)| own.meets(name)))
        .chain(&found.guests)
        .collect();
    match (source.guests.is_empty(), theirs.is_empty()) {
        (true, true) => Featured::Agree,
        (true, false) | (false, true) => Featured::OneSided,
        (false, false) => {
            let common = source
                .guests
                .iter()
                .any(|(_, guest)| theirs.iter().any(|(_, name)| guest.meets(name)));
            match common {
                true => Featured::Agree,
                false => Featured::Conflict,
            }
        }
    }
}

/// How the explicit flags compare.
fn explicit(source: Explicit, found: Explicit) -> ExplicitMatch {
    match (source, found) {
        (Explicit::Unknown, _) | (_, Explicit::Unknown) => ExplicitMatch::Unknown,
        (Explicit::Yes, Explicit::No) => ExplicitMatch::CleanForExplicit,
        (Explicit::No, Explicit::Yes) => ExplicitMatch::ExplicitForClean,
        _ => ExplicitMatch::Same,
    }
}

/// The edit distance between two texts, by characters.
fn edits(one: &str, other: &str) -> usize {
    let other: Vec<char> = other.chars().collect();
    let mut row: Vec<usize> = (0..=other.len()).collect();
    for (at, a) in one.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = at + 1;
        for (column, b) in other.iter().enumerate() {
            let above = row[column + 1];
            row[column + 1] = (above + 1)
                .min(row[column] + 1)
                .min(diagonal + usize::from(a != *b));
            diagonal = above;
        }
    }
    row[other.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_near_title_is_a_small_edit_with_the_same_numbers() {
        let policy = Policy::default();
        assert_eq!(
            compare("dont stop me now", "dont stop me now", &policy),
            TitleMatch::Equal
        );
        assert_eq!(
            compare("everybody hurts", "everybodys hurts", &policy),
            TitleMatch::Near
        );
        assert_eq!(
            compare("song part 2", "song part 3", &policy),
            TitleMatch::Different
        );
        assert_eq!(compare("hello", "hallo", &policy), TitleMatch::Different);
        assert_eq!(
            compare("live forever", "forever young", &policy),
            TitleMatch::Different
        );
        assert_eq!(edits("kitten", "sitting"), 3);
    }
}
