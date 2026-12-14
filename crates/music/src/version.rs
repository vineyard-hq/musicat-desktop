//! Which recording of a song a track is, as far as its title and album say. Services name a
//! version in a qualifier after the song's name, such as `Coffee (Live in London)`,
//! `Cowboys and Angels - Remastered` or `Sorry (Alternate Edit)`, and two tracks with the same
//! name and different versions are different recordings.

/// One way a recording differs from the song's plain studio take. A track can be several at
/// once, such as a live acoustic set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Version {
    Live,
    Session,
    Acoustic,
    /// A cut or censored edit, such as a radio edit.
    Edit,
    /// A recording made apart from the released one, such as an alternate take.
    Alternate,
    Clean,
    Remaster,
    Remix,
    Demo,
    Instrumental,
    /// A cut of the recording made for a music video, which can carry an intro of its own.
    Video,
    /// The album's cut, named as such beside a single or radio cut.
    Album,
    /// A newer recording the artist made of their own song, such as a "2024 Version".
    Rerecorded,
    /// Another act's recording of the song.
    Cover,
    /// A backing track made to sing along to.
    Karaoke,
    /// The recording played faster, usually pitched up with it.
    SpedUp,
    /// The recording played slower, with or without reverb added.
    Slowed,
    /// The recording sped up and pitched up in the nightcore style.
    Nightcore,
    /// A longer cut, such as an extended or club mix.
    Extended,
}

impl Version {
    /// Whether a track of this kind is still the same recording as the plain one, so a match
    /// may treat the two as one. A remaster or the album's cut changes only the mastering or the
    /// label. A clean edit is told apart by the explicit flag rather than as a version. Every
    /// other kind is a different recording.
    pub fn keeps_recording(self) -> bool {
        match self {
            Self::Remaster | Self::Album | Self::Clean => true,
            Self::Live
            | Self::Session
            | Self::Acoustic
            | Self::Edit
            | Self::Alternate
            | Self::Remix
            | Self::Demo
            | Self::Instrumental
            | Self::Video
            | Self::Rerecorded
            | Self::Cover
            | Self::Karaoke
            | Self::SpedUp
            | Self::Slowed
            | Self::Nightcore
            | Self::Extended => false,
        }
    }
}

/// The qualifiers of a title: what follows a ` - ` and what sits in brackets, lowercased.
pub fn qualifiers(title: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut depth = 0usize;
    let mut current = String::new();
    for c in title.chars() {
        match c {
            '(' | '[' => {
                if depth == 0 {
                    current.clear();
                }
                depth += 1;
            }
            ')' | ']' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    found.push(current.trim().to_lowercase());
                    current.clear();
                }
            }
            _ if depth > 0 => current.push(c),
            _ => {}
        }
    }
    let outside: String = {
        let mut depth = 0usize;
        title
            .chars()
            .filter(|c| match c {
                '(' | '[' => {
                    depth += 1;
                    false
                }
                ')' | ']' => {
                    depth = depth.saturating_sub(1);
                    false
                }
                _ => depth == 0,
            })
            .collect()
    };
    found.extend(
        outside
            .split(" - ")
            .skip(1)
            .map(|part| part.trim().to_lowercase()),
    );
    found
}

/// The versions one lowercased qualifier of [`qualifiers`] names, in a fixed order, so a caller
/// can tell which qualifier named which version. A credit such as `feat. …` names none.
pub fn named_by(qualifier: &str) -> Vec<Version> {
    let mut found = Vec::new();
    named(qualifier, &mut found);
    found.sort();
    found
}

/// The versions one qualifier names, such as `live in london` or `alternate edit`. A credit
/// such as `feat. …` names people, not a version.
fn named(qualifier: &str, into: &mut Vec<Version>) {
    if ["feat", "ft", "with", "prod"]
        .iter()
        .any(|credit| qualifier.split([' ', '.']).next() == Some(*credit))
    {
        return;
    }
    let words: Vec<&str> = qualifier
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let has = |wanted: &str| words.contains(&wanted);
    let mut add = |version| {
        if !into.contains(&version) {
            into.push(version);
        }
    };
    if has("live") || has("unplugged") {
        add(Version::Live);
    }
    if has("session") || has("sessions") {
        add(Version::Session);
    }
    if has("acoustic") || has("unplugged") {
        add(Version::Acoustic);
    }
    if has("alternate") || has("alt") || has("take") {
        add(Version::Alternate);
    }
    if has("edit") {
        add(Version::Edit);
    }
    if has("clean") || has("censored") {
        add(Version::Clean);
    }
    if has("remaster") || has("remastered") {
        add(Version::Remaster);
    }
    if has("remix") || has("rmx") {
        add(Version::Remix);
    }
    if has("demo") {
        add(Version::Demo);
    }
    if has("instrumental") {
        add(Version::Instrumental);
    }
    if has("video") {
        add(Version::Video);
    }
    if has("album") && has("version") {
        add(Version::Album);
    }
    // "2024 Version", "Taylor's Version": the artist recorded the song again
    let rerecorded = words.windows(2).any(|pair| {
        pair[1] == "version"
            && (pair[0] == "s" || pair[0].len() == 4 && pair[0].chars().all(|c| c.is_ascii_digit()))
    });
    if rerecorded {
        add(Version::Rerecorded);
    }
    if has("cover") {
        add(Version::Cover);
    }
    if has("karaoke") {
        add(Version::Karaoke);
    }
    let sped_up = has("spedup")
        || words
            .windows(2)
            .any(|pair| matches!(pair, ["sped" | "speed", "up"]));
    if sped_up {
        add(Version::SpedUp);
    }
    if has("slowed") {
        add(Version::Slowed);
    }
    if has("nightcore") {
        add(Version::Nightcore);
    }
    // "Extended Mix" is a longer cut, "Extended Play" an EP
    if has("extended") && !has("play") {
        add(Version::Extended);
    }
}

/// Whether an album name suggests a different recording. Use this conservative check when
/// comparing releases without recording ids, since a label may apply to only some tracks.
pub fn versioned_release(album: &str) -> bool {
    let mut versions = Vec::new();
    named(&album.to_lowercase(), &mut versions);
    !versions.is_empty()
}

/// The song's name with its qualifiers taken off, such as `Coffee` for `Coffee (Live in
/// London)`, so a search for it finds every version.
pub fn plain(title: &str) -> String {
    let mut depth = 0usize;
    let outside: String = title
        .chars()
        .filter(|c| match c {
            '(' | '[' => {
                depth += 1;
                false
            }
            ')' | ']' => {
                depth = depth.saturating_sub(1);
                false
            }
            _ => depth == 0,
        })
        .collect();
    let name = outside.split(" - ").next().unwrap_or_default();
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The versions a track's `title` names in its qualifiers, with what its `album` adds when the
/// album is a live or session record of its own, in a fixed order.
pub fn versions(title: &str, album: &str) -> Vec<Version> {
    let mut found = Vec::new();
    for qualifier in qualifiers(title) {
        named(&qualifier, &mut found);
    }
    // an album such as "Live in London" or "Loveworm (Bedroom Sessions)" says so for every song
    // on it, even one whose title names no version
    for qualifier in qualifiers(album)
        .into_iter()
        .chain(std::iter::once(album.to_lowercase()))
    {
        let mut from_album = Vec::new();
        named(&qualifier, &mut from_album);
        for version in from_album {
            if matches!(
                version,
                Version::Live | Version::Session | Version::Acoustic
            ) && !found.contains(&version)
            {
                found.push(version);
            }
        }
    }
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_title_names_no_version() {
        assert!(versions("Coffee", "Coffee").is_empty());
        assert!(versions("Live Forever", "Definitely Maybe").is_empty());
    }

    #[test]
    fn bracketed_and_dashed_qualifiers_name_versions() {
        assert_eq!(
            versions("Coffee (Live in London)", "Live in London"),
            [Version::Live]
        );
        assert_eq!(
            versions(
                "Cowboys and Angels - Remastered",
                "Listen Without Prejudice"
            ),
            [Version::Remaster]
        );
        assert_eq!(
            versions("Sorry (Alternate Edit)", "Sorry"),
            [Version::Edit, Version::Alternate]
        );
        assert_eq!(
            versions("Ceilings - Bedroom Session", "Loveworm (Bedroom Sessions)"),
            [Version::Session]
        );
        assert_eq!(
            versions("Duvet - Acoustic", "Twilight"),
            [Version::Acoustic]
        );
        assert_eq!(
            versions("Song (Radio Edit) [Clean]", ""),
            [Version::Edit, Version::Clean]
        );
    }

    #[test]
    fn a_live_or_session_album_marks_its_songs() {
        assert_eq!(versions("Coffee", "Live in London"), [Version::Live]);
        assert_eq!(
            versions("1999", "Loveworm (Bedroom Sessions)"),
            [Version::Session]
        );
    }

    #[test]
    fn a_rerecording_is_its_own_version_but_a_cover_series_is_not() {
        assert_eq!(
            versions("At Ends - 2024 Version", ""),
            [Version::Rerecorded]
        );
        assert_eq!(
            versions("Love Story (Taylor's Version)", ""),
            [Version::Rerecorded]
        );
        assert!(versions("Sway - triple j Like A Version", "").is_empty());
        assert_eq!(versions("Song (Album Version)", ""), [Version::Album]);
    }

    #[test]
    fn a_hyphen_inside_a_name_is_not_a_qualifier() {
        assert!(versions("Anti-Hero", "Midnights").is_empty());
    }

    #[test]
    fn the_plain_name_drops_every_qualifier() {
        assert_eq!(plain("Coffee (Live in London)"), "Coffee");
        assert_eq!(
            plain("Cowboys and Angels - Remastered"),
            "Cowboys and Angels"
        );
        assert_eq!(plain("Anti-Hero"), "Anti-Hero");
    }

    #[test]
    fn a_word_of_the_title_itself_is_no_version() {
        for title in [
            "Live Forever",
            "Cover Me",
            "Stay With Me",
            "Slow Dancing in a Burning Room",
            "Extended Play",
            "Nightcore",
            "Karaoke Night",
        ] {
            assert!(versions(title, "").is_empty(), "{title}");
        }
    }

    #[test]
    fn altered_and_imitating_recordings_are_versions() {
        assert_eq!(versions("Little Life (Sped Up)", ""), [Version::SpedUp]);
        assert_eq!(
            versions("Little Life - Sped-Up Version", ""),
            [Version::SpedUp]
        );
        assert_eq!(versions("Heather - Slowed + Reverb", ""), [Version::Slowed]);
        assert_eq!(
            versions("Shallow (Karaoke Version)", ""),
            [Version::Karaoke]
        );
        assert_eq!(versions("Strobe [Extended Mix]", ""), [Version::Extended]);
        assert_eq!(versions("Angel (Nightcore)", ""), [Version::Nightcore]);
        assert_eq!(
            versions("Hallelujah - Acoustic Cover", ""),
            [Version::Acoustic, Version::Cover]
        );
    }

    #[test]
    fn only_mastering_and_labels_keep_the_recording() {
        assert!(Version::Remaster.keeps_recording());
        assert!(Version::Album.keeps_recording());
        assert!(!Version::Live.keeps_recording());
        assert!(!Version::SpedUp.keeps_recording());
        assert!(!Version::Cover.keeps_recording());
    }

    #[test]
    fn a_credit_names_no_version() {
        assert_eq!(
            versions("Infinity Repeating (2013 Demo) [feat. Live Wire]", ""),
            [Version::Demo]
        );
    }
}
