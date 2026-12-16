//! The one-line lyrics strip of the mini player: the verse being sung, lit word by word where
//! the lyrics time their words, hidden when the track has no timed lyrics.

use std::time::Duration;

use gpui::prelude::*;

use gpui::accesskit::Role;
use gpui::{
    AnyElement, App, Context, Entity, HighlightStyle, Pixels, Render, SharedString, StyledText,
    Task, TextRun, Window, div,
};
use i18n::t;
use music::LyricsLine;
use state::{AppSettings, Lyrics, LyricsState, Musicat, Playback, PlaybackState};
use ui::{ActiveTheme as _, Text};

/// How long the quiet after a verse's last word has to be before the strip moves on to the next
/// verse early, dimmed, the way the lyrics sheet marks a melody break.
const BREAK: Duration = Duration::from_secs(5);
/// How far past a word or verse boundary a wake lands, so the clock it reads is past it.
const LATE: Duration = Duration::from_millis(12);
/// Which verse the strip shows, and how far into it the song is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verse {
    /// The verse being sung, with how many of its timed words have begun. `None` lights the
    /// whole verse, for a verse without timed words or with word lighting off.
    Sung { line: usize, words: Option<usize> },
    /// The next verse, dimmed, before the first verse and across a long break.
    Ahead(usize),
}

/// A line wakes at word boundaries and animates only during a sweep or pan.
/// It stays mounted to request timed lyrics while the tray is collapsed.
pub(crate) struct MiniLyrics {
    playback: Entity<Playback>,
    lyrics: Entity<Lyrics>,
    settings: Entity<AppSettings>,
    /// What the last render drew.
    drawn: Option<Verse>,
    /// The wake set for the next boundary the strip has to show, while the song plays.
    wake: Option<Task<()>>,
    deadline: Option<Duration>,
    visibility: Option<gpui::Subscription>,
    visible: bool,
    playing: bool,
    paged: bool,
}

impl MiniLyrics {
    pub(crate) fn new(cx: &mut Context<Self>) -> Self {
        let musicat = Musicat::global(cx);
        let playback = musicat.playback.clone();
        let lyrics = musicat.lyrics.clone();
        let settings = musicat.settings.clone();
        cx.observe(&playback, |this, _, cx| this.follow(cx))
            .detach();
        let ticks = playback.read(cx).ticks().clone();
        cx.observe(&ticks, |this, _, cx| this.follow(cx)).detach();
        // a new answer, a recheck asking to be drawn or lyrics turned off always redraw
        cx.observe(&lyrics, |this, _, cx| {
            this.deadline = None;
            this.wake = None;
            cx.notify();
        })
        .detach();
        cx.observe(&settings, |_, _, cx| cx.notify()).detach();
        Self {
            playback,
            lyrics,
            settings,
            drawn: None,
            wake: None,
            deadline: None,
            visibility: None,
            visible: false,
            playing: false,
            paged: false,
        }
    }

    /// The parent grows the window only for timed lyrics. Keeping the strip
    /// mounted lets it request deferred lyrics even before a result is available.
    pub(crate) fn available(&self, cx: &App) -> bool {
        synced(self.lyrics.read(cx)).is_some()
    }

    /// A paused line has no pending wake. A seek or a new set of lyrics redraws it.
    fn follow(&mut self, cx: &mut Context<Self>) {
        if !self.visible {
            return;
        }
        let (verse, at, until) = self.shown(cx);
        if self.drawn != verse || self.paged {
            cx.notify();
        }
        self.deadline = None;
        self.arm(at, until, cx);
    }

    fn shown(&mut self, cx: &App) -> (Option<Verse>, Duration, Option<Duration>) {
        let Some(lines) = synced(self.lyrics.read(cx)) else {
            return (None, Duration::ZERO, None);
        };
        let playback = self.playback.read(cx);
        let (at, playing) = match playback.steered(cx) {
            Some(remote) => (remote.state.live_position(), remote.state.playing),
            None => (
                playback.live_position(),
                matches!(playback.state(), PlaybackState::Playing),
            ),
        };
        self.playing = playing;
        let lyrics = self.lyrics.read(cx);
        let Some(clock) = lyrics.sheet_time(at) else {
            // During the delay, wake when the sheet reaches zero. A cue at zero
            // must stay dim until then, including after a seek while paused.
            let until = (playing && self.visible).then(|| lyrics.audio_time(Duration::ZERO));
            return (Some(Verse::Ahead(0)), at, until);
        };
        let worded = self.settings.read(cx).karaoke_lyrics();
        let until = (playing && self.visible)
            .then(|| next_change(lines, clock, worded))
            .flatten()
            .map(|cue| lyrics.audio_time(cue));
        (verse(lines, clock, worded), at, until)
    }

    /// Wakes the strip at song time `until`, dropping the wake set before. Nothing is set while
    /// the song is paused, when position reports and the playback itself say when it moves.
    fn arm(&mut self, at: Duration, until: Option<Duration>, cx: &mut Context<Self>) {
        if until.is_some() && self.deadline == until {
            return;
        }
        self.deadline = until;
        self.wake = None;
        let Some(until) = until else {
            return;
        };
        let wait = until.saturating_sub(at) + LATE;
        self.wake = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            this.update(cx, |this, cx| this.follow(cx)).ok();
        }));
    }

    /// A clipped second copy sweeps over the dim line without changing its shaping.
    fn draw_verse(
        &self,
        lines: &[LyricsLine],
        verse: Verse,
        clock: Option<Duration>,
        window: &Window,
        cx: &App,
    ) -> (AnyElement, Option<Duration>) {
        let theme = cx.theme();
        let at = clock.unwrap_or_default();
        let (index, lit) = match verse {
            Verse::Sung { line, words } => (line, words),
            Verse::Ahead(line) => (line, Some(0)),
        };
        let line = &lines[index];
        let text = match line.text.trim() {
            "" => line
                .words
                .iter()
                .flatten()
                .map(|word| word.text.trim())
                .collect::<Vec<_>>()
                .join(" "),
            text => text.to_owned(),
        };
        let rtl = unicode_bidi::get_base_direction(text.as_str()) == unicode_bidi::Direction::Rtl;
        let text = SharedString::from(text);
        let size = theme.text(Text::Small);
        let run = TextRun {
            len: text.len(),
            font: crate::root::window_font(cx),
            color: theme.foreground,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let shaped = window
            .text_system()
            .shape_line(text.clone(), size, &[run], None);
        let width = shaped.width;
        let room = (window.viewport_size().width - theme.metrics.pad * 3.).max(Pixels::ZERO);
        let overflow = (width - room).max(Pixels::ZERO);
        let moving = !cx.reduce_motion() && self.visible;
        let mut animate = false;
        // Overlapping voices can start in a different order from their text.
        // A single sweeping clip would light the wrong prefix in that case.
        let unordered = lit.is_some_and(|n| n > 0)
            && line
                .words
                .as_ref()
                .is_some_and(|words| !words.is_sorted_by_key(|word| word.start));
        let spans = unordered.then(|| active_spans(&text, line, at)).flatten();
        let fill = match lit {
            _ if spans.is_some() => Pixels::ZERO,
            _ if unordered => width,
            Some(0) => Pixels::ZERO,
            Some(n) => {
                let words = line.words.as_deref().unwrap_or_default();
                let word = &words[n - 1];
                let end = words
                    .get(n)
                    .map_or(word.end, |next| next.start.min(word.end));
                let part = portion(at, word.start, end);
                if let Some((start, end)) =
                    lit_until(&text, line, n - 1).zip(lit_until(&text, line, n))
                {
                    animate = moving && part < 1.;
                    let from = shaped.x_for_index(start);
                    let to = shaped.x_for_index(end);
                    let (from, to) = match rtl {
                        true => (width - from, width - to),
                        false => (from, to),
                    };
                    match moving && to >= from {
                        true => from + (to - from) * part,
                        false => to,
                    }
                } else {
                    width
                }
            }
            None => width,
        };
        let mut left = ((room - width) / 2.).max(Pixels::ZERO);
        let mut next_page = None;
        if overflow > Pixels::ZERO && room > Pixels::ZERO {
            let end = line
                .sung_end()
                .or_else(|| lines.get(index + 1).map(|line| line.start))
                .unwrap_or(line.start + BREAK);
            let progress = portion(at, line.start, end);
            let phase = if clock.is_none() {
                0.
            } else if moving {
                animate |= (0.1..0.9).contains(&progress);
                ((progress - 0.1) / 0.8).clamp(0., 1.)
            } else {
                let (position, next) = page(width / room, progress);
                next_page = next
                    .map(|fraction| line.start + end.saturating_sub(line.start).mul_f32(fraction));
                position
            };
            left = -overflow
                * match rtl {
                    true => 1. - phase,
                    false => phase,
                };
        }
        if animate && self.playing {
            window.request_animation_frame();
        }
        let edge = match rtl {
            true => width - fill,
            false => Pixels::ZERO,
        };
        let copy = |ink, content: StyledText| {
            div()
                .w(width)
                .h_full()
                .flex()
                .items_center()
                .whitespace_nowrap()
                .text_color(ink)
                .child(content)
        };
        let base = StyledText::new(text.clone()).with_highlights(spans.into_iter().flatten().map(
            |range| {
                (
                    range,
                    HighlightStyle {
                        color: Some(theme.foreground),
                        ..Default::default()
                    },
                )
            },
        ));
        let element = div()
            .id("mini-lyrics-verse")
            .role(Role::Label)
            .aria_value(text.clone())
            .relative()
            .size_full()
            .overflow_hidden()
            .text_size(size)
            .child(
                div()
                    .absolute()
                    .left(left)
                    .top_0()
                    .h_full()
                    .w(width)
                    .child(copy(theme.muted_foreground, base))
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left(edge)
                            .h_full()
                            .w(fill)
                            .overflow_hidden()
                            .child(
                                copy(theme.foreground, StyledText::new(text))
                                    .absolute()
                                    .left(-edge),
                            ),
                    ),
            )
            .into_any_element();
        (element, next_page)
    }
}

impl Render for MiniLyrics {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.visibility.get_or_insert_with(|| {
            let this = cx.weak_entity();
            window.observe_window_visibility(move |visibility, _, cx| {
                this.update(cx, |strip, cx| {
                    strip.visible = visibility.is_visible();
                    if strip.visible {
                        cx.notify();
                    } else {
                        strip.deadline = None;
                        strip.wake = None;
                    }
                })
                .ok();
            })
        });
        self.visible = window.is_visible();
        // lyrics that wait to be on screen before they are asked for are on screen now
        if self.visible {
            self.lyrics.read(cx).seen();
        }
        if self.visible && self.lyrics.read(cx).waits() {
            let lyrics = self.lyrics.clone();
            cx.defer(move |cx| lyrics.update(cx, |lyrics, cx| lyrics.ask(cx)));
        }
        let (shown, at, until) = self.shown(cx);
        self.drawn = shown;
        let lyrics = self.lyrics.read(cx);
        let (body, next_page) = match (synced(lyrics), shown) {
            (Some(lines), Some(verse)) => {
                self.draw_verse(lines, verse, lyrics.sheet_time(at), window, cx)
            }
            _ => (div().into_any_element(), None),
        };
        self.paged = next_page.is_some();
        let page_wake = next_page
            .map(|cue| lyrics.audio_time(cue))
            .filter(|next| self.playing && self.visible && *next > at);
        self.arm(at, until.into_iter().chain(page_wake).min(), cx);
        div()
            .id("mini-lyrics")
            .role(Role::Group)
            .aria_label(t!("lyrics-title"))
            .flex()
            .items_center()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .px(cx.theme().metrics.pad)
            .child(body)
    }
}

/// Show stationary, slightly overlapping sections for readers who disable motion.
/// Return the offset and the next page boundary as fractions of the line.
fn page(width_in_screens: f32, progress: f32) -> (f32, Option<f32>) {
    let pages = ((width_in_screens - 1.) / 0.9).ceil().max(1.) + 1.;
    let index = (progress * pages).floor().min(pages - 1.);
    (
        index / (pages - 1.),
        (index + 1. < pages).then_some((index + 1.) / pages),
    )
}

/// Match words in display order and use their individual timestamps for highlighting.
fn active_spans(
    text: &str,
    line: &LyricsLine,
    at: Duration,
) -> Option<Vec<std::ops::Range<usize>>> {
    let mut cursor = 0;
    let mut spans = Vec::new();
    for word in line.words.as_ref()? {
        let wanted = word.text.trim();
        if wanted.is_empty() {
            continue;
        }
        let start = cursor + text.get(cursor..)?.find(wanted)?;
        cursor = start + wanted.len();
        if word.start <= at {
            spans.push(start..cursor);
        }
    }
    Some(spans)
}

/// Fraction of a timed word or line that has played, including zero-length tags.
fn portion(at: Duration, start: Duration, end: Duration) -> f32 {
    if at < start {
        return 0.;
    }
    if at >= end {
        return 1.;
    }
    (at - start).as_secs_f32() / (end - start).as_secs_f32()
}

/// The timed verses of the lyrics on show, when there are any.
fn synced(lyrics: &Lyrics) -> Option<&[LyricsLine]> {
    match (lyrics.state(), lyrics.current().map(|hit| &hit.lyrics)) {
        (LyricsState::Ready, Some(music::Lyrics::Synced { lines })) if !lines.is_empty() => {
            Some(&lines[..])
        }
        _ => None,
    }
}

/// The verse to show at `at`, lighting its timed words when `worded`.
fn verse(lines: &[LyricsLine], at: Duration, worded: bool) -> Option<Verse> {
    let Some(index) = lyrics::active(lines, at) else {
        return (!lines.is_empty()).then_some(Verse::Ahead(0));
    };
    let line = &lines[index];
    if let Some(next) = lines.get(index + 1)
        && let Some(end) = line.sung_end()
        && at >= end
        && next.start.saturating_sub(end) >= BREAK
    {
        return Some(Verse::Ahead(index + 1));
    }
    let words = line
        .words
        .as_ref()
        .filter(|words| worded && !words.is_empty())
        .map(|words| words.iter().filter(|word| word.start <= at).count());
    Some(Verse::Sung { line: index, words })
}

/// The song time after `at` when the verse shown or its lit words next change: the next verse
/// beginning, the current one ending ahead of a break, or its next timed word beginning.
fn next_change(lines: &[LyricsLine], at: Duration, worded: bool) -> Option<Duration> {
    let next = lines
        .iter()
        .map(|line| line.start)
        .filter(|start| *start > at)
        .min();
    let current = lyrics::active(lines, at).map(|index| &lines[index]);
    let end = current
        .and_then(LyricsLine::sung_end)
        .filter(|end| *end > at);
    let word = current
        .filter(|_| worded)
        .and_then(|line| line.words.as_ref())
        .and_then(|words| {
            words
                .iter()
                .map(|word| word.start)
                .filter(|start| *start > at)
                .min()
        });
    [next, end, word].into_iter().flatten().min()
}

/// Where in `text`, the verse as shown, the first `reached` timed words of `line` end. `None`
/// when the words cannot be found in order in the text, which then lights whole.
fn lit_until(text: &str, line: &LyricsLine, reached: usize) -> Option<usize> {
    let words = line.words.as_ref()?;
    let mut cursor = 0;
    for word in words.iter().take(reached) {
        let wanted = word.text.trim();
        if wanted.is_empty() {
            continue;
        }
        let found = text.get(cursor..)?.find(wanted)?;
        cursor += found + wanted.len();
    }
    Some(cursor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use music::LyricsWord;

    fn secs(value: u64) -> Duration {
        Duration::from_secs(value)
    }

    fn line(start: u64, end: u64, words: &[(u64, u64, &str)]) -> LyricsLine {
        LyricsLine {
            start: secs(start),
            end: Some(secs(end)),
            text: words
                .iter()
                .map(|(_, _, text)| *text)
                .collect::<Vec<_>>()
                .join(" "),
            words: Some(
                words
                    .iter()
                    .map(|(start, end, text)| LyricsWord {
                        start: secs(*start),
                        end: secs(*end),
                        text: text.to_string(),
                    })
                    .collect(),
            ),
            ..Default::default()
        }
    }

    #[test]
    fn shows_the_first_verse_ahead_before_it_starts() {
        let lines = [line(10, 12, &[(10, 11, "hello"), (11, 12, "there")])];
        assert!(matches!(
            verse(&lines, secs(2), true),
            Some(Verse::Ahead(0))
        ));
        assert_eq!(next_change(&lines, secs(2), true), Some(secs(10)));
    }

    #[test]
    fn sweep_is_bounded_even_for_an_instant_word() {
        assert_eq!(portion(secs(1), secs(2), secs(2)), 0.);
        assert_eq!(portion(secs(2), secs(2), secs(2)), 1.);
        assert_eq!(portion(secs(3), secs(2), secs(4)), 0.5);
        assert_eq!(portion(secs(5), secs(2), secs(4)), 1.);
    }

    #[test]
    fn lights_the_words_begun() {
        let lines = [line(10, 12, &[(10, 11, "hello"), (11, 12, "there")])];
        let shown = verse(&lines, Duration::from_millis(11_500), true);
        assert!(matches!(
            shown,
            Some(Verse::Sung {
                line: 0,
                words: Some(2)
            })
        ));
        assert_eq!(lit_until(&lines[0].text, &lines[0], 1), Some(5));
        assert_eq!(lit_until(&lines[0].text, &lines[0], 2), Some(11));
    }

    #[test]
    fn lights_whole_verses_with_words_off() {
        let lines = [line(10, 12, &[(10, 11, "hello"), (11, 12, "there")])];
        assert!(matches!(
            verse(&lines, secs(11), false),
            Some(Verse::Sung {
                line: 0,
                words: None
            })
        ));
        assert_eq!(next_change(&lines, secs(10), false), Some(secs(12)));
    }

    #[test]
    fn moves_on_early_across_a_long_break() {
        let lines = [
            line(0, 2, &[(0, 2, "one")]),
            line(20, 22, &[(20, 22, "two")]),
        ];
        assert!(matches!(
            verse(&lines, secs(3), true),
            Some(Verse::Ahead(1))
        ));
        assert!(matches!(
            verse(&lines, secs(1), true),
            Some(Verse::Sung { line: 0, .. })
        ));
    }

    #[test]
    fn keeps_a_verse_through_a_short_gap() {
        let lines = [line(0, 2, &[(0, 2, "one")]), line(4, 6, &[(4, 6, "two")])];
        assert!(matches!(
            verse(&lines, secs(3), true),
            Some(Verse::Sung { line: 0, .. })
        ));
    }

    #[test]
    fn unordered_verse_stays_visible_until_its_last_sung_word_ends() {
        let lines = [
            line(1, 10, &[(8, 10, "alpha"), (1, 2, "beta")]),
            line(10, 12, &[(10, 12, "next")]),
        ];
        assert_eq!(next_change(&lines, secs(1), true), Some(secs(8)));
        assert_eq!(next_change(&lines, secs(1), false), Some(secs(10)));
        assert!(matches!(
            verse(&lines, secs(9), true),
            Some(Verse::Sung {
                line: 0,
                words: Some(2)
            })
        ));
        assert!(matches!(
            verse(&lines, secs(10), true),
            Some(Verse::Sung { line: 1, .. })
        ));
    }

    #[test]
    fn unordered_words_light_in_time_order_without_reordering_text() {
        let shown = line(1, 3, &[(2, 3, "a"), (1, 2, "b")]);
        let ranges = active_spans(&shown.text, &shown, Duration::from_millis(1500)).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(&shown.text[ranges[0].clone()], "b");
        assert_eq!(
            active_spans(&shown.text, &shown, secs(2)).unwrap(),
            [0..1, 2..3]
        );
    }

    #[test]
    fn reduced_motion_pages_cover_the_line_without_continuous_movement() {
        let (start, next) = page(2.5, 0.);
        assert_eq!(start, 0.);
        assert_eq!(page(2.5, 0.2).0, start);
        assert_eq!(page(2.5, next.unwrap()).0, 0.5);
        assert_eq!(page(2.5, 1.), (1., None));
    }

    #[test]
    fn unfound_words_light_whole() {
        let mut shown = line(0, 2, &[(0, 1, "one"), (1, 2, "two")]);
        shown.text = "something else".into();
        assert_eq!(lit_until(&shown.text, &shown, 1), None);
    }
}
