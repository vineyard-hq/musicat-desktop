//! Recognition and validation of public SoundCloud URLs and pagination links.

use reqwest::Url;

const API_HOST: &str = "api-v2.soundcloud.com";
const SHORT_HOST: &str = "on.soundcloud.com";
const PUBLIC_HOSTS: [&str; 3] = ["soundcloud.com", "www.soundcloud.com", "m.soundcloud.com"];
const PROFILE_TABS: [&str; 5] = ["tracks", "albums", "sets", "popular-tracks", "reposts"];
const RESERVED_ROOTS: [&str; 19] = [
    "discover",
    "search",
    "stream",
    "charts",
    "upload",
    "you",
    "settings",
    "notifications",
    "messages",
    "stations",
    "signin",
    "signup",
    "popular",
    "people",
    "pages",
    "terms-of-use",
    "imprint",
    "jobs",
    "pro",
];

/// What a search query parses as when it is a SoundCloud web address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ParsedLink {
    /// An `on.soundcloud.com` short link that must be expanded before resolving.
    Short(Url),
    /// A canonical public SoundCloud URL ready for `/resolve`.
    Canonical(CanonicalLink),
    /// A private SoundCloud share link or non-catalog SoundCloud page that must not be resolved.
    Ignored,
}

/// A normalized public SoundCloud URL and what it refers to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CanonicalLink {
    pub url: String,
    pub kind: LinkKind,
}

/// Whether a canonical URL resolves directly to an item or to a user's synthetic likes playlist.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LinkKind {
    Resource,
    UserLikes,
}

/// Recognizes a SoundCloud URL in a search query, returning `None` for plain text or other sites.
pub(super) fn parse_query_link(query: &str) -> Option<ParsedLink> {
    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let url = parse_candidate_url(trimmed)?;
    if !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if host == SHORT_HOST {
        return parse_short_url(url);
    }
    if PUBLIC_HOSTS.contains(&host.as_str()) {
        return classify_public_url(&url);
    }
    None
}

/// Validates the destination returned when expanding an `on.soundcloud.com` short link.
pub(super) fn parse_expanded_url(url: &Url) -> Option<ParsedLink> {
    if !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if !PUBLIC_HOSTS.contains(&host.as_str()) {
        return None;
    }
    classify_public_url(url)
}

/// Only follow a cursor for the same user and the same public collection.
pub(super) fn validate_next_href(raw: &str, path: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    if url.scheme() != "https"
        || url.host_str() != Some(API_HOST)
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    if url.path() != path || url.fragment().is_some() {
        return None;
    }
    Some(url.into())
}

/// Validates a SoundCloud `permalink_url` for a public user profile and returns its canonical
/// `https://soundcloud.com/<user>` address.
pub(super) fn canonical_user_permalink(raw: &str) -> Option<String> {
    let segments = public_permalink_segments(raw)?;
    match segments.as_slice() {
        [user] => Some(format!("https://soundcloud.com/{user}")),
        _ => None,
    }
}

/// Validates a SoundCloud user `permalink_url` and returns the canonical
/// `https://soundcloud.com/<user>/likes` address for their public likes playlist.
pub(super) fn canonical_likes_permalink(raw: &str) -> Option<String> {
    let user_url = canonical_user_permalink(raw)?;
    Some(format!("{user_url}/likes"))
}

/// Validates a SoundCloud `permalink_url` for a public track and returns its canonical
/// `https://soundcloud.com/<user>/<track>` address.
pub(super) fn canonical_track_permalink(raw: &str) -> Option<String> {
    let segments = public_permalink_segments(raw)?;
    match segments.as_slice() {
        [user, track]
            if !track.eq_ignore_ascii_case("likes")
                && !PROFILE_TABS
                    .iter()
                    .any(|tab| track.eq_ignore_ascii_case(tab)) =>
        {
            Some(format!("https://soundcloud.com/{user}/{track}"))
        }
        _ => None,
    }
}

/// Validates a SoundCloud `permalink_url` for a public album or playlist set and returns its
/// canonical `https://soundcloud.com/<user>/sets/<set>` address.
pub(super) fn canonical_set_permalink(raw: &str) -> Option<String> {
    let segments = public_permalink_segments(raw)?;
    match segments.as_slice() {
        [user, sets, slug] if sets.eq_ignore_ascii_case("sets") => {
            Some(format!("https://soundcloud.com/{user}/sets/{slug}"))
        }
        _ => None,
    }
}

fn parse_candidate_url(trimmed: &str) -> Option<Url> {
    if has_http_scheme(trimmed) {
        return Url::parse(trimmed).ok();
    }
    let (authority, _) = trimmed.split_once('/')?;
    let lower = authority.to_ascii_lowercase();
    if lower == SHORT_HOST || PUBLIC_HOSTS.contains(&lower.as_str()) {
        return Url::parse(&format!("https://{trimmed}")).ok();
    }
    None
}

fn has_http_scheme(value: &str) -> bool {
    value
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        || value
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
}

fn parse_short_url(mut url: Url) -> Option<ParsedLink> {
    let has_segment = url
        .path_segments()
        .is_some_and(|mut segments| segments.any(|segment| !segment.is_empty()));
    if !has_segment || has_secret_token_query(&url) {
        return Some(ParsedLink::Ignored);
    }
    url.set_scheme("https").ok()?;
    url.set_fragment(None);
    url.set_query(None);
    Some(ParsedLink::Short(url))
}

fn classify_public_url(url: &Url) -> Option<ParsedLink> {
    let segments: Vec<&str> = url
        .path_segments()
        .map(|parts| parts.filter(|part| !part.is_empty()).collect())
        .unwrap_or_default();
    if segments.is_empty() {
        return Some(ParsedLink::Ignored);
    }
    if has_secret_token_query(url) {
        return Some(ParsedLink::Ignored);
    }
    let root = segments[0].to_ascii_lowercase();
    if RESERVED_ROOTS.contains(&root.as_str()) {
        return Some(ParsedLink::Ignored);
    }
    let parsed = match segments.as_slice() {
        [user] => ParsedLink::Canonical(CanonicalLink {
            url: format!("https://soundcloud.com/{user}"),
            kind: LinkKind::Resource,
        }),
        [user, tab] if tab.eq_ignore_ascii_case("likes") => ParsedLink::Canonical(CanonicalLink {
            url: format!("https://soundcloud.com/{user}"),
            kind: LinkKind::UserLikes,
        }),
        [user, tab]
            if PROFILE_TABS
                .iter()
                .any(|known| tab.eq_ignore_ascii_case(known)) =>
        {
            ParsedLink::Canonical(CanonicalLink {
                url: format!("https://soundcloud.com/{user}"),
                kind: LinkKind::Resource,
            })
        }
        [user, track] => ParsedLink::Canonical(CanonicalLink {
            url: format!("https://soundcloud.com/{user}/{track}"),
            kind: LinkKind::Resource,
        }),
        [user, sets, playlist] if sets.eq_ignore_ascii_case("sets") => {
            ParsedLink::Canonical(CanonicalLink {
                url: format!("https://soundcloud.com/{user}/sets/{playlist}"),
                kind: LinkKind::Resource,
            })
        }
        // Rejects private share-token paths (`/user/track/s-...`, `/user/sets/name/s-...`)
        // and any other non-catalog SoundCloud sub-routes.
        _ => ParsedLink::Ignored,
    };
    Some(parsed)
}

fn has_secret_token_query(url: &Url) -> bool {
    url.query_pairs()
        .any(|(key, value)| key.eq_ignore_ascii_case("secret_token") && !value.trim().is_empty())
}

fn public_permalink_segments(raw: &str) -> Option<Vec<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let url = Url::parse(trimmed).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if !PUBLIC_HOSTS.contains(&host.as_str()) {
        return None;
    }
    let mut segments: Vec<String> = url.path_segments()?.map(str::to_owned).collect();
    if segments.last().is_some_and(String::is_empty) {
        segments.pop();
    }
    if segments.is_empty() || segments.iter().any(|segment| !is_safe_segment(segment)) {
        return None;
    }
    let root = segments[0].to_ascii_lowercase();
    if RESERVED_ROOTS.contains(&root.as_str()) {
        return None;
    }
    Some(segments)
}

fn is_safe_segment(segment: &str) -> bool {
    if segment.is_empty()
        || matches!(segment, "." | "..")
        || segment.bytes().any(|byte| byte.is_ascii_control())
    {
        return false;
    }
    let bytes = segment.as_bytes();
    for (index, &byte) in bytes.iter().enumerate() {
        if byte != b'%' {
            continue;
        }
        let Some(pair) = bytes.get(index + 1..index + 3) else {
            return false;
        };
        if !pair.iter().all(u8::is_ascii_hexdigit)
            || pair.eq_ignore_ascii_case(b"2f")
            || pair.eq_ignore_ascii_case(b"5c")
            || pair.eq_ignore_ascii_case(b"3f")
            || pair.eq_ignore_ascii_case(b"23")
        {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_public_resource_and_likes_links() {
        assert_eq!(
            parse_query_link("https://soundcloud.com/forss/soulhack?si=abc#t=10"),
            Some(ParsedLink::Canonical(CanonicalLink {
                url: "https://soundcloud.com/forss/soulhack".to_owned(),
                kind: LinkKind::Resource,
            }))
        );
        assert_eq!(
            parse_query_link("m.soundcloud.com/forss/sets/ecclesia/"),
            Some(ParsedLink::Canonical(CanonicalLink {
                url: "https://soundcloud.com/forss/sets/ecclesia".to_owned(),
                kind: LinkKind::Resource,
            }))
        );
        assert_eq!(
            parse_query_link("https://www.soundcloud.com/forss/likes?utm_source=web"),
            Some(ParsedLink::Canonical(CanonicalLink {
                url: "https://soundcloud.com/forss".to_owned(),
                kind: LinkKind::UserLikes,
            }))
        );
        assert_eq!(
            parse_query_link("https://soundcloud.com/forss/s-rank"),
            Some(ParsedLink::Canonical(CanonicalLink {
                url: "https://soundcloud.com/forss/s-rank".to_owned(),
                kind: LinkKind::Resource,
            }))
        );
    }

    #[test]
    fn upgrades_short_links_and_ignores_private_or_reserved_links() {
        assert_eq!(
            parse_query_link("http://on.soundcloud.com/AbCdE#frag"),
            Some(ParsedLink::Short(
                Url::parse("https://on.soundcloud.com/AbCdE").unwrap()
            ))
        );
        for ignored in [
            "https://soundcloud.com/forss/track/s-secret123",
            "https://soundcloud.com/forss/sets/private/s-secret123",
            "https://soundcloud.com/forss/track?secret_token=s-secret123",
            "https://soundcloud.com/you/likes",
            "https://soundcloud.com/discover",
            "https://soundcloud.com/",
        ] {
            assert_eq!(
                parse_query_link(ignored),
                Some(ParsedLink::Ignored),
                "{ignored}"
            );
        }
    }

    #[test]
    fn leaves_plain_queries_and_other_hosts_alone() {
        for query in [
            "forss soulhack",
            "soundcloud.com cool mix",
            "https://example.com/forss/soulhack",
            "https://user:pass@soundcloud.com/forss",
            "https://soundcloud.com:8443/forss",
        ] {
            assert_eq!(parse_query_link(query), None, "{query}");
        }
    }

    #[test]
    fn validates_likes_next_href_strictly() {
        assert_eq!(
            validate_next_href(
                "https://api-v2.soundcloud.com/users/183/track_likes?offset=abc&limit=200",
                "/users/183/track_likes",
            ),
            Some(
                "https://api-v2.soundcloud.com/users/183/track_likes?offset=abc&limit=200"
                    .to_owned()
            )
        );
        for bad in [
            "https://api-v2.soundcloud.com/users/183/tracks?offset=abc",
            "http://api-v2.soundcloud.com/users/183/track_likes?offset=abc",
            "https://evil.example/users/183/track_likes?offset=abc",
            "https://api-v2.soundcloud.com/users/999/track_likes?offset=abc",
            "https://api-v2.soundcloud.com:444/users/183/track_likes?offset=abc",
            "https://u:p@api-v2.soundcloud.com/users/183/track_likes?offset=abc",
        ] {
            assert_eq!(
                validate_next_href(bad, "/users/183/track_likes"),
                None,
                "{bad}"
            );
        }
    }

    #[test]
    fn validates_canonical_public_permalinks_by_kind() {
        assert_eq!(
            canonical_user_permalink("http://www.soundcloud.com/forss/").as_deref(),
            Some("https://soundcloud.com/forss")
        );
        assert_eq!(
            canonical_likes_permalink("https://m.soundcloud.com/forss").as_deref(),
            Some("https://soundcloud.com/forss/likes")
        );
        assert_eq!(
            canonical_track_permalink("https://soundcloud.com/forss/soulhack").as_deref(),
            Some("https://soundcloud.com/forss/soulhack")
        );
        assert_eq!(
            canonical_track_permalink("https://soundcloud.com/forss/s-rank").as_deref(),
            Some("https://soundcloud.com/forss/s-rank")
        );
        assert_eq!(
            canonical_set_permalink("https://m.soundcloud.com/forss/SETS/ecclesia/").as_deref(),
            Some("https://soundcloud.com/forss/sets/ecclesia")
        );

        // Cross-kind paths are rejected by the wrong kind validator.
        assert_eq!(
            canonical_user_permalink("https://soundcloud.com/forss/soulhack"),
            None
        );
        assert_eq!(
            canonical_track_permalink("https://soundcloud.com/forss"),
            None
        );
        assert_eq!(
            canonical_track_permalink("https://soundcloud.com/forss/sets/ecclesia"),
            None
        );
        assert_eq!(
            canonical_track_permalink("https://soundcloud.com/forss/likes"),
            None
        );
        assert_eq!(
            canonical_track_permalink("https://soundcloud.com/forss/tracks"),
            None
        );
        assert_eq!(
            canonical_set_permalink("https://soundcloud.com/forss/soulhack"),
            None
        );
        assert_eq!(
            canonical_likes_permalink("https://soundcloud.com/forss/likes"),
            None
        );

        // Private share links, credential-bearing URLs, off-host URLs and encoded delimiters
        // are rejected for every resource kind.
        for untrusted in [
            "https://soundcloud.com/forss/soulhack/s-secret123",
            "https://soundcloud.com/forss/sets/ecclesia/s-secret123",
            "https://soundcloud.com/forss/soulhack?secret_token=s-secret123",
            "https://soundcloud.com/forss/soulhack?client_id=abc",
            "https://soundcloud.com/forss/soulhack#frag",
            "https://user:pass@soundcloud.com/forss/soulhack",
            "https://soundcloud.com:8443/forss/soulhack",
            "https://on.soundcloud.com/AbCdE",
            "https://api-v2.soundcloud.com/tracks/291",
            "https://evil.example/forss/soulhack",
            "https://soundcloud.com/discover",
            "https://soundcloud.com/you/likes",
            "https://soundcloud.com/forss/soulhack%2Fs-secret123",
            "https://soundcloud.com/forss/soulhack%3Fsecret_token=1",
            "https://soundcloud.com//forss",
            "soundcloud.com/forss/soulhack",
        ] {
            assert_eq!(
                canonical_user_permalink(untrusted),
                None,
                "user {untrusted}"
            );
            assert_eq!(
                canonical_likes_permalink(untrusted),
                None,
                "likes {untrusted}"
            );
            assert_eq!(
                canonical_track_permalink(untrusted),
                None,
                "track {untrusted}"
            );
            assert_eq!(canonical_set_permalink(untrusted), None, "set {untrusted}");
        }
    }
}
