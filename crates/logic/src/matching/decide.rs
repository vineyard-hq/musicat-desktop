//! The decision over the evidence of every candidate: which are vetoed, whether the best is
//! confident, and if not, the doubts that say why.

use std::cmp::Ordering;
use std::time::Duration;

use music::import::{Explicit, SourceRecording};
use music::{TrackId, Version};

use super::catalog::{Candidate, Upload};
use super::evidence::{
    AlbumMatch, ArtistMatch, Evidence, ExplicitMatch, Featured, IsrcMatch, Length, TitleMatch,
    VersionMatch, YearMatch, gather,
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

/// Why a proposal is not confident, in terms the review screen can put into plain words.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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
    /// Both credit guests, and none in common.
    Guests,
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
    let mut judged: Vec<Judged> = candidates
        .iter()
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

/// Whether the evidence removes a candidate from being proposed: another title, another main
/// artist, another version, a length far off, or an imitation.
fn vetoed(evidence: &Evidence) -> bool {
    evidence.title == TitleMatch::Different
        || evidence.primary == ArtistMatch::Differ
        || evidence.versions == VersionMatch::Differ
        || evidence.length == Length::Far
        || evidence.imitation
}

/// Why a candidate that survived the vetoes is not confident on its own evidence. Empty when
/// every confident condition holds; the gap and the songs already taken are judged apart.
fn doubts(source: &Form, evidence: &Evidence) -> Vec<Doubt> {
    let mut doubts = Vec::new();
    let backed = evidence.length == Length::Tight && evidence.album == AlbumMatch::Equal;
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
    match (evidence.length, evidence.lengths) {
        (Length::Tight, _) => {}
        (Length::Close, _) if evidence.album == AlbumMatch::Equal => {}
        (Length::Unknown, _) if evidence.album == AlbumMatch::Equal => {}
        (Length::Unknown, _) => doubts.push(Doubt::UnknownLength),
        (_, Some((source, found))) => doubts.push(Doubt::Length { source, found }),
        (_, None) => doubts.push(Doubt::UnknownLength),
    }
    if evidence.featured == Featured::Conflict {
        doubts.push(Doubt::Guests);
    }
    if evidence.explicit == ExplicitMatch::CleanForExplicit {
        doubts.push(Doubt::CleanOnly);
    }
    match evidence.upload {
        Upload::Song => {}
        Upload::OfficialVideo | Upload::FanVideo => doubts.push(Doubt::VideoOnly),
        Upload::SoundCloud => {
            let exact = evidence.title == TitleMatch::Equal
                && !evidence.title_romanised
                && evidence.primary == ArtistMatch::Equal
                && evidence.length == Length::Tight;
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
/// copy, so they do not compete in the gap test: the same title, versions and artist, and
/// lengths known and tight. Their explicit flags may differ, since the explicit rule chooses
/// between those.
fn same_recording(one: &Judged, other: &Judged, policy: &Policy) -> bool {
    let (one, other) = (&one.form, &other.form);
    let lengths = one
        .duration
        .zip(other.duration)
        .is_some_and(|(one, other)| one.abs_diff(other) <= policy.tight);
    one.title.core == other.title.core
        && one.versions() == other.versions()
        && one.title.marks == other.title.marks
        && one
            .artists
            .iter()
            .any(|(_, name)| other.artists.iter().any(|(_, theirs)| name.meets(theirs)))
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
        Featured::OneSided => 0.0,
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
    title + primary + featured + length + album + explicit + upload + isrc + year + compilation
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
        assert_eq!(doubts_of(&uncoded), [Doubt::SoundCloudOnly]);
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
        assert_eq!(doubts_of(&decided(&road, &[other])), [Doubt::Guests]);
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
}
