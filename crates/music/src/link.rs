//! Links to a provider's pages read back into what they point at, and the one fetch a short
//! link needs before it can be read.

use std::sync::OnceLock;
use std::time::Duration;

use reqwest::Url;

/// How long a short link may take to answer before it is given up on.
const TIMEOUT: Duration = Duration::from_secs(10);
/// How many redirects a short link may take, the same as reqwest's default policy.
const REDIRECTS: usize = 10;
/// How much of a short link's page is read when its address alone does not say where it goes.
const PAGE_LIMIT: usize = 2 * 1024 * 1024;
/// What ends an address written into a page.
const ADDRESS_END: [char; 7] = ['"', '\'', '<', '>', '\\', ' ', '`'];
/// Hosts of music services a link is recognised on even when pasted without its scheme.
const KNOWN_HOSTS: [&str; 19] = [
    "open.spotify.com",
    "play.spotify.com",
    "spotify.link",
    "spotify.app.link",
    "music.apple.com",
    "itunes.apple.com",
    "apple.co",
    "music.youtube.com",
    "youtube.com",
    "youtu.be",
    "soundcloud.com",
    "on.soundcloud.com",
    "deezer.com",
    "link.deezer.com",
    "deezer.page.link",
    "dzr.page.link",
    "tidal.com",
    "listen.tidal.com",
    "tidal.link",
];
/// The hosts a short link may start on, by service, and the hosts its redirects may lead
/// through, a host's subdomains included. A link is followed only within its own service, so
/// no request goes to a host its service does not answer from.
const SERVICES: [(&[&str], &[&str]); 6] = [
    (
        &["spotify.link", "spotify.app.link"],
        &["spotify.link", "spotify.app.link", "spotify.com"],
    ),
    (
        &["link.deezer.com", "deezer.page.link", "dzr.page.link"],
        &["deezer.com", "deezer.page.link", "dzr.page.link"],
    ),
    (&["apple.co"], &["apple.co", "apple.com"]),
    (&["on.soundcloud.com"], &["soundcloud.com"]),
    (
        &["youtu.be", "youtube.com", "music.youtube.com"],
        &["youtu.be", "youtube.com"],
    ),
    (&["tidal.link"], &["tidal.link", "tidal.com"]),
];
/// What may close a sentence or wrap a link in pasted text without being part of the link.
const WRAPPING: [char; 14] = [
    '.', ',', ';', ':', '!', '?', ')', '(', ']', '[', '"', '\'', '<', '>',
];

/// What a link points at, in the ids its provider's client takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Linked {
    /// A public catalogue URL whose kind and id are known only after resolution.
    Guest(String),
    Track(String),
    Album(String),
    Artist(String),
    Playlist(String),
    User(String),
    /// A link whose destination id must be resolved from a redirect or page metadata.
    Short,
}

impl Linked {
    /// Resolve a guest address through its session's catalogue. Never guess the kind
    /// from the URL slug or fall back to a text search for the title.
    pub async fn resolve(self, client: &dyn crate::MusicApi) -> Option<Self> {
        let Self::Guest(url) = self else {
            return Some(self);
        };
        let found = client.search_all(&url).await;
        if let Some(track) = found.tracks.ok().and_then(|rows| rows.into_iter().next()) {
            return Some(Self::Track(track.id?.to_string()));
        }
        if let Some(album) = found.albums.ok().and_then(|rows| rows.into_iter().next()) {
            return Some(Self::Album(album.id.to_string()));
        }
        if let Some(list) = found
            .playlists
            .ok()
            .and_then(|rows| rows.into_iter().next())
        {
            return Some(Self::Playlist(list.id.to_string()));
        }
        found
            .artists
            .ok()?
            .into_iter()
            .next()
            .map(|artist| Self::Artist(artist.id.to_string()))
    }
}

/// Where a short link led: the address it ended at and the start of the page there, since some
/// short links answer with a page that names the target instead of redirecting to it.
pub struct Followed {
    pub address: String,
    pub page: String,
    /// Whether the page came whole: the host refused it for now, with a server error or a
    /// throttle, or its body broke off before its end or the most that is read. A page that did not
    /// come whole says nothing about whether the link leads anywhere.
    pub whole: bool,
}

/// Why a short link could not be followed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unfollowed {
    /// The link's host could not be reached, or the request failed on the way.
    Unreachable,
    /// The link is not an https address of a service's short link, or it redirects off https,
    /// off its service's hosts or round in circles, so it leads nowhere it could be read from.
    Dead,
}

/// Reads `link` as a web address or an address in a provider's own scheme. Whatever does not
/// parse is no link at all.
pub fn address(link: &str) -> Option<Url> {
    Url::parse(link.trim()).ok()
}

/// The first link in pasted text, such as the address in "Check out this playlist!
/// https://…". A link may be a web address or a `spotify:` address. Punctuation that ends the
/// sentence around it is left off, and a known music service's address pasted without its
/// scheme is read as https.
pub fn pasted(text: &str) -> Option<Url> {
    text.split_whitespace().find_map(|word| {
        let lowered = word.to_ascii_lowercase();
        let start = ["https://", "http://", "spotify:"]
            .iter()
            .filter_map(|scheme| lowered.find(scheme))
            .min();
        let link = match start {
            Some(start) => word[start..].trim_end_matches(WRAPPING).to_owned(),
            None => {
                let bare = word.trim_matches(WRAPPING);
                let host = bare.split(['/', '?', '#']).next()?.to_ascii_lowercase();
                let host = host
                    .strip_prefix("www.")
                    .or_else(|| host.strip_prefix("m."))
                    .unwrap_or(&host);
                if !KNOWN_HOSTS.contains(&host) {
                    return None;
                }
                format!("https://{bare}")
            }
        };
        address(&link).filter(|url| match url.scheme() {
            "http" | "https" => url.host_str().is_some(),
            scheme => scheme == "spotify" && url.path().contains(':'),
        })
    })
}

/// A pasted SoundCloud address belongs exclusively to its public catalogue.
pub fn soundcloud(text: &str) -> bool {
    address(text)
        .or_else(|| address(&format!("https://{}", text.trim())))
        .is_some_and(|url| {
            matches!(url.scheme(), "https" | "http")
                && matches!(host(&url), Some("soundcloud.com" | "on.soundcloud.com"))
        })
}

/// The host of a web address without its `www.` or `m.`, so a provider matches one name.
pub fn host(url: &Url) -> Option<&str> {
    let host = url.host_str()?;
    Some(
        host.strip_prefix("www.")
            .or_else(|| host.strip_prefix("m."))
            .unwrap_or(host),
    )
}

/// The non-empty parts of an address's path.
pub fn segments(url: &Url) -> Vec<&str> {
    url.path_segments()
        .map(|parts| parts.filter(|part| !part.is_empty()).collect())
        .unwrap_or_default()
}

/// The value of `key` in an address's query, when it has a non-empty one.
pub fn query(url: &Url, key: &str) -> Option<String> {
    url.query_pairs()
        .find(|(name, value)| name == key && !value.is_empty())
        .map(|(_, value)| value.into_owned())
}

/// Fetches an https short link, following its redirects, and reads the start of the page it
/// ends at. Nothing but https is ever fetched, so a redirect to any other scheme fails the follow.
pub async fn follow(link: &str) -> Option<Followed> {
    follow_to(link).await.ok()
}

/// Like [`follow`], saying why a link could not be followed: a host that cannot be reached is
/// [`Unfollowed::Unreachable`], and a link that is no https address on a service's short-link
/// host, or whose redirects leave https or that service's hosts or loop, is
/// [`Unfollowed::Dead`], the first without being contacted.
pub async fn follow_to(link: &str) -> Result<Followed, Unfollowed> {
    let url = address(link)
        .filter(|url| url.scheme() == "https" && service(url).is_some())
        .and_then(follow_address)
        .ok_or(Unfollowed::Dead)?;
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    let client = CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(TIMEOUT)
                .redirect(reqwest::redirect::Policy::custom(https_only))
                .build()
                .ok()
        })
        .as_ref()
        .ok_or(Unfollowed::Unreachable)?;
    let mut response = client.get(url).send().await.map_err(|error| {
        let dead = error.is_redirect() || error.is_builder();
        log::warn!("links: cannot follow a short link: {}", error.without_url());
        match dead {
            true => Unfollowed::Dead,
            false => Unfollowed::Unreachable,
        }
    })?;
    let address = response.url().to_string();
    let status = response.status();
    let mut whole = !status.is_server_error() && status != reqwest::StatusCode::TOO_MANY_REQUESTS;
    let mut page = Vec::new();
    while page.len() < PAGE_LIMIT {
        match response.chunk().await {
            Ok(Some(chunk)) => page.extend_from_slice(&chunk),
            Ok(None) => break,
            Err(error) => {
                log::warn!(
                    "links: a short link's page broke off: {}",
                    error.without_url()
                );
                whole = false;
                break;
            }
        }
    }
    Ok(Followed {
        address,
        page: String::from_utf8_lossy(&page).into_owned(),
        whole,
    })
}

/// Every https address written out in `page`, in the order they appear.
pub fn addresses(page: &str) -> impl Iterator<Item = &str> {
    page.match_indices("https://").map(|(at, _)| {
        let rest = &page[at..];
        let end = rest.find(ADDRESS_END).unwrap_or(rest.len());
        &rest[..end]
    })
}

/// Resolves YouTube Music handles on YouTube, whose page exposes the channel id.
/// Other addresses retain their original host, path and query.
fn follow_address(mut url: Url) -> Option<Url> {
    if host(&url) == Some("music.youtube.com")
        && segments(&url)
            .first()
            .is_some_and(|part| part.starts_with('@') && part.len() > 1)
    {
        url.set_host(Some("www.youtube.com")).ok()?;
    }
    Some(url)
}

/// The hosts a short link starting at `url` may lead through, when `url` is on a service's
/// short-link host.
fn service(url: &Url) -> Option<&'static [&'static str]> {
    let host = host(url)?;
    SERVICES
        .iter()
        .find(|(starts, _)| starts.contains(&host))
        .map(|(_, hosts)| *hosts)
}

/// Whether a redirect from the short link `first` to `next` stays on https and on the hosts of
/// the short link's service.
fn stays_within(first: &Url, next: &Url) -> bool {
    let Some((hosts, host)) = service(first).zip(next.host_str()) else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    next.scheme() == "https"
        && hosts.iter().any(|allowed| {
            host == *allowed
                || host
                    .strip_suffix(allowed)
                    .is_some_and(|sub| sub.ends_with('.'))
        })
}

/// Follows a redirect only to another https address of the short link's own service and only
/// within `REDIRECTS` hops.
fn https_only(attempt: reqwest::redirect::Attempt) -> reqwest::redirect::Action {
    let within = attempt
        .previous()
        .first()
        .is_some_and(|first| stays_within(first, attempt.url()));
    if !within {
        attempt.error("redirect leaves the short link's service")
    } else if attempt.previous().len() > REDIRECTS {
        attempt.error("too many redirects")
    } else {
        attempt.follow()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(text: &str) -> Option<String> {
        pasted(text).map(String::from)
    }

    #[test]
    fn a_link_that_is_no_https_address_is_dead_without_a_request() {
        for link in [
            "http://apple.co/abc",
            "ftp://link.deezer.com/s/1",
            "not a link",
            // no short link of a service
            "https://example.com/abc",
            "https://bit.ly/abc",
            "https://evil.spotify.link.example.com/abc",
        ] {
            let followed = futures::executor::block_on(follow_to(link));
            assert_eq!(followed.err(), Some(Unfollowed::Dead), "{link}");
        }
    }

    #[test]
    fn a_short_link_is_followed_only_through_its_own_services_hosts() {
        let url = |text: &str| Url::parse(text).unwrap();
        let within = |from: &str, to: &str| stays_within(&url(from), &url(to));
        assert!(within(
            "https://spotify.link/abc",
            "https://spotify.app.link/abc?_p=1"
        ));
        assert!(within(
            "https://spotify.app.link/abc",
            "https://open.spotify.com/playlist/37i9"
        ));
        assert!(within(
            "https://link.deezer.com/s/30abc",
            "https://www.deezer.com/en/playlist/908622995"
        ));
        assert!(within(
            "https://apple.co/3xYz",
            "https://music.apple.com/us/playlist/pl.u-1"
        ));
        // every short-link host the Deezer reader knows is followed, an old Firebase one too
        assert!(within(
            "https://dzr.page.link/abc",
            "https://www.deezer.com/en/playlist/908622995"
        ));
        assert!(within(
            "https://deezer.page.link/abc",
            "https://dzr.page.link/abc?d=1"
        ));
        assert!(within(
            "https://on.soundcloud.com/AbCdE",
            "https://m.soundcloud.com/artist/sets/mix"
        ));
        assert!(within(
            "https://www.youtube.com/@handle",
            "https://consent.youtube.com/m?continue=1"
        ));
        // another service, a lookalike host, plain http or no short link at the start
        assert!(!within(
            "https://spotify.link/abc",
            "https://www.deezer.com/x"
        ));
        assert!(!within(
            "https://spotify.link/abc",
            "https://notspotify.com/x"
        ));
        assert!(!within(
            "https://apple.co/3xYz",
            "https://apple.com.example.net/x"
        ));
        assert!(!within("https://apple.co/3xYz", "http://music.apple.com/x"));
        assert!(!within(
            "https://example.com/abc",
            "https://open.spotify.com/x"
        ));
    }

    #[test]
    fn the_first_link_is_taken_from_share_text() {
        assert_eq!(
            link(
                "Check out this playlist! https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M?si=abc."
            ),
            Some("https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M?si=abc".to_owned())
        );
        assert_eq!(
            link("(https://soundcloud.com/artist/sets/mix), and https://youtu.be/x"),
            Some("https://soundcloud.com/artist/sets/mix".to_owned())
        );
        assert_eq!(
            link("listen:https://music.youtube.com/playlist?list=PL1"),
            Some("https://music.youtube.com/playlist?list=PL1".to_owned())
        );
    }

    #[test]
    fn a_spotify_address_is_a_link() {
        assert_eq!(
            link("spotify:playlist:37i9dQZF1DXcBWIGoYBM5M"),
            Some("spotify:playlist:37i9dQZF1DXcBWIGoYBM5M".to_owned())
        );
        assert_eq!(link("spotify: is great"), None);
    }

    #[test]
    fn a_known_host_without_its_scheme_is_read_as_https() {
        assert_eq!(
            link("open.spotify.com/album/4aawyAB9vmqN3uQ7FjRGTy"),
            Some("https://open.spotify.com/album/4aawyAB9vmqN3uQ7FjRGTy".to_owned())
        );
        assert_eq!(
            link("www.deezer.com/en/playlist/908622995!"),
            Some("https://www.deezer.com/en/playlist/908622995".to_owned())
        );
        assert_eq!(link("example.com/playlist/1"), None);
        assert_eq!(link("just some words."), None);
    }
}
