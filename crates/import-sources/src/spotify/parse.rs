//! Spotify's answers read into recordings: the embed page, the server-rendered page, the web
//! player's paged queries, its per-song metadata and its script. Every reader checks for the
//! error shapes Spotify sends with status 200, and a shape it does not know is `Changed`.

use std::time::Duration;

use base64::Engine as _;
use music::import::{
    Availability, Credit, Explicit, Isrc, RecordingId, RetrieveError, SourceKind, SourceRecording,
};
use serde_json::Value;

use crate::read::{self, Raw};

/// The script tag that carries the embed page's data.
const NEXT_DATA: &str = r#"<script id="__NEXT_DATA__" type="application/json">"#;
/// The script tag that carries the server-rendered page's data, as base64 JSON.
const INITIAL_STATE: &str = r#"<script id="initialState" type="text/plain">"#;
/// How the embed joins the artists of a song: a comma and a no-break space. A comma inside a
/// name keeps an ordinary space, as in "Earth, Wind & Fire".
const ARTIST_JOIN: &str = ",\u{a0}";
/// What marks an explicit song in the web player's content ratings.
const EXPLICIT: &str = "CONTENT_RATING_EXPLICIT";
/// Where a cover's file id is served.
const IMAGE_HOST: &str = "https://i.scdn.co/image/";

/// What the embed page of a list or song holds: its name and cover, up to 100 rows with exact
/// lengths and explicit flags, and the anonymous token the page hands every visitor.
pub(super) struct Embed {
    pub name: String,
    pub owner: Option<String>,
    pub artwork: Option<String>,
    pub token: Option<String>,
    pub rows: Vec<SourceRecording>,
}

/// One page of a list as the server-rendered page or the web player's query gives it.
pub(super) struct Listing {
    pub name: String,
    pub owner: Option<String>,
    pub artwork: Option<String>,
    pub total: Option<u32>,
    /// Where the next page starts, or `None` at the end of the list.
    pub next: Option<u32>,
    pub rows: Vec<SourceRecording>,
}

/// Reads an embed page. An embed for a missing or private list answers 200 with a 404 inside.
pub(super) fn embed(html: &str) -> Result<Embed, RetrieveError> {
    let data = between(html, NEXT_DATA, "</script>").ok_or_else(|| changed("embed data"))?;
    let data: Value = serde_json::from_str(data).map_err(|_| changed("embed json"))?;
    let props = &data["props"]["pageProps"];
    match props["status"].as_u64() {
        Some(404) => return Err(RetrieveError::NotFound),
        Some(status) if status >= 500 => return Err(RetrieveError::Offline),
        Some(status) if status != 200 => return Err(changed("embed status")),
        _ => {}
    }
    let state = &props["state"];
    let entity = &state["data"]["entity"];
    let name = text(&entity["name"]).ok_or_else(|| changed("embed name"))?;
    let token = text(&state["settings"]["session"]["accessToken"]);
    let artwork = largest(&entity["coverArt"]["sources"])
        .or_else(|| largest(&entity["visualIdentity"]["image"]));
    let rows = match entity["type"].as_str() {
        Some("track") => vec![embed_song(entity)?],
        _ => entity["trackList"]
            .as_array()
            .ok_or_else(|| changed("embed track list"))?
            .iter()
            .enumerate()
            .map(|(at, row)| embed_row(at, row))
            .collect::<Result<_, _>>()?,
    };
    Ok(Embed {
        name,
        owner: text(&entity["subtitle"]),
        artwork,
        token,
        rows,
    })
}

/// Reads the base64 state of the server-rendered page of `uri`, such as
/// `spotify:playlist:{id}`. It holds the list's length and its first 30 rows with albums.
pub(super) fn page(html: &str, uri: &str) -> Result<Listing, RetrieveError> {
    let state = between(html, INITIAL_STATE, "</script>").ok_or_else(|| changed("page state"))?;
    let state = base64::engine::general_purpose::STANDARD
        .decode(state.trim())
        .map_err(|_| changed("page base64"))?;
    let state: Value = serde_json::from_slice(&state).map_err(|_| changed("page json"))?;
    let item = &state["entities"]["items"][uri];
    match item["__typename"].as_str() {
        Some("Playlist") => playlist(item),
        Some("Album") => album(item),
        Some("NotFound") => Err(RetrieveError::NotFound),
        None if item.is_null() => Err(RetrieveError::NotFound),
        _ => Err(changed("page item")),
    }
}

/// Reads the answer of the web player's playlist query, `data.playlistV2`.
pub(super) fn playlist_query(body: &str) -> Result<Listing, RetrieveError> {
    let union = query_union(body, "playlistV2")?;
    match union["__typename"].as_str() {
        Some("Playlist") => playlist(&union),
        _ => Err(union_error(&union)),
    }
}

/// Reads the answer of the web player's album query, `data.albumUnion`.
pub(super) fn album_query(body: &str) -> Result<Listing, RetrieveError> {
    let union = query_union(body, "albumUnion")?;
    match union["__typename"].as_str() {
        Some("Album") => album(&union),
        _ => Err(union_error(&union)),
    }
}

/// Adds what the web player's metadata of one song says to `recording`: the ISRC, the exact
/// length, the credits with their roles, the album with its artist, year and cover, and the
/// explicit flag. A body in an unknown shape, or one that names a song other than `gid`, leaves
/// the recording as it was. Answers whether anything the matcher reads changed, so a song
/// described before is not matched again for nothing.
pub(super) fn enrich(recording: &mut SourceRecording, body: &str, gid: &str) -> bool {
    let Ok(meta) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    if text(&meta["name"]).is_none() {
        return false;
    }
    // another song's ISRC would let the second look match the wrong recording
    if meta["gid"]
        .as_str()
        .is_some_and(|answered| !answered.eq_ignore_ascii_case(gid))
    {
        return false;
    }
    let read = |recording: &SourceRecording| {
        (
            recording.isrc.clone(),
            recording.duration,
            recording.explicit,
            recording.artists.clone(),
            recording.album.clone(),
            recording.album_artist.clone(),
            recording.year,
        )
    };
    let before = read(recording);
    let mut raw = Raw::default();
    let isrc = meta["external_id"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|id| id["type"] == "isrc")
        .and_then(|id| id["id"].as_str());
    raw.maybe("metadata.isrc", isrc);
    if let Some(isrc) = isrc.and_then(Isrc::new) {
        recording.isrc = Some(isrc);
    }
    if let Some(ms) = meta["duration"].as_u64().filter(|ms| *ms > 0) {
        raw.put("metadata.duration_ms", ms);
        recording.duration = Some(Duration::from_millis(ms));
    }
    // an answer without the flag says nothing about it, so the row's own flag stays
    if let Some(explicit) = meta["explicit"].as_bool() {
        raw.put("metadata.explicit", explicit);
        recording.explicit = match explicit {
            true => Explicit::Yes,
            false => Explicit::No,
        };
    }
    let credits: Vec<Credit> = meta["artist_with_role"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|artist| {
            let name = artist["artist_name"].as_str()?;
            let role = artist["role"].as_str().unwrap_or_default();
            raw.put("metadata.artist_with_role", format!("{name} ({role})"));
            match role {
                "ARTIST_ROLE_MAIN_ARTIST" => Some(Credit::primary(name)),
                "ARTIST_ROLE_FEATURED_ARTIST" => Some(Credit::featured(name)),
                _ => None,
            }
        })
        .collect();
    if credits
        .iter()
        .any(|credit| credit.role == music::import::Role::Primary)
    {
        recording.artists = credits;
    }
    let album = &meta["album"];
    if let Some(name) = text(&album["name"]) {
        raw.put("metadata.album", &name);
        recording.album = Some(name);
    }
    if let Some(artist) = album["artist"]
        .as_array()
        .and_then(|artists| artists.first())
        .and_then(|artist| text(&artist["name"]))
    {
        recording.album_artist = Some(artist);
    }
    if let Some(year) = album["date"]["year"]
        .as_i64()
        .and_then(|year| i32::try_from(year).ok())
    {
        raw.put("metadata.year", year);
        recording.year = Some(year);
    }
    raw.maybe("metadata.label", album["label"].as_str());
    raw.maybe("metadata.version_title", meta["version_title"].as_str());
    raw.maybe("metadata.original_title", meta["original_title"].as_str());
    raw.maybe("metadata.number", meta["number"].as_u64());
    raw.maybe("metadata.disc_number", meta["disc_number"].as_u64());
    raw.maybe("metadata.popularity", meta["popularity"].as_u64());
    if let Some(file) = album["cover_group"]["image"]
        .as_array()
        .into_iter()
        .flatten()
        .max_by_key(|image| image["width"].as_u64().unwrap_or(0))
        .and_then(|image| image["file_id"].as_str())
    {
        recording.artwork = Some(format!("{IMAGE_HOST}{file}"));
    }
    recording.raw.extend(raw.done());
    read(recording) != before
}

/// The persisted-query id the web player's script gives `operation`, such as `queryPlaylist`.
/// Spotify changes these ids with its releases, so they are read from the script at run time.
pub(super) fn query_id(script: &str, operation: &str) -> Option<String> {
    let marker = format!(r#""{operation}","query",""#);
    let start = script.find(&marker)? + marker.len();
    let id = script.get(start..start + 64)?;
    id.bytes()
        .all(|byte| byte.is_ascii_hexdigit())
        .then(|| id.to_owned())
}

/// The address of the web player's main script named by a server-rendered page.
pub(super) fn script(html: &str) -> Option<String> {
    link_addresses(html).find(|address| {
        address.ends_with(".js")
            && address.contains("/mobile-web-player/mobile-web-player.")
            && address.starts_with("https://open.spotifycdn.com/")
    })
}

/// The id a `spotify:track:{id}` address names.
pub(super) fn track_id(uri: &str) -> Option<&str> {
    uri.strip_prefix("spotify:track:")
        .filter(|id| super::links::is_id(id))
}

/// The 32 hex digits of the number a base-62 Spotify id spells, as the metadata service takes it.
pub(super) fn gid(id: &str) -> Option<String> {
    let mut number: u128 = 0;
    for byte in id.bytes() {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'z' => byte - b'a' + 10,
            b'A'..=b'Z' => byte - b'A' + 36,
            _ => return None,
        };
        number = number.checked_mul(62)?.checked_add(u128::from(digit))?;
    }
    Some(format!("{number:032x}"))
}

/// A playlist object, the same in the page's state and the web player's query.
fn playlist(item: &Value) -> Result<Listing, RetrieveError> {
    let name = text(&item["name"]).ok_or_else(|| changed("playlist name"))?;
    let content = &item["content"];
    let items = content["items"]
        .as_array()
        .ok_or_else(|| changed("playlist items"))?;
    Ok(Listing {
        name,
        owner: text(&item["ownerV2"]["data"]["name"]),
        artwork: item["images"]["items"]
            .as_array()
            .and_then(|images| images.first())
            .and_then(|image| largest(&image["sources"])),
        total: count(&content["totalCount"]),
        next: count(&content["pagingInfo"]["nextOffset"]),
        rows: items
            .iter()
            .map(|item| playlist_row(&item["itemV3"]["data"]))
            .collect(),
    })
}

/// An album object, the same in the page's state and the web player's query.
fn album(item: &Value) -> Result<Listing, RetrieveError> {
    let name = text(&item["name"]).ok_or_else(|| changed("album name"))?;
    let tracks = &item["tracksV2"];
    let items = tracks["items"]
        .as_array()
        .ok_or_else(|| changed("album items"))?;
    let artist = item["artists"]["items"]
        .as_array()
        .and_then(|artists| artists.first())
        .and_then(|artist| text(&artist["profile"]["name"]));
    let artwork = largest(&item["coverArt"]["sources"]);
    let year = item["date"]["year"]
        .as_i64()
        .and_then(|year| i32::try_from(year).ok());
    let rows = items
        .iter()
        .map(|row| {
            let mut recording = album_row(&row["track"]);
            recording.album = Some(name.clone());
            recording.album_artist.clone_from(&artist);
            recording.artwork.clone_from(&artwork);
            recording.year = year;
            recording
        })
        .collect();
    Ok(Listing {
        owner: artist,
        name,
        artwork,
        total: count(&tracks["totalCount"]),
        next: count(&tracks["pagingInfo"]["nextOffset"]),
        rows,
    })
}

/// One playlist row, `itemV3.data`. A row that is no longer a song, such as a removed one,
/// is kept as an unavailable recording in its place.
fn playlist_row(data: &Value) -> SourceRecording {
    let mut raw = Raw::default();
    let uri = text(&data["uri"]);
    let identity = &data["identityTrait"];
    let title = text(&identity["name"]).unwrap_or_default();
    let mut recording = SourceRecording::new(0, title);
    raw.maybe("uri", uri.as_deref());
    raw.maybe("typename", data["__typename"].as_str());
    raw.maybe("type", data["entityTypeTrait"]["type"].as_str());
    recording.id = uri
        .as_deref()
        .and_then(track_id)
        .map(|id| RecordingId::new(SourceKind::Spotify, id));
    recording.link = recording
        .id
        .as_ref()
        .map(|id| format!("https://open.spotify.com/track/{}", id.id));
    recording.artists = identity["contributors"]["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|artist| {
            raw.maybe("artist_uri", artist["uri"].as_str());
            text(&artist["name"]).map(Credit::primary)
        })
        .collect();
    let parent = &identity["contentHierarchyParent"];
    recording.album = text(&parent["identityTrait"]["name"]);
    raw.maybe("album", recording.album.as_deref());
    raw.maybe("album_uri", parent["uri"].as_str());
    let experience = &data["consumptionExperienceTrait"];
    if let Some(seconds) = experience["duration"]["seconds"].as_u64() {
        raw.put("duration_seconds", seconds);
        recording.duration = Some(Duration::from_secs(seconds));
    }
    if let Some(ratings) = experience["contentRatings"].as_array() {
        let explicit = ratings.iter().any(|rating| rating == EXPLICIT);
        raw.put("explicit", explicit);
        recording.explicit = match explicit {
            true => Explicit::Yes,
            false => Explicit::No,
        };
    }
    recording.availability = playability(&data["playability"], &mut raw);
    if data["__typename"] != "Entity" || recording.id.is_none() {
        recording.availability = Availability::Unavailable;
    }
    recording.artwork =
        largest(&data["visualIdentityTrait"]["squareCoverImage"]["image"]["data"]["sources"]);
    recording.raw = raw.done();
    recording
}

/// One album row, `tracksV2.items[].track`.
fn album_row(track: &Value) -> SourceRecording {
    let mut raw = Raw::default();
    let uri = text(&track["uri"]);
    let mut recording = SourceRecording::new(0, text(&track["name"]).unwrap_or_default());
    raw.maybe("uri", uri.as_deref());
    recording.id = uri
        .as_deref()
        .and_then(track_id)
        .map(|id| RecordingId::new(SourceKind::Spotify, id));
    recording.link = recording
        .id
        .as_ref()
        .map(|id| format!("https://open.spotify.com/track/{}", id.id));
    recording.artists = track["artists"]["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|artist| text(&artist["profile"]["name"]).map(Credit::primary))
        .collect();
    if let Some(ms) = track["duration"]["totalMilliseconds"].as_u64() {
        raw.put("duration_ms", ms);
        recording.duration = Some(Duration::from_millis(ms));
    }
    recording.explicit = match &track["contentRatingV2"] {
        Value::Null => Explicit::No,
        rating => match rating.to_string().contains("EXPLICIT") {
            true => Explicit::Yes,
            false => Explicit::Unknown,
        },
    };
    raw.maybe("track_number", track["trackNumber"].as_u64());
    raw.maybe("disc_number", track["discNumber"].as_u64());
    recording.availability = playability(&track["playability"], &mut raw);
    if recording.id.is_none() {
        recording.availability = Availability::Unavailable;
    }
    recording.raw = raw.done();
    recording
}

/// One row of an embed's track list.
fn embed_row(at: usize, row: &Value) -> Result<SourceRecording, RetrieveError> {
    let mut raw = Raw::default();
    let title = text(&row["title"]).ok_or_else(|| changed("embed row title"))?;
    let mut recording = SourceRecording::new(at as u32, title);
    let uri = text(&row["uri"]);
    raw.maybe("uri", uri.as_deref());
    raw.maybe("uid", row["uid"].as_str());
    recording.id = uri
        .as_deref()
        .and_then(track_id)
        .map(|id| RecordingId::new(SourceKind::Spotify, id));
    recording.link = recording
        .id
        .as_ref()
        .map(|id| format!("https://open.spotify.com/track/{}", id.id));
    if let Some(subtitle) = row["subtitle"].as_str() {
        raw.put("subtitle", subtitle);
        recording.artists = subtitle
            .split(ARTIST_JOIN)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(Credit::primary)
            .collect();
    }
    if let Some(ms) = row["duration"].as_u64().filter(|ms| *ms > 0) {
        raw.put("duration_ms", ms);
        recording.duration = Some(Duration::from_millis(ms));
    }
    if let Some(explicit) = row["isExplicit"].as_bool() {
        raw.put("explicit", explicit);
        recording.explicit = match explicit {
            true => Explicit::Yes,
            false => Explicit::No,
        };
    }
    raw.maybe("playability_reason", row["playabilityReason"].as_str());
    recording.availability = match row["isPlayable"].as_bool() {
        Some(true) if recording.id.is_some() => Availability::Available,
        Some(_) => Availability::Unavailable,
        None => Availability::Unknown,
    };
    recording.raw = raw.done();
    Ok(recording)
}

/// The single song of a track embed, whose artists come as a list.
fn embed_song(entity: &Value) -> Result<SourceRecording, RetrieveError> {
    let mut recording = embed_row(0, entity)?;
    recording.artists = entity["artists"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|artist| text(&artist["name"]).map(Credit::primary))
        .collect();
    recording.year = entity["releaseDate"]["isoString"]
        .as_str()
        .and_then(read::year);
    Ok(recording)
}

/// Whether a `playability` object says the song plays, keeping its reason.
fn playability(value: &Value, raw: &mut Raw) -> Availability {
    raw.maybe("playability_reason", value["reason"].as_str());
    match value["playable"].as_bool() {
        Some(true) => Availability::Available,
        Some(false) => Availability::Unavailable,
        None => Availability::Unknown,
    }
}

/// The object a web player query answered with under `key`, after checking for the errors
/// array it sends with status 200.
fn query_union(body: &str, key: &str) -> Result<Value, RetrieveError> {
    let mut answer: Value = serde_json::from_str(body).map_err(|_| changed("query json"))?;
    if answer["data"][key].is_null() {
        if let Some(errors) = answer["errors"].as_array() {
            log::warn!("import: spotify query answered errors: {errors:?}");
        }
        return Err(changed("query data"));
    }
    Ok(answer["data"][key].take())
}

/// The error a union that is not the asked-for object stands for.
fn union_error(union: &Value) -> RetrieveError {
    match union["__typename"].as_str() {
        Some("NotFound") => RetrieveError::NotFound,
        Some("GenericError") => {
            log::warn!("import: spotify query failed: {}", union["message"]);
            RetrieveError::Offline
        }
        _ => changed("query union"),
    }
}

/// The address of the widest image in a `sources` list.
fn largest(sources: &Value) -> Option<String> {
    sources
        .as_array()?
        .iter()
        .max_by_key(|source| {
            source["width"]
                .as_u64()
                .or_else(|| source["maxWidth"].as_u64())
                .unwrap_or(0)
        })
        .and_then(|source| text(&source["url"]))
}

/// A non-empty string field.
fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn count(value: &Value) -> Option<u32> {
    value.as_u64().and_then(|count| u32::try_from(count).ok())
}

/// The text between `start` and the next `end` in `page`.
fn between<'a>(page: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let from = page.find(start)? + start.len();
    let to = page[from..].find(end)? + from;
    Some(&page[from..to])
}

/// Every address a page loads a script or a link from.
fn link_addresses(html: &str) -> impl Iterator<Item = String> + '_ {
    html.match_indices("src=\"").filter_map(|(at, marker)| {
        let rest = &html[at + marker.len()..];
        rest.find('"').map(|end| rest[..end].to_owned())
    })
}

/// Logs which part of a Spotify answer no longer has the shape the reader knows.
fn changed(part: &str) -> RetrieveError {
    log::warn!("import: spotify changed its {part}");
    RetrieveError::Changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let path = format!("{}/fixtures/spotify/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn an_embed_gives_rows_with_exact_lengths_and_the_token() {
        let embed = embed(&fixture("embed_playlist.html")).ok().unwrap();
        assert_eq!(embed.name, "All Out 80s");
        assert_eq!(embed.owner.as_deref(), Some("Spotify"));
        assert_eq!(embed.token.as_deref(), Some("TEST-TOKEN-NOT-REAL"));
        assert!(embed.artwork.is_some());
        assert_eq!(embed.rows.len(), 3);
        let first = &embed.rows[0];
        assert_eq!(first.title, "Hungry Like the Wolf - 2009 Remaster");
        assert_eq!(first.primary(), Some("Duran Duran"));
        assert_eq!(first.duration, Some(Duration::from_millis(220626)));
        assert_eq!(first.explicit, Explicit::No);
        assert_eq!(first.availability, Availability::Available);
        assert_eq!(first.id.as_ref().unwrap().id, "39lSeqnyjZJejRuaREfyLL");
        assert_eq!(embed.rows[2].availability, Availability::Unavailable);
        assert_eq!(embed.rows[2].position, 2);
    }

    #[test]
    fn a_404_inside_a_success_page_is_not_found() {
        assert!(matches!(
            embed(&fixture("embed_404.html")),
            Err(RetrieveError::NotFound)
        ));
    }

    #[test]
    fn a_page_that_lost_its_data_is_changed_not_empty() {
        assert!(matches!(
            embed("<html><body>new player</body></html>"),
            Err(RetrieveError::Changed)
        ));
        let renamed = fixture("embed_playlist.html").replace("trackList", "tracks");
        assert!(matches!(embed(&renamed), Err(RetrieveError::Changed)));
        assert!(matches!(
            page("<html></html>", "spotify:playlist:x"),
            Err(RetrieveError::Changed)
        ));
        assert!(matches!(
            playlist_query(r#"{"errors":[{"message":"PersistedQueryNotFound"}]}"#),
            Err(RetrieveError::Changed)
        ));
    }

    #[test]
    fn the_embed_splits_artists_on_its_own_join_only() {
        let row = serde_json::json!({
            "uri": "spotify:track:39lSeqnyjZJejRuaREfyLL",
            "title": "September",
            "subtitle": "Earth, Wind & Fire,\u{a0}Tyler, The Creator",
            "duration": 215000,
            "isPlayable": true
        });
        let recording = embed_row(0, &row).ok().unwrap();
        assert_eq!(
            recording.artists,
            vec![
                Credit::primary("Earth, Wind & Fire"),
                Credit::primary("Tyler, The Creator")
            ]
        );
    }

    #[test]
    fn a_track_embed_gives_its_artist_list_and_year() {
        let embed = embed(&fixture("embed_track.html")).ok().unwrap();
        assert_eq!(embed.rows.len(), 1);
        assert_eq!(embed.rows[0].primary(), Some("Rick Astley"));
        assert_eq!(embed.rows[0].year, Some(1987));
    }

    #[test]
    fn a_query_page_gives_albums_the_total_and_where_to_go_next() {
        let page = playlist_query(&fixture("pathfinder_playlist.json"))
            .ok()
            .unwrap();
        assert_eq!(page.name, "RapCaviar");
        assert_eq!(page.total, Some(50));
        assert_eq!(page.next, Some(3));
        assert_eq!(page.rows.len(), 3);
        let first = &page.rows[0];
        assert!(first.album.is_some());
        assert_eq!(first.explicit, Explicit::Yes);
        assert!(first.duration.is_some());
        assert!(first.artwork.is_some());
        let guests = &page.rows[1];
        assert!(guests.artists.len() > 1);
        assert!(guests.raw.iter().any(|(key, _)| key == "album_uri"));
    }

    #[test]
    fn a_missing_list_in_a_query_is_not_found() {
        assert!(matches!(
            playlist_query(
                r#"{"data":{"playlistV2":{"__typename":"NotFound","message":"Object not found"}}}"#
            ),
            Err(RetrieveError::NotFound)
        ));
    }

    #[test]
    fn a_removed_row_is_kept_as_unavailable() {
        let row = serde_json::json!({
            "__typename": "NotFound",
            "uri": "spotify:track:39lSeqnyjZJejRuaREfyLL",
        });
        let recording = playlist_row(&row);
        assert_eq!(recording.availability, Availability::Unavailable);
        assert!(recording.id.is_some());
    }

    #[test]
    fn an_album_query_gives_its_rows_the_album() {
        let page = album_query(&fixture("pathfinder_album.json")).ok().unwrap();
        assert_eq!(page.name, "Abbey Road (Remastered 2009)");
        assert_eq!(page.total, Some(17));
        let first = &page.rows[0];
        assert_eq!(first.album.as_deref(), Some("Abbey Road (Remastered 2009)"));
        assert_eq!(first.album_artist.as_deref(), Some("The Beatles"));
        assert_eq!(first.year, Some(1969));
        assert_eq!(first.explicit, Explicit::No);
        assert!(first.duration.is_some());
    }

    #[test]
    fn the_server_page_gives_the_total_and_the_first_rows() {
        let listing = page(
            &fixture("page_playlist.html"),
            "spotify:playlist:37i9dQZF1DX4UtSsGT1Sbe",
        )
        .ok()
        .unwrap();
        assert_eq!(listing.total, Some(150));
        assert_eq!(listing.rows.len(), 2);
        assert_eq!(
            listing.rows[0].album.as_deref(),
            Some("Rio (Collector's Edition)")
        );
        assert_eq!(
            script(&fixture("page_playlist.html")).as_deref(),
            Some(
                "https://open.spotifycdn.com/cdn/build/mobile-web-player/mobile-web-player.0123abcd.js"
            )
        );
    }

    #[test]
    fn metadata_adds_the_isrc_roles_and_album() {
        let mut recording = SourceRecording::new(0, "Ya Hit");
        assert!(enrich(&mut recording, &fixture("metadata_track.json"), GID));
        assert_eq!(recording.isrc.as_ref().unwrap().as_str(), "USSM12605494");
        assert_eq!(recording.duration, Some(Duration::from_millis(214000)));
        assert_eq!(recording.explicit, Explicit::Yes);
        assert_eq!(recording.primary(), Some("Future"));
        assert!(recording.album.is_some());
        assert!(recording.year.is_some());
        // the same metadata again adds nothing
        assert!(!enrich(
            &mut recording,
            &fixture("metadata_track.json"),
            GID
        ));
        assert!(!enrich(&mut SourceRecording::new(0, "x"), "{}", GID));
    }

    const GID: &str = "e958efc0fa334ec192b065f39755f319";

    #[test]
    fn metadata_for_another_song_is_not_taken() {
        let mut recording = SourceRecording::new(0, "Ya Hit");
        let other = "00000000000000000000000000000001";
        assert!(!enrich(
            &mut recording,
            &fixture("metadata_track.json"),
            other
        ));
        assert!(recording.isrc.is_none());
    }

    #[test]
    fn metadata_without_the_explicit_flag_keeps_the_rows_own() {
        let mut recording = SourceRecording::new(0, "Ya Hit");
        recording.explicit = Explicit::Yes;
        assert!(enrich(
            &mut recording,
            r#"{"name":"Ya Hit","duration":214000}"#,
            GID
        ));
        assert_eq!(recording.explicit, Explicit::Yes);
        assert!(enrich(
            &mut recording,
            r#"{"name":"Ya Hit","explicit":false}"#,
            GID
        ));
        assert_eq!(recording.explicit, Explicit::No);
    }

    #[test]
    fn a_query_id_is_read_from_the_script() {
        let script = format!(
            r#"let a=new r.l("queryAlbum","query","{}",null),b=new r.l("queryPlaylist","query","{}",null)"#,
            "a".repeat(64),
            "0123456789abcdef".repeat(4)
        );
        assert_eq!(query_id(&script, "queryAlbum"), Some("a".repeat(64)));
        assert_eq!(
            query_id(&script, "queryPlaylist"),
            Some("0123456789abcdef".repeat(4))
        );
        assert_eq!(query_id(&script, "queryTrack"), None);
    }

    #[test]
    fn a_base62_id_becomes_a_gid() {
        // the gid the metadata service answered with for this song
        assert_eq!(
            gid("76jR5C9oKb1DJR3rab6dGV").as_deref(),
            Some("e958efc0fa334ec192b065f39755f319")
        );
        assert_eq!(
            gid("0000000000000000000000").as_deref(),
            Some("00000000000000000000000000000000")
        );
        assert_eq!(gid("not-an-id"), None);
    }
}
