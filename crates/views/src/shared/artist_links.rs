use gpui::{Hsla, SharedString};
use music::{ArtistRef, SavedArtist};
use router::{Destination, navigate};
use state::{Musicat, Peek, Spot};
use ui::{InlineLink, InlineLinks, Pin, PinKind};

use crate::shared::ahead::rest;
use crate::shared::menus::{CardMenu, Item};
use crate::shared::shelved::routed;

/// What separates the artists of a credit line, as providers and the library write it.
const SEPARATOR: &str = ", ";

/// Artist names as links, the way every page lists the artists of a track or an album.
pub(crate) trait ArtistLinks {
    /// Links each of `artists` to its page. A right click opens the artist's menu and a drag
    /// hauls a pin of the artist. `fallback` shows when the list is empty, and when it names
    /// more artists than the list, the names left out show as plain text between the links.
    fn artists(
        id: impl Into<SharedString>,
        artists: &[ArtistRef],
        fallback: impl Into<SharedString>,
        color: Hsla,
    ) -> Self;

    /// Like `artists`, but keeps only the first `limit` items of the line, counting a run of
    /// plain names as one, for a caption too narrow to show the rest.
    fn artists_up_to(
        id: impl Into<SharedString>,
        artists: &[ArtistRef],
        fallback: impl Into<SharedString>,
        color: Hsla,
        limit: usize,
    ) -> Self;
}

impl ArtistLinks for InlineLinks {
    fn artists(
        id: impl Into<SharedString>,
        artists: &[ArtistRef],
        fallback: impl Into<SharedString>,
        color: Hsla,
    ) -> Self {
        Self::artists_up_to(id, artists, fallback, color, usize::MAX)
    }

    fn artists_up_to(
        id: impl Into<SharedString>,
        artists: &[ArtistRef],
        fallback: impl Into<SharedString>,
        color: Hsla,
        limit: usize,
    ) -> Self {
        let fallback = fallback.into();
        InlineLinks::new(id, credited(artists, &fallback, limit), fallback, color)
            .on_click(|id, cx| navigate(Destination::Artist(id), cx))
            .on_rest(|id, resting, cx| rest(Peek::Artist(routed(&id)), Spot::Link, resting, cx))
            .on_secondary(|link, event, window, cx| {
                let Some(id) = link.value.as_deref().map(routed) else {
                    return;
                };
                let musicat = Musicat::global(cx);
                let artist = musicat
                    .library
                    .read(cx)
                    .artist(&id)
                    .cloned()
                    .unwrap_or_else(|| SavedArtist {
                        id,
                        name: link.label.to_string(),
                        ..SavedArtist::default()
                    });
                let playback = musicat.playback.clone();
                CardMenu::opener(Item::Artist(artist), playback)(event, window, cx);
            })
            .pin_with(|link, cx| {
                let id = routed(link.value.as_deref()?);
                let library = Musicat::global(cx).library.read(cx);
                let cover = library.artist(&id).and_then(|artist| artist.cover.clone());
                Some(Pin::new(PinKind::Artist, id.to_string(), link.label.as_ref()).cover(cover))
            })
    }
}

/// The links of a credit line whose structured artists are `artists` and whose full text is
/// `line`. When every artist appears whole and in order between ", " separators, the text no
/// artist claims stays as plain, unlinked items, so a credit the structure lost still shows. Any
/// other line, such as one joined with " & ", shows the artists alone. Only the first `limit`
/// links are kept, counted after the matching so a plain name keeps its place.
fn credited(artists: &[ArtistRef], line: &str, limit: usize) -> Vec<InlineLink> {
    let linked = |artist: &ArtistRef| {
        InlineLink::new(
            artist.name.clone(),
            artist.id.clone().map(|id| id.text().into()),
        )
    };
    // with no artists the line is the fallback itself, which the links draw on their own
    if artists.is_empty() {
        return Vec::new();
    }
    let mut links = Vec::new();
    let mut plain = String::new();
    let mut pending = artists.iter().peekable();
    let mut rest = line;
    while !rest.is_empty() {
        let after = pending
            .peek()
            .filter(|artist| !artist.name.is_empty())
            .and_then(|artist| rest.strip_prefix(artist.name.as_str()))
            .filter(|after| after.is_empty() || after.starts_with(SEPARATOR));
        if let Some(after) = after {
            if !plain.is_empty() {
                links.push(InlineLink::new(std::mem::take(&mut plain), None));
            }
            links.extend(pending.next().map(linked));
            rest = after.strip_prefix(SEPARATOR).unwrap_or(after);
            continue;
        }
        // unknown names stay one run of text, since a comma inside one cannot be told apart
        let (unknown, after) = rest.split_once(SEPARATOR).unwrap_or((rest, ""));
        if !plain.is_empty() && !unknown.is_empty() {
            plain.push_str(SEPARATOR);
        }
        plain.push_str(unknown);
        rest = after;
    }
    if pending.peek().is_some() {
        return artists.iter().take(limit).map(linked).collect();
    }
    if !plain.is_empty() {
        links.push(InlineLink::new(plain, None));
    }
    links.truncate(limit);
    links
}

#[cfg(test)]
mod tests {
    use music::ItemId;

    use super::*;

    fn artist(name: &str) -> ArtistRef {
        ArtistRef {
            name: name.to_owned(),
            id: Some(ItemId::provider(name)),
            ..ArtistRef::default()
        }
    }

    fn shown(artists: &[ArtistRef], line: &str) -> Vec<(String, bool)> {
        credited(artists, line, usize::MAX)
            .into_iter()
            .map(|link| (link.label.to_string(), link.value.is_some()))
            .collect()
    }

    #[test]
    fn keeps_a_credit_the_structure_lost() {
        let label = |name: &str, linked| (name.to_owned(), linked);
        assert_eq!(
            shown(&[artist("A")], "A, B"),
            [label("A", true), label("B", false)]
        );
        assert_eq!(
            shown(&[artist("B")], "A, C, B"),
            [label("A, C", false), label("B", true)]
        );
        assert_eq!(
            shown(&[artist("Earth, Wind & Fire")], "Earth, Wind & Fire, B"),
            [label("Earth, Wind & Fire", true), label("B", false)]
        );
    }

    #[test]
    fn caps_after_matching() {
        let shown = credited(&[artist("A"), artist("C"), artist("D")], "A, B, C, D", 3)
            .into_iter()
            .map(|link| (link.label.to_string(), link.value.is_some()))
            .collect::<Vec<_>>();
        let label = |name: &str, linked| (name.to_owned(), linked);
        assert_eq!(
            shown,
            [label("A", true), label("B", false), label("C", true)]
        );
    }

    #[test]
    fn links_only_whole_names_in_order() {
        let alone = |names: &[&str]| {
            names
                .iter()
                .map(|name| (name.to_string(), true))
                .collect::<Vec<_>>()
        };
        assert_eq!(shown(&[artist("A")], "AB, C"), alone(&["A"]));
        assert_eq!(
            shown(&[artist("A"), artist("B")], "A & B"),
            alone(&["A", "B"])
        );
        assert_eq!(
            shown(&[artist("A"), artist("B")], "B, A"),
            alone(&["A", "B"])
        );
        assert_eq!(shown(&[artist("A"), artist("B")], ""), alone(&["A", "B"]));
        assert_eq!(shown(&[], "A, B"), alone(&[]));
    }
}
