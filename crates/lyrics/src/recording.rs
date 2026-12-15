//! Whether a hit's title and album name the same recording as the track asked about, read with
//! the version vocabulary of [`music::version`]. A label that only changes mastering or packaging,
//! such as a remaster, and the music video tag YouTube adds to almost every upload say nothing
//! about the recording, so neither counts.

use music::LyricsQuery;
use music::version::{self, Version};

/// Whether a hit names a version the queried track does not, such as a live take for a studio
/// track or a sped-up upload, so its timing belongs to another recording. A hit that names no
/// version is never apart, since sources often drop the label.
pub(crate) fn apart(query: &LyricsQuery, title: &str, album: Option<&str>) -> bool {
    let asked = asked(query);
    named(title, album)
        .into_iter()
        .any(|version| !asked.contains(&version))
}

/// Whether a hit names exactly the versions the queried track does, so it is known to be the
/// same recording rather than merely not another one.
pub(crate) fn confirmed(query: &LyricsQuery, title: &str, album: Option<&str>) -> bool {
    named(title, album) == asked(query)
}

fn asked(query: &LyricsQuery) -> Vec<Version> {
    named(&query.title, query.album.as_deref())
}

/// The versions a title and album name that make a different recording, in a fixed order.
fn named(title: &str, album: Option<&str>) -> Vec<Version> {
    version::versions(title, album.unwrap_or_default())
        .into_iter()
        .filter(|version| !version.keeps_recording() && *version != Version::Video)
        .collect()
}
