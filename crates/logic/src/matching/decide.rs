//! The decision over the evidence of every candidate: which are vetoed, whether the best is
//! confident, and if not, the doubts that say why.

use std::cmp::Ordering;
use std::time::Duration;

use music::import::{Explicit, SourceRecording};
use music::{TrackId, Version};

use super::catalog::{Candidate, Upload};
use super::evidence::{
    AlbumMatch, ArtistMatch, Evidence, ExplicitMatch, Featured, IsrcMatch, Length, QualifierMatch,
    TitleMatch, VersionMatch, YearMatch, featured, gather,
};
use super::form::Form;
use super::policy::{Policy, Weights};

/// The most alternatives an ambiguous outcome keeps beside its best candidate.
const OTHERS: usize = 4;

/// The most vetoed candidates a no-match keeps for the listener to pick from.
const NEAREST: usize = 4;

/// What the matcher decided for one source recording.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// Accepted without asking anyone.
    Confident { pick: Candidate },
    /// A proposal for review, never placed silently. `others` holds at most four alternatives,
    /// best first, and `doubts` says why `best` is not confident.
    Ambiguous {
        best: Candidate,
        others: Vec<Candidate>,
        doubts: Vec<Doubt>,
    },
    /// Nothing survived the vetoes. `nearest` holds at most four of the vetoed candidates, best
    /// first, for the listener to pick from.
    NoMatch { nearest: Vec<Candidate> },
}

/// Why a proposal is not confident, in terms the review screen can put into plain words. Stored
/// as JSON with an import's outcomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Doubt {
    /// Both name this kind of version, in different words and on different albums, such as two
    /// remixes or two live recordings.
    Version(Version),
    /// The lengths are further apart than a confident match allows.
    Length { source: Duration, found: Duration },
    /// The candidate's or the source's length is unknown, and the album does not make up for it.
    UnknownLength,
    /// The source is explicit and only a clean version was found.
    CleanOnly,
    /// The source is clean and the proposal explicit, whether or not a clean version was found.
    NotClean,
    /// The source names no artist.
    NoArtist,
    /// Each side credits an artist the other does not, such as another guest or another
    /// performer of the same piece.
    Credits,
    /// One side credits a main artist the other does not, and neither the album nor the ISRC
    /// shows it is the same release.
    ExtraArtists,
    /// The titles are a small edit apart, and neither the album nor the ISRC backs them.
    NearTitle,
    /// One title says something about the recording the other does not, in words the matcher
    /// cannot read, such as `(Something Nobody Named)`.
    Qualifier,
    /// The proposal is a video, which can carry an intro or another cut.
    VideoOnly,
    /// The proposal is a SoundCloud upload without the evidence one needs.
    SoundCloudOnly,
    /// The title or the artist agrees only once romanised, without a tight length and an equal
    /// album to back it.
    CrossScript,
    /// A candidate of a different recording is nearly as strong.
    CloseSecond,
    /// Another recording of this import was already matched to this song.
    SameSongTaken,
    /// The ISRCs differ.
    OtherIsrc,
}

impl Outcome {
    /// Whether a fuller description of the source could still make this outcome confident: a
    /// no-match, which another name of the artist may find, or a proposal whose every doubt is
    /// about something the source's own details or a catalog can add, its length, album, ISRC,
    /// guests or the artist's other names. A proposal held back by anything else, such as a
    /// version, a video or a song another entry took, stays as it is.
    pub fn wants_evidence(&self) -> bool {
        match self {
            Self::Confident { .. } => false,
            Self::NoMatch { .. } => true,
            Self::Ambiguous { doubts, .. } => doubts.iter().all(|doubt| doubt.lifted_by_evidence()),
        }
    }
}

impl Outcome {
    /// Whether another name of the main artist could still change this outcome: a no-match,
    /// which a search by another name may find, or a proposal the artists or a cross-script
    /// comparison held back.
    pub fn wants_names(&self) -> bool {
        match self {
            Self::Confident { .. } => false,
            Self::NoMatch { .. } => true,
            Self::Ambiguous { doubts, .. } => doubts.iter().any(|doubt| {
                matches!(
                    doubt,
                    Doubt::CrossScript | Doubt::Credits | Doubt::ExtraArtists
                )
            }),
        }
    }
}

impl Doubt {
    /// Whether more of what the source or a catalog knows can lift this doubt.
    fn lifted_by_evidence(self) -> bool {
        match self {
            Self::UnknownLength
            | Self::NoArtist
            | Self::Credits
            | Self::ExtraArtists
            | Self::NearTitle
            | Self::SoundCloudOnly
            | Self::CrossScript => true,
            Self::Version(_)
            | Self::Length { .. }
            | Self::CleanOnly
            | Self::NotClean
            | Self::Qualifier
            | Self::VideoOnly
            | Self::CloseSecond
            | Self::SameSongTaken
            | Self::OtherIsrc => false,
        }
    }
}

/// One candidate with what was observed about it.
struct Judged<'a> {
    candidate: &'a Candidate,
    form: Form,
    evidence: Evidence,
    score: f32,
}

/// Decides among `candidates` for `source`, as one search would. The ladder decides the same
/// way, and also knows which songs other recordings of the import took.
pub fn decide(source: &SourceRecording, candidates: &[Candidate], policy: &Policy) -> Outcome {
    judge(&Form::source(source), candidates, policy, &|_| false)
}

/// Decides among `candidates` for the source read as `source`. `taken` says whether another
/// recording of the import was already matched to a song.
pub(crate) fn judge(
    source: &Form,
    candidates: &[Candidate],
    policy: &Policy,
    taken: &dyn Fn(&TrackId) -> bool,
) -> Outcome {
    // a song that cannot be played or saved is never proposed
    let mut judged: Vec<Judged> = candidates
        .iter()
        .filter(|candidate| candidate.track.playable && candidate.track.id.is_some())
        .map(|candidate| {
            let form = Form::candidate(candidate, source);
            let evidence = gather(source, &form, candidate.upload, policy);
            let score = score(&evidence, &policy.weights);
            Judged {
                candidate,
                form,
                evidence,
                score,
            }
        })
        .collect();
    judged.sort_by(|one, other| {
        other
            .score
            .partial_cmp(&one.score)
            .unwrap_or(Ordering::Equal)
    });
    let (mut survivors, vetoed): (Vec<Judged>, Vec<Judged>) = judged
        .into_iter()
        .partition(|judged| !vetoed(&judged.evidence));
    // a fan upload is proposed only when nothing better survives
    if survivors
        .iter()
        .any(|judged| judged.evidence.upload != Upload::FanVideo)
    {
        survivors.retain(|judged| judged.evidence.upload != Upload::FanVideo);
    }
    let Some(best) = survivors.first() else {
        return Outcome::NoMatch {
            nearest: vetoed
                .iter()
                .take(NEAREST)
                .map(|judged| judged.candidate.clone())
                .collect(),
        };
    };
    let mut doubts = doubts(source, &best.evidence);
    if source.explicit == Explicit::No && best.form.explicit == Explicit::Yes {
        doubts.push(Doubt::NotClean);
    }
    let close = survivors[1..]
        .iter()
        .any(|other| other.score > best.score - policy.gap && !same_recording(best, other, policy));
    if close {
        doubts.push(Doubt::CloseSecond);
    }
    if best.candidate.track.id.as_ref().is_some_and(taken) {
        doubts.push(Doubt::SameSongTaken);
    }
    if doubts.is_empty() {
        return Outcome::Confident {
            pick: best.candidate.clone(),
        };
    }
    Outcome::Ambiguous {
        best: best.candidate.clone(),
        others: survivors[1..]
            .iter()
            .take(OTHERS)
            .map(|judged| judged.candidate.clone())
            .collect(),
        doubts,
    }
}

/// The candidate among `nearest`, a no-match's vetoed candidates best first, that was held back
/// for its length alone: the same title and main artist, no other version, no imitation, and
/// only the lengths far apart. It comes with the doubts a proposal of it carries, the length
/// first among them, so the review shows it as the likeliest song rather than "no match". This
/// never changes what the matcher decides: it is asked only after a no-match, and the song still
/// goes in only when the listener accepts it.
pub fn held_back_by_length(
    source: &SourceRecording,
    nearest: &[Candidate],
    policy: &Policy,
) -> Option<(Candidate, Vec<Doubt>)> {
    let form = Form::source(source);
    nearest
        .iter()
        .filter(|candidate| candidate.track.playable && candidate.track.id.is_some())
        .find_map(|candidate| {
            let found = Form::candidate(candidate, &form);
            let evidence = gather(&form, &found, candidate.upload, policy);
            let only_length = evidence.length == Length::Far
                && evidence.title == TitleMatch::Equal
                && evidence.primary == ArtistMatch::Equal
                && evidence.versions != VersionMatch::Differ
                && !evidence.imitation;
            if !only_length {
                return None;
            }
            let mut doubts = doubts(&form, &evidence);
            // an explicit version proposed for a clean song says so, as any proposal does
            if form.explicit == Explicit::No && found.explicit == Explicit::Yes {
                doubts.push(Doubt::NotClean);
            }
            doubts.sort_by_key(|doubt| !matches!(doubt, Doubt::Length { .. }));
            Some((candidate.clone(), doubts))
        })
}

/// Whether the evidence removes a candidate from being proposed: another title, another main
/// artist, another version, a length far off, or an imitation. A length only a catalog gave may
/// belong to another take, so it never removes a candidate.
fn vetoed(evidence: &Evidence) -> bool {
    evidence.title == TitleMatch::Different
        || evidence.primary == ArtistMatch::Differ
        || evidence.versions == VersionMatch::Differ
        || (evidence.length == Length::Far && !evidence.length_borrowed)
        || evidence.imitation
}

/// Why a candidate that survived the vetoes is not confident on its own evidence. Empty when
/// every confident condition holds; the gap and the songs already taken are judged apart. A
/// length or album only a catalog gave backs nothing, so the doubt it would lift stays: neither
/// a cross-script or other-name agreement, a SoundCloud upload nor an unknown length.
fn doubts(source: &Form, evidence: &Evidence) -> Vec<Doubt> {
    let mut doubts = Vec::new();
    let album = evidence.album == AlbumMatch::Equal && !evidence.album_borrowed;
    let tight = evidence.length == Length::Tight && !evidence.length_borrowed;
    let backed = tight && album;
    let release = album || evidence.isrc == IsrcMatch::Equal;
    if (evidence.title_romanised || evidence.primary == ArtistMatch::Romanised) && !backed {
        doubts.push(Doubt::CrossScript);
    }
    if evidence.primary == ArtistMatch::Unknown {
        doubts.push(Doubt::NoArtist);
    }
    if evidence.versions == VersionMatch::SameKind
        && let Some(version) = source.versions().first()
    {
        doubts.push(Doubt::Version(*version));
    }
    if evidence.qualifiers == QualifierMatch::Differ {
        doubts.push(Doubt::Qualifier);
    }
    // an equal album does not back a near title, since one release holds songs one letter apart
    if evidence.title == TitleMatch::Near
        && !evidence.title_romanised
        && evidence.isrc != IsrcMatch::Equal
    {
        doubts.push(Doubt::NearTitle);
    }
    match (evidence.length, evidence.lengths) {
        (_, _) if evidence.length_borrowed && album => {}
        (_, _) if evidence.length_borrowed => doubts.push(Doubt::UnknownLength),
        (Length::Tight, _) => {}
        (Length::Close, _) if album => {}
        (Length::Unknown, _) if album => {}
        (Length::Unknown, _) => doubts.push(Doubt::UnknownLength),
        (_, Some((source, found))) => doubts.push(Doubt::Length { source, found }),
        (_, None) => doubts.push(Doubt::UnknownLength),
    }
    // a main artist one side credits and the other does not may be another performance, unless
    // the release shows it is the same; a guest only the catalog credits is common
    let known = evidence.primary != ArtistMatch::Unknown;
    match evidence.featured {
        Featured::Conflict => doubts.push(Doubt::Credits),
        Featured::CandidateOnly { main: true } | Featured::SourceOnly { main: true }
            if known && !release =>
        {
            doubts.push(Doubt::ExtraArtists)
        }
        _ => {}
    }
    if evidence.explicit == ExplicitMatch::CleanForExplicit {
        doubts.push(Doubt::CleanOnly);
    }
    match evidence.upload {
        Upload::Song => {}
        Upload::OfficialVideo | Upload::FanVideo => doubts.push(Doubt::VideoOnly),
        Upload::SoundCloud => {
            // an artist read only from an "Artist - Title" upload title proves nothing
            let exact = evidence.title == TitleMatch::Equal
                && !evidence.title_romanised
                && evidence.primary == ArtistMatch::Equal
                && evidence.account
                && tight;
            if evidence.isrc != IsrcMatch::Equal && !exact {
                doubts.push(Doubt::SoundCloudOnly);
            }
        }
    }
    if evidence.isrc == IsrcMatch::Differ {
        doubts.push(Doubt::OtherIsrc);
    }
    doubts
}

/// Whether two candidates are one recording on two releases, such as a single and its album
/// copy, so they do not compete in the gap test: the same title, versions, qualifiers and
/// artists, no two different ISRCs, and lengths known and tight. Two live or session cuts are
/// one recording only when they share an ISRC or name the same concert or session, by more than
/// a generic `Live`. Their
/// explicit flags may differ, since the explicit rule chooses between those.
fn same_recording(one: &Judged, other: &Judged, policy: &Policy) -> bool {
    let (one, other) = (&one.form, &other.form);
    let shared = one.isrc.is_some() && one.isrc == other.isrc;
    let concert = !one.performed()
        || shared
        || (one.same_concert(other) == Some(true) && one.names_concert());
    let lengths = one
        .duration
        .zip(other.duration)
        .is_some_and(|(one, other)| one.abs_diff(other) <= policy.tight);
    let codes = match (&one.isrc, &other.isrc) {
        (Some(code), Some(theirs)) => code == theirs,
        _ => true,
    };
    one.title.core == other.title.core
        && one.versions() == other.versions()
        && one.title.marks == other.title.marks
        && one.title.unread == other.title.unread
        && featured(one, other) == Featured::Agree
        && codes
        && concert
        && lengths
}

/// The internal score that ranks candidates and measures the gap. Never shown.
fn score(evidence: &Evidence, weights: &Weights) -> f32 {
    let title = match evidence.title {
        TitleMatch::Equal => weights.title_equal,
        TitleMatch::Near => weights.title_near,
        TitleMatch::Different => 0.0,
    };
    let primary = match evidence.primary {
        ArtistMatch::Equal => weights.artist_equal,
        ArtistMatch::Romanised => weights.artist_romanised,
        ArtistMatch::Differ | ArtistMatch::Unknown => 0.0,
    };
    let featured = match evidence.featured {
        Featured::Agree => weights.featured_agree,
        Featured::SourceOnly { .. } | Featured::CandidateOnly { .. } => 0.0,
        Featured::Conflict => weights.featured_conflict,
    };
    let length = match evidence.length {
        Length::Tight => weights.length_tight,
        Length::Close => weights.length_close,
        Length::Loose => weights.length_loose,
        Length::Far | Length::Unknown => 0.0,
    };
    let album = match evidence.album {
        AlbumMatch::Equal => weights.album_equal,
        AlbumMatch::Differ | AlbumMatch::Unknown => 0.0,
    };
    let explicit = match (evidence.explicit, evidence.explicit_preferred) {
        (ExplicitMatch::CleanForExplicit, _) => weights.clean_for_explicit,
        (_, true) => weights.explicit_preferred,
        (_, false) => 0.0,
    };
    let upload = match evidence.upload {
        Upload::Song => weights.song,
        Upload::OfficialVideo => weights.official_video,
        Upload::FanVideo => weights.fan_video,
        Upload::SoundCloud => weights.soundcloud,
    };
    let isrc = match evidence.isrc {
        IsrcMatch::Equal => weights.isrc_equal,
        IsrcMatch::Differ => weights.isrc_differ,
        IsrcMatch::Unchecked | IsrcMatch::Unknown => 0.0,
    };
    let year = match evidence.year {
        YearMatch::Agree => weights.year_agree,
        YearMatch::Differ | YearMatch::Unknown => 0.0,
    };
    let compilation = match evidence.compilation {
        true => weights.compilation,
        false => 0.0,
    };
    let qualifiers = match evidence.qualifiers {
        QualifierMatch::Equal => 0.0,
        QualifierMatch::Differ => weights.qualifier_differ,
    };
    title
        + primary
        + featured
        + length
        + album
        + explicit
        + upload
        + isrc
        + year
        + compilation
        + qualifiers
}

#[cfg(test)]
mod tests {
    use music::import::{Credit, Isrc};
    use music::{ArtistRef, Track};

    use super::*;

    fn source(title: &str, artist: &str, seconds: u64) -> SourceRecording {
        let mut source = SourceRecording::new(0, title);
        source.artists = vec![Credit::primary(artist)];
        source.duration = Some(Duration::from_secs(seconds));
        source
    }

    fn track(id: &str, title: &str, artists: &[&str], album: &str, seconds: u64) -> Track {
        Track {
            id: Some(TrackId::Provider(id.to_owned())),
            name: title.to_owned(),
            playable: true,
            artists: artists.join(", ").into(),
            artist_refs: artists
                .iter()
                .map(|name| ArtistRef {
                    name: (*name).to_owned(),
                    ..ArtistRef::default()
                })
                .collect::<Vec<_>>()
                .into(),
            album: album.into(),
            duration: Duration::from_secs(seconds),
            ..Track::default()
        }
    }

    fn song(id: &str, title: &str, artist: &str, album: &str, seconds: u64) -> Candidate {
        Candidate::song(track(id, title, &[artist], album, seconds))
    }

    fn picked(outcome: &Outcome) -> Option<&str> {
        match outcome {
            Outcome::Confident { pick } => pick.track.id.as_ref().and_then(TrackId::provider),
            _ => None,
        }
    }

    fn doubts_of(outcome: &Outcome) -> &[Doubt] {
        match outcome {
            Outcome::Ambiguous { doubts, .. } => doubts,
            _ => &[],
        }
    }

    fn decided(source: &SourceRecording, candidates: &[Candidate]) -> Outcome {
        decide(source, candidates, &Policy::default())
    }

    fn credited(title: &str, primaries: &[&str], guests: &[&str], seconds: u64) -> SourceRecording {
        let mut source = SourceRecording::new(0, title);
        source.artists = primaries
            .iter()
            .map(|name| Credit::primary(*name))
            .collect();
        source
            .artists
            .extend(guests.iter().map(|name| Credit::featured(*name)));
        source.duration = Some(Duration::from_secs(seconds));
        source
    }

    fn confident(outcome: &Outcome) -> bool {
        matches!(outcome, Outcome::Confident { .. })
    }

    #[test]
    fn a_song_held_back_only_by_its_length_is_proposed_with_both_lengths() {
        let wrong_length = source("Shape of You", "Ed Sheeran", 330);
        let nearest = [
            song("cover", "Shape of You", "Someone Else", "", 234),
            song("right", "Shape of You", "Ed Sheeran", "÷", 234),
        ];
        let outcome = decided(&wrong_length, &nearest);
        assert!(matches!(outcome, Outcome::NoMatch { .. }));
        let (proposal, doubts) =
            held_back_by_length(&wrong_length, &nearest, &Policy::default()).unwrap();
        assert_eq!(proposal.track.id, nearest[1].track.id);
        assert_eq!(
            doubts.first(),
            Some(&Doubt::Length {
                source: Duration::from_secs(330),
                found: Duration::from_secs(234)
            })
        );
        // another title or another artist is never proposed this way
        let other = [song("other", "Perfect", "Ed Sheeran", "", 234)];
        assert!(held_back_by_length(&wrong_length, &other, &Policy::default()).is_none());
        assert!(held_back_by_length(&wrong_length, &nearest[..1], &Policy::default()).is_none());

        // a clean song offered only an explicit version says so too
        let mut clean = wrong_length.clone();
        clean.explicit = Explicit::No;
        let mut explicit = nearest.clone();
        explicit[1].track.explicit = true;
        let (_, doubts) = held_back_by_length(&clean, &explicit, &Policy::default()).unwrap();
        assert!(matches!(doubts.first(), Some(Doubt::Length { .. })));
        assert!(doubts.contains(&Doubt::NotClean));
    }

    #[test]
    fn only_doubts_more_evidence_can_lift_ask_for_a_second_look() {
        let candidate = Candidate::song(Track::default());
        let proposal = |doubts: Vec<Doubt>| Outcome::Ambiguous {
            best: candidate.clone(),
            others: Vec::new(),
            doubts,
        };
        assert!(
            !Outcome::Confident {
                pick: candidate.clone()
            }
            .wants_evidence()
        );
        assert!(
            Outcome::NoMatch {
                nearest: Vec::new()
            }
            .wants_evidence()
        );
        assert!(proposal(vec![Doubt::UnknownLength, Doubt::NearTitle]).wants_evidence());
        assert!(proposal(vec![Doubt::CrossScript]).wants_evidence());
        assert!(!proposal(vec![Doubt::UnknownLength, Doubt::VideoOnly]).wants_evidence());
        // another name of the artist helps only where the artists held the match back
        assert!(!proposal(vec![Doubt::UnknownLength]).wants_names());
        assert!(proposal(vec![Doubt::UnknownLength, Doubt::CrossScript]).wants_names());
        assert!(proposal(vec![Doubt::ExtraArtists]).wants_names());
        assert!(!proposal(vec![Doubt::SameSongTaken]).wants_evidence());
        assert!(!proposal(vec![Doubt::CloseSecond]).wants_evidence());
    }

    #[test]
    fn a_qualifier_on_one_side_only_is_never_confident() {
        let plain = source("Song", "Artist", 200);
        for qualifier in [
            "(Inst.)",
            "(Acapella)",
            "(A Cappella)",
            "(Japanese Ver.)",
            "(Korean Version)",
            "(English Ver.)",
            "(En Vivo)",
            "(Ao Vivo)",
            "(En Directo)",
            "(ライブ)",
            "(Off Vocal)",
            "(Piano Version)",
            "(Orchestral Version)",
            "(Reprise)",
            "(Club Mix)",
            "(Radio Mix)",
            "(8D Audio)",
            "(Reverb)",
            "(Bass Boosted)",
            "(VIP)",
            "(Bootleg)",
            "(Rework)",
            "(Dub)",
            "(Versión Acústica)",
            "(Remezcla)",
            "(Chopped & Screwed)",
            "(Stripped)",
            "(Duet Version)",
            "(2019 Mix)",
            "(Something Nobody Has Named)",
            "- Something Nobody Has Named",
        ] {
            let title = format!("Song {qualifier}");
            let outcome = decided(&plain, &[song("other", &title, "Artist", "", 200)]);
            assert!(!confident(&outcome), "{title}");
            // and the other way round
            let named = source(&title, "Artist", 200);
            let outcome = decided(&named, &[song("plain", "Song", "Artist", "", 200)]);
            assert!(!confident(&outcome), "{title} as the source");
        }
    }

    #[test]
    fn a_live_album_in_any_language_marks_its_songs() {
        let plain = source("Song", "Artist", 200);
        for album in ["En Vivo Desde Mexico", "Ao Vivo", "En Directo"] {
            let outcome = decided(&plain, &[song("live", "Song", "Artist", album, 200)]);
            assert!(!confident(&outcome), "{album}");
        }
    }

    #[test]
    fn a_known_same_recording_suffix_stays_confident() {
        let plain = source("Song", "Artist", 200);
        for title in [
            "Song (Mono)",
            "Song - Stereo",
            "Song (Original Mix)",
            "Song (From \"Some Film\")",
            "Song - From The Motion Picture",
            "Song (Single Version)",
            "Song [Bonus Track]",
            "Song - 2009 Remaster",
            "Song (Prod. Someone)",
        ] {
            let outcome = decided(&plain, &[song("same", title, "Artist", "", 200)]);
            assert_eq!(picked(&outcome), Some("same"), "{title}");
        }
    }

    #[test]
    fn a_title_naming_its_artist_on_soundcloud_needs_the_account_or_the_code() {
        // a listener's upload titled "Radiohead - No Surprises"
        let isrc = Isrc::new("GBAYE9700124").unwrap();
        let mut surprises = source("No Surprises", "Radiohead", 229);
        let upload = |account: &str, code: Option<&Isrc>| {
            let mut track = track("cloud", "Radiohead - No Surprises", &[account], "", 230);
            if let Some(code) = code {
                track
                    .meta
                    .edit(|meta| meta.isrc = Some(code.as_str().to_owned()));
            }
            Candidate::new(track, Upload::SoundCloud)
        };
        let outcome = decided(&surprises, &[upload("Anderson Luis", None)]);
        assert!(doubts_of(&outcome).contains(&Doubt::SoundCloudOnly));
        assert_eq!(
            picked(&decided(&surprises, &[upload("Radiohead", None)])),
            Some("cloud")
        );
        surprises.isrc = Some(isrc.clone());
        assert_eq!(
            picked(&decided(
                &surprises,
                &[upload("Anderson Luis", Some(&isrc))]
            )),
            Some("cloud")
        );
    }

    #[test]
    fn artists_each_side_lacks_are_never_confident() {
        let pairs: [(&[&str], &[&str], &[&str]); 3] = [
            (
                &["Calvin Harris", "Rihanna"],
                &[],
                &["Calvin Harris", "Dua Lipa"],
            ),
            (
                &[
                    "Ludwig van Beethoven",
                    "Carlos Kleiber",
                    "Wiener Philharmoniker",
                ],
                &[],
                &[
                    "Ludwig van Beethoven",
                    "Herbert von Karajan",
                    "Berliner Philharmoniker",
                ],
            ),
            (&["Artist"], &["B", "C"], &["Artist", "B", "D"]),
        ];
        for (primaries, guests, theirs) in pairs {
            let source = credited("Song", primaries, guests, 440);
            let candidate = Candidate::song(track("other", "Song", theirs, "", 441));
            assert!(!confident(&decided(&source, &[candidate])), "{theirs:?}");
        }
        // guests named in one title credit
        let source = source("Song (feat. B & C)", "Artist", 200);
        let candidate = song("other", "Song (feat. B & D)", "Artist", "", 200);
        assert!(!confident(&decided(&source, &[candidate])));
    }

    #[test]
    fn main_artists_only_the_candidate_names_need_the_album_or_the_code() {
        let mut titanium = source("Titanium", "David Guetta", 245);
        let candidate = Candidate::song(track(
            "other",
            "Titanium",
            &["David Guetta", "Alesso"],
            "Nothing but the Beat",
            245,
        ));
        assert!(!confident(&decided(
            &titanium,
            std::slice::from_ref(&candidate)
        )));
        let drake = source("Song", "Drake", 200);
        let both = Candidate::song(track("both", "Song", &["Rihanna", "Drake"], "", 200));
        assert!(!confident(&decided(&drake, &[both])));
        titanium.album = Some("Nothing but the Beat".to_owned());
        assert_eq!(picked(&decided(&titanium, &[candidate])), Some("other"));
    }

    #[test]
    fn a_main_artist_only_the_source_names_needs_the_album_or_the_code() {
        let both = credited("Song", &["Calvin Harris", "Rihanna"], &[], 200);
        let outcome = decided(&both, &[song("one", "Song", "Calvin Harris", "", 200)]);
        assert!(doubts_of(&outcome).contains(&Doubt::ExtraArtists));
        // a guest the catalog leaves out is common
        let guest = credited("Song", &["Calvin Harris"], &["Rihanna"], 200);
        let outcome = decided(&guest, &[song("one", "Song", "Calvin Harris", "", 200)]);
        assert_eq!(picked(&outcome), Some("one"));
    }

    #[test]
    fn two_performances_sharing_a_composer_compete() {
        let symphony = credited(
            "Symphony No. 5: I. Allegro con brio",
            &["Ludwig van Beethoven"],
            &[],
            440,
        );
        let outcome = decided(
            &symphony,
            &[
                Candidate::song(track(
                    "kleiber",
                    "Symphony No. 5: I. Allegro con brio",
                    &["Ludwig van Beethoven", "Carlos Kleiber"],
                    "",
                    440,
                )),
                Candidate::song(track(
                    "karajan",
                    "Symphony No. 5: I. Allegro con brio",
                    &["Ludwig van Beethoven", "Herbert von Karajan"],
                    "",
                    441,
                )),
            ],
        );
        assert!(!confident(&outcome));
    }

    #[test]
    fn a_name_inside_one_act_is_another_artist() {
        for (own, act) in [
            ("Earth", "Earth, Wind & Fire"),
            ("Florence", "Florence + the Machine"),
            ("Hootie", "Hootie & the Blowfish"),
            ("Prince", "Prince and the Revolution"),
        ] {
            let source = source("Song", own, 200);
            let outcome = decided(&source, &[song("act", "Song", act, "", 200)]);
            assert!(!confident(&outcome), "{own} in {act}");
        }
    }

    #[test]
    fn a_near_title_needs_the_code() {
        let mut tender = source("Love Me Tender Now", "Artist", 200);
        let mut near = song("near", "Love Me Tender Not", "Artist", "Album", 200);
        assert!(!confident(&decided(&tender, std::slice::from_ref(&near))));
        near.track
            .meta
            .edit(|meta| meta.isrc = Some("USAAA0000001".to_owned()));
        tender.isrc = Isrc::new("USAAA0000001");
        assert_eq!(picked(&decided(&tender, &[near])), Some("near"));
    }

    #[test]
    fn two_live_records_of_a_song_from_different_concerts_are_ambiguous() {
        let mut live = source("Song (Live)", "Artist", 200);
        live.album = Some("Live at Wembley".to_owned());
        let other = song("tokyo", "Song (Live)", "Artist", "Live in Tokyo", 200);
        assert!(!confident(&decided(&live, std::slice::from_ref(&other))));
        let same = song("wembley", "Song (Live)", "Artist", "Live at Wembley", 200);
        assert_eq!(picked(&decided(&live, &[same])), Some("wembley"));
    }

    #[test]
    fn two_concerts_named_in_brackets_are_different_live_albums() {
        let mut live = source("Song (Live)", "Artist", 200);
        live.album = Some("Live (Wembley)".to_owned());
        let tokyo = song("tokyo", "Song (Live)", "Artist", "Live (Tokyo)", 200);
        assert!(!confident(&decided(&live, &[tokyo])));
        let wembley = song(
            "wembley",
            "Song (Live)",
            "Artist",
            "Live (Wembley) [Deluxe]",
            200,
        );
        assert_eq!(picked(&decided(&live, &[wembley])), Some("wembley"));
    }

    #[test]
    fn two_uncoded_concerts_alike_compete_when_the_source_names_none() {
        let live = source("Song (Live)", "Artist", 200);
        let outcome = decided(
            &live,
            &[
                song("wembley", "Song (Live)", "Artist", "Live at Wembley", 200),
                song("tokyo", "Song (Live)", "Artist", "Live in Tokyo", 200),
            ],
        );
        assert!(doubts_of(&outcome).contains(&Doubt::CloseSecond));
        // one concert on two releases is still one recording
        let outcome = decided(
            &live,
            &[
                song("wembley", "Song (Live)", "Artist", "Live at Wembley", 200),
                song(
                    "again",
                    "Song (Live)",
                    "Artist",
                    "Live at Wembley (Deluxe)",
                    200,
                ),
            ],
        );
        assert_eq!(picked(&outcome), Some("wembley"));
    }

    #[test]
    fn two_versions_of_one_kind_on_one_release_stay_apart() {
        for (own, theirs) in [
            ("Song (Japanese Ver.)", "Song (Korean Ver.)"),
            ("Song (Skrillex Remix)", "Song (Diplo Remix)"),
            ("Song (Club Mix)", "Song (Radio Mix)"),
        ] {
            let mut named = source(own, "Artist", 200);
            named.album = Some("Album".to_owned());
            let outcome = decided(&named, &[song("other", theirs, "Artist", "Album", 200)]);
            assert!(!confident(&outcome), "{own} for {theirs}");
        }
        // a live album naming its concert where the title says only live agrees
        let mut live = source("Song (Live)", "Artist", 200);
        live.album = Some("Live at Wembley".to_owned());
        let same = song(
            "same",
            "Song - Live at Wembley",
            "Artist",
            "Live at Wembley",
            200,
        );
        assert_eq!(picked(&decided(&live, &[same])), Some("same"));
    }

    #[test]
    fn two_live_albums_named_only_live_are_not_one_concert() {
        let live = source("Song (Live)", "Artist", 200);
        let outcome = decided(
            &live,
            &[
                song("one", "Song (Live)", "Artist", "Live", 200),
                song("two", "Song (Live)", "Artist", "Live", 201),
            ],
        );
        assert!(doubts_of(&outcome).contains(&Doubt::CloseSecond));
        let outcome = decided(
            &live,
            &[
                song("one", "Song (Live)", "Artist", "Live in Concert", 200),
                song(
                    "two",
                    "Song (Live)",
                    "Artist",
                    "Live in Concert (Deluxe)",
                    201,
                ),
            ],
        );
        assert!(doubts_of(&outcome).contains(&Doubt::CloseSecond));
        // a shared code still makes them one recording
        let mut one = song("one", "Song (Live)", "Artist", "Live", 200);
        let mut two = song("two", "Song (Live)", "Artist", "Live", 201);
        for candidate in [&mut one, &mut two] {
            candidate
                .track
                .meta
                .edit(|meta| meta.isrc = Some("USAAA0000001".to_owned()));
        }
        assert_eq!(picked(&decided(&live, &[one, two])), Some("one"));
    }

    #[test]
    fn a_version_saying_more_needs_the_album_to_say_it() {
        for (own, theirs) in [
            ("Song (Radio Mix)", "Song (UK Radio Mix)"),
            ("Song (UK Radio Mix)", "Song (Radio Mix)"),
            ("Song (Remix)", "Song (Skrillex Remix)"),
        ] {
            let mut named = source(own, "Artist", 200);
            named.album = Some("Album".to_owned());
            let outcome = decided(&named, &[song("other", theirs, "Artist", "Album", 200)]);
            assert!(!confident(&outcome), "{own} for {theirs}");
        }
        // a title saying only live on an album that names no concert
        let mut live = source("Song (Live)", "Artist", 200);
        live.album = Some("Live".to_owned());
        let outcome = decided(
            &live,
            &[song(
                "other",
                "Song (Live at Wembley)",
                "Artist",
                "Live",
                200,
            )],
        );
        assert!(!confident(&outcome));
    }

    #[test]
    fn the_same_concert_in_other_small_words_agrees() {
        for (own, theirs) in [
            ("Song (Live at Wembley)", "Song (Live from Wembley)"),
            ("Song (Live at the Wembley)", "Song - Live in Wembley"),
            (
                "Song (En Vivo en el Wembley)",
                "Song (En Vivo desde Wembley)",
            ),
        ] {
            let mut live = source(own, "Artist", 200);
            live.album = Some("Live at Wembley".to_owned());
            let outcome = decided(
                &live,
                &[song("same", theirs, "Artist", "Live at Wembley", 200)],
            );
            assert_eq!(picked(&outcome), Some("same"), "{own} for {theirs}");
        }
        let mut live = source("Song (Live at Wembley)", "Artist", 200);
        live.album = Some("Live".to_owned());
        let outcome = decided(
            &live,
            &[song(
                "other",
                "Song (Live from Tokyo)",
                "Artist",
                "Live",
                200,
            )],
        );
        assert!(!confident(&outcome));
    }

    #[test]
    fn a_near_title_on_the_same_album_still_needs_the_code() {
        let mut tender = source("Love Me Tender Now", "Artist", 200);
        tender.album = Some("Album".to_owned());
        let near = song("near", "Love Me Tender Not", "Artist", "Album", 200);
        let outcome = decided(&tender, std::slice::from_ref(&near));
        assert_eq!(doubts_of(&outcome), [Doubt::NearTitle]);
    }

    #[test]
    fn candidates_with_different_codes_are_different_recordings() {
        let plain = source("Song", "Artist", 200);
        let coded = |id: &str, album: &str, code: &str| {
            let mut track = track(id, "Song", &["Artist"], album, 200);
            track.meta.edit(|meta| meta.isrc = Some(code.to_owned()));
            Candidate::song(track)
        };
        let outcome = decided(
            &plain,
            &[
                coded("first", "First", "USAAA0000001"),
                coded("second", "Second", "USAAA0000002"),
            ],
        );
        assert!(doubts_of(&outcome).contains(&Doubt::CloseSecond));
    }

    #[test]
    fn an_unplayable_or_idless_song_is_never_picked() {
        let plain = source("Song", "Artist", 200);
        let mut gone = song("gone", "Song", "Artist", "", 200);
        gone.track.playable = false;
        let mut idless = song("idless", "Song", "Artist", "", 200);
        idless.track.id = None;
        for candidate in [gone.clone(), idless] {
            assert!(!confident(&decided(&plain, &[candidate])));
        }
        let here = song("here", "Song", "Artist", "Album", 200);
        assert_eq!(picked(&decided(&plain, &[gone, here])), Some("here"));
    }

    #[test]
    fn live_forever_is_a_title_and_not_a_live_recording() {
        let mut oasis = source("Live Forever", "Oasis", 276);
        oasis.album = Some("Definitely Maybe".to_owned());
        let studio = song("studio", "Live Forever", "Oasis", "Definitely Maybe", 276);
        let live = song(
            "live",
            "Live Forever - Live at Knebworth",
            "Oasis",
            "Knebworth 1996",
            277,
        );
        let outcome = decided(&oasis, &[live.clone(), studio]);
        assert_eq!(picked(&outcome), Some("studio"));
        assert_eq!(
            decided(&oasis, std::slice::from_ref(&live)),
            Outcome::NoMatch {
                nearest: vec![live]
            }
        );
    }

    #[test]
    fn a_plain_song_never_takes_another_recording_of_it() {
        let plain = source("Song", "Artist", 200);
        for title in [
            "Song (Live)",
            "Song (Remix)",
            "Song (Karaoke Version)",
            "Song (Sped Up)",
            "Song - Acoustic Cover",
            "Song (Instrumental)",
            "Song (Taylor's Version)",
        ] {
            let outcome = decided(&plain, &[song("other", title, "Artist", "", 200)]);
            assert!(matches!(outcome, Outcome::NoMatch { .. }), "{title}");
        }
    }

    #[test]
    fn a_remaster_or_album_version_is_the_same_recording() {
        let plain = source("Song", "Artist", 200);
        for title in [
            "Song - 2011 Remaster",
            "Song (Album Version)",
            "Song (Official Audio)",
        ] {
            let outcome = decided(&plain, &[song("same", title, "Artist", "", 201)]);
            assert_eq!(picked(&outcome), Some("same"), "{title}");
        }
    }

    #[test]
    fn the_same_title_by_another_artist_is_vetoed() {
        let eve = source("Blue Mile", "Eve", 200);
        let outcome = decided(&eve, &[song("steve", "Blue Mile", "Steve Lacy", "", 200)]);
        assert!(matches!(outcome, Outcome::NoMatch { .. }));
    }

    #[test]
    fn a_name_with_a_comma_is_one_artist() {
        let tyler = source("EARFQUAKE", "Tyler, The Creator", 190);
        let outcome = decided(
            &tyler,
            &[song(
                "tyler",
                "EARFQUAKE",
                "Tyler, The Creator",
                "IGOR",
                190,
            )],
        );
        assert_eq!(picked(&outcome), Some("tyler"));
        let other = decided(&tyler, &[song("other", "EARFQUAKE", "Tyler", "", 190)]);
        assert!(matches!(other, Outcome::NoMatch { .. }));
    }

    #[test]
    fn credits_split_at_a_comma_agree_with_the_act_they_spell() {
        for (credits, theirs) in [
            (&["Tyler", "The Creator"][..], &["Tyler, The Creator"][..]),
            (&["Earth", "Wind & Fire"], &["Earth, Wind & Fire"]),
            (
                &["Taylor Swift", "The National"],
                &["Taylor Swift", "The National"],
            ),
        ] {
            let source = credited("Song", credits, &[], 200);
            let candidate = Candidate::song(track("act", "Song", theirs, "", 200));
            assert_eq!(
                picked(&decided(&source, &[candidate])),
                Some("act"),
                "{credits:?} for {theirs:?}"
            );
        }
        // a short name alone is still another act
        let earth = credited("Song", &["Earth"], &[], 200);
        let act = Candidate::song(track("act", "Song", &["Earth, Wind & Fire"], "", 200));
        assert!(!confident(&decided(&earth, &[act])));
    }

    #[test]
    fn an_imitation_is_vetoed_unless_the_source_is_one_too() {
        let mut starboy = source("Starboy", "The Weeknd", 230);
        let tribute = song(
            "tribute",
            "Starboy",
            "The Weeknd",
            "Made Famous by The Weeknd",
            230,
        );
        let karaoke = Candidate::song(track(
            "karaoke",
            "Starboy (In the Style of The Weeknd)",
            &["Karaoke Hits", "The Weeknd"],
            "",
            230,
        ));
        for candidate in [&tribute, &karaoke] {
            let outcome = decided(&starboy, std::slice::from_ref(candidate));
            assert!(matches!(outcome, Outcome::NoMatch { .. }));
        }
        starboy.album = Some("Made Famous by The Weeknd".to_owned());
        assert_eq!(picked(&decided(&starboy, &[tribute])), Some("tribute"));
    }

    /// The Vitamin String Quartet's "Starboy" as YouTube Music lists it (`OZ2poUsw9WY`, 3:54 on
    /// "VSQ Performs the Weeknd"), against the original's row of a playlist file. Also as an
    /// album track list could give it, credited to the act it covers.
    #[test]
    fn a_string_quartet_cover_never_stands_in_for_the_original() {
        let mut starboy = source("Starboy", "The Weeknd", 230);
        starboy.album = Some("Starboy".to_owned());
        let cover = song(
            "OZ2poUsw9WY",
            "Starboy",
            "Vitamin String Quartet",
            "VSQ Performs the Weeknd",
            234,
        );
        let credited = song(
            "OZ2poUsw9WY",
            "Starboy",
            "The Weeknd",
            "VSQ Performs the Weeknd",
            234,
        );
        for candidate in [&cover, &credited] {
            let outcome = decided(&starboy, std::slice::from_ref(candidate));
            assert!(matches!(outcome, Outcome::NoMatch { .. }), "{outcome:?}");
        }
        // the quartet's own row of the file takes its own recording
        let mut quartet = source("Starboy", "Vitamin String Quartet", 233);
        quartet.album = Some("VSQ Performs the Weeknd".to_owned());
        assert_eq!(picked(&decided(&quartet, &[cover])), Some("OZ2poUsw9WY"));
    }

    #[test]
    fn an_explicit_source_with_only_a_clean_version_is_ambiguous() {
        let mut explicit = source("Song", "Artist", 200);
        explicit.explicit = Explicit::Yes;
        let outcome = decided(&explicit, &[song("clean", "Song", "Artist", "", 200)]);
        assert_eq!(doubts_of(&outcome), [Doubt::CleanOnly]);
    }

    #[test]
    fn an_unknown_flag_prefers_the_explicit_version() {
        let unknown = source("Song", "Artist", 200);
        let clean = song("clean", "Song", "Artist", "Album", 200);
        let mut explicit = song("explicit", "Song", "Artist", "Album", 200);
        explicit.track.explicit = true;
        let outcome = decided(&unknown, &[clean.clone(), explicit.clone()]);
        assert_eq!(picked(&outcome), Some("explicit"));

        // a clean source takes the clean version, and never an explicit one on its own
        let mut clean_source = source("Song", "Artist", 200);
        clean_source.explicit = Explicit::No;
        assert_eq!(
            picked(&decided(&clean_source, &[explicit, clean])),
            Some("clean")
        );
    }

    #[test]
    fn a_clean_source_with_only_an_explicit_version_is_ambiguous() {
        // a clean "Without Me" whose catalog has only the explicit album copy
        let mut clean = source("Without Me", "Eminem", 290);
        clean.explicit = Explicit::No;
        let mut explicit = song("explicit", "Without Me", "Eminem", "The Eminem Show", 291);
        explicit.track.explicit = true;
        let outcome = decided(&clean, &[explicit]);
        assert_eq!(doubts_of(&outcome), [Doubt::NotClean]);
    }

    #[test]
    fn a_far_length_vetoes_and_an_unknown_one_needs_the_album() {
        let mut timed = source("Song", "Artist", 200);
        let far = decided(&timed, &[song("far", "Song", "Artist", "", 260)]);
        assert!(matches!(far, Outcome::NoMatch { .. }));

        let unknown = song("unknown", "Song", "Artist", "Album", 0);
        let outcome = decided(&timed, std::slice::from_ref(&unknown));
        assert_eq!(doubts_of(&outcome), [Doubt::UnknownLength]);
        timed.album = Some("Album".to_owned());
        assert_eq!(picked(&decided(&timed, &[unknown])), Some("unknown"));
    }

    #[test]
    fn a_length_neither_tight_nor_backed_by_the_album_is_ambiguous() {
        let timed = source("Song", "Artist", 200);
        let outcome = decided(&timed, &[song("close", "Song", "Artist", "Album", 204)]);
        assert_eq!(
            doubts_of(&outcome),
            [Doubt::Length {
                source: Duration::from_secs(200),
                found: Duration::from_secs(204),
            }]
        );
    }

    #[test]
    fn two_recordings_alike_fail_the_gap_but_one_recording_on_two_releases_does_not() {
        let between = source("Song", "Artist", 203);
        let outcome = decided(
            &between,
            &[
                song("first", "Song", "Artist", "First", 201),
                song("second", "Song", "Artist", "Second", 205),
            ],
        );
        assert!(doubts_of(&outcome).contains(&Doubt::CloseSecond));

        let mut on_album = source("Song", "Artist", 200);
        on_album.album = Some("Album".to_owned());
        let outcome = decided(
            &on_album,
            &[
                song("single", "Song", "Artist", "Song", 200),
                song("album", "Song", "Artist", "Album (Deluxe)", 201),
            ],
        );
        assert_eq!(picked(&outcome), Some("album"));
    }

    #[test]
    fn an_equal_isrc_counts_only_with_the_title_and_length() {
        let isrc = Isrc::new("GBUM72205415").unwrap();
        let mut coded = source("Everybody Hurts", "R.E.M.", 200);
        coded.isrc = Some(isrc.clone());
        let upload = |title: &str, seconds: u64| {
            let mut track = track("cloud", title, &["REM"], "", seconds);
            track
                .meta
                .edit(|meta| meta.isrc = Some(isrc.as_str().to_owned()));
            Candidate::new(track, Upload::SoundCloud)
        };
        // a near title is not enough for an upload on its own, but the code backs it
        assert_eq!(
            picked(&decided(&coded, &[upload("Everybodys Hurts", 202)])),
            Some("cloud")
        );
        let off = decided(&coded, &[upload("Everybodys Hurts", 204)]);
        assert!(doubts_of(&off).contains(&Doubt::SoundCloudOnly));
        coded.isrc = None;
        let uncoded = decided(&coded, &[upload("Everybodys Hurts", 202)]);
        assert_eq!(
            doubts_of(&uncoded),
            [Doubt::NearTitle, Doubt::SoundCloudOnly]
        );
        // without a code, an upload needs an exact title, artist and tight length
        assert_eq!(
            picked(&decided(&coded, &[upload("Everybody Hurts", 201)])),
            Some("cloud")
        );
    }

    #[test]
    fn an_artist_in_another_script_matches_only_with_corroboration() {
        let mut kino = source("Kukushka", "Кино", 400);
        let candidate = song("kino", "Kukushka", "Kino", "Kukushka", 400);
        let outcome = decided(&kino, std::slice::from_ref(&candidate));
        assert_eq!(doubts_of(&outcome), [Doubt::CrossScript]);
        kino.album = Some("Kukushka".to_owned());
        assert_eq!(picked(&decided(&kino, &[candidate])), Some("kino"));
        let other = decided(&kino, &[song("kina", "Kukushka", "Kina", "Kukushka", 400)]);
        assert!(matches!(other, Outcome::NoMatch { .. }));
    }

    #[test]
    fn a_title_in_another_script_matches_only_with_corroboration() {
        let mut kino = source("Кукушка", "Kino", 400);
        let candidate = song("kino", "Kukushka", "Kino", "Kukushka", 400);
        let outcome = decided(&kino, std::slice::from_ref(&candidate));
        assert_eq!(doubts_of(&outcome), [Doubt::CrossScript]);
        kino.album = Some("Kukushka".to_owned());
        assert_eq!(picked(&decided(&kino, &[candidate])), Some("kino"));
    }

    #[test]
    fn guests_with_none_in_common_are_ambiguous() {
        let mut road = source("Old Town Road", "Lil Nas X", 157);
        road.artists.push(Credit::featured("Billy Ray Cyrus"));
        let other = Candidate::song(track("rm", "Old Town Road", &["Lil Nas X", "RM"], "", 157));
        assert_eq!(doubts_of(&decided(&road, &[other])), [Doubt::Credits]);
        let same = Candidate::song(track(
            "billy",
            "Old Town Road",
            &["Lil Nas X", "Billy Ray Cyrus"],
            "",
            157,
        ));
        assert_eq!(picked(&decided(&road, &[same])), Some("billy"));
    }

    #[test]
    fn a_video_is_never_confident_and_a_fan_upload_never_beats_a_song() {
        let plain = source("Song", "Artist", 200);
        let official = Candidate::new(
            track(
                "official",
                "Artist - Song (Official Video)",
                &["ArtistVEVO"],
                "",
                200,
            ),
            Upload::OfficialVideo,
        );
        let outcome = decided(&plain, std::slice::from_ref(&official));
        assert_eq!(doubts_of(&outcome), [Doubt::VideoOnly]);

        let fan = Candidate::new(
            track("fan", "Artist - Song (lyrics)", &["some fan"], "", 200),
            Upload::FanVideo,
        );
        let song = song("song", "Song", "Artist", "", 208);
        let Outcome::Ambiguous { best, others, .. } = decided(&plain, &[fan, song]) else {
            panic!("a song with a loose length is ambiguous");
        };
        assert_eq!(best.track.id, Some(TrackId::Provider("song".to_owned())));
        assert!(others.is_empty());
    }

    #[test]
    fn two_remixes_by_different_hands_are_ambiguous() {
        let remix = source("Song (Skrillex Remix)", "Artist", 200);
        let other = song("diplo", "Song (Diplo Remix)", "Artist", "", 200);
        assert_eq!(
            doubts_of(&decided(&remix, &[other])),
            [Doubt::Version(Version::Remix)]
        );
        let same = song("skrillex", "Song (Skrillex Remix)", "Artist", "", 200);
        assert_eq!(picked(&decided(&remix, &[same])), Some("skrillex"));
    }

    #[test]
    fn a_source_without_an_artist_is_never_confident() {
        let mut bare = SourceRecording::new(0, "Song");
        bare.duration = Some(Duration::from_secs(200));
        let outcome = decided(&bare, &[song("song", "Song", "Artist", "", 200)]);
        assert_eq!(doubts_of(&outcome), [Doubt::NoArtist]);
    }

    #[test]
    fn a_joining_word_alone_is_no_artist_of_a_credit() {
        // the band X against Muse: "x" joins names, but no name was matched
        let mut x = source("Song", "X", 200);
        x.album = Some("Album".to_owned());
        let muse = song("muse", "Song", "Muse", "Album", 200);
        assert!(!confident(&decided(&x, &[muse])));
        let joined = credited("Song", &["A", "B"], &[], 200);
        assert!(confident(&decided(
            &joined,
            &[Candidate::song(track("ab", "Song", &["A x B"], "", 200))]
        )));
        let same = song("x", "Song", "X", "Album", 200);
        assert_eq!(picked(&decided(&x, &[same])), Some("x"));
    }

    #[test]
    fn a_romanised_name_inside_a_joined_credit_needs_the_other_names() {
        let mut kino = source("Song", "Кино", 200);
        kino.album = Some("Album".to_owned());
        let joined = song("joined", "Song", "Kino and Muse", "Album", 200);
        assert!(!confident(&decided(&kino, &[joined])));
        let whole = song("whole", "Song", "Kino", "Album", 200);
        assert_eq!(picked(&decided(&kino, &[whole])), Some("whole"));
    }

    #[test]
    fn spacing_never_joins_two_numbers() {
        let episode = source("Episode 1 23", "Artist", 200);
        let other = song("other", "Episode 12 3", "Artist", "", 200);
        assert!(!confident(&decided(&episode, &[other])));
        let spaced = song("spaced", "Episode 1 23", "Artist", "", 200);
        assert_eq!(picked(&decided(&episode, &[spaced])), Some("spaced"));
    }

    #[test]
    fn an_explicit_version_label_marks_the_source_explicit() {
        for title in ["Song (Explicit Version)", "Song (Explicit)"] {
            let explicit = source(title, "Artist", 200);
            let clean = song("clean", "Song", "Artist", "", 200);
            assert!(
                doubts_of(&decided(&explicit, &[clean])).contains(&Doubt::CleanOnly),
                "{title}"
            );
        }
    }

    #[test]
    fn a_clean_title_keeps_an_explicit_copy_in_review() {
        // the title's own clean mark counts, whether the flag is unknown or says clean, and a
        // negated "explicit" beside it never reads as an explicit mark
        let titles = ["Song [Clean]", "Song (Clean Non-Explicit Version)"];
        for (title, flag) in titles
            .into_iter()
            .flat_map(|title| [(title, Explicit::Unknown), (title, Explicit::No)])
        {
            let mut clean = source(title, "Artist", 200);
            clean.explicit = flag;
            let mut explicit = track("explicit", "Song", &["Artist"], "", 200);
            explicit.explicit = true;
            let outcome = decided(&clean, &[Candidate::song(explicit)]);
            assert!(
                doubts_of(&outcome).contains(&Doubt::NotClean),
                "{title} {flag:?}"
            );
        }
    }

    #[test]
    fn an_artist_before_any_dash_is_read_from_the_title() {
        for title in [
            "Oasis - Wonderwall",
            "Oasis – Wonderwall",
            "Oasis — Wonderwall",
        ] {
            let bare = SourceRecording::new(0, title);
            let form = Form::source(&bare);
            assert_eq!(form.title.core, "wonderwall", "{title}");
            assert_eq!(form.primary.as_deref(), Some("Oasis"), "{title}");
        }
    }
}
