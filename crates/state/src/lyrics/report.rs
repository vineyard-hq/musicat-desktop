//! A report belongs to the sheet the listener saw when they opened the form.
//! Neither the final ranking nor a later server validator can identify that sheet.
use std::time::Duration;

use gpui::{App, Context, Task};
use music::lyrics_wire::{Candidate, Issue, ONLINE, Report, ShownTiming};
use music::{AudioEvidence, ContentKind, LyricsHit};
use sha2::{Digest as _, Sha256};

use super::{Lyrics, Play, sync};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ReportState {
    Choosing,
    Sending,
    Sent,
    Failed(Issue),
    AudioUnavailable(Issue),
}

pub(super) struct Submission {
    target: Target,
    audio: AudioEvidence,
    offset_ms: i32,
    timing: ShownTiming,
    state: ReportState,
    retry: Option<Report>,
    task: Option<Task<()>>,
}

/// Only local playback knows what was heard. The two counters stay on this device.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    play: u64,
    request: music::PlayRequest,
    session: u64,
    candidate: Candidate,
    asset: [u8; 32],
}

impl Lyrics {
    pub(super) fn public_asset(&self, cx: &App) -> Option<[u8; 32]> {
        let Play::Local(play) = self.play else {
            return None;
        };
        let playback = self.playback.read(cx);
        let id = self.following.as_ref()?;
        let session = self.session.read(cx);
        let track = playback.track()?;
        if !self.enabled
            || self.offline_now(cx)
            || session.signing_out()
            || session.local_only()
            || playback.steered(cx).is_some()
            || play != playback.lyrics_play_id()
            || track.id.as_ref()? != id
            || !public_track(track.content_kind, session.guest() || session.on_musicat())
            || self.track_key(id, cx) != self.following_query.as_ref()?.track
            || !self.asked(id, cx).iter().any(|p| p.name() == ONLINE)
        {
            return None;
        }
        let video = self.following_query.as_ref()?.id_for(music::YOUTUBE)?;
        if id.provider()? != video {
            return None;
        }
        Some(asset(video))
    }

    fn report_target(&self, cx: &App) -> Option<Target> {
        if !self.locked {
            return None;
        }
        let Play::Local(play) = self.play else {
            return None;
        };
        let playback = self.playback.read(cx);
        let session = self.session.read(cx);
        Some(Target {
            play,
            request: playback.lyrics_request()?,
            session: session.streaming_epoch()?,
            candidate: displayed(self.current()?)?,
            asset: self.public_asset(cx)?,
        })
    }

    pub(super) fn check_report(&mut self, cx: &mut Context<Self>) {
        if self.report.as_ref().map(|form| form.target) != self.report_target(cx) {
            self.close_report(cx);
        }
    }

    pub fn can_report(&self, cx: &App) -> bool {
        self.report_target(cx).is_some() && self.playback.read(cx).lyrics_audio(cx).is_some()
    }

    /// Freeze the time and adjustment before asking which issue the listener noticed.
    /// Taking a weak reference to the audio here reads no media and sends nothing.
    pub fn begin_report(&mut self, cx: &mut Context<Self>) {
        if self.report.is_some() {
            return;
        }
        let Some(target) = self.report_target(cx) else {
            return;
        };
        let Some(audio) = self.playback.read(cx).lyrics_audio(cx) else {
            return;
        };
        let Some(hit) = self.current() else { return };
        let timing = shown_timing(
            &hit.lyrics,
            self.settings.read(cx).karaoke_lyrics() && ui::effects(),
        );
        self.report = Some(Submission {
            timing,
            target,
            audio,
            offset_ms: self.offset_ms(),
            state: ReportState::Choosing,
            retry: None,
            task: None,
        });
        cx.notify();
    }

    pub fn report_state(&self) -> Option<ReportState> {
        self.report.as_ref().map(|report| report.state)
    }

    pub fn report_position(&self) -> Duration {
        self.report
            .as_ref()
            .map_or(Duration::ZERO, |report| report.audio.position())
    }

    pub fn report_offset_ms(&self) -> i32 {
        self.report.as_ref().map_or(0, |report| report.offset_ms)
    }

    pub fn close_report(&mut self, cx: &mut Context<Self>) {
        if self.report.take().is_some() {
            cx.notify();
        }
    }

    /// Only an explicit send starts the hash. Recheck the play and permissions after
    /// reading the media, before starting the one cancellable network request.
    pub fn send_report(&mut self, issue: Issue, cx: &mut Context<Self>) {
        let Some(form) = &self.report else { return };
        let target = form.target;
        if self.report_target(cx) != Some(target) {
            return self.close_report(cx);
        }
        if matches!(form.state, ReportState::Sending | ReportState::Sent) {
            return;
        }
        // A lost response can mean the server already stored the report.
        // Retries use the same body, even if the media has since gone away.
        let retry = form.retry.clone();
        let audio = form.audio.clone();
        let offset = form.offset_ms;
        let timing = form.timing;
        let task = cx.spawn(async move |this, cx| {
            let report = if let Some(report) = retry {
                Some(report)
            } else {
                // Give the current download a moment to finish. This never opens a stream.
                let deadline = cx.background_executor().timer(Duration::from_secs(3));
                let _ = futures::future::select(Box::pin(audio.finished()), deadline).await;
                cx.background_executor()
                    .spawn(async move {
                        Report::new(
                            target.candidate,
                            target.asset,
                            audio.version()?,
                            issue,
                            timing,
                            audio.position(),
                            offset,
                        )
                    })
                    .await
            };
            let (result, retry) = match report {
                None => (ReportState::AudioUnavailable(issue), None),
                Some(report) => {
                    // An old cached sheet may outlive the API's evidence window. Try a
                    // single read without sending any metadata, then recheck consent even
                    // if the read failed or returned another version.
                    let replay = this.update(cx, |lyrics, cx| {
                        if lyrics.report_target(cx) != Some(target) {
                            return None;
                        }
                        let id = lyrics.following()?;
                        let providers = lyrics.asked(id, cx);
                        let (_, found) = lyrics.recent.iter().find(|(held, _)| held == id)?;
                        let prior = found.prior(lyrics.following_query.as_ref()?, &providers)?;
                        let provider = providers.into_iter().find(|p| p.name() == ONLINE)?;
                        Some(lyrics.io.spawn(async move {
                            provider.replay_for_report(&prior, target.candidate).await;
                            Ok(())
                        }))
                    });
                    if let Ok(Some(replay)) = replay {
                        let _ = sync::wait_for(replay).await;
                    }
                    let Ok(Some(request)) = this.update(cx, |lyrics, cx| {
                        if lyrics.report_target(cx) != Some(target) {
                            lyrics.close_report(cx);
                            return None;
                        }
                        let provider = lyrics
                            .asked(lyrics.following()?, cx)
                            .into_iter()
                            .find(|p| p.name() == ONLINE)?;
                        let body = report.clone();
                        Some(lyrics.io.spawn(async move { provider.report(&body).await }))
                    }) else {
                        return;
                    };
                    match sync::wait_for(request).await {
                        Ok(()) => (ReportState::Sent, None),
                        Err(_) => (ReportState::Failed(report.issue()), Some(report)),
                    }
                }
            };
            this.update(cx, |lyrics, cx| {
                if let Some(form) = &mut lyrics.report
                    && form.target == target
                {
                    form.state = result;
                    form.retry = retry;
                    form.task = None;
                    cx.notify();
                }
            })
            .ok();
        });
        if let Some(form) = &mut self.report {
            form.state = ReportState::Sending;
            form.task = Some(task);
        }
        cx.notify();
    }
}

/// A signed-in YouTube session can play private uploads. Only anonymous catalog
/// playback (including Musicat browser accounts) may trust an unclassified listing.
fn public_track(kind: ContentKind, anonymous: bool) -> bool {
    match kind {
        ContentKind::Song | ContentKind::Video => true,
        ContentKind::Upload | ContentKind::Podcast => false,
        ContentKind::Unknown | ContentKind::Unspecified => anonymous,
    }
}

fn shown_timing(sheet: &music::Lyrics, karaoke: bool) -> ShownTiming {
    match sheet {
        music::Lyrics::Plain { .. } => ShownTiming::Plain,
        _ if karaoke && sheet.worded() => ShownTiming::Words,
        _ => ShownTiming::Lines,
    }
}

fn displayed(hit: &LyricsHit) -> Option<Candidate> {
    music::lyrics_wire::source(hit.source)?;
    hit.candidate
}

/// Recomputable from the public catalog id alone. Encoding changes are tracked separately.
pub(super) fn asset(video: &str) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"musicat-youtube-v1\0")
        .chain_update(video)
        .finalize()
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncertain_uploads_are_never_reported_from_a_signed_in_catalog() {
        for anonymous in [false, true] {
            assert!(!public_track(ContentKind::Upload, anonymous));
            assert!(!public_track(ContentKind::Podcast, anonymous));
            assert!(public_track(ContentKind::Song, anonymous));
            assert!(public_track(ContentKind::Video, anonymous));
            assert_eq!(public_track(ContentKind::Unknown, anonymous), anonymous);
            assert_eq!(public_track(ContentKind::Unspecified, anonymous), anonymous);
        }
    }

    #[test]
    fn only_a_served_online_sheet_can_name_a_candidate() {
        let mut hit = LyricsHit {
            source: "Kugou",
            ..Default::default()
        };
        assert!(displayed(&hit).is_none());
        let old = hit.clone();
        hit.candidate = Candidate::of_line(b"synthetic-line", 1);
        assert_eq!(old, hit);
        assert!(!super::super::same(&old, &hit));
        let mut other = hit.clone();
        other.candidate = Candidate::of_line(b"other", 1);
        assert!(!super::super::same(&other, &hit));
        assert_eq!(displayed(&hit), hit.candidate);
        hit.source = lyrics::LOCAL;
        assert!(displayed(&hit).is_none());
    }

    #[test]
    fn the_report_names_the_display_mode_after_local_preferences() {
        let sheet = music::Lyrics::Synced {
            lines: vec![music::LyricsLine {
                words: Some(vec![music::LyricsWord {
                    text: "example".into(),
                    end: Duration::from_secs(1),
                    ..Default::default()
                }]),
                ..Default::default()
            }]
            .into(),
        };
        assert_eq!(shown_timing(&sheet, true), ShownTiming::Words);
        assert_eq!(shown_timing(&sheet, false), ShownTiming::Lines);
        assert_eq!(
            shown_timing(&lyrics::plain("example"), true),
            ShownTiming::Plain
        );
    }

    #[test]
    fn equal_lengths_cannot_collapse_two_concerts_or_two_encodings() {
        let candidate = Candidate::of_line(b"synthetic-line", 0).unwrap();
        let report = |video, audio| {
            Report::new(
                candidate,
                asset(video),
                [audio; 32],
                Issue::WrongTiming,
                ShownTiming::Lines,
                Duration::from_secs(30),
                -100,
            )
            .unwrap()
        };
        assert_ne!(report("first", 1), report("second", 1));
        assert_ne!(report("first", 1), report("first", 2));
        assert_eq!(report("first", 1), report("first", 1));
    }
}
