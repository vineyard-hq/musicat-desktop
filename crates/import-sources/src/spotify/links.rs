//! Spotify links read into what they name: web addresses on `open.spotify.com` and
//! `play.spotify.com`, embed addresses, `spotify:` addresses and the short links of
//! `spotify.link`.

use music::import::{ListKind, Recognised, SourceKind, SourceRef};
use music::link;
use reqwest::Url;

/// Hosts whose links redirect to an `open.spotify.com` address. One that leads to the bare home
/// page names nothing, which the caller reports as a dead link.
const SHORT_HOSTS: [&str; 2] = ["spotify.link", "spotify.app.link"];
/// Hosts that serve Spotify's own pages.
const PAGE_HOSTS: [&str; 2] = ["open.spotify.com", "play.spotify.com"];
/// How long a Spotify id is: 22 characters of base 62.
const ID_LENGTH: usize = 22;

/// What a Spotify link names, from its text alone.
pub(super) fn recognise(url: &Url) -> Option<Recognised> {
    if url.scheme() == "spotify" {
        return uri(url.path()).map(Recognised::Ref);
    }
    let host = link::host(url)?;
    if SHORT_HOSTS.contains(&host) {
        return Some(Recognised::Follow);
    }
    if !PAGE_HOSTS.contains(&host) {
        return None;
    }
    let parts = link::segments(url);
    // `intl-de/…` and `embed/…` wrap the same path, and the legacy `user/{name}/playlist/{id}`
    // names the playlist alone
    let parts: Vec<&str> = parts
        .into_iter()
        .skip_while(|part| part.starts_with("intl-") || *part == "embed")
        .collect();
    let parts = match parts.as_slice() {
        ["user", _, rest @ ..] => rest,
        rest => rest,
    };
    match parts {
        [kind, id, ..] => named(kind, id).map(Recognised::Ref),
        _ => None,
    }
}

/// Reads the body of a `spotify:` address, such as `playlist:{id}` or the legacy
/// `user:{name}:playlist:{id}`.
fn uri(body: &str) -> Option<SourceRef> {
    let parts: Vec<&str> = body.split(':').collect();
    match parts.as_slice() {
        [kind, id] | ["user", _, kind, id] => named(kind, id),
        _ => None,
    }
}

/// The list a kind word and an id name, when both are Spotify's.
fn named(kind: &str, id: &str) -> Option<SourceRef> {
    let list = match kind {
        "playlist" => ListKind::Playlist,
        "album" => ListKind::Album,
        "track" => ListKind::Track,
        _ => return None,
    };
    is_id(id).then(|| SourceRef {
        kind: SourceKind::Spotify,
        list,
        id: id.to_owned(),
        region: None,
    })
}

/// Whether `id` has the shape of a Spotify id.
pub(super) fn is_id(id: &str) -> bool {
    id.len() == ID_LENGTH && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "37i9dQZF1DX4UtSsGT1Sbe";

    fn named(text: &str) -> Option<Recognised> {
        recognise(&link::pasted(text).unwrap())
    }

    fn list(list: ListKind) -> Option<Recognised> {
        Some(Recognised::Ref(SourceRef {
            kind: SourceKind::Spotify,
            list,
            id: ID.to_owned(),
            region: None,
        }))
    }

    #[test]
    fn every_link_shape_is_recognised() {
        let playlist = list(ListKind::Playlist);
        for text in [
            "https://open.spotify.com/playlist/37i9dQZF1DX4UtSsGT1Sbe",
            "https://open.spotify.com/playlist/37i9dQZF1DX4UtSsGT1Sbe?si=abc&pi=x",
            "https://open.spotify.com/intl-de/playlist/37i9dQZF1DX4UtSsGT1Sbe?si=abc",
            "https://open.spotify.com/embed/playlist/37i9dQZF1DX4UtSsGT1Sbe?utm_source=generator",
            "https://open.spotify.com/user/spotify/playlist/37i9dQZF1DX4UtSsGT1Sbe",
            "https://play.spotify.com/playlist/37i9dQZF1DX4UtSsGT1Sbe",
            "open.spotify.com/playlist/37i9dQZF1DX4UtSsGT1Sbe",
            "spotify:playlist:37i9dQZF1DX4UtSsGT1Sbe",
            "spotify:user:spotify:playlist:37i9dQZF1DX4UtSsGT1Sbe",
            "Listen to this! https://open.spotify.com/playlist/37i9dQZF1DX4UtSsGT1Sbe.",
        ] {
            assert_eq!(named(text), playlist, "{text}");
        }
        assert_eq!(
            named("https://open.spotify.com/album/37i9dQZF1DX4UtSsGT1Sbe"),
            list(ListKind::Album)
        );
        assert_eq!(
            named("spotify:track:37i9dQZF1DX4UtSsGT1Sbe"),
            list(ListKind::Track)
        );
    }

    #[test]
    fn short_links_are_followed_and_other_pages_are_not_lists() {
        assert_eq!(
            named("https://spotify.link/AbCdEf"),
            Some(Recognised::Follow)
        );
        assert_eq!(
            named("https://spotify.app.link/AbCdEf?_p=1"),
            Some(Recognised::Follow)
        );
        assert_eq!(named("https://open.spotify.com/"), None);
        assert_eq!(
            named("https://open.spotify.com/artist/37i9dQZF1DX4UtSsGT1Sbe"),
            None
        );
        assert_eq!(named("https://open.spotify.com/playlist/short"), None);
        assert_eq!(named("spotify:episode:37i9dQZF1DX4UtSsGT1Sbe"), None);
        assert_eq!(
            named("https://example.com/playlist/37i9dQZF1DX4UtSsGT1Sbe"),
            None
        );
    }
}
