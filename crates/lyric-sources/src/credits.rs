//! Shared credit labels in the opening lines of Kuwo and QQ Music sheets.

use std::collections::HashSet;

use lyrics::sheet;
use music::LyricsLine;

/// How far into a sheet credit lines are looked for, past the title line they follow.
const CREDIT_REACH: usize = 12;
/// Credit labels naming who wrote the words or the music, kept as the sheet's writers.
const WRITERS: &[&str] = &[
    "词",
    "詞",
    "作词",
    "作詞",
    "曲",
    "作曲",
    "lyrics by",
    "lyricist",
    "written by",
    "composed by",
    "composer",
    "music by",
];
/// Other credit labels QQ Music opens a sheet with, which are dropped like the writers.
const CREDITS: &[&str] = &[
    "编曲",
    "編曲",
    "制作人",
    "製作人",
    "制作",
    "製作",
    "合声",
    "和声",
    "和聲",
    "监制",
    "監製",
    "混音",
    "母带",
    "录音",
    "錄音",
    "produced by",
    "producer",
    "arranged by",
    "arranger",
    "mixed by",
    "mastered by",
    "recorded by",
];

/// Whether a line is nothing but an instrumental mark closed by a fullwidth colon, which the
/// header check takes for a credit label and strips before the sheet can be read as quiet.
pub(crate) fn bare_quiet(text: &str) -> bool {
    text.trim()
        .strip_suffix('\u{ff1a}')
        .map(str::trim)
        .is_some_and(|label| label.eq_ignore_ascii_case("instrumental") || label == "纯音乐")
}

/// Check the heading before accepting an instrumental notice. Only an otherwise empty
/// sheet can be classified by a bare marker that the heading cleanup removed.
pub(crate) fn read(
    lines: &mut Vec<LyricsLine>,
    title: &str,
    artists: &[String],
) -> Option<(Vec<String>, bool)> {
    let writers = take(lines);
    let marked = lines.iter().any(|line| bare_quiet(&line.text));
    if !sheet::headed(lines, title, artists) {
        return None;
    }
    let quiet = sheet::instrumental(lines) || (marked && lines.is_empty());
    Some((writers, quiet))
}

/// Drops the credit lines that open a sheet and answers the writers they name. The title line
/// before them is left to `lyrics::sheet::headed`.
pub(crate) fn take(lines: &mut Vec<LyricsLine>) -> Vec<String> {
    let mut writers = Vec::new();
    let mut seen = HashSet::new();
    let mut index = 0;
    for _ in 0..CREDIT_REACH.min(lines.len()) {
        let Some((label, names)) = lines[index].text.split_once(['\u{ff1a}', ':']) else {
            index += 1;
            continue;
        };
        let Some(writes) = roles(label) else {
            index += 1;
            continue;
        };
        if writes {
            for name in names.split(['/', '\u{3001}']).map(str::trim) {
                if !name.is_empty() && seen.insert(name.to_owned()) {
                    writers.push(name.to_owned());
                }
            }
        }
        lines.remove(index);
    }
    writers
}

/// Whether a label names who wrote the song, read role by role so a combined label such as
/// `作词/作曲` counts: `Some(true)` when one of its roles is a writer, `Some(false)` when every role
/// is another credit, and `None` when any part is no known role, so the line is lyrics.
fn roles(label: &str) -> Option<bool> {
    let label = label.trim().to_lowercase();
    let mut writes = false;
    for role in label
        .split(['/', '\u{ff0f}', '\u{3001}', '&', '\u{ff06}'])
        .map(str::trim)
    {
        match (WRITERS.contains(&role), CREDITS.contains(&role)) {
            (true, _) => writes = true,
            (false, true) => {}
            (false, false) => return None,
        }
    }
    Some(writes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sheet(texts: &[&str]) -> Vec<LyricsLine> {
        texts
            .iter()
            .map(|text| LyricsLine {
                text: (*text).to_owned(),
                ..LyricsLine::default()
            })
            .collect()
    }

    #[test]
    fn combined_writer_labels_are_kept_once() {
        let mut lines = sheet(&[
            "Song - Artist",
            "作词/作曲：Writer One",
            "词、曲：Writer One/Writer Two",
            "Lyricist & Composer: Writer Three",
            "作曲/编曲：Writer Four",
            "编曲/制作人：Producer",
            "作词/Guest：Not a role",
            "first line",
        ]);
        let writers = take(&mut lines);
        assert_eq!(
            writers,
            ["Writer One", "Writer Two", "Writer Three", "Writer Four"]
        );
        let left: Vec<&str> = lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(
            left,
            ["Song - Artist", "作词/Guest：Not a role", "first line"]
        );
    }
}
