//! Internal, stateless Studio preflight. Only the API knows cases or writes approvals.
use std::time::Duration;

use axum::{Json, extract::State, http::StatusCode};
use music::lyrics_wire::{Event, RESPONSE_LIMIT, Request};
use music::{Lyrics, LyricsHit, LyricsQuery, LyricsWord};
use serde_json::{Value, json};

use crate::server::Worker;
use crate::slots::Class;

/// Tolerate the same small rounding backstep as automatic word validation.
const ROUNDING: Duration = Duration::from_millis(100);

/// Check one frozen source reply with Desktop's own parser and recording rules.
/// Never consult the provider cache or substitute another hit.
pub async fn check(
    State(worker): State<Worker>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, StatusCode> {
    let slot = worker
        .admit(Class::Background)
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let (query, hit) = decode(&body)?;
        Ok(Json(match validate(&query, &hit) {
            Ok(()) => json!({
                "grade":format!("{:?}", lyrics::automatic_grade(&query,&hit)),
                "dropped": dropped_words(&hit.lyrics, query.duration),
            }),
            Err(problem) => json!({"problem":problem}),
        }))
    })
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
}

/// Enforce the wire budget even outside the router, then accept exactly one
/// bounded recording request and one hit from a known online source.
fn decode(body: &[u8]) -> Result<(LyricsQuery, LyricsHit), StatusCode> {
    if body.len() > RESPONSE_LIMIT {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let Json((request, reply)) =
        Json::<(Request, Event)>::from_bytes(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let query = request.into_query().map_err(|_| StatusCode::BAD_REQUEST)?;
    let (_, hits) = reply
        .into_reply()
        .ok()
        .flatten()
        .ok_or(StatusCode::BAD_REQUEST)?;
    let [hit] = hits.try_into().map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok((query, hit))
}

/// Return the flattened lane indices where Desktop will hide unreliable word
/// timing. Count each primary cue followed by its backing lanes in source order.
fn dropped_words(sheet: &Lyrics, duration: Duration) -> Vec<usize> {
    let mut display = sheet.clone();
    lyrics::prepare_approval(&mut display, duration);
    let (Lyrics::Synced { lines }, Lyrics::Synced { lines: cleaned }) = (sheet, &display) else {
        return Vec::new();
    };
    fn timed(line: &music::LyricsLine) -> impl Iterator<Item = bool> + '_ {
        std::iter::once(line.words.as_ref().is_some_and(|w| !w.is_empty()))
            .chain(line.secondary.iter().map(music::LyricsLane::worded))
    }
    lines
        .iter()
        .flat_map(timed)
        .zip(cleaned.iter().flat_map(timed))
        .enumerate()
        .filter_map(|(i, (was, kept))| (was && !kept).then_some(i))
        .collect()
}

fn validate(query: &LyricsQuery, hit: &LyricsHit) -> Result<(), &'static str> {
    if query.duration.is_zero()
        || hit.instrumental
        || !lyrics::same_performance(query, hit)
        || hit
            .duration
            .is_some_and(|d| d.abs_diff(query.duration) > Duration::from_secs(3))
    {
        return Err("recording");
    }
    if !lyrics::eligible(query, hit)
        || matches!(
            lyrics::automatic_grade(query, hit),
            lyrics::Grade::Truncated | lyrics::Grade::Uncertain
        )
    {
        return Err("coverage");
    }
    if let Lyrics::Synced { lines } = &hit.lyrics {
        let mut ends = [Duration::ZERO; 2];
        let mut last = Duration::ZERO;
        for (index, line) in lines.iter().enumerate() {
            let end = &mut ends[usize::from(!line.voice.lead())];
            if line.start < last || line.start.saturating_add(ROUNDING) < *end {
                return Err("overlap");
            }
            last = line.start;
            *end = span(
                line.start,
                lyrics::line_end(lines, index),
                &line.text,
                line.words.as_deref(),
                query.duration,
            )?;
            for lane in &line.secondary {
                span(
                    lane.start,
                    lane.end,
                    &lane.text,
                    lane.words.as_deref(),
                    query.duration,
                )?;
            }
        }
    }
    Ok(())
}

/// Independent background voices may overlap. Within a lane, every word must fit.
fn span(
    start: Duration,
    end: Option<Duration>,
    text: &str,
    words: Option<&[LyricsWord]>,
    duration: Duration,
) -> Result<Duration, &'static str> {
    let limit = end.unwrap_or(duration);
    if text.trim().is_empty()
        && words.is_none_or(|w| w.is_empty())
        && start <= duration
        && end.is_none_or(|e| e >= start && e <= duration)
    {
        return Ok(start);
    }
    if text.trim().is_empty() || start >= limit || limit > duration {
        return Err("span");
    }
    let mut previous = start;
    for word in words.unwrap_or_default() {
        if word.start.saturating_add(ROUNDING) < start
            || word.start.saturating_add(ROUNDING) < previous
            || word.end <= word.start
            || word.end > limit.saturating_add(ROUNDING).min(duration)
        {
            return Err("word");
        }
        previous = previous.max(word.end);
    }
    Ok(end.unwrap_or(start).max(previous))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_bounds_the_body_before_parsing_a_single_candidate() {
        let query = Request::from(&crate::cache::tests::query());
        let encode = |n| {
            let reply = Event::reply("Kugou", vec![LyricsHit::default(); n]);
            serde_json::to_vec(&(&query, reply)).unwrap()
        };
        let mut body = encode(1);
        body.resize(RESPONSE_LIMIT, b' ');
        assert!(decode(&body).is_ok());
        body.push(b' ');
        assert_eq!(decode(&body).err(), Some(StatusCode::PAYLOAD_TOO_LARGE));
        for invalid in [encode(0), encode(2), b"[".to_vec()] {
            assert_eq!(decode(&invalid).err(), Some(StatusCode::BAD_REQUEST));
        }
    }

    #[test]
    fn another_voice_can_start_before_the_last_word_finishes() {
        use music::{LyricsLine, Voice};
        let at = Duration::from_secs;
        let query = LyricsQuery {
            title: "Example".into(),
            artist: "Sample".into(),
            duration: at(18),
            ..Default::default()
        };
        let check = |voice| {
            let lead = LyricsLine {
                start: at(10),
                end: Some(at(12)),
                text: "first".into(),
                words: Some(vec![LyricsWord {
                    start: at(10),
                    end: at(15),
                    text: "first".into(),
                }]),
                ..Default::default()
            };
            let next = LyricsLine {
                start: at(12),
                end: Some(at(17)),
                text: "second".into(),
                voice,
                ..Default::default()
            };
            let hit = LyricsHit {
                title: query.title.clone(),
                artist: query.artist.clone(),
                duration: Some(query.duration),
                lyrics: Lyrics::Synced {
                    lines: vec![lead, next].into(),
                },
                ..Default::default()
            };
            validate(&query, &hit)
        };
        assert_eq!(check(Voice::Counter), Ok(()));
        assert_eq!(check(Voice::Lead), Err("overlap"));
    }

    #[test]
    fn one_singers_words_must_fit_their_own_lane() {
        let at = Duration::from_secs;
        let word = |a, b| LyricsWord {
            start: at(a),
            end: at(b),
            text: "cue".into(),
        };
        let check = |words: &[LyricsWord]| span(at(2), Some(at(5)), "cue", Some(words), at(8));
        assert_eq!(check(&[word(2, 3), word(3, 5)]), Ok(at(5)));
        let mut rounded = word(2, 5);
        rounded.start -= ROUNDING;
        rounded.end += ROUNDING;
        assert!(check(&[rounded.clone()]).is_ok());
        assert!(span(at(2), Some(at(5)), "cue", Some(&[rounded]), at(5)).is_err());
        assert!(check(&[word(2, 4), word(3, 5)]).is_err());
        assert!(check(&[word(2, 6)]).is_err());
    }
}
