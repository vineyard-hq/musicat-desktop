//! Opening and reading the sheets QQ Music hands over: hex text that decrypts to a zlib stream,
//! holding either a QRC document timed word by word or a plain LRC sheet.

use std::io::Read as _;
use std::time::Duration;

use anyhow::{Context as _, Result};
use music::{LyricsLine, LyricsWord, Voice};

use super::des;

/// The most text one sheet may inflate to. Real sheets stay under 20 KiB.
const INFLATED: usize = 1024 * 1024;
const CONTENT: &str = "LyricContent=\"";
/// What one sheet turned out to be.
#[derive(Debug, PartialEq)]
pub(super) enum Sheet {
    /// A QRC document's lines, timed word by word.
    Qrc(Vec<LyricsLine>),
    /// A plain LRC sheet, for a song QQ Music has no QRC for.
    Lrc(String),
}

/// Decrypts and inflates a sheet's hex text, within [`INFLATED`].
pub(super) fn open(hex: &str) -> Result<String> {
    let mut data = unhex(hex.trim()).context("the qq music sheet is not hex")?;
    des::decrypt(&mut data).context("the qq music sheet is not whole blocks")?;
    let mut text = Vec::new();
    flate2::read::ZlibDecoder::new(data.as_slice())
        .take(INFLATED as u64 + 1)
        .read_to_end(&mut text)
        .context("cannot inflate the qq music sheet")?;
    anyhow::ensure!(text.len() <= INFLATED, "oversized qq music sheet");
    let text = String::from_utf8(text).context("the qq music sheet is not utf-8")?;
    Ok(text.trim_start_matches('\u{feff}').to_owned())
}

/// Reads an opened sheet, or `None` for a QRC document that shifts its stamps with an offset,
/// since only the stamps as written are known to be right.
pub(super) fn read(text: &str, qrc: bool) -> Option<Sheet> {
    if !qrc {
        return Some(Sheet::Lrc(music::escape::unescape(text).into_owned()));
    }
    let content = content(text)?;
    let shifted = content.lines().any(|line| {
        line.trim()
            .strip_prefix("[offset:")
            .and_then(|rest| rest.strip_suffix(']'))
            .is_some_and(|offset| offset.trim().parse::<i64>() != Ok(0))
    });
    if shifted {
        return None;
    }
    Some(Sheet::Qrc(content.lines().filter_map(line).collect()))
}

/// The QRC text of a document. QQ Music leaves quotes in it unescaped, so the attribute runs to
/// the `"/>` that closes its element rather than to the next quote, and no XML parser reads it.
fn content(text: &str) -> Option<String> {
    let start = text.find(CONTENT)? + CONTENT.len();
    let length = text[start..].find("\"/>")?;
    Some(music::escape::unescape(&text[start..start + length]).into_owned())
}

/// One `[start,length]word(start,length)…` line. Word stamps are absolute milliseconds.
fn line(text: &str) -> Option<LyricsLine> {
    let (header, rest) = text.trim_end().strip_prefix('[')?.split_once(']')?;
    let (start, span) = pair(header)?;

    let mut words = Vec::new();
    let mut said = String::new();
    let mut cursor = 0;
    let mut from = 0;
    while let Some(open) = rest[from..].find('(').map(|at| from + at) {
        // Bound each scan even on a malformed line containing only opening parentheses.
        let tail = &rest[open + 1..];
        let stamp = tail
            .as_bytes()
            .iter()
            .take(48)
            .position(|b| *b == b')')
            .and_then(|len| pair(&tail[..len]).map(|stamp| (stamp, len)));
        let Some(((at, length), inside)) = stamp else {
            from = open + 1;
            continue;
        };
        let word = &rest[cursor..open];
        if !word.is_empty() {
            words.push(LyricsWord {
                start: at,
                end: at + length,
                text: word.to_owned(),
            });
            said.push_str(word);
        }
        cursor = open + inside + 2;
        from = cursor;
    }
    said.push_str(&rest[cursor..]);

    let said = said.trim().to_owned();
    if said.is_empty() {
        return None;
    }
    Some(LyricsLine {
        start,
        end: Some(start + span),
        words: (!words.is_empty()).then_some(words),
        text: said,
        romanized: None,
        secondary: Vec::new(),
        voice: Voice::Lead,
    })
}

fn pair(text: &str) -> Option<(Duration, Duration)> {
    let (at, length) = text.split_once(',')?;
    let millis = |part: &str| match part.bytes().all(|byte| byte.is_ascii_digit()) {
        true => part.parse().ok().map(Duration::from_millis),
        false => None,
    };
    Some((millis(at)?, millis(length)?))
}

fn unhex(hex: &str) -> Option<Vec<u8>> {
    let (pairs, rest) = hex.as_bytes().as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|&[high, low]| {
            let high = char::from(high).to_digit(16)?;
            let low = char::from(low).to_digit(16)?;
            u8::try_from(high * 16 + low).ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    fn document(content: &str) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<QrcInfos>\n<LyricInfo LyricCount=\"1\">\n<Lyric_1 LyricType=\"1\" LyricContent=\"{content}\"/>\n</LyricInfo>\n</QrcInfos>"
        )
    }

    #[test]
    fn words_keep_their_own_absolute_stamps() {
        let line = line("[1000,2000]Hel(1000,300)lo (1300,200)world(1500,1500)").unwrap();
        assert_eq!(line.start, ms(1000));
        assert_eq!(line.end, Some(ms(3000)));
        assert_eq!(line.text, "Hello world");
        let words = line.words.unwrap();
        assert_eq!(words.len(), 3);
        assert_eq!(words[1].text, "lo ");
        assert_eq!((words[2].start, words[2].end), (ms(1500), ms(3000)));
    }

    #[test]
    fn parentheses_in_the_words_are_not_stamps() {
        let line = line("[0,900](Ooh(0,300) yeah)(300,300) (a)(600,300)").unwrap();
        assert_eq!(line.text, "(Ooh yeah) (a)");
        let words = line.words.unwrap();
        assert_eq!(words[0].text, "(Ooh");
        assert_eq!(words[2].text, " (a)");
        assert_eq!(words[2].start, ms(600));
    }

    #[test]
    fn unquoted_credits_do_not_cut_the_document_short() {
        let text = document(
            "[ti:Song]\n[offset:0]\n[0,500]Lyrics by\u{ff1a}Abel \"The Weeknd\" Tesfaye(0,500)\n[500,500]la(500,500)",
        );
        let Some(Sheet::Qrc(lines)) = read(&text, true) else {
            panic!("the document should read as qrc");
        };
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0].text,
            "Lyrics by\u{ff1a}Abel \"The Weeknd\" Tesfaye"
        );
    }

    #[test]
    fn numeric_entities_are_decoded_once_in_both_formats() {
        assert_eq!(
            read("&#x27; &amp;apos;", false),
            Some(Sheet::Lrc("' &apos;".to_owned()))
        );
        assert_eq!(content(&document("&#39;&#10;xx")).unwrap(), "'\nxx");
    }

    #[test]
    fn an_offset_sheet_is_refused() {
        let text = document("[offset:300]\n[0,500]la(0,500)");
        assert_eq!(read(&text, true), None);
        assert_eq!(read("<QrcInfos/>", true), None);
    }

    #[test]
    fn credit_lines_name_the_writers_and_go() {
        let mut lines: Vec<LyricsLine> = [
            "[0,100]Song - Singer(0,100)",
            "[100,100]词\u{ff1a}A/B(100,100)",
            "[200,100]曲\u{ff1a}C(200,100)",
            "[300,100]编曲\u{ff1a}D(300,100)",
            "[400,100]Composed by: B(400,100)",
            "[500,100]Time: now(500,100)",
        ]
        .into_iter()
        .filter_map(line)
        .collect();
        let writers = crate::credits::take(&mut lines);
        assert_eq!(writers, vec!["A", "B", "C"]);
        let left: Vec<&str> = lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(left, vec!["Song - Singer", "Time: now"]);
    }

    #[test]
    fn a_sheet_too_large_to_inflate_is_refused() {
        let mut packed = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        packed.write_all(&vec![b'a'; INFLATED + 1]).unwrap();
        let mut packed = packed.finish().unwrap();
        packed.resize(packed.len().next_multiple_of(8), 0);
        des::encrypt(&mut packed);
        assert!(open(&hex(&packed)).is_err());
    }

    #[test]
    fn an_encrypted_sheet_opens() {
        let text = document("[0,500]la(0,500)");
        let mut packed =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        packed.write_all(text.as_bytes()).unwrap();
        let mut packed = packed.finish().unwrap();
        packed.resize(packed.len().next_multiple_of(8), 0);
        des::encrypt(&mut packed);
        assert_eq!(open(&hex(&packed)).unwrap(), text);
    }

    #[test]
    fn bad_hex_is_refused() {
        assert!(open("abc").is_err());
        assert!(open("zz").is_err());
        assert!(open("0000000000000000").is_err());
    }

    fn hex(data: &[u8]) -> String {
        data.iter().map(|byte| format!("{byte:02X}")).collect()
    }
}
