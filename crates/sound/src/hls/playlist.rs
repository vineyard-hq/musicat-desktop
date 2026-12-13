//! Strict RFC 8216 VOD HLS media playlist parsing, EXTINF timestamp lookup, and renewal
//! compatibility checking.

use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use reqwest::Url;

/// Maximum per-segment EXTINF drift tolerated across a renewed manifest.
const SEGMENT_TIMING_TOLERANCE: Duration = Duration::from_millis(1);
/// Maximum cumulative start or total duration drift tolerated across a renewed manifest.
const TOTAL_TIMING_TOLERANCE: Duration = Duration::from_millis(5);
/// Upper bound for a single segment's declared EXTINF duration (24 hours), guarding arithmetic.
const MAX_SEGMENT_SECONDS: f64 = 86_400.0;
/// Bound allocation even for playlists of short relative paths.
const MAX_SEGMENTS: usize = 32_768;

/// Supported container framing for an incremental VOD HLS media playlist.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    /// Fragmented MP4 segments preceded by a single `#EXT-X-MAP` initialization segment.
    Fmp4,
    /// Packed MPEG Layer III audio segments without `#EXT-X-MAP`.
    PackedMp3,
}

/// Classification of an HLS playlist parse failure.
#[derive(Debug)]
pub(crate) enum PlaylistError {
    /// Truncated or incomplete VOD playlist response that may succeed on retry.
    Incomplete(anyhow::Error),
    /// Permanent refusal for live, encrypted, multivariant, malformed, or unsupported playlists.
    Permanent(anyhow::Error),
}

/// Declared `#EXT-X-PLAYLIST-TYPE` tag value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlaylistType {
    Vod,
    Event,
}

/// One media segment entry in a VOD playlist with its cumulative EXTINF start timestamp.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Segment {
    pub url: Url,
    pub start: Duration,
    pub duration: Duration,
}

/// A validated, finite VOD HLS media playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Playlist {
    pub format: Format,
    pub media_sequence: u64,
    pub init_url: Option<Url>,
    pub segments: Vec<Segment>,
    pub duration: Duration,
}

impl Playlist {
    /// Parses and validates a completed HLS media playlist fetched from `base_url`.
    ///
    /// Refuses multivariant/master playlists, live or incomplete playlists missing
    /// `#EXT-X-ENDLIST`, low-latency partial segments, encrypted streams, byte-range playlists,
    /// discontinuities, invalid or misplaced `#EXT-X-MEDIA-SEQUENCE` tags, multiple or misplaced
    /// initialization segments, missing `#EXTINF` durations, and empty playlists. Partial VOD or
    /// untyped responses cut off before `#EXT-X-ENDLIST` (including mid-`#EXTINF`) classify as
    /// [`PlaylistError::Incomplete`].
    pub(crate) fn parse(base_url: &Url, text: &str) -> std::result::Result<Self, PlaylistError> {
        use PlaylistError::{Incomplete, Permanent};

        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut lines = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .peekable();

        match lines.next() {
            Some("#EXTM3U") => {}
            None => return Err(Incomplete(anyhow!("empty hls playlist"))),
            Some(_) => {
                return Err(Permanent(anyhow!(
                    "hls playlist is missing the #EXTM3U header"
                )));
            }
        }

        let mut init_url: Option<Url> = None;
        let mut playlist_type: Option<PlaylistType> = None;
        let mut media_sequence: Option<u64> = None;
        let mut pending_duration: Option<Duration> = None;
        let mut segments = Vec::new();
        let mut cursor = Duration::ZERO;
        let mut has_endlist = false;

        while let Some(line) = lines.next() {
            if let Some(tag) = line.strip_prefix('#') {
                if !tag.starts_with("EXT") {
                    continue;
                }
                if tag == "EXT-X-ENDLIST" {
                    has_endlist = true;
                    continue;
                }
                if tag.starts_with("EXT-X-STREAM-INF")
                    || tag.starts_with("EXT-X-I-FRAME-STREAM-INF")
                    || tag.starts_with("EXT-X-MEDIA:")
                    || tag.starts_with("EXT-X-SESSION-DATA")
                {
                    return Err(Permanent(anyhow!(
                        "hls multivariant playlists are unsupported"
                    )));
                }
                if tag.starts_with("EXT-X-SESSION-KEY") {
                    return Err(Permanent(anyhow!(
                        "encrypted hls playlists are unsupported"
                    )));
                }
                if tag.starts_with("EXT-X-BYTERANGE") {
                    return Err(Permanent(anyhow!(
                        "hls byte-range segments are unsupported"
                    )));
                }
                if tag == "EXT-X-DISCONTINUITY" || tag.starts_with("EXT-X-DISCONTINUITY-SEQUENCE") {
                    return Err(Permanent(anyhow!("hls discontinuity tags are unsupported")));
                }
                if tag.starts_with("EXT-X-I-FRAMES-ONLY") {
                    return Err(Permanent(anyhow!(
                        "hls i-frames-only playlists are unsupported"
                    )));
                }
                if tag == "EXT-X-GAP" {
                    return Err(Permanent(anyhow!("hls gap segments are unsupported")));
                }
                if tag.starts_with("EXT-X-PART")
                    || tag.starts_with("EXT-X-PRELOAD-HINT")
                    || tag.starts_with("EXT-X-RENDITION-REPORT")
                    || tag.starts_with("EXT-X-SERVER-CONTROL")
                    || tag.starts_with("EXT-X-SKIP")
                {
                    return Err(Permanent(anyhow!(
                        "low-latency live hls playlists are unsupported"
                    )));
                }
                if tag == "EXT-X-PLAYLIST-TYPE" {
                    return Err(Permanent(anyhow!("unsupported hls playlist type")));
                }
                if let Some(kind) = tag.strip_prefix("EXT-X-PLAYLIST-TYPE:") {
                    let parsed = match kind.trim() {
                        "VOD" => PlaylistType::Vod,
                        "EVENT" => PlaylistType::Event,
                        other => {
                            return Err(Permanent(anyhow!(
                                "unsupported hls playlist type: {other}"
                            )));
                        }
                    };
                    if playlist_type.is_some() {
                        return Err(Permanent(anyhow!("duplicate EXT-X-PLAYLIST-TYPE tag")));
                    }
                    playlist_type = Some(parsed);
                    continue;
                }
                if tag == "EXT-X-MEDIA-SEQUENCE" {
                    return Err(Permanent(anyhow!("invalid EXT-X-MEDIA-SEQUENCE tag")));
                }
                if let Some(rest) = tag.strip_prefix("EXT-X-MEDIA-SEQUENCE:") {
                    if media_sequence.is_some() {
                        return Err(Permanent(anyhow!("duplicate EXT-X-MEDIA-SEQUENCE tag")));
                    }
                    if !segments.is_empty() || pending_duration.is_some() {
                        return Err(Permanent(anyhow!(
                            "EXT-X-MEDIA-SEQUENCE must appear before media segments"
                        )));
                    }
                    media_sequence = Some(parse_media_sequence(rest).map_err(Permanent)?);
                    continue;
                }
                if tag == "EXT-X-KEY" {
                    return Err(Permanent(anyhow!("encrypted hls streams are unsupported")));
                }
                if let Some(rest) = tag.strip_prefix("EXT-X-KEY:") {
                    validate_key_tag(rest).map_err(Permanent)?;
                    continue;
                }
                if let Some(rest) = tag.strip_prefix("EXT-X-MAP:") {
                    if init_url.is_some() || !segments.is_empty() {
                        return Err(Permanent(anyhow!(
                            "hls requires a single initialization segment before media segments"
                        )));
                    }
                    init_url = Some(parse_map_tag(base_url, rest).map_err(Permanent)?);
                    continue;
                }
                if let Some(rest) = tag.strip_prefix("EXTINF:") {
                    if pending_duration.is_some() {
                        return Err(Permanent(anyhow!(
                            "hls playlist has consecutive EXTINF tags without a segment uri"
                        )));
                    }
                    match parse_extinf(rest) {
                        Ok(duration) => pending_duration = Some(duration),
                        Err(error)
                            if lines.peek().is_none()
                                && !has_endlist
                                && playlist_type != Some(PlaylistType::Event)
                                && is_truncated_extinf(rest) =>
                        {
                            return Err(Incomplete(error));
                        }
                        Err(error) => return Err(Permanent(error)),
                    }
                    continue;
                }
                continue;
            }

            let Some(duration) = pending_duration.take() else {
                return Err(Permanent(anyhow!(
                    "hls media segment is missing an EXTINF duration"
                )));
            };
            let url = resolve_uri(base_url, line).map_err(Permanent)?;
            let start = cursor;
            cursor = cursor
                .checked_add(duration)
                .context("hls playlist duration overflows")
                .map_err(Permanent)?;
            if segments.len() >= MAX_SEGMENTS {
                return Err(Permanent(anyhow!("too many hls segments")));
            }
            segments.push(Segment {
                url,
                start,
                duration,
            });
        }

        if !has_endlist {
            let error = anyhow!("live or incomplete hls playlists are unsupported");
            return Err(match playlist_type {
                Some(PlaylistType::Event) => Permanent(error),
                Some(PlaylistType::Vod) | None => Incomplete(error),
            });
        }
        if pending_duration.is_some() {
            return Err(Permanent(anyhow!(
                "hls playlist has a trailing EXTINF tag without a segment uri"
            )));
        }
        if segments.is_empty() {
            return Err(Permanent(anyhow!(
                "hls playlist contains no media segments"
            )));
        }

        let format = match init_url {
            Some(_) => Format::Fmp4,
            None => Format::PackedMp3,
        };
        Ok(Self {
            format,
            media_sequence: media_sequence.unwrap_or(0),
            init_url,
            segments,
            duration: cursor,
        })
    }

    /// Maps `position` onto `(segment_index, offset_within_segment)` using the playlist's EXTINF
    /// timeline, or returns `None` when `position` is at or past the end of the stream.
    pub(crate) fn locate(&self, position: Duration) -> Option<(usize, Duration)> {
        if position >= self.duration || self.segments.is_empty() {
            return None;
        }
        let index = self
            .segments
            .partition_point(|segment| segment.start <= position)
            .saturating_sub(1);
        let offset = position.saturating_sub(self.segments[index].start);
        Some((index, offset))
    }

    /// Verifies that `renewed` describes the same media layout and EXTINF timing as `self`,
    /// so segment indices and cached payloads stay aligned after a manifest refresh.
    pub(crate) fn ensure_compatible(&self, renewed: &Self) -> Result<()> {
        if self.format != renewed.format {
            bail!("renewed hls manifest changed container format");
        }
        if self.media_sequence != renewed.media_sequence {
            bail!(
                "renewed hls manifest changed media sequence from {} to {}",
                self.media_sequence,
                renewed.media_sequence
            );
        }
        if self.segments.len() != renewed.segments.len() {
            bail!(
                "renewed hls manifest changed segment count from {} to {}",
                self.segments.len(),
                renewed.segments.len()
            );
        }
        if self.duration.abs_diff(renewed.duration) > TOTAL_TIMING_TOLERANCE {
            bail!(
                "renewed hls manifest changed total duration from {:?} to {:?}",
                self.duration,
                renewed.duration
            );
        }
        for (index, (original, fresh)) in self.segments.iter().zip(&renewed.segments).enumerate() {
            // Signatures and CDN hosts can rotate, but cached indices must
            // continue to name the same media resources.
            if original.url.path() != fresh.url.path() {
                bail!("renewed hls manifest changed segment path at index {index}");
            }
            if original.duration.abs_diff(fresh.duration) > SEGMENT_TIMING_TOLERANCE
                || original.start.abs_diff(fresh.start) > TOTAL_TIMING_TOLERANCE
            {
                bail!("renewed hls manifest timing diverged at segment {index}");
            }
        }
        Ok(())
    }
}

/// Parses `#EXT-X-MEDIA-SEQUENCE:<number>` as a non-negative RFC 8216 decimal integer.
fn parse_media_sequence(rest: &str) -> Result<u64> {
    let raw = rest.trim();
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("invalid EXT-X-MEDIA-SEQUENCE value: {raw}");
    }
    raw.parse::<u64>()
        .with_context(|| format!("cannot parse EXT-X-MEDIA-SEQUENCE '{raw}'"))
}

/// Parses `#EXTINF:<duration>[,<title>]`.
fn parse_extinf(rest: &str) -> Result<Duration> {
    let raw = rest.split(',').next().unwrap_or_default().trim();
    let seconds: f64 = raw
        .parse()
        .with_context(|| format!("cannot parse EXTINF duration '{raw}'"))?;
    if !seconds.is_finite() || seconds <= 0.0 || seconds > MAX_SEGMENT_SECONDS {
        bail!("invalid EXTINF segment duration: {raw}");
    }
    let duration = Duration::from_secs_f64(seconds);
    if duration.is_zero() {
        bail!("EXTINF segment duration is zero");
    }
    Ok(duration)
}

/// Whether `rest` after `#EXTINF:` can still be a truncated prefix of a valid positive duration.
fn is_truncated_extinf(rest: &str) -> bool {
    let raw = rest.trim();
    if raw.is_empty() {
        return true;
    }
    if raw.contains(',') || !raw.starts_with('0') {
        return false;
    }
    let mut dots = 0usize;
    raw.bytes().all(|byte| match byte {
        b'0' => true,
        b'.' => {
            dots += 1;
            dots <= 1
        }
        _ => false,
    })
}

/// Validates `#EXT-X-KEY` attributes and refuses every method other than `METHOD=NONE`.
fn validate_key_tag(rest: &str) -> Result<()> {
    let attributes = parse_attributes(rest)?;
    let method = attributes
        .iter()
        .find(|(key, _)| *key == "METHOD")
        .map(|(_, value)| *value);
    if method != Some("NONE") {
        bail!("encrypted hls streams are unsupported");
    }
    Ok(())
}

/// Parses `#EXT-X-MAP` attributes, rejecting byte ranges and resolving the initialization URI.
fn parse_map_tag(base_url: &Url, rest: &str) -> Result<Url> {
    let attributes = parse_attributes(rest)?;
    let mut uri: Option<&str> = None;
    for (key, value) in attributes {
        match key {
            "URI" => uri = Some(value),
            "BYTERANGE" => bail!("hls byte-range initialization segments are unsupported"),
            _ => {}
        }
    }
    let uri = uri
        .map(str::trim)
        .filter(|uri| !uri.is_empty())
        .context("hls EXT-X-MAP tag is missing a URI")?;
    resolve_uri(base_url, uri)
}

/// Parses an RFC 8216 attribute list (`KEY=VALUE,KEY="QUOTED,VALUE"`), unquoting quoted strings.
fn parse_attributes(input: &str) -> Result<Vec<(&str, &str)>> {
    let mut out = Vec::new();
    let mut rest = input.trim();
    while !rest.is_empty() {
        let Some((key, after_eq)) = rest.split_once('=') else {
            bail!("malformed hls attribute list");
        };
        let key = key.trim();
        if key.is_empty() {
            bail!("empty key in hls attribute list");
        }
        let after_eq = after_eq.trim_start();
        let (value, tail) = if let Some(quoted) = after_eq.strip_prefix('"') {
            let Some((inside, after_quote)) = quoted.split_once('"') else {
                bail!("unterminated quoted string in hls attribute list");
            };
            let after_quote = after_quote.trim_start();
            let tail = match after_quote.is_empty() {
                true => "",
                false => after_quote
                    .strip_prefix(',')
                    .context("missing comma in hls attribute list")?,
            };
            (inside, tail)
        } else {
            match after_eq.split_once(',') {
                Some((value, tail)) => (value.trim(), tail),
                None => (after_eq.trim(), ""),
            }
        };
        out.push((key, value));
        rest = tail.trim_start();
    }
    Ok(out)
}

/// Resolves a segment or map URI against `base_url`, decoding HTML-escaped `&amp;` query dividers.
fn resolve_uri(base_url: &Url, raw: &str) -> Result<Url> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("empty hls segment uri");
    }
    let mut url = base_url
        .join(raw)
        .context("cannot resolve hls segment uri")?;
    if let Some(query) = url.query().filter(|q| q.contains("&amp;")) {
        url.set_query(Some(&query.replace("&amp;", "&")));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://cdn.example/streams/track/playlist.m3u8?token=abc").unwrap()
    }

    #[test]
    fn preserves_literal_entities_outside_query_strings() {
        let resource = resolve_uri(&base(), "audio&amp;live.mp3?a=1&amp;b=2#c&amp;d").unwrap();
        assert_eq!(resource.path(), "/streams/track/audio&amp;live.mp3");
        assert_eq!(resource.query(), Some("a=1&b=2"));
        assert_eq!(resource.fragment(), Some("c&amp;d"));
    }

    #[test]
    fn parses_fmp4_and_packed_mp3_vod_playlists() {
        let fmp4 = "\u{feff}#EXTM3U\r\n\
            #EXT-X-VERSION:7\r\n\
            #EXT-X-TARGETDURATION:10\r\n\
            #EXT-X-PLAYLIST-TYPE:VOD\r\n\
            #EXT-X-MAP:URI=\"init,0.mp4?a=1&amp;b=2\"\r\n\
            #EXTINF:4.500,title\r\n\
            seg0.m4s?sig=1&amp;x=2\r\n\
            #EXTINF:5.500,\r\n\
            /root/seg1.m4s\r\n\
            #EXT-X-ENDLIST\r\n";

        let parsed = Playlist::parse(&base(), fmp4).unwrap();
        assert_eq!(parsed.format, Format::Fmp4);
        assert_eq!(
            parsed.init_url.as_ref().map(Url::as_str),
            Some("https://cdn.example/streams/track/init,0.mp4?a=1&b=2")
        );
        assert_eq!(parsed.segments.len(), 2);
        assert_eq!(
            parsed.segments[0].url.as_str(),
            "https://cdn.example/streams/track/seg0.m4s?sig=1&x=2"
        );
        assert_eq!(
            parsed.segments[1].url.as_str(),
            "https://cdn.example/root/seg1.m4s"
        );
        assert_eq!(parsed.segments[0].start, Duration::ZERO);
        assert_eq!(parsed.segments[1].start, Duration::from_millis(4500));
        assert_eq!(parsed.duration, Duration::from_secs(10));

        let mp3 = "#EXTM3U\n\
            #EXT-X-KEY:METHOD=NONE\n\
            #EXTINF:10.0,\n\
            https://media.example/0.mp3\n\
            #EXTINF:2.25,\n\
            https://media.example/1.mp3\n\
            #EXT-X-ENDLIST\n";
        let parsed = Playlist::parse(&base(), mp3).unwrap();
        assert_eq!(parsed.format, Format::PackedMp3);
        assert_eq!(parsed.media_sequence, 0);
        assert!(parsed.init_url.is_none());
        assert_eq!(parsed.duration, Duration::from_millis(12_250));
        let early = mp3
            .replace("#EXT-X-ENDLIST", "")
            .replace("#EXTINF:2.25", "#EXT-X-ENDLIST\n#EXTINF:2.25");
        assert_eq!(
            Playlist::parse(&base(), &early).unwrap().duration,
            parsed.duration
        );
        let leading_endlist = "#EXTM3U\n\
            #EXT-X-ENDLIST\n\
            #EXTINF:10.0,\n\
            https://media.example/0.mp3\n\
            #EXTINF:2.25,\n\
            https://media.example/1.mp3\n";
        assert_eq!(
            Playlist::parse(&base(), leading_endlist).unwrap().duration,
            parsed.duration
        );

        let completed_event = "#EXTM3U\n\
            #EXT-X-PLAYLIST-TYPE:EVENT\n\
            #EXT-X-MEDIA-SEQUENCE:42\n\
            #EXTINF:4.0,\n\
            seg42.mp3\n\
            #EXT-X-ENDLIST\n";
        let event = Playlist::parse(&base(), completed_event).unwrap();
        assert_eq!(event.media_sequence, 42);
        assert_eq!(event.segments.len(), 1);
    }

    #[test]
    fn refuses_encrypted_live_and_unsupported_playlists() {
        let cases = [
            ("not a playlist", "missing header"),
            ("#EXTM3U\n#EXT-X-ENDLIST\n", "empty"),
            ("#EXTM3U\n#EXTINF:4.0,\nseg0.mp3\n", "live without endlist"),
            (
                "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4.0,\nseg0.mp3\n",
                "vod without endlist",
            ),
            (
                "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:4.0,\nseg0.mp3\n",
                "unfinished event",
            ),
            (
                "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE\n#EXTINF:4.0,\nseg0.mp3\n#EXT-X-ENDLIST\n",
                "media sequence without value",
            ),
            (
                "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:\n#EXTINF:4.0,\nseg0.mp3\n#EXT-X-ENDLIST\n",
                "empty media sequence",
            ),
            (
                "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:-1\n#EXTINF:4.0,\nseg0.mp3\n#EXT-X-ENDLIST\n",
                "negative media sequence",
            ),
            (
                "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:+1\n#EXTINF:4.0,\nseg0.mp3\n#EXT-X-ENDLIST\n",
                "signed media sequence",
            ),
            (
                "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:1.5\n#EXTINF:4.0,\nseg0.mp3\n#EXT-X-ENDLIST\n",
                "fractional media sequence",
            ),
            (
                "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:abc\n#EXTINF:4.0,\nseg0.mp3\n#EXT-X-ENDLIST\n",
                "non-numeric media sequence",
            ),
            (
                "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:4.0,\nseg0.mp3\n#EXT-X-ENDLIST\n",
                "duplicate media sequence",
            ),
            (
                "#EXTM3U\n#EXTINF:4.0,\n#EXT-X-MEDIA-SEQUENCE:1\nseg0.mp3\n#EXT-X-ENDLIST\n",
                "media sequence inside segment",
            ),
            (
                "#EXTM3U\n#EXTINF:4.0,\nseg0.mp3\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-ENDLIST\n",
                "media sequence after segment",
            ),
            (
                "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nlow.m3u8\n#EXT-X-ENDLIST\n",
                "multivariant",
            ),
            (
                "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4.0,\nseg0.mp3\n#EXT-X-ENDLIST\n",
                "aes-128 encrypted",
            ),
            (
                "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key.bin\"\n#EXTINF:4.0,\nseg0.mp3\n#EXT-X-ENDLIST\n",
                "sample-aes encrypted",
            ),
            (
                "#EXTM3U\n#EXT-X-SESSION-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4.0,\nseg0.mp3\n#EXT-X-ENDLIST\n",
                "session key",
            ),
            (
                "#EXTM3U\n#EXT-X-BYTERANGE:1000@0\n#EXTINF:4.0,\nseg0.mp3\n#EXT-X-ENDLIST\n",
                "byte range",
            ),
            (
                "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"700@0\"\n#EXTINF:4.0,\nseg0.m4s\n#EXT-X-ENDLIST\n",
                "map byte range",
            ),
            (
                "#EXTM3U\n#EXT-X-MAP:URI=\"a.mp4\"\n#EXTINF:4.0,\nseg0.m4s\n#EXT-X-MAP:URI=\"b.mp4\"\n#EXTINF:4.0,\nseg1.m4s\n#EXT-X-ENDLIST\n",
                "second map",
            ),
            (
                "#EXTM3U\n#EXTINF:4.0,\nseg0.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:4.0,\nseg1.m4s\n#EXT-X-ENDLIST\n",
                "discontinuity",
            ),
            (
                "#EXTM3U\n#EXT-X-PART:DURATION=0.5,URI=\"p.m4s\"\n#EXTINF:4.0,\nseg0.m4s\n#EXT-X-ENDLIST\n",
                "ll-hls part",
            ),
            ("#EXTM3U\nseg0.mp3\n#EXT-X-ENDLIST\n", "missing extinf"),
            (
                "#EXTM3U\n#EXTINF:0.0,\nseg0.mp3\n#EXT-X-ENDLIST\n",
                "zero extinf",
            ),
        ];

        for (playlist, label) in cases {
            assert!(
                Playlist::parse(&base(), playlist).is_err(),
                "expected refusal for {label}"
            );
        }
    }

    #[test]
    fn classifies_partial_vod_manifests_separately_from_live_and_unsupported() {
        let incomplete_cases = [
            ("", "empty"),
            ("#EXTM3U\n#EXT-X-VERSION:3\n", "header only"),
            ("#EXTM3U\n#EXTINF:4.0,\n", "truncated after extinf"),
            (
                "#EXTM3U\n#EXTINF:4.0,\nseg0.mp3\n",
                "untyped missing endlist",
            ),
            (
                "#EXTM3U\n#EXTINF:4.0,\nseg0.mp3\n#EXTINF:",
                "untyped cut inside final extinf",
            ),
            (
                "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4.0,\nseg0.mp3\n",
                "vod missing endlist",
            ),
            (
                "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4.0,\n",
                "vod truncated mid-entry",
            ),
            (
                "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4.0,\nseg0.mp3\n#EXTINF:",
                "vod cut inside final extinf",
            ),
            (
                "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4.0,\nseg0.mp3\n#EXTINF:0.",
                "vod cut inside fractional extinf",
            ),
        ];
        for (playlist, label) in incomplete_cases {
            assert!(
                matches!(
                    Playlist::parse(&base(), playlist),
                    Err(PlaylistError::Incomplete(_))
                ),
                "expected Incomplete for {label}"
            );
        }

        let permanent_cases = [
            ("not a playlist", "missing header"),
            ("#EXTM3U\n#EXT-X-ENDLIST\n", "empty completed"),
            (
                "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:4.0,\nseg0.mp3\n",
                "unfinished event",
            ),
            (
                "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:",
                "event cut inside extinf",
            ),
            (
                "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:\nseg0.mp3\n#EXT-X-ENDLIST\n",
                "malformed extinf in completed vod",
            ),
            (
                "#EXTM3U\n#EXT-X-ENDLIST\n#EXTINF:",
                "malformed extinf after leading endlist",
            ),
            (
                "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:abc",
                "non-numeric final extinf",
            ),
            (
                "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:0.0,",
                "zero extinf with comma",
            ),
            (
                "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:4.0,\nseg0.mp3\n",
                "encrypted vod missing endlist",
            ),
            (
                "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-PART:DURATION=0.5,URI=\"p.m4s\"\n#EXTINF:4.0,\nseg0.m4s\n",
                "ll-hls missing endlist",
            ),
            (
                "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nlow.m3u8\n",
                "multivariant",
            ),
        ];
        for (playlist, label) in permanent_cases {
            assert!(
                matches!(
                    Playlist::parse(&base(), playlist),
                    Err(PlaylistError::Permanent(_))
                ),
                "expected Permanent for {label}"
            );
        }
    }

    #[test]
    fn locates_positions_across_extinf_boundaries() {
        let text = "#EXTM3U\n\
            #EXTINF:4.0,\nseg0.mp3\n\
            #EXTINF:6.0,\nseg1.mp3\n\
            #EXTINF:2.5,\nseg2.mp3\n\
            #EXT-X-ENDLIST\n";
        let playlist = Playlist::parse(&base(), text).unwrap();

        assert_eq!(playlist.locate(Duration::ZERO), Some((0, Duration::ZERO)));
        assert_eq!(
            playlist.locate(Duration::from_millis(3_999)),
            Some((0, Duration::from_millis(3_999)))
        );
        assert_eq!(
            playlist.locate(Duration::from_secs(4)),
            Some((1, Duration::ZERO))
        );
        assert_eq!(
            playlist.locate(Duration::from_millis(7_500)),
            Some((1, Duration::from_millis(3_500)))
        );
        assert_eq!(
            playlist.locate(Duration::from_secs(10)),
            Some((2, Duration::ZERO))
        );
        assert_eq!(
            playlist.locate(Duration::from_millis(12_499)),
            Some((2, Duration::from_millis(2_499)))
        );
        assert_eq!(playlist.locate(Duration::from_millis(12_500)), None);
        assert_eq!(playlist.locate(Duration::from_secs(20)), None);
    }

    #[test]
    fn validates_compatible_timing_on_renewal() {
        let original = Playlist::parse(
            &base(),
            "#EXTM3U\n#EXTINF:4.000,\na.mp3?sig=1\n#EXTINF:6.000,\nb.mp3?sig=1\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let renewed_same = Playlist::parse(
            &base(),
            "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:4.000,\na.mp3?sig=2\n#EXTINF:6.000,\nb.mp3?sig=2\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        assert!(original.ensure_compatible(&renewed_same).is_ok());
        assert!(renewed_same.ensure_compatible(&original).is_ok());

        let mut reordered = renewed_same;
        let (first, rest) = reordered.segments.split_first_mut().unwrap();
        std::mem::swap(&mut first.url, &mut rest[0].url);
        assert!(original.ensure_compatible(&reordered).is_err());

        let shifted_sequence = Playlist::parse(
            &base(),
            "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:4.000,\na.mp3?sig=2\n#EXTINF:6.000,\nb.mp3?sig=2\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        assert!(original.ensure_compatible(&shifted_sequence).is_err());

        let nonzero = Playlist::parse(
            &base(),
            "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:4.000,\na.mp3?sig=1\n#EXTINF:6.000,\nb.mp3?sig=1\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        let nonzero_same = Playlist::parse(
            &base(),
            "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:4.000,\na.mp3?sig=2\n#EXTINF:6.000,\nb.mp3?sig=2\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        assert!(nonzero.ensure_compatible(&nonzero_same).is_ok());
        assert!(nonzero.ensure_compatible(&original).is_err());

        let changed_count = Playlist::parse(
            &base(),
            "#EXTM3U\n#EXTINF:4.000,\na.mp3\n#EXTINF:3.000,\nb.mp3\n#EXTINF:3.000,\nc.mp3\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        assert!(original.ensure_compatible(&changed_count).is_err());

        let changed_timing = Playlist::parse(
            &base(),
            "#EXTM3U\n#EXTINF:5.000,\na.mp3\n#EXTINF:5.000,\nb.mp3\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        assert!(original.ensure_compatible(&changed_timing).is_err());

        let changed_format = Playlist::parse(
            &base(),
            "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4.000,\na.m4s\n#EXTINF:6.000,\nb.m4s\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        assert!(original.ensure_compatible(&changed_format).is_err());
    }
}
