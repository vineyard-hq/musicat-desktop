//! The named observations made about one candidate for one source recording. Only evidence
//! present on both sides counts: a missing album or length neither helps nor hurts.

use std::time::Duration;

use music::Version;
use music::import::Explicit;
#[cfg(any(test, feature = "bench"))]
use music::import::SourceRecording;
use music::version;

use super::artists::{self, Agreement, Name};
#[cfg(any(test, feature = "bench"))]
use super::catalog::Candidate;
use super::catalog::Upload;
use super::form::Form;
use super::normalise::numbers;
use super::policy::Policy;
use super::script;

/// The small words that introduce a venue in a live or session mark, in the languages the
/// version vocabulary reads, so `Live at Wembley` and `Live from Wembley` name one concert.
const VENUE_WORDS: &[&str] = &[
    "at", "from", "in", "on", "the", "en", "el", "la", "los", "las", "de", "del", "desde", "em",
    "no", "na", "do", "da", "o", "a", "ao", "al", "dal", "di", "il", "lo", "au", "le", "les", "du",
    "im", "aus", "vom", "am", "der", "die", "das",
];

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

/// How every artist each side credits, main or guest, compares with the other side's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Featured {
    /// Every artist one side credits, the other credits too.
    Agree,
    /// Only the source credits artists the candidate does not. `main` says whether one of them
    /// is a main artist rather than a guest.
    SourceOnly { main: bool },
    /// Only the candidate credits artists the source does not. `main` says whether one of them
    /// is listed as an artist rather than credited as a guest in the title.
    CandidateOnly { main: bool },
    /// Each side credits an artist the other does not.
    Conflict,
}

/// How the qualifiers neither side could read compare, such as `(Something Nobody Named)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QualifierMatch {
    Equal,
    /// One side names something about the recording the other does not.
    Differ,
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
    pub qualifiers: QualifierMatch,
    pub primary: ArtistMatch,
    /// Whether the uploader's own name agrees with the source's main artist, rather than only an
    /// artist read from an `Artist - Title` upload title.
    pub account: bool,
    pub featured: Featured,
    pub length: Length,
    /// The two lengths, when both are known.
    pub lengths: Option<(Duration, Duration)>,
    /// Whether the source's length came from a catalog rather than the source, so it ranks but
    /// proves nothing.
    pub length_borrowed: bool,
    pub album: AlbumMatch,
    /// Whether the source's album came from a catalog rather than the source, held like
    /// [`Evidence::length_borrowed`].
    pub album_borrowed: bool,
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

/// What is observed about `candidate` as a match for `source`, for a benchmark that looks at
/// one piece of evidence on its own.
#[cfg(any(test, feature = "bench"))]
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
    let listed = source.names(found);
    let primary = match source.artists.is_empty() || found.artists.is_empty() {
        true => ArtistMatch::Unknown,
        false => match artists::agree(&source.artists, &found.artists, &listed) {
            Agreement::Native => ArtistMatch::Equal,
            Agreement::Romanised => ArtistMatch::Romanised,
            // another name a catalog knows the main artist by needs the proof a romanised one does
            Agreement::None
                if artists::agree(&source.aliases, &found.artists, &listed) != Agreement::None =>
            {
                ArtistMatch::Romanised
            }
            Agreement::None => ArtistMatch::Differ,
        },
    };
    let account = artists::agree(&source.artists, found.listed(), &listed) == Agreement::Native;
    let isrc = match (&source.isrc, &found.isrc) {
        (Some(one), Some(other)) if one == other => {
            let near = matches!(title, TitleMatch::Equal | TitleMatch::Near);
            // a length a catalog gave for the code may be another take's, so it vouches for nothing
            let short = !source.catalog_length
                && lengths.is_some_and(|(one, other)| one.abs_diff(other) <= policy.isrc_length);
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
    // an album only a catalog gave may be another concert's or mix's, so it ranks and is
    // searched for but never says two versions are one
    let stated = match source.catalog_album {
        true => AlbumMatch::Unknown,
        false => album,
    };
    Evidence {
        title,
        title_romanised,
        versions: versions(source, found, stated),
        qualifiers: match source.title.unread == found.title.unread {
            true => QualifierMatch::Equal,
            false => QualifierMatch::Differ,
        },
        primary,
        account,
        featured: featured(source, found),
        length,
        lengths,
        length_borrowed: source.catalog_length,
        album,
        album_borrowed: source.catalog_album,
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
    // spacing is forgiven only where it moves no number: `episode 1 23` is not `episode 12 3`
    let spaced = numbers(one) == numbers(other) && one.replace(' ', "") == other.replace(' ', "");
    if one == other || spaced {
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
/// same words, or come from the same album in words that do not conflict. Two live or session
/// recordings on two different albums are told apart by the album, venue and date included,
/// since each names its own concert. `album` is how the albums compare where the source stated
/// its own, and unknown where only a catalog gave it.
fn versions(source: &Form, found: &Form, album: AlbumMatch) -> VersionMatch {
    if source.versions() != found.versions() {
        return VersionMatch::Differ;
    }
    if source.performed()
        && (album == AlbumMatch::Differ || source.same_concert(found) == Some(false))
    {
        return VersionMatch::SameKind;
    }
    if source.versions().is_empty() || source.title.marks == found.title.marks {
        return VersionMatch::Equal;
    }
    match album == AlbumMatch::Equal && !conflict(source, found) {
        true => VersionMatch::Equal,
        false => VersionMatch::SameKind,
    }
}

/// Whether two titles name their versions in conflicting words: each says something the other
/// does not, as `Japanese Ver.` and `Korean Ver.` or two remixers do. One that only says more
/// does not conflict when its album says it too: `Live` on the album `Live at Wembley` beside
/// `Live at Wembley`. Otherwise the extra words may name another mix or concert, as `UK Radio
/// Mix` does beside `Radio Mix`. The small words that introduce a venue are left out.
fn conflict(one: &Form, other: &Form) -> bool {
    let (mine, theirs) = (words(&one.title.marks), words(&other.title.marks));
    !says_more(&theirs, &mine, one) && !says_more(&mine, &theirs, other)
}

/// Whether `more` holds every word of `fewer`, and each word it adds is in the album of the side
/// that said `fewer`, `form`. An album only a catalog gave says nothing here.
fn says_more(more: &[String], fewer: &[String], form: &Form) -> bool {
    let album: Vec<&str> = form
        .concert
        .iter()
        .chain(&form.album)
        .filter(|_| !form.catalog_album)
        .flat_map(|key| key.split(' '))
        .collect();
    fewer.iter().all(|word| more.contains(word))
        && more
            .iter()
            .filter(|word| !fewer.contains(word))
            .all(|word| album.contains(&word.as_str()))
}

/// The words of version marks, without the small words that introduce a venue in a live or
/// session mark.
fn words(marks: &[String]) -> Vec<String> {
    marks
        .iter()
        .flat_map(|mark| {
            let performed = version::named_by(mark)
                .iter()
                .any(|version| matches!(version, Version::Live | Version::Session));
            mark.split(' ')
                .filter(move |word| !word.is_empty() && !(performed && VENUE_WORDS.contains(word)))
        })
        .map(str::to_owned)
        .collect()
}

/// How every artist each side credits compares with the other side's. A credit is matched when
/// the other side credits the same act, or a joined credit made of listed names, so a catalog
/// that lists a song's guest among its artists agrees with a source that credits the guest.
pub(crate) fn featured(source: &Form, found: &Form) -> Featured {
    let listed = source.names(found);
    let source_all: Vec<(String, Name)> = source
        .artists
        .iter()
        .chain(&source.guests)
        .cloned()
        .collect();
    let found_all: Vec<(String, Name)> =
        found.artists.iter().chain(&found.guests).cloned().collect();
    let lacking = |names: &[(String, Name)], others: &[(String, Name)]| -> Vec<Name> {
        names
            .iter()
            .filter(|(text, name)| {
                !artists::covered(name, others, &listed)
                    && !others
                        .iter()
                        .any(|(other, _)| artists::romanised(text, other))
            })
            .map(|(_, name)| name.clone())
            .collect()
    };
    // an act an export split at its comma is read whole where the other side credits it so
    let (source_all, found_all) = (
        artists::reunite(&source_all, &found_all),
        artists::reunite(&found_all, &source_all),
    );
    // the main artist credited under another name a catalog knows it by is no extra artist
    let aliased = source
        .aliases
        .iter()
        .any(|(_, alias)| artists::covered(alias, &found_all, &listed));
    let main = source.artists.first().map(|(_, name)| name);
    let source_extra: Vec<Name> = lacking(&source_all, &found_all)
        .into_iter()
        .filter(|name| !(aliased && main.is_some_and(|main| main.same(name))))
        .collect();
    let source_named: Vec<(String, Name)> =
        source_all.iter().chain(&source.aliases).cloned().collect();
    let found_extra = lacking(&found_all, &source_named);
    let guest = |name: &Name, guests: &[(String, Name)]| {
        guests.iter().any(|(_, guest)| name.joins(guest, &listed))
    };
    match (source_extra.is_empty(), found_extra.is_empty()) {
        (true, true) => Featured::Agree,
        (false, false) => Featured::Conflict,
        (false, true) => Featured::SourceOnly {
            main: source_extra.iter().any(|name| !guest(name, &source.guests)),
        },
        (true, false) => Featured::CandidateOnly {
            main: found_extra.iter().any(|name| !guest(name, &found.guests)),
        },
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
        assert_eq!(
            compare("ac dc song", "acdc song", &policy),
            TitleMatch::Equal
        );
        assert_eq!(
            compare("episode 1 23", "episode 12 3", &policy),
            TitleMatch::Different
        );
    }
}
