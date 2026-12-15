//! The records of delimited text: RFC 4180 quoting, any line ending, and the delimiter guessed
//! from the first line that holds one.

/// The delimiters a spreadsheet export uses: a comma, a semicolon where the comma is the
/// decimal mark, and a tab.
const DELIMITERS: [char; 3] = [',', ';', '\t'];
/// The line Excel writes first to name a file's delimiter, such as `sep=;`.
const SEPARATOR_LINE: &str = "sep=";
/// The most lines one record may span. A quoted cell still open past them is a stray quote, so
/// recovering from one reads at most this many lines again, however many rows are malformed.
const RECORD_LINES: usize = 100;
/// How many lines at the top are looked at for the delimiter, as many as a header may follow
/// details written above it.
const GUESS_LINES: usize = 20;

/// One record of the file: its cells, and the line it starts on, from 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Record {
    pub line: usize,
    pub cells: Vec<String>,
    /// A quote opened in this record was never closed. The record holds only its first line,
    /// and the lines after it were read again from the next line, so one stray quote costs one
    /// row.
    pub unterminated: bool,
}

/// The records of `text`. The delimiter is the one an Excel `sep=` line names, or else the most
/// frequent of comma, semicolon and tab outside quotes on the first line that holds any, so a
/// playlist's name written alone above a semicolon header does not hide it. A tab-separated file
/// whose header holds no quote is read without quoting, as Apple Music writes it, so a title such
/// as `"Heroes"` keeps its quotes. Blank lines are no records.
pub(super) fn records(text: &str) -> Vec<Record> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let first = first_line(text);
    let (delimiter, text, skipped) = match first.trim().strip_prefix(SEPARATOR_LINE) {
        Some(named) if named.chars().count() == 1 => {
            let delimiter = named.chars().next().unwrap_or(',');
            // only the directive's own line ending, so the lines after it keep their numbers
            let rest = &text[first.len()..];
            let rest = rest
                .strip_prefix("\r\n")
                .or_else(|| rest.strip_prefix(['\r', '\n']))
                .unwrap_or(rest);
            (delimiter, rest, 1)
        }
        _ => {
            let delimiter = header(text)
                .and_then(|line| most(&counts(line)))
                .unwrap_or(DELIMITERS[0]);
            (delimiter, text, 0)
        }
    };
    let header = header(text).unwrap_or_else(|| first_line(text));
    let quoting = delimiter != '\t' || header.contains('"');
    split(text, delimiter, quoting)
        .into_iter()
        .map(|mut record| {
            record.line += skipped;
            record
        })
        .collect()
}

/// The first line of `text`, ended by CR or LF, since Apple Music ends its lines with CR alone.
fn first_line(text: &str) -> &str {
    text.split(['\r', '\n']).next().unwrap_or_default()
}

/// The first of the top lines of `text` that holds a delimiter outside quotes.
fn header(text: &str) -> Option<&str> {
    text.split(['\r', '\n'])
        .filter(|line| !line.trim().is_empty())
        .take(GUESS_LINES)
        .find(|line| counts(line).iter().any(|count| *count > 0))
}

/// How often each of [`DELIMITERS`] appears outside quotes on `line`.
fn counts(line: &str) -> [usize; DELIMITERS.len()] {
    let mut counts = [0usize; DELIMITERS.len()];
    let mut quoted = false;
    for c in line.chars() {
        match c {
            '"' => quoted = !quoted,
            _ if quoted => {}
            _ => {
                if let Some(at) = DELIMITERS.iter().position(|&d| d == c) {
                    counts[at] += 1;
                }
            }
        }
    }
    counts
}

/// The most frequent delimiter of `counts`, the earliest of [`DELIMITERS`] on a tie, `None` when
/// none appears.
fn most(counts: &[usize; DELIMITERS.len()]) -> Option<char> {
    let mut best = 0;
    for at in 1..DELIMITERS.len() {
        if counts[at] > counts[best] {
            best = at;
        }
    }
    (counts[best] > 0).then_some(DELIMITERS[best])
}

/// Splits `text` into records. A quoted cell may hold delimiters, line breaks and doubled quotes,
/// and text after its closing quote is kept rather than refused. A line ends at CR, LF or CRLF.
/// A quote never closed, one that keeps its record open past [`RECORD_LINES`], or one that spans
/// a line break and is closed by a quote with neither a delimiter nor a line end after it, spaces
/// and tabs aside, is a stray: the row it opens in is
/// kept as an unterminated record of its first line, and the text after that line is split again
/// the same way, quotes included.
fn split(text: &str, delimiter: char, quoting: bool) -> Vec<Record> {
    let mut records = Vec::new();
    let mut rest = text;
    let mut lines = 0;
    while let Some((after, read)) = scan(rest, delimiter, quoting, lines, &mut records) {
        rest = after;
        lines += read;
    }
    records
}

/// Adds the records of `text` to `records`, numbering its lines after the first `lines`. At a
/// stray quote, adds the first line of its row as an unterminated record and returns the text
/// after that line with the number of lines read up to it, for the caller to scan again.
fn scan<'a>(
    text: &'a str,
    delimiter: char,
    quoting: bool,
    lines: usize,
    records: &mut Vec<Record>,
) -> Option<(&'a str, usize)> {
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut line = 1;
    let mut start = 1;
    let mut quoted = false;
    // the line the open quote opened on
    let mut opened = 0;
    let mut at_cell_start = true;
    let mut record_at = 0;
    let mut chars = text.chars().peekable();
    let mut offset = 0;
    while let Some(c) = chars.next() {
        offset += c.len_utf8();
        if quoted {
            match c {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    offset += 1;
                    cell.push('"');
                }
                '"' => {
                    quoted = false;
                    // spaces or tabs may pad a closing quote before the delimiter or line end
                    let mut after = chars
                        .clone()
                        .skip_while(|&c| matches!(c, ' ' | '\t') && c != delimiter);
                    let ends = match after.next() {
                        None | Some('\r' | '\n') => true,
                        Some(next) => next == delimiter,
                    };
                    if line > opened && !ends {
                        return unreadable(&text[record_at..], delimiter, lines, start, records);
                    }
                }
                '\r' | '\n' => {
                    if c == '\r' && chars.peek() == Some(&'\n') {
                        chars.next();
                        offset += 1;
                    }
                    line += 1;
                    if line - start >= RECORD_LINES {
                        return unreadable(&text[record_at..], delimiter, lines, start, records);
                    }
                    cell.push('\n');
                }
                _ => cell.push(c),
            }
            continue;
        }
        match c {
            '"' if quoting && at_cell_start => {
                quoted = true;
                opened = line;
                at_cell_start = false;
            }
            _ if c == delimiter => {
                cells.push(std::mem::take(&mut cell));
                at_cell_start = true;
            }
            '\r' | '\n' => {
                if c == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                    offset += 1;
                }
                cells.push(std::mem::take(&mut cell));
                push(records, std::mem::take(&mut cells), lines + start, false);
                line += 1;
                start = line;
                record_at = offset;
                at_cell_start = true;
            }
            _ => {
                cell.push(c);
                at_cell_start = false;
            }
        }
    }
    if quoted {
        return unreadable(&text[record_at..], delimiter, lines, start, records);
    }
    if !cell.is_empty() || !cells.is_empty() {
        cells.push(cell);
        push(records, cells, lines + start, false);
    }
    None
}

/// Keeps the first line of `rest`, a row with a stray quote on line `start` after the first
/// `lines`, as the one row that cannot be read, and returns the text after that line with the
/// number of lines read up to it.
fn unreadable<'a>(
    rest: &'a str,
    delimiter: char,
    lines: usize,
    start: usize,
    records: &mut Vec<Record>,
) -> Option<(&'a str, usize)> {
    let end = rest.find(['\r', '\n']).unwrap_or(rest.len());
    let first = rest[..end].split(delimiter).map(str::to_owned).collect();
    push(records, first, lines + start, true);
    let after = rest[end..]
        .strip_prefix("\r\n")
        .or_else(|| rest[end..].strip_prefix(['\r', '\n']))?;
    Some((after, start))
}

/// Adds a record unless it is a blank line.
fn push(records: &mut Vec<Record>, cells: Vec<String>, line: usize, unterminated: bool) {
    let blank = cells.iter().all(|cell| cell.trim().is_empty());
    if !blank || unterminated {
        records.push(Record {
            line,
            cells,
            unterminated,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(text: &str) -> Vec<Vec<String>> {
        records(text)
            .into_iter()
            .map(|record| record.cells)
            .collect()
    }

    #[test]
    fn quoted_cells_hold_delimiters_quotes_and_line_breaks() {
        let text = "title,artist\r\n\"Hello, \"\"World\"\"\",\"Two\nLines\"\r\n\r\nlast,one";
        let read = records(text);
        assert_eq!(
            cells(text),
            [
                vec!["title", "artist"],
                vec!["Hello, \"World\"", "Two\nLines"],
                vec!["last", "one"],
            ]
        );
        assert_eq!(
            read.iter().map(|record| record.line).collect::<Vec<_>>(),
            [1, 2, 5]
        );
    }

    #[test]
    fn the_delimiter_is_guessed_or_named() {
        assert_eq!(
            cells("a;b;c\n1;2,5;3"),
            [vec!["a", "b", "c"], vec!["1", "2,5", "3"]]
        );
        assert_eq!(cells("sep=;\na;b\n1;2")[1], ["1", "2"]);
        assert_eq!(
            cells("Name\tArtist\rSong\tBand\r"),
            [vec!["Name", "Artist"], vec!["Song", "Band"]]
        );
    }

    #[test]
    fn blank_lines_after_a_separator_line_keep_their_numbers() {
        let read = records("sep=;\r\n\r\nTitle;Artist\r\n;Band\r\n");
        assert_eq!(read[0].cells, ["Title", "Artist"]);
        assert_eq!(read[0].line, 3);
        assert_eq!(read[1].line, 4);
    }

    #[test]
    fn the_delimiter_is_guessed_below_a_line_without_one() {
        assert_eq!(
            cells("Road Trip\nTitle;Artist\nSong;Band\n"),
            [
                vec!["Road Trip"],
                vec!["Title", "Artist"],
                vec!["Song", "Band"]
            ]
        );
        assert_eq!(
            cells("Road Trip\nName\tArtist\n\"Heroes\"\tDavid Bowie\n")[2],
            ["\"Heroes\"", "David Bowie"]
        );
    }

    #[test]
    fn apple_tab_text_keeps_quotes_inside_titles() {
        assert_eq!(
            cells("Name\tArtist\n\"Heroes\"\tDavid Bowie")[1],
            ["\"Heroes\"", "David Bowie"]
        );
    }

    #[test]
    fn an_unclosed_quote_costs_its_own_row_only() {
        let read = records("a,b\n\"open,never closed\nmore,x\r\nlast,y");
        assert!(read[1].unterminated);
        assert_eq!(read[1].line, 2);
        assert_eq!(read[2].cells, ["more", "x"]);
        assert_eq!(read[2].line, 3);
        assert_eq!(read[3].cells, ["last", "y"]);
        assert!(!read[3].unterminated);
    }

    #[test]
    fn quoting_resumes_on_the_line_after_an_unclosed_quote() {
        let text =
            "title,artist,album\n\"open,x,y\n\"Hello, World\",Band,\"Two\nLines\"\nlast,one,z";
        let read = records(text);
        assert!(read[1].unterminated);
        assert_eq!(read[1].line, 2);
        assert_eq!(read[2].cells, ["Hello, World", "Band", "Two\nLines"]);
        assert!(!read[2].unterminated);
        assert_eq!(read[2].line, 3);
        assert_eq!(read[3].cells, ["last", "one", "z"]);
        assert_eq!(read[3].line, 5);
        // a quote never closed: the rows after it are read with quoting again
        let read = records("a,b,c\n\"open,x\nx,\"\",y");
        assert!(read[1].unterminated);
        assert_eq!(read[2].cells, ["x", "", "y"]);
        assert_eq!(read[2].line, 3);
    }

    #[test]
    fn a_run_of_stray_quotes_is_read_in_bounded_work() {
        // each row closes the quote the row above opened and opens another, so no record ends
        // before the end of the file
        let mut text = String::from("title,artist\n");
        for _ in 0..20_000 {
            text.push_str("x\",\"open\n");
        }
        let read = records(&text);
        assert_eq!(read.len(), 20_001);
        assert!(read[1..].iter().all(|record| record.unterminated));
        assert_eq!(read[20_000].line, 20_001);
    }

    #[test]
    fn a_quoted_cell_past_the_line_limit_is_a_stray() {
        let lines = "line\n".repeat(RECORD_LINES);
        let text = format!("title,artist\n\"{lines}\",Band\nlast,one");
        let read = records(&text);
        assert!(read[1].unterminated);
        assert_eq!(
            read.last().map(|record| record.cells.clone()),
            Some(vec!["last".to_owned(), "one".to_owned()])
        );
        let lines = "line\n".repeat(RECORD_LINES - 2);
        let text = format!("title,artist\n\"{lines}\",Band\nlast,one");
        assert_eq!(records(&text).len(), 3);
    }

    #[test]
    fn padding_after_a_multi_line_quote_still_closes_it() {
        for text in [
            "title,artist\n\"Two\nLines\" ,Band\nlast,one",
            "title,artist\n\"Two\nLines\"\t,Band\nlast,one",
            "title,artist\nBand,\"Two\nLines\"  \nlast,one",
        ] {
            let read = records(text);
            assert_eq!(read.len(), 3, "{text:?}");
            assert!(read.iter().all(|record| !record.unterminated), "{text:?}");
            assert_eq!(read[2].cells, ["last", "one"], "{text:?}");
            assert_eq!(read[2].line, 4, "{text:?}");
        }
        assert_eq!(
            records("a,b\n\"Two\nLines\" ,Band")[1].cells,
            ["Two\nLines ", "Band"]
        );
    }
}
