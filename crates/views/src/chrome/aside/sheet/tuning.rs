//! The sheet's own timing and report controls: a small button in the panel's title row that
//! opens a card over the top of the lyrics, with a personal timing adjustment for the song and a
//! voluntary report of what is wrong with the lyrics shown.

use gpui::prelude::*;

use gpui::accesskit::Role;
use gpui::{
    AnyElement, App, ClickEvent, Context, Div, KeyDownEvent, Pixels, SharedString, Window, div,
    rems,
};
use i18n::t;
use music::lyrics_wire::Issue;
use state::ReportState;
use ui::{ActiveTheme as _, Button, Glass as _, Label, Radio, Spinner, Text, clock, snapped};

use super::LyricsSheet;

/// How far one press of earlier or later moves the lyrics, in milliseconds.
const STEP_MS: i32 = 100;
/// The furthest the lyrics move either way, which the adjustment is kept within.
const LIMIT_MS: i32 = 10_000;
/// The widest the card grows, in rems, however wide the panel is.
const CARD_WIDTH: f32 = 20.;

/// What the sheet keeps of its card between frames.
#[derive(Default)]
pub(super) struct Tuning {
    /// Whether the card is open under the button.
    open: bool,
    /// The problem picked for the report under way. It is forgotten whenever no report is, so a
    /// new report never starts with an old choice.
    issue: Option<Issue>,
}

/// Which way the lyrics are moved, as Fluent selects it.
fn direction(ms: i32) -> &'static str {
    match ms.signum() {
        1 => "later",
        -1 => "earlier",
        _ => "none",
    }
}

/// The adjustment as it is shown, signed and in milliseconds.
fn offset_text(ms: i32) -> SharedString {
    t!(
        "lyrics-timing-value",
        direction = direction(ms),
        ms = ms.unsigned_abs()
    )
}

/// The adjustment as a screen reader says it.
fn offset_spoken(ms: i32) -> SharedString {
    t!(
        "lyrics-timing-spoken",
        direction = direction(ms),
        ms = ms.unsigned_abs()
    )
}

/// The Fluent key of what a report option says.
fn issue_key(issue: Issue) -> &'static str {
    match issue {
        Issue::WrongSong => "lyrics-report-issue-song",
        Issue::WrongWords => "lyrics-report-issue-words",
        Issue::WrongTiming => "lyrics-report-issue-timing",
    }
}

impl LyricsSheet {
    /// The button that opens and closes the card, for lyrics whose timing can be adjusted or
    /// that can be reported, or while a report is under way. Without either the card closes.
    pub(super) fn tuning_button(&mut self, cx: &mut Context<Self>) -> Option<Button> {
        let lyrics = self.lyrics.read(cx);
        let adjusts = lyrics.can_adjust();
        let shifted = lyrics.offset_ms() != 0;
        if !adjusts && !lyrics.can_report(cx) && lyrics.report_state().is_none() {
            self.tuning = Tuning::default();
            return None;
        }
        let open = self.tuning.open;
        Some(
            Button::new("lyrics-tune")
                .small()
                .reachable()
                .icon(match adjusts {
                    true => "icons/sliders-horizontal.svg",
                    false => "icons/circle-alert.svg",
                })
                .tooltip(match adjusts {
                    true => "lyrics-tune",
                    false => "lyrics-report-title",
                })
                // a dot says the song's lyrics are moved while the card is closed
                .indicator(shifted)
                .selected(open)
                .reveals(open)
                .when(!self.panel.titled, Button::frosted)
                .on_click(cx.listener(|this, _, _, cx| match this.tuning.open {
                    true => this.close_tuning(cx),
                    false => {
                        this.tuning.open = true;
                        cx.notify();
                    }
                })),
        )
    }

    /// The open card, floating at the top of the sheet's body. It lies over the lyrics rather
    /// than pushing them down, and narrows with the panel.
    pub(super) fn tuning_card(&mut self, window: &Window, cx: &mut Context<Self>) -> Option<Div> {
        if !self.tuning.open {
            return None;
        }
        let report = self.lyrics.read(cx).report_state();
        if report.is_none() {
            self.tuning.issue = None;
        }
        let theme = *cx.theme();
        // the fullscreen sheet has no title row, and its button floats where the row would be
        let top = match self.panel.titled {
            true => Pixels::ZERO,
            false => snapped(theme.metrics.header, window),
        };
        let (name, content) = match report {
            None => (t!("lyrics-tune"), self.adjuster(cx)),
            Some(report) => (t!("lyrics-report-title"), self.reporter(report, cx)),
        };
        Some(
            div()
                .absolute()
                .top(top)
                .bottom_0()
                .items_start()
                .left_0()
                .right_0()
                .px_2()
                .flex()
                .justify_end()
                .child(
                    div()
                        .popover_surface(cx)
                        .id("lyrics-tuning")
                        .role(Role::Group)
                        .aria_label(name)
                        .block_mouse_except_scroll()
                        .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                            if event.keystroke.key == "escape" {
                                this.close_tuning(cx);
                                cx.stop_propagation();
                            }
                        }))
                        .w_full()
                        .min_w_0()
                        .max_w(rems(CARD_WIDTH))
                        // Keep Send and Cancel reachable in a short player or at large text sizes.
                        .max_h_full()
                        .overflow_y_scroll()
                        .p_3()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.border)
                        .shadow_lg()
                        .child(content),
                ),
        )
    }

    /// Closes the card, and with it a report that is not on its way. A report already sending
    /// finishes, and the card shows how it went when it opens again.
    fn close_tuning(&mut self, cx: &mut Context<Self>) {
        self.tuning.open = false;
        let report = self.lyrics.read(cx).report_state();
        if report.is_some_and(|report| !matches!(report, ReportState::Sending)) {
            self.lyrics.update(cx, |lyrics, cx| lyrics.close_report(cx));
        }
        cx.notify();
    }

    /// The timing adjustment, when the lyrics have one, and the way into a report.
    fn adjuster(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let lyrics = self.lyrics.read(cx);
        let adjusts = lyrics.can_adjust();
        let reports = lyrics.can_report(cx);
        let ms = lyrics.offset_ms();
        let step = |by: i32| {
            let next = (ms + by).clamp(-LIMIT_MS, LIMIT_MS);
            (next != ms).then_some(next)
        };
        let set = |next: Option<i32>| {
            let lyrics = self.lyrics.clone();
            next.map(|next| {
                move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                    lyrics.update(cx, |lyrics, cx| lyrics.set_offset_ms(next, cx));
                }
            })
        };
        let stepper =
            |id: &'static str, glyph: &'static str, tooltip: &'static str, next: Option<i32>| {
                Button::new(id)
                    .label(glyph)
                    .name(i18n::lookup(tooltip, None))
                    .tooltip(tooltip)
                    .small()
                    .outline()
                    .reachable()
                    .disabled(next.is_none())
                    .when_some(set(next), Button::on_click)
            };
        let earlier = stepper(
            "lyrics-timing-earlier",
            "\u{2212}",
            "lyrics-timing-earlier",
            step(-STEP_MS),
        );
        let later = stepper(
            "lyrics-timing-later",
            "+",
            "lyrics-timing-later",
            step(STEP_MS),
        );
        let reset = Button::new("lyrics-timing-reset")
            .label(t!("lyrics-timing-reset"))
            .name(t!("lyrics-timing-reset-name"))
            .small()
            .reachable()
            .disabled(ms == 0)
            .when_some(set((ms != 0).then_some(0)), Button::on_click);

        div()
            .flex()
            .flex_col()
            .gap_3()
            .when(adjusts, |this| {
                this.child(
                    div()
                        .id("lyrics-timing")
                        .role(Role::Group)
                        .aria_label(t!("lyrics-timing"))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(Label::new(t!("lyrics-timing")).eyebrow())
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(earlier)
                                        .child(
                                            Label::new(offset_text(ms))
                                                .steady([
                                                    offset_text(-LIMIT_MS),
                                                    offset_text(LIMIT_MS),
                                                ])
                                                .status("lyrics-timing-value")
                                                .said(offset_spoken(ms)),
                                        )
                                        .child(later),
                                )
                                .child(reset),
                        )
                        .child(
                            div()
                                .text_size(theme.text(Text::Small))
                                .text_color(theme.muted_foreground)
                                .child(t!("lyrics-timing-note")),
                        ),
                )
            })
            .when(reports, |this| {
                let lyrics = self.lyrics.clone();
                this.child(
                    Button::new("lyrics-report-open")
                        .label(t!("lyrics-report-open"))
                        .icon("icons/circle-alert.svg")
                        .small()
                        .reachable()
                        .self_start()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.tuning.issue = None;
                            lyrics.update(cx, |lyrics, cx| lyrics.begin_report(cx));
                            cx.notify();
                        })),
                )
            })
            .into_any_element()
    }

    /// The report under way: the problem to pick and what sending it shares, then how it went.
    fn reporter(&self, report: ReportState, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let note = |text: SharedString| {
            div()
                .text_size(theme.text(Text::Small))
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let heading = Label::new(t!("lyrics-report-open")).heading("lyrics-report-heading", 2);
        let body = div().flex().flex_col().gap_3().child(heading);
        let close = |key: &'static str| {
            Button::new("lyrics-report-close")
                .label(i18n::lookup(key, None))
                .small()
                .reachable()
                .on_click(cx.listener(|this, _, _, cx| this.close_tuning(cx)))
        };
        let actions = || div().flex().flex_wrap().justify_end().gap_2();

        match report {
            ReportState::Choosing => {
                let lyrics = self.lyrics.read(cx);
                let timed = lyrics
                    .current()
                    .is_some_and(|hit| matches!(hit.lyrics, music::Lyrics::Synced { .. }));
                let position = clock(lyrics.report_position());
                let offset = offset_text(lyrics.report_offset_ms());
                let disclosure = t!(
                    "lyrics-report-disclosure",
                    position = &position,
                    offset = &offset
                );
                let issues = [Issue::WrongSong, Issue::WrongWords, Issue::WrongTiming]
                    .into_iter()
                    .filter(|issue| timed || *issue != Issue::WrongTiming)
                    .collect::<Vec<_>>();
                let picked = self.tuning.issue.filter(|issue| issues.contains(issue));
                let options = issues.iter().enumerate().map(|(place, &issue)| {
                    let chosen = picked == Some(issue);
                    Button::new(("lyrics-report-issue", place))
                        .leading(Radio::new(("lyrics-report-mark", place), chosen).silent())
                        .label(i18n::lookup(issue_key(issue), None))
                        .small()
                        .reachable()
                        .toggled(chosen)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.tuning.issue = Some(issue);
                            cx.notify();
                        }))
                });
                let lyrics = self.lyrics.clone();
                let send = Button::new("lyrics-report-send")
                    .label(t!("lyrics-report-send"))
                    .small()
                    .primary()
                    .reachable()
                    .disabled(picked.is_none())
                    .when_some(picked, |button, issue| {
                        button.on_click(cx.listener(move |_, _, _, cx| {
                            lyrics.update(cx, |lyrics, cx| lyrics.send_report(issue, cx));
                        }))
                    });

                body.child(
                    div()
                        .id("lyrics-report-issues")
                        .role(Role::Group)
                        .aria_label(t!("lyrics-report-question"))
                        .flex()
                        .flex_col()
                        .items_start()
                        .gap_1()
                        .child(Label::new(t!("lyrics-report-question")))
                        .children(options),
                )
                .child(note(disclosure))
                .child(actions().child(close("lyrics-report-cancel")).child(send))
                .into_any_element()
            }
            ReportState::Sending => body
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(Spinner::new("lyrics-report-spinner"))
                        .child(
                            Label::new(t!("lyrics-report-sending")).status("lyrics-report-status"),
                        ),
                )
                .into_any_element(),
            ReportState::Sent => body
                .child(Label::new(t!("lyrics-report-sent")).status("lyrics-report-status"))
                .child(actions().child(close("lyrics-report-done")))
                .into_any_element(),
            ReportState::Failed(issue) | ReportState::AudioUnavailable(issue) => {
                let lyrics = self.lyrics.clone();
                let status = match report {
                    ReportState::Failed(_) => {
                        Label::new(t!("lyrics-report-failed")).text_color(theme.status_error)
                    }
                    _ => Label::new(t!("lyrics-report-audio-unavailable")),
                };
                body.child(Label::new(i18n::lookup(issue_key(issue), None)))
                    .child(status.status("lyrics-report-status"))
                    .child(
                        actions().child(close("lyrics-report-cancel")).child(
                            Button::new("lyrics-report-again")
                                .label(t!("lyrics-report-retry"))
                                .small()
                                .primary()
                                .reachable()
                                .on_click(move |_, _, cx| {
                                    lyrics.update(cx, |lyrics, cx| lyrics.send_report(issue, cx));
                                }),
                        ),
                    )
                    .into_any_element()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_adjustment_reads_signed_in_milliseconds() {
        assert_eq!(offset_text(300).as_ref(), "+300 ms");
        assert_eq!(offset_text(-1_200).as_ref(), "\u{2212}1200 ms");
        assert_eq!(offset_text(0).as_ref(), "0 ms");
    }

    #[test]
    fn the_adjustment_is_spoken_as_a_sentence() {
        assert_eq!(
            offset_spoken(-100).as_ref(),
            "Lyrics appear 100 milliseconds earlier"
        );
        assert_eq!(
            offset_spoken(0).as_ref(),
            "Lyrics appear at their original time"
        );
    }

    #[test]
    fn every_issue_has_its_own_words() {
        let keys = [Issue::WrongSong, Issue::WrongWords, Issue::WrongTiming].map(issue_key);
        assert!(
            keys.iter()
                .all(|key| i18n::lookup(key, None).as_ref() != *key)
        );
        assert_ne!(keys[0], keys[1]);
        assert_ne!(keys[1], keys[2]);
    }
}
