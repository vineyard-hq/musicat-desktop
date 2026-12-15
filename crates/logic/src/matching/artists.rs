//! Artist names in comparison form, compared by whole words so a short name never matches inside
//! a longer one, and the imitator acts a match refuses.

use music::text;

use super::script;

/// Words that join two names in one credit, such as `A x B` or `A feat. B`. A name may start or
/// end at one of them, and they belong to neither name.
const JOINERS: &[&str] = &[
    "and",
    "x",
    "feat",
    "ft",
    "featuring",
    "with",
    "vs",
    "versus",
];

/// Characters that separate names in one credit. A comma before `the` is part of a name, as in
/// `Tyler, The Creator` or `Beatles, The`.
const SEPARATORS: &[char] = &[',', ';', '/', '|'];

/// Word runs that mark an act imitating another, or a recording made to imitate one.
const IMITATORS: &[&[&str]] = &[
    &["karaoke"],
    &["tribute"],
    &["in", "the", "style", "of"],
    &["made", "famous", "by"],
    &["originally", "performed", "by"],
    &["lullaby"],
    &["lullabies"],
    &["8", "bit"],
    &["cover", "band"],
    &["backing", "track"],
];

/// One artist name, or several joined in one credit, in comparison form: its folded words, with
/// a leading "the", a trailing ", The" and a channel tail such as " - Topic" or "VEVO" taken
/// off, and the places a name inside it may start or end.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Name {
    words: Vec<String>,
    /// Word positions a name may start or end at: both ends, and both sides of a separator or a
    /// joining word.
    edges: Vec<usize>,
}

/// How two lists of names agree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Agreement {
    /// One name of each list agree as written.
    Native,
    /// They agree only once both are romanised.
    Romanised,
    None,
}

impl Name {
    pub fn new(text: &str) -> Self {
        let mut raw = text.trim();
        for tail in [" - topic", ", the"] {
            if raw.len() > tail.len()
                && raw.is_char_boundary(raw.len() - tail.len())
                && raw[raw.len() - tail.len()..].eq_ignore_ascii_case(tail)
            {
                raw = raw[..raw.len() - tail.len()].trim_end();
            }
        }
        let mut words: Vec<String> = Vec::new();
        let mut edges = vec![0];
        for chunk in chunks(raw) {
            for word in text::key(chunk).split(' ').filter(|word| !word.is_empty()) {
                let joiner = JOINERS.contains(&word);
                if joiner {
                    edges.push(words.len());
                }
                words.push(word.to_owned());
                if joiner {
                    edges.push(words.len());
                }
            }
            edges.push(words.len());
        }
        let mut name = Self { words, edges };
        name.fold_channel();
        name.fold_article();
        name.edges.retain(|edge| *edge <= name.words.len());
        name.edges.push(name.words.len());
        name.edges.sort_unstable();
        name.edges.dedup();
        name
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// Whether both name the same act: the same words, or the same letters once the spaces are
    /// gone, as `AC/DC` and `ACDC` or `TaylorSwiftVEVO` and `Taylor Swift` are.
    pub fn same(&self, other: &Self) -> bool {
        !self.is_empty() && (self.words == other.words || self.joined() == other.joined())
    }

    /// Whether this name is one of the names joined in `other`, starting and ending where a name
    /// may, as `Lil Nas X` is in `Lil Nas X, Billy Ray Cyrus`. "Eve" is never in "Steve Lacy",
    /// nor in "Eve 6".
    pub fn within(&self, other: &Self) -> bool {
        if self.is_empty() {
            return false;
        }
        let len = self.words.len();
        other.edges.iter().any(|&start| {
            other.edges.contains(&(start + len))
                && other.words.get(start..start + len) == Some(&self.words[..])
        })
    }

    /// Whether this name and `other` agree: the same act, or one of them a name joined in the
    /// other.
    pub fn meets(&self, other: &Self) -> bool {
        self.same(other) || self.within(other) || other.within(self)
    }

    /// Whether this name and `other` name the same act, or one is a credit that joins the other
    /// with names that are all in `listed`, as "Lil Nas X, Billy Ray Cyrus" joins "Lil Nas X"
    /// when "Billy Ray Cyrus" is listed too. "Prince" never joins "Prince and the Revolution"
    /// unless "the Revolution" is listed on its own.
    pub fn joins(&self, other: &Self, listed: &[Self]) -> bool {
        let built = |joined: &Self| {
            let parts: Vec<Self> = listed
                .iter()
                .filter(|name| !name.same(joined))
                .cloned()
                .collect();
            joined.made_of(&parts)
        };
        self.same(other)
            || (self.within(other) && built(other))
            || (other.within(self) && built(self))
    }

    /// Whether this joined credit is made entirely of names in `names` and the words that join
    /// them, as `Lil Nas X feat. Billy Ray Cyrus` is of `[Lil Nas X, Billy Ray Cyrus]`.
    pub fn made_of(&self, names: &[Self]) -> bool {
        let len = self.words.len();
        let mut reached = vec![false; len + 1];
        reached[0] = true;
        for at in 0..len {
            if !reached[at] || !self.edges.contains(&at) {
                continue;
            }
            if JOINERS.contains(&self.words[at].as_str()) {
                reached[at + 1] = true;
            }
            for name in names.iter().filter(|name| !name.is_empty()) {
                let end = at + name.words.len();
                if self.edges.contains(&end) && self.words.get(at..end) == Some(&name.words[..]) {
                    reached[end] = true;
                }
            }
        }
        len > 0 && reached[len]
    }

    /// The words without spaces.
    fn joined(&self) -> String {
        self.words.concat()
    }

    /// Takes off a channel tail: a trailing `vevo`, glued on or not, and a trailing `official`
    /// or `official artist channel`.
    fn fold_channel(&mut self) {
        if self
            .words
            .ends_with(&["official", "artist", "channel"].map(String::from))
        {
            self.words.truncate(self.words.len() - 3);
        }
        if self.words.len() > 1 && self.words.last().is_some_and(|word| word == "official") {
            self.words.pop();
        }
        if let Some(last) = self.words.last_mut()
            && last.len() > "vevo".len()
            && last.ends_with("vevo")
        {
            last.truncate(last.len() - "vevo".len());
        } else if self.words.len() > 1 && self.words.last().is_some_and(|word| word == "vevo") {
            self.words.pop();
        }
    }

    /// Takes off a leading "the" of a name of more words, so "The Weeknd" is "Weeknd".
    fn fold_article(&mut self) {
        if self.words.len() > 1 && self.words[0] == "the" {
            self.words.remove(0);
            self.edges = self
                .edges
                .iter()
                .filter_map(|edge| edge.checked_sub(1))
                .collect();
            self.edges.push(0);
        }
    }
}

/// Whether one of `names` and one of `others` agree. A name inside a joined credit agrees only
/// when the rest of that credit is made of other names of `listed`, so "Earth" never agrees with
/// "Earth, Wind & Fire". When the two are written in different scripts, both are compared
/// romanised, and the answer says so.
pub(crate) fn agree(
    names: &[(String, Name)],
    others: &[(String, Name)],
    listed: &[Name],
) -> Agreement {
    let (names, others) = (reunite(names, others), reunite(others, names));
    let (names, others) = (&names[..], &others[..]);
    let natively = names.iter().any(|(_, name)| covered(name, others, listed));
    if natively {
        return Agreement::Native;
    }
    let crossed = names
        .iter()
        .any(|(text, _)| others.iter().any(|(other, _)| romanised(text, other)));
    match crossed {
        true => Agreement::Romanised,
        false => Agreement::None,
    }
}

/// Whether one of `others` names the act `name` names, as [`agree`] judges it, or `name` is a
/// joined credit made of names of `others`.
pub(crate) fn covered(name: &Name, others: &[(String, Name)], listed: &[Name]) -> bool {
    let parts: Vec<Name> = others.iter().map(|(_, other)| other.clone()).collect();
    others.iter().any(|(_, other)| name.joins(other, listed)) || name.made_of(&parts)
}

/// `names` with every run of two or more consecutive names joined into one where `others` credits
/// the joined text as one act, as `Tyler` and `The Creator` are joined when `others` credits
/// `Tyler, The Creator`. An export that splits artists at every comma splits such an act, and
/// this reads it whole again at comparison time. One name alone is never joined, so "Earth"
/// stays apart from "Earth, Wind & Fire", and two acts the other side credits apart stay apart.
pub(crate) fn reunite(names: &[(String, Name)], others: &[(String, Name)]) -> Vec<(String, Name)> {
    let mut out = Vec::with_capacity(names.len());
    let mut at = 0;
    while at < names.len() {
        let joined = (at + 2..=names.len()).rev().find_map(|end| {
            let text = names[at..end]
                .iter()
                .map(|(text, _)| text.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let name = Name::new(&text);
            others
                .iter()
                .any(|(_, other)| other.same(&name))
                .then_some((end, (text, name)))
        });
        match joined {
            Some((end, name)) => {
                out.push(name);
                at = end;
            }
            None => {
                out.push(names[at].clone());
                at += 1;
            }
        }
    }
    out
}

/// Whether `text` and `other` are written in different scripts and agree once romanised.
pub(crate) fn romanised(text: &str, other: &str) -> bool {
    script::crosses(text, other)
        && Name::new(&script::latin(text)).meets(&Name::new(&script::latin(other)))
}

/// Whether `text` marks an imitating act or recording, such as a karaoke or tribute act, by
/// whole words.
pub(crate) fn imitates(text: &str) -> bool {
    let key = text::key(text);
    let words: Vec<&str> = key.split(' ').collect();
    IMITATORS
        .iter()
        .any(|marker| words.windows(marker.len()).any(|window| window == *marker))
}

/// The parts of a credit between separators. A comma followed by `the` does not separate.
fn chunks(text: &str) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut start = 0;
    for (at, c) in text.char_indices() {
        if !SEPARATORS.contains(&c) {
            continue;
        }
        let after = text[at + c.len_utf8()..].trim_start();
        let article = c == ','
            && after.len() >= 3
            && after.is_char_boundary(3)
            && after[..3].eq_ignore_ascii_case("the")
            && after[3..]
                .chars()
                .next()
                .is_none_or(|next| !next.is_alphanumeric());
        if article {
            continue;
        }
        chunks.push(&text[start..at]);
        start = at + c.len_utf8();
    }
    chunks.push(&text[start..]);
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(texts: &[&str]) -> Vec<(String, Name)> {
        texts
            .iter()
            .map(|text| ((*text).to_owned(), Name::new(text)))
            .collect()
    }

    #[test]
    fn a_short_name_never_matches_inside_a_longer_one() {
        assert!(!Name::new("Eve").meets(&Name::new("Steve Lacy")));
        assert!(!Name::new("Eve").meets(&Name::new("Eve 6")));
        assert!(!Name::new("Drake").meets(&Name::new("Drake Bell")));
        assert_eq!(
            agree(&names(&["Eve"]), &names(&["Steve Lacy"]), &[]),
            Agreement::None
        );
    }

    #[test]
    fn articles_and_channel_tails_fold_away() {
        assert!(Name::new("The Weeknd").same(&Name::new("Weeknd")));
        assert!(Name::new("Beatles, The").same(&Name::new("The Beatles")));
        assert!(Name::new("Adele - Topic").same(&Name::new("Adele")));
        assert!(Name::new("TaylorSwiftVEVO").same(&Name::new("Taylor Swift")));
        assert!(Name::new("Muse Official").same(&Name::new("Muse")));
        assert!(Name::new("AC/DC").same(&Name::new("ACDC")));
        assert!(Name::new("Beyoncé").same(&Name::new("BEYONCE")));
    }

    #[test]
    fn a_name_with_a_comma_stays_whole() {
        let tyler = Name::new("Tyler, The Creator");
        assert!(tyler.same(&Name::new("Tyler, The Creator")));
        assert!(!Name::new("Tyler").meets(&tyler));
        assert!(!Name::new("Creator").meets(&tyler));
        assert_eq!(
            agree(
                &names(&["Tyler, The Creator"]),
                &names(&["Tyler, The Creator", "Kali Uchis"]),
                &[]
            ),
            Agreement::Native
        );
    }

    #[test]
    fn a_joined_credit_agrees_with_the_names_it_joins() {
        let joined = names(&["Lil Nas X, Billy Ray Cyrus"]);
        assert_eq!(
            agree(&joined, &names(&["Lil Nas X", "Billy Ray Cyrus"]), &[]),
            Agreement::Native
        );
        assert!(
            Name::new("Lil Nas X feat. Billy Ray Cyrus")
                .made_of(&[Name::new("Lil Nas X"), Name::new("Billy Ray Cyrus")])
        );
        assert!(Name::new("Simon & Garfunkel").same(&Name::new("Simon and Garfunkel")));
        let joined = Name::new("Calvin Harris x Dua Lipa");
        let listed = [Name::new("Calvin Harris"), Name::new("Dua Lipa")];
        assert!(Name::new("Calvin Harris").joins(&joined, &listed));
    }

    #[test]
    fn a_name_inside_one_act_joins_it_only_beside_the_other_names() {
        for (own, act) in [
            ("Earth", "Earth, Wind & Fire"),
            ("Florence", "Florence + the Machine"),
            ("Hootie", "Hootie & the Blowfish"),
            ("Prince", "Prince and the Revolution"),
            ("Calvin Harris", "Calvin Harris x Dua Lipa"),
        ] {
            let own = Name::new(own);
            assert!(
                !own.joins(&Name::new(act), std::slice::from_ref(&own)),
                "{act}"
            );
        }
    }

    #[test]
    fn consecutive_credits_spelling_one_act_are_read_whole() {
        let tyler = names(&["Tyler, The Creator"]);
        assert_eq!(
            agree(&names(&["Tyler", "The Creator"]), &tyler, &[]),
            Agreement::Native
        );
        let earth = names(&["Earth, Wind & Fire"]);
        assert_eq!(reunite(&names(&["Earth", "Wind & Fire"]), &earth).len(), 1);
        let apart = names(&["Taylor Swift", "The National"]);
        assert_eq!(reunite(&apart, &apart).len(), 2);
        assert_eq!(agree(&names(&["Earth"]), &earth, &[]), Agreement::None);
    }

    #[test]
    fn a_name_in_another_script_agrees_only_romanised() {
        assert_eq!(
            agree(&names(&["Кино"]), &names(&["Kino"]), &[]),
            Agreement::Romanised
        );
        assert_eq!(
            agree(&names(&["Кино"]), &names(&["Kina"]), &[]),
            Agreement::None
        );
        assert_eq!(
            agree(&names(&["宇多田ヒカル"]), &names(&["Utada Hikaru"]), &[]),
            Agreement::Romanised
        );
    }

    #[test]
    fn imitating_acts_are_told_by_whole_words() {
        for text in [
            "The Karaoke Channel",
            "Piano Tribute Players",
            "Starboy (In the Style of The Weeknd)",
            "Made Famous by Adele",
            "Originally Performed by Queen",
            "Lullaby Renditions of Radiohead",
            "8-Bit Arcade",
        ] {
            assert!(imitates(text), "{text}");
        }
        for text in ["The Weeknd", "Tributary", "Karaokes", "Bit by Bit"] {
            assert!(!imitates(text), "{text}");
        }
    }
}
