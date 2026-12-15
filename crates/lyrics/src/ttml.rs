use std::collections::{HashMap, HashSet};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use roxmltree::{Document, Node};

use music::{Lyrics, LyricsLane, LyricsLine, LyricsWord, Voice};

const META: &str = "http://www.w3.org/ns/ttml#metadata";
const XML: &str = "http://www.w3.org/XML/1998/namespace";
const COMPOSER: &str = "https://composer.betterlyrics.org/ttml";
const BACKGROUND: &str = "x-bg";
const ASIDES: [&str; 2] = ["x-translation", "x-roman"];
/// Bound recursion when reading nested vocal spans.
const MAX_DEPTH: usize = 64;

pub struct Sheet {
    pub lyrics: Lyrics,
    pub writers: Vec<String>,
}

impl From<Lyrics> for Sheet {
    fn from(lyrics: Lyrics) -> Self {
        Self {
            lyrics,
            writers: Vec::new(),
        }
    }
}

/// Keep the worker's existing songwriter list within its shared reply budget.
pub fn parse(xml: &str) -> Result<Sheet> {
    decode(xml, false)
}

/// Local files and offline samples can also include Better Lyrics Composer credits.
pub fn parse_with_composer(xml: &str) -> Result<Sheet> {
    decode(xml, true)
}

fn decode(xml: &str, composer: bool) -> Result<Sheet> {
    let document = Document::parse(xml).context("cannot read the ttml")?;
    // Each paragraph owns its descendants. Nested paragraphs would copy the
    // same text into every enclosing line before the sheet size is known.
    for node in document.descendants().filter(Node::is_element) {
        ensure!(
            node.ancestors().nth(MAX_DEPTH).is_none(),
            "ttml nesting too deep"
        );
        if named(node, "p") {
            ensure!(
                !node.ancestors().skip(1).any(|parent| named(parent, "p")),
                "nested ttml paragraph"
            );
        }
    }
    let singers = singers(&document);
    let lead = lead(&document, &singers);
    let mut lines: Vec<LyricsLine> = paragraphs(&document)
        .filter_map(|paragraph| line(paragraph, lead, &singers))
        .collect();

    let timed = lines
        .iter()
        .any(|line| line.end.is_some() || line.words.is_some());
    let lyrics = match timed {
        true => {
            super::lrc::normalize(&mut lines);
            Lyrics::Synced {
                lines: lines.into(),
            }
        }
        false => crate::plain(
            lines
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        ),
    };

    Ok(Sheet {
        lyrics,
        writers: writers(&document, composer),
    })
}

fn paragraphs<'a>(document: &'a Document<'a>) -> impl Iterator<Item = Node<'a, 'a>> {
    document.descendants().filter(|node| named(*node, "p"))
}

/// Keep the original credits first. Better Lyrics Composer stores additional
/// songwriters alongside unrelated metadata such as the submitter.
fn writers(document: &Document, composer: bool) -> Vec<String> {
    let original = document
        .descendants()
        .filter(|node| named(*node, "songwriter"))
        .filter_map(|node| node.text())
        .map(str::trim)
        .filter(|name| !name.is_empty());
    if !composer {
        return original.map(str::to_owned).collect();
    }
    let composed = document
        .root()
        .children()
        .filter(|node| named(*node, "tt"))
        .flat_map(|tt| tt.children())
        .filter(|node| named(*node, "head"))
        .flat_map(|head| head.children())
        .filter(|node| named(*node, "metadata"))
        .flat_map(|metadata| metadata.children())
        .filter(|node| {
            node.has_tag_name((COMPOSER, "meta")) && node.attribute("key") == Some("songwriter")
        })
        .filter_map(|node| node.attribute("value"))
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let mut seen = HashSet::new();
    original
        .chain(composed)
        .filter(|name| seen.insert(*name))
        .map(str::to_owned)
        .collect()
}

fn singers<'a>(document: &'a Document<'a>) -> HashMap<&'a str, bool> {
    document
        .descendants()
        .filter(|node| named(*node, "agent"))
        .filter_map(|node| {
            let id = node.attribute((XML, "id"))?;
            Some((id, node.attribute("type") == Some("person")))
        })
        .collect()
}

fn lead<'a>(document: &'a Document<'a>, singers: &HashMap<&str, bool>) -> Option<&'a str> {
    paragraphs(document)
        .filter_map(|paragraph| paragraph.attribute((META, "agent")))
        .find(|agent| sings(singers, agent))
}

fn line(paragraph: Node, lead: Option<&str>, singers: &HashMap<&str, bool>) -> Option<LyricsLine> {
    let (mut words, secondary) = sung(paragraph);
    let text = match words.is_empty() {
        true => spoken(paragraph),
        false => joined(&mut words),
    };
    if text.is_empty() && secondary.is_empty() {
        return None;
    }

    let start = stamp(paragraph, "begin")
        .or_else(|| words.first().map(|word| word.start))
        .or_else(|| secondary.first().map(|lane| lane.start))
        .unwrap_or(Duration::ZERO);
    let end = stamp(paragraph, "end").or_else(|| words.last().map(|word| word.end));

    Some(LyricsLine {
        start,
        end: end.map(|end| end.max(start)),
        text,
        romanized: None,
        words: (!words.is_empty()).then_some(words),
        secondary,
        voice: voice(paragraph, lead, singers),
    })
}

fn voice(paragraph: Node, lead: Option<&str>, singers: &HashMap<&str, bool>) -> Voice {
    let Some(agent) = paragraph.attribute((META, "agent")) else {
        return Voice::Lead;
    };
    match sings(singers, agent) && Some(agent) != lead {
        true => Voice::Counter,
        false => Voice::Lead,
    }
}

fn sings(singers: &HashMap<&str, bool>, agent: &str) -> bool {
    singers.get(agent).copied().unwrap_or(false)
}

fn sung(parent: Node) -> (Vec<LyricsWord>, Vec<LyricsLane>) {
    let mut words: Vec<LyricsWord> = Vec::new();
    let mut lanes = Vec::new();
    for child in parent.children() {
        if child.is_text() {
            if let Some(word) = words.last_mut() {
                word.text.push_str(child.text().unwrap_or_default());
            }
            continue;
        }
        if !child.is_element() {
            continue;
        }
        match role(child) {
            Some(BACKGROUND) => lanes.extend(lane(child)),
            Some(role) if ASIDES.contains(&role) => {}
            _ if child.has_attribute("begin") => {
                let Some(word) = word(child) else { continue };
                match (word.text.trim().is_empty(), words.last_mut()) {
                    (false, _) => words.push(word),
                    (true, Some(previous)) => previous.text.push_str(&word.text),
                    (true, None) => {}
                }
            }
            _ => {
                let (inner, mut nested) = sung(child);
                words.extend(inner);
                lanes.append(&mut nested);
            }
        }
    }
    (words, lanes)
}

fn lane(span: Node) -> Option<LyricsLane> {
    let (mut words, _) = sung(span);
    let text = joined(&mut words);
    if text.is_empty() {
        return None;
    }
    Some(LyricsLane {
        start: stamp(span, "begin").or_else(|| words.first().map(|word| word.start))?,
        end: stamp(span, "end").or_else(|| words.last().map(|word| word.end)),
        text,
        romanized: None,
        words: Some(words),
    })
}

/// A timed span as one word. A span that holds only a space is still a word here, so the caller
/// can keep that space between the words around it.
fn word(span: Node) -> Option<LyricsWord> {
    let start = stamp(span, "begin")?;
    let end = stamp(span, "end").unwrap_or(start);
    let text: String = span
        .children()
        .filter(Node::is_text)
        .filter_map(|node| node.text())
        .collect();
    Some(LyricsWord {
        start,
        end: end.max(start),
        text,
    })
}

fn spoken(paragraph: Node) -> String {
    paragraph
        .descendants()
        .filter(Node::is_text)
        .filter(|node| !aside(*node))
        .filter_map(|node| node.text())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn aside(node: Node) -> bool {
    node.ancestors()
        .filter_map(role)
        .any(|role| role == BACKGROUND || ASIDES.contains(&role))
}

/// The text the words spell. The space before the first word and after the last is cut from the
/// words too, so each word is still found in the text it is part of.
fn joined(words: &mut [LyricsWord]) -> String {
    if let Some(first) = words.first_mut() {
        first.text = first.text.trim_start().to_owned();
    }
    if let Some(last) = words.last_mut() {
        let kept = last.text.trim_end().len();
        last.text.truncate(kept);
    }
    words.iter().map(|word| word.text.as_str()).collect()
}

fn role<'a>(node: Node<'a, 'a>) -> Option<&'a str> {
    node.attribute((META, "role"))
}

fn named(node: Node, name: &str) -> bool {
    node.is_element() && node.tag_name().name() == name
}

fn stamp(node: Node, name: &str) -> Option<Duration> {
    let stamp = node.attribute(name)?.trim().trim_end_matches('s');
    let mut seconds = 0f64;
    for part in stamp.split(':') {
        seconds = seconds * 60. + part.parse::<f64>().ok()?;
    }
    if !seconds.is_finite() {
        return None;
    }
    Duration::try_from_secs_f64(seconds.max(0.)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = r#"<body><div><p begin="0s" end="1s">Synthetic line</p></div></body>"#;

    fn sheet(head: &str, body: &str) -> Sheet {
        let xml = format!(
            r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttm="http://www.w3.org/ns/ttml#metadata" xmlns:c="https://composer.betterlyrics.org/ttml" xmlns:o="https://example.invalid/other"><head>{head}</head>{body}</tt>"#
        );
        parse_with_composer(&xml).expect("synthetic ttml parses")
    }

    #[test]
    fn composer_songwriters_are_read_in_order_and_trimmed() {
        let head = r#"<metadata>
            <c:meta key="songwriter" value=" Synthetic Writer "/>
            <c:meta key="songwriter" value="   "/>
            <c:meta key="songwriter" value="Second Synthetic"/>
        </metadata>"#;
        let parsed = sheet(head, BODY);
        assert_eq!(parsed.lyrics, sheet("", BODY).lyrics);
        assert_eq!(parsed.writers, ["Synthetic Writer", "Second Synthetic"]);
    }

    #[test]
    fn apple_songwriters_still_come_first_and_are_not_repeated() {
        let head = r#"<metadata>
            <c:meta key="songwriter" value="Shared Synthetic"/>
            <c:meta key="songwriter" value="Composer Only"/>
            <iTunesMetadata><songwriters>
                <songwriter> Apple Synthetic </songwriter>
                <songwriter>Shared Synthetic</songwriter>
            </songwriters></iTunesMetadata>
        </metadata>"#;
        assert_eq!(
            sheet(head, BODY).writers,
            ["Apple Synthetic", "Shared Synthetic", "Composer Only"]
        );
        let xml = format!(r#"<tt xmlns:c="{COMPOSER}"><head>{head}</head>{BODY}</tt>"#);
        assert_eq!(
            parse(&xml).unwrap().writers,
            ["Apple Synthetic", "Shared Synthetic"]
        );
    }

    #[test]
    fn other_keys_namespaces_and_places_credit_nobody() {
        let head = r#"<metadata>
            <c:meta key="submitter" value="Synthetic Submitter"/>
            <c:meta key="translator" value="Synthetic Translator"/>
            <c:meta key="role" value="Synthetic Role"/>
            <c:meta key="Songwriter" value="Wrong Case"/>
            <c:meta value="No Key"/>
            <o:meta key="songwriter" value="Other Namespace"/>
            <meta key="songwriter" value="Ttml Namespace"/>
            <c:group><c:meta key="songwriter" value="Nested Deeper"/></c:group>
        </metadata>
        <c:meta key="songwriter" value="Outside Metadata"/>"#;
        let body = r#"<body><metadata><c:meta key="songwriter" value="Body Metadata"/></metadata>
            <div><p begin="0s" end="1s"><c:meta key="songwriter" value="Body Markup"/>Synthetic line</p></div></body>"#;
        assert!(sheet(head, body).writers.is_empty());
    }
}
