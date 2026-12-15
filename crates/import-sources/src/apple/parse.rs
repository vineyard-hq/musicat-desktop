//! Apple Music's answers read into recordings: the catalog API the web player calls, the data
//! its public pages are drawn from, and the web player's script that carries the catalog's
//! anonymous token.

use std::time::Duration;

use base64::Engine as _;
use music::import::{
    Availability, Credit, Explicit, Isrc, RecordingId, RetrieveError, SourceKind, SourceRecording,
};
use serde::Deserialize;
use serde_json::Value;

use crate::read::{self, Raw};

/// The script tag that carries a page's data.
const PAGE_DATA: &str = r#"id="serialized-server-data">"#;
/// The size covers are asked for in.
const COVER_SIZE: &str = "1000x1000";

/// One answer of the catalog API: its resources, or the errors it sends instead.
#[derive(Deserialize)]
pub(super) struct Catalog {
    #[serde(default)]
    pub data: Vec<Resource>,
    #[serde(default)]
    pub next: Option<String>,
    #[serde(default)]
    errors: Vec<CatalogError>,
}

#[derive(Deserialize)]
struct CatalogError {
    #[serde(default)]
    status: String,
    #[serde(default)]
    code: String,
}

/// A playlist, an album or a song of the catalog.
#[derive(Deserialize)]
pub(super) struct Resource {
    pub id: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub attributes: Attributes,
    #[serde(default)]
    pub relationships: Relationships,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(super) struct Attributes {
    pub name: Option<String>,
    pub artist_name: Option<String>,
    pub curator_name: Option<String>,
    pub album_name: Option<String>,
    pub album_artist_name: Option<String>,
    pub composer_name: Option<String>,
    pub duration_in_millis: Option<u64>,
    pub release_date: Option<String>,
    pub isrc: Option<String>,
    pub content_rating: Option<String>,
    pub artwork: Option<Artwork>,
    pub url: Option<String>,
    pub track_count: Option<u32>,
    pub track_number: Option<u32>,
    pub disc_number: Option<u32>,
    pub play_params: Option<Value>,
}

#[derive(Deserialize)]
pub(super) struct Artwork {
    url: String,
}

#[derive(Deserialize, Default)]
pub(super) struct Relationships {
    #[serde(default)]
    pub tracks: Option<Related>,
    #[serde(default)]
    pub artists: Option<Related>,
}

#[derive(Deserialize)]
pub(super) struct Related {
    #[serde(default)]
    pub data: Vec<Resource>,
    #[serde(default)]
    pub next: Option<String>,
}

/// What a public page of a playlist or album shows: its header and the rows it lists.
pub(super) struct Page {
    pub name: String,
    pub owner: Option<String>,
    pub artwork: Option<String>,
    pub total: Option<u32>,
    pub rows: Vec<SourceRecording>,
}

/// Reads a catalog answer, turning the errors it may send instead of data into a typed error. An
/// answer with neither errors nor `data` is in a shape this does not know, never an empty page.
pub(super) fn catalog(body: &str) -> Result<Catalog, RetrieveError> {
    let value: Value = serde_json::from_str(body).map_err(|_| changed("catalog json"))?;
    let has_data = value.get("data").is_some_and(Value::is_array);
    let catalog = Catalog::deserialize(value).map_err(|_| changed("catalog json"))?;
    if let Some(error) = catalog.errors.first() {
        log::warn!(
            "import: apple music catalog refused: {} {}",
            error.status,
            error.code
        );
        return Err(match error.status.as_str() {
            "404" => RetrieveError::NotFound,
            "401" | "403" => RetrieveError::Private,
            "429" => RetrieveError::RateLimited { retry_after: None },
            _ => RetrieveError::Changed,
        });
    }
    if !has_data {
        return Err(changed("catalog data"));
    }
    Ok(catalog)
}

/// One catalog song as a recording.
pub(super) fn song(song: &Resource) -> SourceRecording {
    let attributes = &song.attributes;
    let mut raw = Raw::default();
    raw.put("id", &song.id);
    raw.put("type", &song.kind);
    raw.maybe("name", attributes.name.as_deref());
    raw.maybe("artistName", attributes.artist_name.as_deref());
    raw.maybe("albumName", attributes.album_name.as_deref());
    raw.maybe("albumArtistName", attributes.album_artist_name.as_deref());
    raw.maybe("composerName", attributes.composer_name.as_deref());
    raw.maybe("durationInMillis", attributes.duration_in_millis);
    raw.maybe("releaseDate", attributes.release_date.as_deref());
    raw.maybe("isrc", attributes.isrc.as_deref());
    raw.maybe("contentRating", attributes.content_rating.as_deref());
    raw.maybe("trackNumber", attributes.track_number);
    raw.maybe("discNumber", attributes.disc_number);

    let mut recording = SourceRecording::new(0, attributes.name.clone().unwrap_or_default());
    recording.id = Some(RecordingId::new(SourceKind::AppleMusic, &song.id));
    let named: Vec<Credit> = song
        .relationships
        .artists
        .iter()
        .flat_map(|artists| &artists.data)
        .filter_map(|artist| artist.attributes.name.as_deref())
        .map(Credit::primary)
        .collect();
    recording.artists = match named.is_empty() {
        // the joined display name, such as "A, B & C", is kept whole rather than guessed apart
        true => attributes.artist_name.iter().map(Credit::primary).collect(),
        false => named,
    };
    recording.album.clone_from(&attributes.album_name);
    recording
        .album_artist
        .clone_from(&attributes.album_artist_name);
    recording.duration = attributes
        .duration_in_millis
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis);
    recording.year = attributes.release_date.as_deref().and_then(read::year);
    recording.isrc = attributes.isrc.as_deref().and_then(Isrc::new);
    recording.explicit = match attributes.content_rating.as_deref() {
        Some("explicit") => Explicit::Yes,
        Some("clean") => Explicit::No,
        // an unrated song is neither, but Apple marks every explicit one
        None => Explicit::No,
        Some(_) => Explicit::Unknown,
    };
    recording.artwork = attributes.artwork.as_ref().map(cover);
    // a song the storefront cannot play comes without play parameters
    recording.availability = match attributes.play_params.is_some() {
        true => Availability::Available,
        false => Availability::Unavailable,
    };
    recording.link.clone_from(&attributes.url);
    recording.raw = raw.done();
    recording
}

/// Reads the data a public page is drawn from. A page in an unknown shape is `Changed`.
pub(super) fn page(html: &str) -> Result<Page, RetrieveError> {
    let start = html.find(PAGE_DATA).ok_or_else(|| changed("page data"))? + PAGE_DATA.len();
    let end = html[start..]
        .find("</script>")
        .ok_or_else(|| changed("page data end"))?
        + start;
    let data: Value = serde_json::from_str(&html[start..end]).map_err(|_| changed("page json"))?;
    let sections = data["data"][0]["data"]["sections"]
        .as_array()
        .ok_or_else(|| changed("page sections"))?;
    let section = |kind: &str| {
        sections
            .iter()
            .find(|section| section["itemKind"] == kind)
            .and_then(|section| section["items"].as_array())
    };
    let header = section("containerDetailHeaderLockup")
        .and_then(|items| items.first())
        .ok_or_else(|| changed("page header"))?;
    let rows = section("trackLockup").ok_or_else(|| changed("page rows"))?;
    Ok(Page {
        name: text(&header["title"]).ok_or_else(|| changed("page title"))?,
        owner: header["subtitleLinks"]
            .as_array()
            .and_then(|links| links.first())
            .and_then(|link| text(&link["title"])),
        artwork: header["artwork"]["dictionary"]["url"].as_str().map(sized),
        total: header["trackCount"]
            .as_u64()
            .and_then(|count| u32::try_from(count).ok()),
        rows: rows.iter().map(page_row).collect(),
    })
}

/// The catalog token the web player's script carries: the first signed token whose claims name
/// an apple.com origin and have not run out. It is read at run time, never kept in the source.
pub(super) fn token(script: &str, now: u64) -> Option<(String, u64)> {
    script.match_indices("eyJ").find_map(|(at, _)| {
        let rest = &script[at..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
            .unwrap_or(rest.len());
        let token = &rest[..end];
        let mut parts = token.split('.');
        let (_, claims, _) = (parts.next()?, parts.next()?, parts.next()?);
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(claims)
            .ok()?;
        let claims: Value = serde_json::from_slice(&claims).ok()?;
        let expires = claims["exp"].as_u64()?;
        let apple = claims["root_https_origin"]
            .to_string()
            .contains("apple.com");
        (apple && expires > now).then(|| (token.to_owned(), expires))
    })
}

/// A cover address at a fixed size, from the catalog's `{w}x{h}` template.
fn cover(artwork: &Artwork) -> String {
    sized(&artwork.url)
}

fn sized(template: &str) -> String {
    template
        .replace("{w}x{h}", COVER_SIZE)
        .replace("{f}", "jpg")
}

/// One row of a page's track list.
fn page_row(row: &Value) -> SourceRecording {
    let mut raw = Raw::default();
    let title = text(&row["title"]).unwrap_or_default();
    let mut recording = SourceRecording::new(0, title);
    let descriptor = &row["contentDescriptor"];
    let id = text(&descriptor["identifiers"]["storeAdamID"]);
    raw.maybe("storeAdamID", id.as_deref());
    raw.maybe("kind", descriptor["kind"].as_str());
    recording.id = id.map(|id| RecordingId::new(SourceKind::AppleMusic, id));
    recording.link = text(&descriptor["url"]);
    let artists: Vec<Credit> = row["subtitleLinks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|link| text(&link["title"]))
        .map(Credit::primary)
        .collect();
    raw.maybe("artistName", row["artistName"].as_str());
    recording.artists = match artists.is_empty() {
        true => text(&row["artistName"])
            .into_iter()
            .map(Credit::primary)
            .collect(),
        false => artists,
    };
    recording.album = row["tertiaryLinks"]
        .as_array()
        .and_then(|links| links.first())
        .and_then(|link| text(&link["title"]));
    raw.maybe("album", recording.album.as_deref());
    if let Some(ms) = row["duration"].as_u64().filter(|ms| *ms > 0) {
        raw.put("duration", ms);
        recording.duration = Some(Duration::from_millis(ms));
    }
    if let Some(explicit) = row["showExplicitBadge"].as_bool() {
        raw.put("showExplicitBadge", explicit);
        recording.explicit = match explicit {
            true => Explicit::Yes,
            false => Explicit::No,
        };
    }
    raw.maybe("composer", row["composer"].as_str());
    raw.maybe("trackNumber", row["trackNumber"].as_u64());
    raw.maybe("discNumber", row["discNumber"].as_u64());
    recording.artwork = row["artwork"]["dictionary"]["url"].as_str().map(sized);
    let disabled = row["isDisabled"].as_bool();
    raw.maybe("isDisabled", disabled);
    recording.availability = match disabled {
        Some(true) => Availability::Unavailable,
        Some(false) if recording.id.is_some() => Availability::Available,
        _ => Availability::Unknown,
    };
    recording.raw = raw.done();
    recording
}

/// The web player's main script a page loads, as a full address.
pub(super) fn script(html: &str) -> Option<String> {
    html.match_indices("src=\"").find_map(|(at, marker)| {
        let rest = &html[at + marker.len()..];
        let path = &rest[..rest.find('"')?];
        (path.starts_with("/assets/index") && path.ends_with(".js"))
            .then(|| format!("https://music.apple.com{path}"))
    })
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Logs which part of an Apple Music answer no longer has the shape the reader knows.
fn changed(part: &str) -> RetrieveError {
    log::warn!("import: apple music changed its {part}");
    RetrieveError::Changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let path = format!("{}/fixtures/apple/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn a_catalog_page_gives_songs_with_isrc_and_artist_lists() {
        let catalog = catalog(&fixture("amp_playlist.json")).ok().unwrap();
        let playlist = &catalog.data[0];
        assert_eq!(playlist.attributes.name.as_deref(), Some("Baby Sleep"));
        assert_eq!(playlist.attributes.track_count, Some(3));
        let tracks = playlist.relationships.tracks.as_ref().unwrap();
        assert!(tracks.next.is_some());
        let first = song(&tracks.data[0]);
        assert_eq!(first.primary(), Some("Fairy Dreams"));
        assert!(first.isrc.is_some());
        assert!(first.duration.is_some());
        assert!(first.year.is_some());
        assert_eq!(first.availability, Availability::Available);
        assert!(first.artwork.as_deref().unwrap().contains("1000x1000"));
    }

    #[test]
    fn a_song_without_play_parameters_is_kept_as_unavailable() {
        let catalog = catalog(&fixture("amp_tracks.json")).ok().unwrap();
        assert!(catalog.next.is_none());
        let last = song(&catalog.data[0]);
        assert_eq!(last.availability, Availability::Unavailable);
        assert!(!last.title.is_empty());
    }

    #[test]
    fn an_album_gives_its_songs_in_order() {
        let catalog = catalog(&fixture("amp_album.json")).ok().unwrap();
        let album = &catalog.data[0];
        let tracks = album.relationships.tracks.as_ref().unwrap();
        let first = song(&tracks.data[0]);
        assert_eq!(first.title, "Come Together");
        assert_eq!(first.isrc.as_ref().unwrap().as_str(), "GBAYE0601690");
        assert_eq!(first.year, Some(1969));
        assert_eq!(first.album.as_deref(), Some("Abbey Road (Remastered)"));
    }

    #[test]
    fn catalog_errors_are_typed() {
        assert!(matches!(
            catalog(&fixture("amp_404.json")),
            Err(RetrieveError::NotFound)
        ));
        assert!(matches!(catalog("<html>"), Err(RetrieveError::Changed)));
        // a page without its data is not an empty last page, though an empty list still is one
        assert!(matches!(catalog("{}"), Err(RetrieveError::Changed)));
        assert!(catalog(r#"{"data":[]}"#).is_ok_and(|page| page.data.is_empty()));
    }

    #[test]
    fn a_page_gives_its_count_rows_and_script() {
        let page = page(&fixture("page_playlist.html")).ok().unwrap();
        assert_eq!(page.name, "Baby Sleep");
        assert_eq!(page.owner.as_deref(), Some("Apple Music Kids"));
        assert_eq!(page.total, Some(4));
        assert_eq!(page.rows.len(), 3);
        assert_eq!(page.rows[0].primary(), Some("Fairy Dreams"));
        assert!(page.rows[0].album.is_some());
        assert_eq!(page.rows[2].availability, Availability::Unavailable);
        assert_eq!(
            script(&fixture("page_playlist.html")).as_deref(),
            Some("https://music.apple.com/assets/index~TEST0001.js")
        );
        assert!(
            read::completeness(
                page.rows.len(),
                page.total,
                None,
                music::import::Shortfall::SourceLimit
            )
            .is_short()
        );
    }

    #[test]
    fn an_album_page_row_takes_its_artist_name() {
        let page = page(&fixture("page_album.html")).ok().unwrap();
        assert_eq!(page.rows[0].title, "Come Together");
        assert_eq!(page.rows[0].primary(), Some("The Beatles"));
    }

    #[test]
    fn a_page_without_its_data_is_changed() {
        assert!(matches!(page("<html></html>"), Err(RetrieveError::Changed)));
        let renamed = fixture("page_playlist.html").replace("trackLockup", "songRow");
        assert!(matches!(page(&renamed), Err(RetrieveError::Changed)));
    }

    #[test]
    fn the_token_is_read_from_the_script_while_it_is_valid() {
        let script = fixture("script.js");
        let (token, expires) = token(&script, 1_800_000_000).unwrap();
        assert!(token.starts_with("eyJ") && token.split('.').count() == 3);
        assert_eq!(expires, 4_102_444_800);
        assert!(super::token(&script, 4_102_444_801).is_none());
        assert!(super::token("no token here", 0).is_none());
    }
}
