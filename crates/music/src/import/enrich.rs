//! Enrichment: what a public catalog adds about an imported recording whose source left details
//! out, such as its length, ISRC, album, year and the other names its artist goes by. Nothing a
//! catalog says confirms a match; it is evidence the matcher checks on its own, and it never
//! replaces what the source itself said.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;

use super::{Isrc, SourceRecording};
use crate::text;

/// How far apart a catalog's length and the source's may be for a text-search hit to be taken
/// as the same recording.
pub const LENGTH_SLACK: Duration = Duration::from_secs(3);

/// A public catalog an enricher asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Catalog {
    Deezer,
    MusicBrainz,
}

/// How a catalog came to what it said.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum How {
    /// The catalog answered for the ISRC the source gave.
    Isrc,
    /// A text search by artist and title, taken only when [`agrees`] says so. What it gives,
    /// its ISRC above all, is derived.
    Search,
    /// The one artist of the catalog answering to the name the source gave.
    Name,
}

/// The recording a catalog found, with whatever it knows of it. Every field but the id is
/// optional, since catalogs leave things out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub how: How,
    /// The catalog's own id of the recording.
    pub id: String,
    /// The title as the catalog writes it.
    pub title: Option<String>,
    /// The credited artists as the catalog writes them, main artist first.
    pub artists: Vec<String>,
    pub duration: Option<Duration>,
    /// The catalog's ISRC. Derived when `how` is [`How::Search`].
    pub isrc: Option<Isrc>,
    pub album: Option<String>,
    pub year: Option<i32>,
}

/// The other names of an artist the source named, from the one catalog artist answering to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Names {
    /// The name as the source gave it.
    pub of: String,
    /// The catalog's own id of the artist.
    pub id: String,
    pub names: Vec<Alias>,
}

/// One name a catalog knows an artist by, in any script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alias {
    pub name: String,
    pub kind: AliasKind,
    /// The locale the name is for, such as `ja` or `en`, when the catalog says.
    pub locale: Option<String>,
}

/// What kind of name an [`Alias`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AliasKind {
    /// The name the catalog files the artist under.
    Name,
    /// The name written for sorting, often family name first and often romanised, such as
    /// `Yonezu, Kenshi`.
    Sort,
    /// Another name the artist goes by or is credited as.
    Alias,
    /// The artist's legal name.
    Legal,
    /// A spelling people search for that is not a name of the artist, such as a misspelling.
    Hint,
}

/// What one catalog said about one recording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Enrichment {
    pub catalog: Catalog,
    /// The recording, when the catalog found it.
    pub recording: Option<Found>,
    /// The main artist's other names, when exactly one catalog artist answers to the name.
    pub artist: Option<Names>,
}

/// Why an enricher gave nothing. Only [`EnrichError::NotFound`] is an answer; every other kind
/// means the question is to be asked again later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnrichError {
    /// The catalog knows nothing it could match to the recording. A normal answer.
    NotFound,
    /// The catalog is refusing for now. Ask again after `retry_after` when it says.
    RateLimited { retry_after: Option<Duration> },
    /// The catalog could not be reached, or kept failing.
    Offline,
    /// The catalog answered in a shape the enricher does not know.
    Changed,
    /// The catalog refused the request itself.
    Refused,
}

/// A public catalog that adds details to an imported recording. It sends only the recording's
/// title, artist names and ISRC, never anything about the list or the person importing it, and
/// paces and retries its own requests.
#[async_trait]
pub trait Enricher: Send + Sync {
    fn catalog(&self) -> Catalog;

    /// What the catalog knows of `recording`. A failure is never reported as
    /// [`EnrichError::NotFound`].
    async fn enrich(&self, recording: &SourceRecording) -> Result<Enrichment, EnrichError>;
}

/// One fact about a recording, with where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fact<T> {
    pub value: T,
    pub from: Origin,
}

/// Where a [`Fact`] came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Origin {
    /// The import source said it.
    Source,
    /// A catalog said it, by way of `how`.
    Catalog { catalog: Catalog, how: How },
}

/// What is known of a source recording once the catalogs have been asked: the source's own
/// length, ISRC, album and year, with the gaps filled from the catalogs, and the other titles
/// and artist names the catalogs know it by. Built by [`Enriched::new`] and [`Enriched::fold`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Enriched {
    pub duration: Option<Fact<Duration>>,
    pub isrc: Option<Fact<Isrc>>,
    pub album: Option<Fact<String>>,
    pub year: Option<Fact<i32>>,
    /// Titles a catalog writes differently from the source, compared under [`text::key`].
    pub titles: Vec<Fact<String>>,
    /// Credited artists a catalog names that the source does not, compared under
    /// [`text::key`].
    pub artists: Vec<Fact<String>>,
    /// The main artist's other names.
    pub names: Vec<Fact<Names>>,
}

impl Catalog {
    /// The name logs know the catalog by.
    pub fn key(self) -> &'static str {
        match self {
            Self::Deezer => "deezer",
            Self::MusicBrainz => "musicbrainz",
        }
    }
}

impl Enrichment {
    /// Whether the catalog said anything at all.
    pub fn is_empty(&self) -> bool {
        self.recording.is_none() && self.artist.is_none()
    }
}

impl EnrichError {
    /// Whether the question is worth asking again later.
    pub fn is_transient(self) -> bool {
        !matches!(self, Self::NotFound)
    }
}

impl<T> Fact<T> {
    /// Whether a catalog rather than the source said it.
    pub fn is_derived(&self) -> bool {
        self.from != Origin::Source
    }
}

impl Origin {
    /// How much a fact from here outranks another: the source above any catalog, an answer for
    /// the source's ISRC above a text search.
    fn rank(self) -> u8 {
        match self {
            Self::Source => 3,
            Self::Catalog { how: How::Isrc, .. } => 2,
            Self::Catalog { .. } => 1,
        }
    }
}

impl Enriched {
    /// What `source` itself says, before any catalog is asked.
    pub fn new(source: &SourceRecording) -> Self {
        let said = |value| Fact {
            value,
            from: Origin::Source,
        };
        Self {
            duration: source.duration.map(said),
            isrc: source.isrc.clone().map(|isrc| Fact {
                value: isrc,
                from: Origin::Source,
            }),
            album: source.album.clone().map(|album| Fact {
                value: album,
                from: Origin::Source,
            }),
            year: source.year.map(|year| Fact {
                value: year,
                from: Origin::Source,
            }),
            ..Self::default()
        }
    }

    /// Adds what `enrichment` says about `source`. A field the source gave is never replaced; a
    /// gap is filled by the first catalog to answer, unless a later one answered for the
    /// source's ISRC where the first only searched. Titles and artist names are added only
    /// when they differ from the source's and from each other.
    pub fn fold(&mut self, source: &SourceRecording, enrichment: &Enrichment) {
        if let Some(found) = &enrichment.recording {
            let from = Origin::Catalog {
                catalog: enrichment.catalog,
                how: found.how,
            };
            fill(&mut self.duration, found.duration, from);
            fill(&mut self.isrc, found.isrc.clone(), from);
            fill(&mut self.album, found.album.clone(), from);
            fill(&mut self.year, found.year, from);
            if let Some(title) = &found.title {
                add(&mut self.titles, title, [source.title.as_str()], from);
            }
            for artist in &found.artists {
                let credited = source.artists.iter().map(|credit| credit.name.as_str());
                add(&mut self.artists, artist, credited, from);
            }
        }
        if let Some(names) = &enrichment.artist
            && !self.names.iter().any(|fact| fact.value.id == names.id)
        {
            self.names.push(Fact {
                value: names.clone(),
                from: Origin::Catalog {
                    catalog: enrichment.catalog,
                    how: How::Name,
                },
            });
        }
    }
}

impl fmt::Display for EnrichError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("the catalog does not know the recording"),
            Self::RateLimited { .. } => f.write_str("the catalog is refusing for now"),
            Self::Offline => f.write_str("the catalog cannot be reached"),
            Self::Changed => f.write_str("the catalog answered in an unknown shape"),
            Self::Refused => f.write_str("the catalog refused the request"),
        }
    }
}

impl std::error::Error for EnrichError {}

/// Whether a text-search hit titled `title`, by `artist`, `duration` long, is `source`: the
/// titles agree under [`text::key`], the artist agrees with one of the source's credits, and,
/// when the source gives a length, the hit's is within [`LENGTH_SLACK`] of it.
pub fn agrees(
    source: &SourceRecording,
    title: &str,
    artist: &str,
    duration: Option<Duration>,
) -> bool {
    let title = text::key(title);
    let artist = text::key(artist);
    if title.is_empty() || artist.is_empty() || title != text::key(&source.title) {
        return false;
    }
    let credited = source
        .artists
        .iter()
        .any(|credit| text::key(&credit.name) == artist);
    let timed = match (source.duration, duration) {
        (None, _) => true,
        (Some(said), Some(found)) => said.abs_diff(found) <= LENGTH_SLACK,
        (Some(_), None) => false,
    };
    credited && timed
}

/// Puts `value` from `from` into `slot` when the slot is empty or holds a fact `from` outranks.
fn fill<T>(slot: &mut Option<Fact<T>>, value: Option<T>, from: Origin) {
    let Some(value) = value else {
        return;
    };
    if slot
        .as_ref()
        .is_none_or(|held| from.rank() > held.from.rank())
    {
        *slot = Some(Fact { value, from });
    }
}

/// Adds `value` to `facts` unless it folds to nothing, or to the same key as one of `said` or of
/// the facts already held.
fn add<'a>(
    facts: &mut Vec<Fact<String>>,
    value: &str,
    said: impl IntoIterator<Item = &'a str>,
    from: Origin,
) {
    let key = text::key(value);
    let held = |seen: &str| text::key(seen) == key;
    if key.is_empty() || said.into_iter().any(held) || facts.iter().any(|fact| held(&fact.value)) {
        return;
    }
    facts.push(Fact {
        value: value.to_owned(),
        from,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::Credit;

    fn source() -> SourceRecording {
        let mut source = SourceRecording::new(0, "One More Time");
        source.artists = vec![Credit::primary("Daft Punk")];
        source
    }

    fn found(how: How) -> Found {
        Found {
            how,
            id: "3135553".to_owned(),
            title: Some("One More Time".to_owned()),
            artists: vec!["Daft Punk".to_owned(), "Romanthony".to_owned()],
            duration: Some(Duration::from_secs(320)),
            isrc: Isrc::new("GBDUW0000053"),
            album: Some("Discovery".to_owned()),
            year: Some(2001),
        }
    }

    fn enrichment(catalog: Catalog, recording: Found) -> Enrichment {
        Enrichment {
            catalog,
            recording: Some(recording),
            artist: None,
        }
    }

    #[test]
    fn a_hit_agrees_only_on_title_artist_and_a_close_length() {
        let mut source = source();
        assert!(agrees(&source, "ONE MORE TIME", "daft punk", None));
        assert!(!agrees(
            &source,
            "One More Time (Radio Edit)",
            "Daft Punk",
            None
        ));
        assert!(!agrees(&source, "One More Time", "Daft Punk Tribute", None));
        source.duration = Some(Duration::from_secs(320));
        assert!(agrees(
            &source,
            "One More Time",
            "Daft Punk",
            Some(Duration::from_secs(322))
        ));
        assert!(agrees(
            &source,
            "One More Time",
            "Daft Punk",
            Some(Duration::from_secs(317))
        ));
        assert!(!agrees(
            &source,
            "One More Time",
            "Daft Punk",
            Some(Duration::from_secs(324))
        ));
        assert!(!agrees(&source, "One More Time", "Daft Punk", None));
    }

    #[test]
    fn a_hit_may_agree_with_any_credit_but_not_with_nothing() {
        let mut source = source();
        source.artists.push(Credit::featured("Romanthony"));
        assert!(agrees(&source, "One More Time", "Romanthony", None));
        source.artists.clear();
        assert!(!agrees(&source, "One More Time", "Daft Punk", None));
        assert!(!agrees(
            &SourceRecording::new(0, "!!!"),
            "!!!",
            "Daft Punk",
            None
        ));
    }

    #[test]
    fn the_source_always_wins_and_catalogs_fill_only_its_gaps() {
        let mut source = source();
        source.duration = Some(Duration::from_secs(321));
        source.album = Some("Discovery (Deluxe)".to_owned());
        let mut known = Enriched::new(&source);
        known.fold(&source, &enrichment(Catalog::Deezer, found(How::Search)));

        let duration = known.duration.as_ref().unwrap();
        assert_eq!(duration.value, Duration::from_secs(321));
        assert!(!duration.is_derived());
        assert_eq!(known.album.as_ref().unwrap().value, "Discovery (Deluxe)");

        let isrc = known.isrc.as_ref().unwrap();
        assert_eq!(isrc.value.as_str(), "GBDUW0000053");
        assert!(isrc.is_derived());
        assert_eq!(
            isrc.from,
            Origin::Catalog {
                catalog: Catalog::Deezer,
                how: How::Search
            }
        );
        assert_eq!(known.year.as_ref().unwrap().value, 2001);
        assert!(known.titles.is_empty());
        assert_eq!(
            known
                .artists
                .iter()
                .map(|fact| fact.value.as_str())
                .collect::<Vec<_>>(),
            ["Romanthony"]
        );
    }

    #[test]
    fn a_source_isrc_is_never_replaced_by_a_catalog_one() {
        let mut source = source();
        source.isrc = Isrc::new("GBDUW0000059");
        let mut known = Enriched::new(&source);
        known.fold(&source, &enrichment(Catalog::Deezer, found(How::Isrc)));
        let isrc = known.isrc.unwrap();
        assert_eq!(isrc.value.as_str(), "GBDUW0000059");
        assert_eq!(isrc.from, Origin::Source);
    }

    #[test]
    fn an_isrc_answer_outranks_a_search_and_the_first_of_equals_stays() {
        let source = source();
        let mut known = Enriched::new(&source);
        known.fold(&source, &enrichment(Catalog::Deezer, found(How::Search)));
        let mut exact = found(How::Isrc);
        exact.duration = Some(Duration::from_secs(319));
        exact.title = Some("One More Time (Short Radio Edit)".to_owned());
        known.fold(&source, &enrichment(Catalog::MusicBrainz, exact.clone()));
        assert_eq!(
            known.duration.as_ref().unwrap().value,
            Duration::from_secs(319)
        );

        exact.duration = Some(Duration::from_secs(100));
        known.fold(&source, &enrichment(Catalog::Deezer, exact));
        let duration = known.duration.unwrap();
        assert_eq!(duration.value, Duration::from_secs(319));
        assert_eq!(
            duration.from,
            Origin::Catalog {
                catalog: Catalog::MusicBrainz,
                how: How::Isrc
            }
        );
        assert_eq!(known.titles.len(), 1);
    }

    #[test]
    fn an_artist_s_names_are_kept_once() {
        let source = source();
        let names = Names {
            of: "Daft Punk".to_owned(),
            id: "056e4f3e-d505-4dad-8ec1-d04f521cbb56".to_owned(),
            names: vec![Alias {
                name: "ダフト・パンク".to_owned(),
                kind: AliasKind::Alias,
                locale: Some("ja".to_owned()),
            }],
        };
        let enrichment = Enrichment {
            catalog: Catalog::MusicBrainz,
            recording: None,
            artist: Some(names),
        };
        let mut known = Enriched::new(&source);
        known.fold(&source, &enrichment);
        known.fold(&source, &enrichment);
        assert_eq!(known.names.len(), 1);
        assert!(known.names[0].is_derived());
        assert_eq!(known.duration, None);
    }
}
