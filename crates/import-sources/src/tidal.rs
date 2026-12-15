//! Tidal links, recognised so a pasted one can be answered with the way that works: exporting
//! the list as a file. Tidal has no route without an account that reads a whole list: its web
//! player sits behind a bot check, and its embed lists rows without saying how many the list
//! holds, so a read through it could never be known to be whole.

use music::import::{ListKind, Recognised, SourceKind, SourceRef};
use music::link;
use reqwest::Url;

/// Hosts whose pages name a Tidal list.
const HOSTS: [&str; 3] = ["tidal.com", "listen.tidal.com", "embed.tidal.com"];

/// What a Tidal link names, so the import dialog can say that Tidal lists come in as exported
/// files. `tidal.link` short links answer `Follow`; follow them and ask again. `None` when the
/// link is not Tidal's or names no list.
pub fn recognise(url: &Url) -> Option<Recognised> {
    let host = link::host(url)?;
    if host == "tidal.link" {
        return Some(Recognised::Follow);
    }
    if !HOSTS.contains(&host) {
        return None;
    }
    let parts = link::segments(url);
    let parts = match parts.as_slice() {
        ["browse", rest @ ..] => rest,
        rest => rest,
    };
    let [kind, id, ..] = parts else {
        return None;
    };
    let list = match *kind {
        "playlist" | "playlists" if uuid(id) => ListKind::Playlist,
        "album" | "albums" if number(id) => ListKind::Album,
        "track" | "tracks" if number(id) => ListKind::Track,
        _ => return None,
    };
    Some(Recognised::Ref(SourceRef {
        kind: SourceKind::Tidal,
        list,
        id: (*id).to_ascii_lowercase(),
        region: None,
    }))
}

/// Whether `id` has the shape of a Tidal playlist id, a UUID.
fn uuid(id: &str) -> bool {
    id.len() == 36
        && id.char_indices().all(|(at, c)| match at {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

fn number(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAYLIST: &str = "36ea71a8-445e-41a4-82ab-6628c581535d";

    fn named(text: &str) -> Option<Recognised> {
        recognise(&link::pasted(text).unwrap())
    }

    fn reference(list: ListKind, id: &str) -> Option<Recognised> {
        Some(Recognised::Ref(SourceRef {
            kind: SourceKind::Tidal,
            list,
            id: id.to_owned(),
            region: None,
        }))
    }

    #[test]
    fn every_link_shape_is_recognised() {
        for text in [
            "https://tidal.com/playlist/36ea71a8-445e-41a4-82ab-6628c581535d",
            "https://tidal.com/browse/playlist/36ea71a8-445e-41a4-82ab-6628c581535d?u",
            "https://listen.tidal.com/playlist/36EA71A8-445E-41A4-82AB-6628C581535D",
            "https://embed.tidal.com/playlists/36ea71a8-445e-41a4-82ab-6628c581535d",
            "tidal.com/playlist/36ea71a8-445e-41a4-82ab-6628c581535d",
        ] {
            assert_eq!(
                named(text),
                reference(ListKind::Playlist, PLAYLIST),
                "{text}"
            );
        }
        assert_eq!(
            named("https://tidal.com/browse/album/77640617"),
            reference(ListKind::Album, "77640617")
        );
        assert_eq!(
            named("https://tidal.com/track/77640618/u"),
            reference(ListKind::Track, "77640618")
        );
        assert_eq!(named("https://tidal.link/AbCd"), Some(Recognised::Follow));
    }

    #[test]
    fn other_tidal_pages_are_not_lists() {
        assert_eq!(named("https://tidal.com/browse/artist/3346"), None);
        assert_eq!(named("https://tidal.com/playlist/not-a-uuid"), None);
        assert_eq!(named("https://tidal.com/"), None);
        assert_eq!(
            named("https://example.com/playlist/36ea71a8-445e-41a4-82ab-6628c581535d"),
            None
        );
    }
}
