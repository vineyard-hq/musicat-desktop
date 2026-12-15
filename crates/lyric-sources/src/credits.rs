//! Shared credit labels in the opening lines of Kuwo and QQ Music sheets.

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

/// Drops the credit lines that open a sheet and answers the writers they name. The title line
/// before them is left to `lyrics::sheet::headed`.
pub(crate) fn take(lines: &mut Vec<LyricsLine>) -> Vec<String> {
    let mut writers: Vec<String> = Vec::new();
    let mut index = 0;
    for _ in 0..CREDIT_REACH.min(lines.len()) {
        let Some((label, names)) = lines[index].text.split_once(['\u{ff1a}', ':']) else {
            index += 1;
            continue;
        };
        let label = label.trim().to_lowercase();
        let writes = WRITERS.contains(&label.as_str());
        if !writes && !CREDITS.contains(&label.as_str()) {
            index += 1;
            continue;
        }
        if writes {
            for name in names.split(['/', '\u{3001}']).map(str::trim) {
                if !name.is_empty() && !writers.iter().any(|known| known == name) {
                    writers.push(name.to_owned());
                }
            }
        }
        lines.remove(index);
    }
    writers
}
