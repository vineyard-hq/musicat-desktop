//! What a pasted link names for an import, read from its text alone. Links of the services
//! Musicat plays itself are read here; the other services' adapters recognise their own.

use reqwest::Url;

use super::{ListKind, SourceKind, SourceRef};
use crate::link;

/// The fewest characters a short link's code is taken to have. A shorter one is still being
/// typed, and following it would only lead nowhere.
const SHORT_CODE: usize = 6;

/// What an import makes of a link before asking anything over the network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pasted {
    /// A list of YouTube Music or YouTube, read through the account's own catalogue.
    Native(SourceRef),
    /// A SoundCloud address, a short one included. Only its public catalogue can say what it
    /// names.
    SoundCloud(String),
    /// A mix YouTube puts together anew each time it is opened, which has no list to import.
    Mix,
    /// A link of a service Musicat has no reader for.
    Elsewhere(SourceKind),
}

/// Reads `url` as a link an import knows, or `None` when it names nothing to import. A watch
/// link that also names a list imports the list.
pub fn read(url: &Url) -> Option<Pasted> {
    if url.scheme() == "spotify" {
        return Some(Pasted::Elsewhere(SourceKind::Spotify));
    }
    if !matches!(url.scheme(), "https" | "http") {
        return None;
    }
    let host = link::host(url)?;
    let youtube = match host {
        "music.youtube.com" => Some(SourceKind::YouTubeMusic),
        "youtube.com" | "youtu.be" => Some(SourceKind::YouTube),
        _ => None,
    };
    if let Some(kind) = youtube {
        return youtube_list(url, host, kind);
    }
    if link::soundcloud(url.as_str()) {
        return Some(Pasted::SoundCloud(url.to_string()));
    }
    elsewhere(host).map(Pasted::Elsewhere)
}

/// Reads `url` as one song of YouTube Music or YouTube, the video of a watch link even when it
/// also names a list, or `None` when it names no single song. A line of a playlist file is one
/// song, so it reads its address with this rather than [`read`].
pub fn song(url: &Url) -> Option<SourceRef> {
    if !matches!(url.scheme(), "https" | "http") {
        return None;
    }
    let host = link::host(url)?;
    let kind = match host {
        "music.youtube.com" => SourceKind::YouTubeMusic,
        "youtube.com" | "youtu.be" => SourceKind::YouTube,
        _ => return None,
    };
    let segments = link::segments(url);
    let id = match (host, segments.as_slice()) {
        ("youtu.be", [id, ..]) => (*id).to_owned(),
        (_, ["watch", ..]) => link::query(url, "v")?,
        _ => return None,
    };
    Some(SourceRef {
        kind,
        list: ListKind::Track,
        id,
        region: None,
    })
}

/// What a YouTube Music or YouTube address names: its list when it names one, else a browse
/// page's playlist or album, else one video.
fn youtube_list(url: &Url, host: &str, kind: SourceKind) -> Option<Pasted> {
    let named = |list: ListKind, id: &str| {
        Pasted::Native(SourceRef {
            kind,
            list,
            id: id.to_owned(),
            region: None,
        })
    };
    if let Some(list) = link::query(url, "list") {
        return Some(match mix(&list) {
            true => Pasted::Mix,
            false => named(ListKind::Playlist, &list),
        });
    }
    let segments = link::segments(url);
    if host == "youtu.be" {
        return segments.first().map(|id| named(ListKind::Track, id));
    }
    match segments.as_slice() {
        ["watch", ..] => link::query(url, "v").map(|id| named(ListKind::Track, &id)),
        ["browse", id, ..] => {
            if let Some(list) = id.strip_prefix("VL") {
                // a mix's browse page is the same mix as its `list=` link
                Some(match mix(list) {
                    true => Pasted::Mix,
                    false => named(ListKind::Playlist, list),
                })
            } else if id.starts_with("MPREb_") {
                Some(named(ListKind::Album, id))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Whether `named`, a list of a service Musicat plays, has an id of the whole length its kind
/// takes, so it is worth asking about. A link still being typed names a shorter id, and asking
/// for it only fails. A video id has 11 characters and an album's 17; a playlist id's length
/// depends on its prefix, and one of a prefix not known here counts as whole.
pub fn complete(named: &SourceRef) -> bool {
    let id = named.id.as_str();
    let shaped = !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    shaped
        && match named.list {
            ListKind::Track => id.len() == 11,
            ListKind::Album => id.len() == 17,
            ListKind::Playlist | ListKind::Likes => whole_list_id(id),
        }
}

/// Whether a SoundCloud address names a whole page: a short link with its code, or an account's
/// address with a track, a set or its likes after the account's name.
pub fn soundcloud_complete(address: &str) -> bool {
    let Some(url) = link::address(address) else {
        return false;
    };
    let segments = link::segments(&url);
    let short = matches!(link::host(&url), Some("on.soundcloud.com" | "snd.sc"));
    match short {
        true => !segments.is_empty(),
        false => segments.len() >= 2,
    }
}

/// Whether a short link of a service with a reader carries its whole code, such as
/// `spotify.link/{code}`, `link.deezer.com/s/{code}` or `apple.co/{code}`, so following it is
/// worth one request. A code is at least [`SHORT_CODE`] letters, digits, dashes or underscores.
pub fn short_complete(address: &str) -> bool {
    let Some(url) = link::address(address) else {
        return false;
    };
    link::segments(&url).last().is_some_and(|code| {
        code.len() >= SHORT_CODE
            && code
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    })
}

/// Whether a YouTube playlist id has the length its prefix takes.
fn whole_list_id(id: &str) -> bool {
    let after = |prefix: &str| {
        id.get(..prefix.len())
            .filter(|head| *head == prefix)
            .map(|_| id.len() - prefix.len())
    };
    if let Some(rest) = after("RDCLAK5uy_").or_else(|| after("OLAK5uy_")) {
        return rest == 33;
    }
    if let Some(rest) = after("PL") {
        return rest == 16 || rest >= 32;
    }
    if let Some(rest) = ["UU", "FL", "UL", "PU"].into_iter().find_map(after) {
        return rest == 22;
    }
    id.len() >= 2
}

/// Whether a YouTube list id names a mix made on the spot rather than a saved list. Curated
/// lists share the mixes' `RD` prefix but go on with `CLAK`.
fn mix(list: &str) -> bool {
    list.starts_with("RD") && !list.starts_with("RDCLAK")
}

/// The service a link of a service without a reader belongs to.
fn elsewhere(host: &str) -> Option<SourceKind> {
    match host {
        "open.spotify.com" | "play.spotify.com" | "spotify.link" | "spotify.app.link" => {
            Some(SourceKind::Spotify)
        }
        "music.apple.com" | "itunes.apple.com" | "apple.co" => Some(SourceKind::AppleMusic),
        "deezer.com" | "link.deezer.com" | "deezer.page.link" | "dzr.page.link" => {
            Some(SourceKind::Deezer)
        }
        "tidal.com" | "listen.tidal.com" | "tidal.link" => Some(SourceKind::Tidal),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_link_is_whole_only_with_its_code() {
        assert!(short_complete("https://spotify.link/AbCdEf"));
        assert!(short_complete(
            "https://link.deezer.com/s/30Gq2bvCJv8xdHzSGn6Xa"
        ));
        assert!(short_complete("https://apple.co/3xYzAbC"));
        assert!(!short_complete("https://spotify.link/"));
        assert!(!short_complete("https://spotify.link/AbC"));
        assert!(!short_complete("https://link.deezer.com/s"));
        assert!(!short_complete("https://apple.co"));
    }

    fn read_text(text: &str) -> Option<Pasted> {
        read(&link::pasted(text)?)
    }

    fn native(kind: SourceKind, list: ListKind, id: &str) -> Option<Pasted> {
        Some(Pasted::Native(SourceRef {
            kind,
            list,
            id: id.to_owned(),
            region: None,
        }))
    }

    #[test]
    fn a_watch_link_with_a_list_imports_the_list() {
        assert_eq!(
            read_text(
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PLx0sYbCqOb8TBPRdmBHs5Iftvv9TPboYG&index=3"
            ),
            native(
                SourceKind::YouTube,
                ListKind::Playlist,
                "PLx0sYbCqOb8TBPRdmBHs5Iftvv9TPboYG"
            )
        );
        assert_eq!(
            read_text("https://youtu.be/dQw4w9WgXcQ?list=PL1"),
            native(SourceKind::YouTube, ListKind::Playlist, "PL1")
        );
        assert_eq!(
            read_text("https://music.youtube.com/watch?v=dQw4w9WgXcQ"),
            native(SourceKind::YouTubeMusic, ListKind::Track, "dQw4w9WgXcQ")
        );
    }

    #[test]
    fn mixes_are_refused_but_curated_lists_are_not() {
        assert_eq!(
            read_text("https://music.youtube.com/watch?v=abc&list=RDAMVMabc"),
            Some(Pasted::Mix)
        );
        assert_eq!(
            read_text("https://www.youtube.com/playlist?list=RDTMAK5uy_x"),
            Some(Pasted::Mix)
        );
        assert_eq!(
            read_text("https://music.youtube.com/browse/VLRDAMVMdQw4w9WgXcQ"),
            Some(Pasted::Mix)
        );
        assert_eq!(
            read_text(
                "https://music.youtube.com/browse/VLRDCLAK5uy_kmPRjHDECIcuVwnKsx2Ng7fyNgFKWNJFs"
            ),
            native(
                SourceKind::YouTubeMusic,
                ListKind::Playlist,
                "RDCLAK5uy_kmPRjHDECIcuVwnKsx2Ng7fyNgFKWNJFs"
            )
        );
        assert_eq!(
            read_text(
                "https://music.youtube.com/playlist?list=RDCLAK5uy_kmPRjHDECIcuVwnKsx2Ng7fyNgFKWNJFs"
            ),
            native(
                SourceKind::YouTubeMusic,
                ListKind::Playlist,
                "RDCLAK5uy_kmPRjHDECIcuVwnKsx2Ng7fyNgFKWNJFs"
            )
        );
    }

    #[test]
    fn browse_pages_name_playlists_and_albums() {
        assert_eq!(
            read_text("https://music.youtube.com/browse/VLPL123"),
            native(SourceKind::YouTubeMusic, ListKind::Playlist, "PL123")
        );
        assert_eq!(
            read_text("music.youtube.com/browse/MPREb_abc"),
            native(SourceKind::YouTubeMusic, ListKind::Album, "MPREb_abc")
        );
        assert_eq!(read_text("https://music.youtube.com/browse/UC123"), None);
    }

    #[test]
    fn soundcloud_and_other_services_are_told_apart() {
        assert_eq!(
            read_text("Listen: https://on.soundcloud.com/abc123"),
            Some(Pasted::SoundCloud(
                "https://on.soundcloud.com/abc123".to_owned()
            ))
        );
        assert_eq!(
            read_text("https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M"),
            Some(Pasted::Elsewhere(SourceKind::Spotify))
        );
        assert_eq!(
            read_text("spotify:album:4aawyAB9vmqN3uQ7FjRGTy"),
            Some(Pasted::Elsewhere(SourceKind::Spotify))
        );
        assert_eq!(
            read_text("https://music.apple.com/us/album/x/1"),
            Some(Pasted::Elsewhere(SourceKind::AppleMusic))
        );
        assert_eq!(
            read_text("https://www.deezer.com/en/playlist/908622995"),
            Some(Pasted::Elsewhere(SourceKind::Deezer))
        );
        assert_eq!(
            read_text("https://tidal.com/browse/playlist/1"),
            Some(Pasted::Elsewhere(SourceKind::Tidal))
        );
        assert_eq!(read_text("https://example.com/playlist/1"), None);
    }

    fn named(list: ListKind, id: &str) -> SourceRef {
        SourceRef {
            kind: SourceKind::YouTubeMusic,
            list,
            id: id.to_owned(),
            region: None,
        }
    }

    #[test]
    fn only_an_id_of_its_whole_length_is_worth_asking_about() {
        let playlist = "PLx0sYbCqOb8TBPRdmBHs5Iftvv9TPboYG";
        assert!(complete(&named(ListKind::Playlist, playlist)));
        for typed in 1..playlist.len() {
            let partial = &playlist[..typed];
            // the old 16-character ids are whole too
            let whole = typed == 18;
            assert_eq!(
                complete(&named(ListKind::Playlist, partial)),
                whole,
                "{partial}"
            );
        }
        assert!(complete(&named(
            ListKind::Playlist,
            "RDCLAK5uy_kmPRjHDECIcuVwnKsx2Ng7fyNgFKWNJFs"
        )));
        assert!(!complete(&named(ListKind::Playlist, "RDCLAK5uy_kmPRjHD")));
        assert!(complete(&named(ListKind::Playlist, "LM")));
        assert!(complete(&named(ListKind::Track, "dQw4w9WgXcQ")));
        assert!(!complete(&named(ListKind::Track, "dQw4w9WgX")));
        assert!(!complete(&named(ListKind::Track, "dQw4w9WgXc!")));
        assert!(complete(&named(ListKind::Album, "MPREb_4pL8gzRtw1p")));
        assert!(!complete(&named(ListKind::Album, "MPREb_4pL8")));
    }

    #[test]
    fn a_soundcloud_address_is_whole_once_it_names_more_than_an_account() {
        assert!(soundcloud_complete(
            "https://soundcloud.com/daftpunk/one-more-time"
        ));
        assert!(soundcloud_complete(
            "https://soundcloud.com/daftpunk/sets/discovery"
        ));
        assert!(soundcloud_complete("https://on.soundcloud.com/abc123"));
        assert!(!soundcloud_complete("https://soundcloud.com/daftpunk"));
        assert!(!soundcloud_complete("https://on.soundcloud.com/"));
    }
}
