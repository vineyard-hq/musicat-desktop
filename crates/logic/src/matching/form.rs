//! A source recording or a candidate read into the form evidence is gathered from.

use std::time::Duration;

use music::import::enrich::{AliasKind, Enriched, How, Origin};
use music::import::{Explicit, Isrc, Role, SourceRecording};
use music::{Version, text, version};

use super::artists::{self, Name};
use super::catalog::{Candidate, Upload};
use super::normalise::{Title, artist_prefix};

/// Trailing words of an album name that name an edition rather than another release.
const EDITIONS: &[&str] = &[
    "deluxe",
    "edition",
    "expanded",
    "remastered",
    "remaster",
    "anniversary",
    "special",
    "bonus",
    "tracks",
    "collectors",
    "super",
    "version",
];

/// Words of a concert key that say only that a record is live or a session, and so name no
/// concert of their own: `Live`, `Live in Concert` and `Unplugged` could be any show.
const UNNAMED_CONCERT: &[&str] = &[
    "live",
    "unplugged",
    "session",
    "sessions",
    "concert",
    "in",
    "at",
    "the",
    "en",
    "ao",
    "al",
    "dal",
    "vivo",
    "directo",
    "concierto",
    "ライブ",
    "ライヴ",
    "라이브",
    "现场",
    "現場",
];

/// The most other names of a source's main artist a form keeps, for the searches they add.
const ALIASES: usize = 4;

/// Word runs that mark a compilation rather than an artist's own release.
const COMPILATIONS: &[&[&str]] = &[
    &["greatest", "hits"],
    &["best", "of"],
    &["collection"],
    &["essentials"],
    &["anthology"],
    &["compilation"],
];

/// One side of a comparison: a source recording or a candidate, read once.
#[derive(Clone, Debug)]
pub(crate) struct Form {
    pub title: Title,
    /// The artists as written and in comparison form. For a source, its primary credits; for a
    /// candidate, every artist it lists.
    pub artists: Vec<(String, Name)>,
    /// The guests, as written and in comparison form. For a source, its featured credits; for
    /// either, the guests its title credits.
    pub guests: Vec<(String, Name)>,
    /// The album as a comparison key with its edition folded, when known.
    pub album: Option<String>,
    /// The album as a key that keeps what tells two concerts or sessions apart, when known.
    pub concert: Option<String>,
    pub duration: Option<Duration>,
    pub explicit: Explicit,
    pub isrc: Option<Isrc>,
    pub year: Option<i32>,
    /// Whether an artist, the album or a qualifier marks an imitating act or recording.
    pub imitates: bool,
    /// Whether the album is a compilation.
    pub compilation: bool,
    /// How many of [`Form::artists`] the catalog itself lists, before an artist read from an
    /// `Artist - Title` upload title. For a source, all of them.
    pub own: usize,
    /// The main artist as written, for a query.
    pub primary: Option<String>,
    /// The album as written, for a query.
    pub album_text: Option<String>,
    /// Who the album is credited to, as written, for a query.
    pub album_artist: Option<String>,
    /// For a source a catalog was asked about, the other names its main artist goes by, as
    /// written and in comparison form. An artist agreeing only by one of these is held to the
    /// same proof as one agreeing only once romanised. Empty for a candidate.
    pub aliases: Vec<(String, Name)>,
    /// Whether [`Form::duration`] came only from a catalog's text-search hit, which may be
    /// another take of the song: it ranks candidates but never clears a doubt on its own.
    pub searched_length: bool,
    /// Whether [`Form::album`] came only from a catalog's text-search hit, held like
    /// [`Form::searched_length`].
    pub searched_album: bool,
}

impl Form {
    /// Reads a source recording. A recording with no artist credit whose title reads
    /// `Artist - Title`, as some exports write it, is read as that artist and title.
    pub fn source(source: &SourceRecording) -> Self {
        let mut credits: Vec<(String, Name, Role)> = source
            .artists
            .iter()
            .map(|credit| (credit.name.clone(), Name::new(&credit.name), credit.role))
            .filter(|(_, name, _)| !name.is_empty())
            .collect();
        let mut raw_title = source.title.as_str();
        if credits.is_empty()
            && let Some((artist, rest)) = artist_prefix(&source.title)
            && version::named_by(&rest.to_lowercase()).is_empty()
        {
            credits.push((artist.to_owned(), Name::new(artist), Role::Primary));
            raw_title = rest;
        }
        let is_artist = |prefix: &str| {
            let prefix = Name::new(prefix);
            credits.iter().any(|(_, name, _)| name.same(&prefix))
        };
        let mut title = Title::read(raw_title, is_artist);
        let album = source
            .album
            .as_deref()
            .filter(|album| !album.trim().is_empty());
        with_album_versions(&mut title, album);
        let artists: Vec<(String, Name)> = credits
            .iter()
            .filter(|(_, _, role)| *role == Role::Primary)
            .map(|(text, name, _)| (text.clone(), name.clone()))
            .collect();
        let guests = credits
            .iter()
            .filter(|(_, _, role)| *role == Role::Featured)
            .map(|(text, name, _)| (text.clone(), name.clone()))
            .chain(named(&title.guests))
            .collect();
        let explicit = explicit(source.explicit, &title);
        let imitates = credits.iter().any(|(text, _, _)| artists::imitates(text))
            || album.is_some_and(artists::imitates)
            || title_imitates(&title);
        Self {
            primary: artists.first().map(|(text, _)| text.clone()),
            own: artists.len(),
            artists,
            guests,
            album: album.map(album_key),
            concert: album.map(concert_key),
            duration: source.duration.filter(|length| !length.is_zero()),
            explicit,
            isrc: source.isrc.clone(),
            year: source.year,
            imitates,
            compilation: album.is_some_and(compilation),
            album_text: album.map(str::to_owned),
            album_artist: source.album_artist.clone(),
            aliases: Vec::new(),
            searched_length: false,
            searched_album: false,
            title,
        }
    }

    /// Reads a source recording with what the catalogs added in `enriched`. The source's own
    /// length, album and year stay; a catalog's fills only a gap. A length or album only a text
    /// search gave is marked as such, since the hit may be another take. An ISRC only a catalog
    /// gave is left out, since it was found by a text search and proves nothing on its own. The
    /// main artist's other names become [`Form::aliases`].
    pub fn enriched(source: &SourceRecording, enriched: &Enriched) -> Self {
        let mut form = Self::source(source);
        let searched = |from: Origin| {
            matches!(
                from,
                Origin::Catalog {
                    how: How::Search,
                    ..
                }
            )
        };
        if form.duration.is_none()
            && let Some(length) = &enriched.duration
            && !length.value.is_zero()
        {
            form.duration = Some(length.value);
            form.searched_length = searched(length.from);
        }
        if form.album.is_none()
            && let Some(album) = &enriched.album
            && !album.value.trim().is_empty()
        {
            form.album = Some(album_key(&album.value));
            form.compilation = compilation(&album.value);
            form.album_text = Some(album.value.clone());
            form.searched_album = searched(album.from);
        }
        form.year = form
            .year
            .or_else(|| enriched.year.as_ref().map(|fact| fact.value));
        if form.isrc.is_none() {
            form.isrc = enriched
                .isrc
                .as_ref()
                .filter(|fact| fact.from == Origin::Source)
                .map(|fact| fact.value.clone());
        }
        let main = form.artists.first().map(|(_, name)| name.clone());
        for alias in enriched
            .names
            .iter()
            .filter(|fact| {
                main.as_ref()
                    .is_some_and(|main| main.same(&Name::new(&fact.value.of)))
            })
            .flat_map(|fact| &fact.value.names)
        {
            let text = match alias.kind {
                AliasKind::Name | AliasKind::Alias => alias.name.clone(),
                // a sort name is written family name first
                AliasKind::Sort => unsorted(&alias.name),
                AliasKind::Legal | AliasKind::Hint => continue,
            };
            let name = Name::new(&text);
            let known = form
                .artists
                .iter()
                .chain(&form.aliases)
                .any(|(_, held)| held.same(&name));
            if name.is_empty() || known || form.aliases.len() >= ALIASES {
                continue;
            }
            form.aliases.push((text, name));
        }
        form
    }

    /// Reads a candidate. A video or upload titled `Artist - Title` whose artist is the
    /// candidate's own or the source's is read as that artist and title.
    pub fn candidate(candidate: &Candidate, source: &Self) -> Self {
        let track = &candidate.track;
        let mut artists: Vec<(String, Name)> = match track.artist_refs.is_empty() {
            true => named(std::slice::from_ref(&track.artists.to_string())),
            false => named(
                &track
                    .artist_refs
                    .iter()
                    .map(|artist| artist.name.clone())
                    .collect::<Vec<_>>(),
            ),
        };
        let own = artists.len();
        // a video titled "Artist - Title" names its artist, whatever channel uploaded it; the
        // uploader is kept apart, since anyone can title an upload so
        if candidate.upload != Upload::Song
            && let Some((artist, _)) = artist_prefix(&track.name)
        {
            let prefix = Name::new(artist);
            let sources = source.artists.iter().any(|(_, name)| name.same(&prefix));
            let listed = artists.iter().any(|(_, name)| name.same(&prefix));
            if sources && !listed {
                artists.push((artist.to_owned(), prefix));
            }
        }
        let is_artist = |prefix: &str| {
            let prefix = Name::new(prefix);
            artists.iter().any(|(_, name)| name.same(&prefix))
        };
        let mut title = Title::read(&track.name, is_artist);
        let album = Some(&*track.album).filter(|album| !album.trim().is_empty());
        with_album_versions(&mut title, album);
        let explicit = match candidate.upload {
            Upload::SoundCloud => explicit(Explicit::Unknown, &title),
            _ => explicit(
                match track.explicit {
                    true => Explicit::Yes,
                    false => Explicit::No,
                },
                &title,
            ),
        };
        let imitates = artists.iter().any(|(text, _)| artists::imitates(text))
            || album.is_some_and(artists::imitates)
            || title_imitates(&title);
        Self {
            primary: artists.first().map(|(text, _)| text.clone()),
            guests: named(&title.guests),
            own,
            artists,
            album: album.map(album_key),
            concert: album.map(concert_key),
            duration: Some(track.duration).filter(|length| !length.is_zero()),
            explicit,
            isrc: track.meta.isrc.as_deref().and_then(Isrc::new),
            year: track
                .release_date
                .and_then(|date| i32::try_from(date.year()).ok()),
            imitates,
            compilation: album.is_some_and(compilation),
            album_text: album.map(str::to_owned),
            album_artist: Some(&*track.album_artist)
                .filter(|artist| !artist.is_empty())
                .map(str::to_owned),
            aliases: Vec::new(),
            searched_length: false,
            searched_album: false,
            title,
        }
    }

    /// The recording-changing versions the title and the album name.
    pub fn versions(&self) -> &[Version] {
        &self.title.versions
    }

    /// Whether a version names a live or session recording, which only its concert or session
    /// tells apart from another of the same kind.
    pub fn performed(&self) -> bool {
        self.versions()
            .iter()
            .any(|version| matches!(version, Version::Live | Version::Session))
    }

    /// Whether both albums name the same concert or session, `None` when either is unknown.
    pub fn same_concert(&self, other: &Self) -> Option<bool> {
        Some(self.concert.as_ref()? == other.concert.as_ref()?)
    }

    /// Whether the album names one concert or session in particular, by more than the words for
    /// live or a session and an edition, so two records sharing it were made at one show.
    pub fn names_concert(&self) -> bool {
        self.concert.as_deref().is_some_and(|key| {
            key.split(' ').any(|word| {
                !word.is_empty() && !UNNAMED_CONCERT.contains(&word) && !EDITIONS.contains(&word)
            })
        })
    }

    /// The artists the catalog itself lists, without one read from an upload's title.
    pub fn listed(&self) -> &[(String, Name)] {
        &self.artists[..self.own]
    }

    /// Every name either form credits, main or guest, for telling whether a joined credit is
    /// made of listed names.
    pub fn names<'a>(&'a self, other: &'a Self) -> Vec<Name> {
        [self, other]
            .into_iter()
            .flat_map(|form| form.artists.iter().chain(&form.guests))
            .map(|(_, name)| name.clone())
            .collect()
    }
}

/// A sort name such as `Yonezu, Kenshi` written the way it is spoken, `Kenshi Yonezu`. A name
/// with no comma, or with more than one, is kept as it is.
fn unsorted(name: &str) -> String {
    match name.split_once(", ") {
        Some((last, first)) if !first.contains(',') && !first.trim().is_empty() => {
            format!("{} {}", first.trim(), last.trim())
        }
        _ => name.to_owned(),
    }
}

/// Every name of `texts` beside its comparison form, leaving out those that fold to nothing.
fn named(texts: &[String]) -> Vec<(String, Name)> {
    texts
        .iter()
        .map(|text| (text.clone(), Name::new(text)))
        .filter(|(_, name)| !name.is_empty())
        .collect()
}

/// Adds the live, session or acoustic version a whole album names, as `Live in London` does for
/// every song on it, with the album as the mark that tells one such record from another.
fn with_album_versions(title: &mut Title, album: Option<&str>) {
    let Some(album) = album else {
        return;
    };
    let mut added = false;
    for version in version::versions("", album) {
        if !title.versions.contains(&version) {
            title.versions.push(version);
            added = true;
        }
    }
    if added {
        title.versions.sort();
        title.marks.push(album_key(album));
        title.marks.sort();
    }
}

/// The explicit flag `given`, corrected by a title that calls itself explicit or clean.
fn explicit(given: Explicit, title: &Title) -> Explicit {
    match (title.explicit, title.clean) {
        (true, false) => Explicit::Yes,
        (false, true) => Explicit::No,
        _ => given,
    }
}

/// Whether a qualifier of the title marks an imitation, such as `(In the Style of Adele)`.
fn title_imitates(title: &Title) -> bool {
    title
        .marks
        .iter()
        .chain(&title.other)
        .any(|qualifier| artists::imitates(qualifier))
}

/// An album name as a comparison key, with its qualifiers and a trailing edition such as
/// `Deluxe Edition` taken off, so the editions of one album compare equal.
fn album_key(album: &str) -> String {
    let plain = version::plain(album);
    let key = text::key(match plain.is_empty() {
        true => album,
        false => &plain,
    });
    let mut words: Vec<&str> = key.split(' ').filter(|word| !word.is_empty()).collect();
    while words.len() > 1 && words.last().is_some_and(|word| EDITIONS.contains(word)) {
        words.pop();
    }
    words.join(" ")
}

/// An album name as a key that tells two concerts or sessions apart: only qualifiers made of
/// edition words and years and a trailing edition are taken off, so `Live (Wembley)` and `Live
/// (Tokyo)` stay apart while `Live (Wembley) [Deluxe]` is `Live (Wembley)`.
fn concert_key(album: &str) -> String {
    let kept = version::qualifiers(album)
        .into_iter()
        .filter(|qualifier| !edition(&text::key(qualifier)));
    let named = std::iter::once(version::plain(album))
        .chain(kept)
        .collect::<Vec<_>>()
        .join(" ");
    let key = text::key(&named);
    let mut words: Vec<&str> = key.split(' ').filter(|word| !word.is_empty()).collect();
    while words.len() > 1 && words.last().is_some_and(|word| EDITIONS.contains(word)) {
        words.pop();
    }
    match words.is_empty() {
        true => album_key(album),
        false => words.join(" "),
    }
}

/// Whether a qualifier key names only an edition, such as `deluxe edition`, `2011 remaster` or
/// `25th anniversary`.
fn edition(key: &str) -> bool {
    let year = |word: &str| word.len() == 4 && word.chars().all(|c| c.is_ascii_digit());
    let ordinal = |word: &str| {
        let digits = word.trim_end_matches(char::is_alphabetic);
        !digits.is_empty()
            && digits.chars().all(|c| c.is_ascii_digit())
            && ["st", "nd", "rd", "th"].contains(&&word[digits.len()..])
    };
    let words: Vec<&str> = key.split(' ').filter(|word| !word.is_empty()).collect();
    words.iter().any(|word| EDITIONS.contains(word))
        && words
            .iter()
            .all(|word| EDITIONS.contains(word) || year(word) || ordinal(word))
}

/// Whether an album name marks a compilation.
fn compilation(album: &str) -> bool {
    let key = text::key(album);
    let words: Vec<&str> = key.split(' ').collect();
    COMPILATIONS
        .iter()
        .any(|marker| words.windows(marker.len()).any(|window| window == *marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_editions_of_one_album_share_a_key() {
        let key = album_key("Rumours");
        for album in [
            "Rumours (Deluxe)",
            "Rumours - 2011 Remaster",
            "Rumours Deluxe Edition",
            "RUMOURS [Super Deluxe]",
        ] {
            assert_eq!(album_key(album), key, "{album}");
        }
        assert_ne!(album_key("Tusk"), key);
    }

    #[test]
    fn a_concert_key_keeps_the_venue_and_drops_the_edition() {
        assert_ne!(concert_key("Live (Wembley)"), concert_key("Live (Tokyo)"));
        assert_eq!(
            concert_key("Live (Wembley)"),
            concert_key("Live (Wembley) [Deluxe Edition]")
        );
        assert_eq!(
            concert_key("Live at Wembley"),
            concert_key("Live at Wembley - 2011 Remaster")
        );
        assert_eq!(
            concert_key("MTV Unplugged In New York"),
            concert_key("MTV Unplugged In New York (25th Anniversary)")
        );
        assert_ne!(concert_key("Live (1999)"), concert_key("Live (2001)"));
    }

    #[test]
    fn an_album_named_only_live_names_no_concert() {
        let named = |album: &str| {
            let mut row = SourceRecording::new(0, "Song (Live)");
            row.album = Some(album.to_owned());
            Form::source(&row).names_concert()
        };
        for album in [
            "Live",
            "Live in Concert",
            "Unplugged",
            "Live [Deluxe Edition]",
            "En Vivo",
        ] {
            assert!(!named(album), "{album}");
        }
        for album in [
            "Live at Wembley",
            "MTV Unplugged",
            "Live (1999)",
            "BBC Sessions",
        ] {
            assert!(named(album), "{album}");
        }
    }

    #[test]
    fn a_title_that_names_its_artist_is_read_as_artist_and_title() {
        let mut row = SourceRecording::new(0, "Oasis - Wonderwall");
        let form = Form::source(&row);
        assert_eq!(form.title.core, "wonderwall");
        assert_eq!(form.primary.as_deref(), Some("Oasis"));
        row.title = "Live Forever - Live at Knebworth".to_owned();
        let form = Form::source(&row);
        assert_eq!(form.title.core, "live forever");
        assert!(form.primary.is_none());
    }
}
