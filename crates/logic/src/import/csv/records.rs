//! The records of delimited text: RFC 4180 quoting, any line ending, and the delimiter guessed
//! from the first line.

/// The delimiters a spreadsheet export uses: a comma, a semicolon where the comma is the
/// decimal mark, and a tab.
const DELIMITERS: [char; 3] = [',', ';', '\t'];
/// The line Excel writes first to name a file's delimiter, such as `sep=;`.
const SEPARATOR_LINE: &str = "sep=";

/// One record of the file: its cells, and the line it starts on, from 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Record {
    pub line: usize,
    pub cells: Vec<String>,
    /// A quote opened in this record was never closed. The record holds only its first line,
    /// and the lines after it were read again without quoting, so one stray quote costs one row.
    pub unterminated: bool,
}

/// The records of `text`. The delimiter is the one an Excel `sep=` line names, or else the most
/// frequent of comma, semicolon and tab outside quotes on the first line. A tab-separated file
/// whose first line holds no quote is read without quoting, as Apple Music writes it, so a
/// title such as `"Heroes"` keeps its quotes. Blank lines are no records.
pub(super) fn records(text: &str) -> Vec<Record> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let first = first_line(text);
    let (delimiter, text, skipped) = match first.trim().strip_prefix(SEPARATOR_LINE) {
        Some(named) if named.chars().count() == 1 => {
            let delimiter = named.chars().next().unwrap_or(',');
            let rest = text[first.len()..].trim_start_matches(['\r', '\n']);
            (delimiter, rest, 1)
        }
        _ => (delimiter(first), text, 0),
    };
    let header = first_line(text);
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

/// The most frequent delimiter outside quotes on `line`, a comma when none appears.
fn delimiter(line: &str) -> char {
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
    let mut best = 0;
    for at in 1..DELIMITERS.len() {
        if counts[at] > counts[best] {
            best = at;
        }
    }
    DELIMITERS[best]
}

/// Splits `text` into records. A quoted cell may hold delimiters, line breaks and doubled quotes,
/// and text after its closing quote is kept rather than refused. A line ends at CR, LF or CRLF.
/// A quote never closed is kept as an unterminated record of its first line, and the text after
/// that line is split again without quoting.
fn split(text: &str, delimiter: char, quoting: bool) -> Vec<Record> {
    let mut records = Vec::new();
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut line = 1;
    let mut start = 1;
    let mut quoted = false;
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
                '"' => quoted = false,
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                        offset += 1;
                    }
                    line += 1;
                    cell.push('\n');
                }
                '\n' => {
                    line += 1;
                    cell.push('\n');
                }
                _ => cell.push(c),
            }
            continue;
        }
        match c {
            '"' if quoting && at_cell_start => {
                quoted = true;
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
                push(&mut records, std::mem::take(&mut cells), start, false);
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
        // keep the first line as the one row that cannot be read, and read on after it
        let rest = &text[record_at..];
        let end = rest.find(['\r', '\n']).unwrap_or(rest.len());
        let first = rest[..end].split(delimiter).map(str::to_owned).collect();
        push(&mut records, first, start, true);
        let after = rest[end..]
            .strip_prefix("\r\n")
            .or_else(|| rest[end..].strip_prefix(['\r', '\n']))
            .unwrap_or_default();
        records.extend(
            split(after, delimiter, false)
                .into_iter()
                .map(|mut record| {
                    record.line += start;
                    record
                }),
        );
        return records;
    }
    if !cell.is_empty() || !cells.is_empty() {
        cells.push(cell);
        push(&mut records, cells, start, false);
    }
    records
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
}
