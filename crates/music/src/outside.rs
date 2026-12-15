//! Playing songs of an outside service's public catalog beside the signed-in account.
//!
//! The service's own engine knows its songs by its own ids, while the app knows them as
//! [`TrackId::Outside`]. [`route`] wraps the engine so each call reaches it with the song's exact
//! id and each event comes back naming the outside song, and so nothing it says is taken as being
//! about the signed-in account.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use async_trait::async_trait;

use crate::{
    Fraction, PlaybackConfig, PlaybackEvent, PlaybackEvents, PlaybackFactory, Player, Spectrum,
    TrackId, Tuning,
};

/// Builds players of `service`'s outside songs from the engine `inner` builds.
pub fn route(service: &'static str, inner: Arc<dyn PlaybackFactory>) -> Arc<dyn PlaybackFactory> {
    Arc::new(Routed { service, inner })
}

struct Routed {
    service: &'static str,
    inner: Arc<dyn PlaybackFactory>,
}

impl PlaybackFactory for Routed {
    fn start(&self, config: PlaybackConfig) -> (Box<dyn Player>, Box<dyn PlaybackEvents>) {
        let (player, events) = self.inner.start(config);
        (
            Box::new(RoutedPlayer {
                service: self.service,
                inner: player,
            }),
            Box::new(RoutedEvents {
                service: self.service,
                inner: events,
                loading: None,
            }),
        )
    }

    /// Nothing outside is downloaded: a guest catalog belongs to no library to keep songs for.
    fn downloads(&self) -> bool {
        false
    }
}

/// An engine of the outside service, taking outside songs of that service only.
struct RoutedPlayer {
    service: &'static str,
    inner: Box<dyn Player>,
}

impl RoutedPlayer {
    /// The engine's own id for `id`, refusing a song of any other service or of the account.
    fn inside(&self, id: &TrackId) -> Result<TrackId> {
        match id.service() == Some(self.service) {
            true => id
                .inside()
                .context("cannot route a song with no outside id"),
            false => anyhow::bail!(
                "the {} engine plays only its own outside songs",
                self.service
            ),
        }
    }
}

impl Player for RoutedPlayer {
    fn load(&self, track_id: &TrackId, at: Duration, seamless: bool) -> Result<crate::PlayRequest> {
        self.inner.load(&self.inside(track_id)?, at, seamless)
    }

    fn load_paused_at(&self, track_id: &TrackId, at: Duration) -> Result<crate::PlayRequest> {
        self.inner.load_paused_at(&self.inside(track_id)?, at)
    }

    /// Fetches ahead but never lines a song up for a gapless join. Once the decoder crosses into
    /// a joined song, its first samples are already queued behind the end of the one heard, and
    /// turning the outside switch off could no longer keep it from starting. Each next song waits
    /// for the queue to move on at the end instead, which asks the switch again, at the cost of
    /// the short gap a normal load takes.
    fn preload(&self, track_id: &TrackId, _segue: bool) -> Result<()> {
        self.inner.preload(&self.inside(track_id)?, false)
    }

    fn unline(&self) {
        self.inner.unline();
    }

    fn unfetch(&self) {
        self.inner.unfetch();
    }

    fn play(&self) {
        self.inner.play();
    }

    fn pause(&self) {
        self.inner.pause();
    }

    fn stop(&self) {
        self.inner.stop();
    }

    fn seek(&self, position: Duration) {
        self.inner.seek(position);
    }

    fn set_gain(&self, gain: f32) {
        self.inner.set_gain(gain);
    }

    fn retune(&self, tuning: Tuning) -> bool {
        self.inner.retune(tuning)
    }

    fn keeps_device(&self) -> bool {
        self.inner.keeps_device()
    }

    fn takes_device_at_start(&self) -> bool {
        self.inner.takes_device_at_start()
    }

    fn interrupts_seeks(&self) -> bool {
        self.inner.interrupts_seeks()
    }

    fn spectrum(&self) -> Option<Spectrum> {
        self.inner.spectrum()
    }

    // The collection, lineup, repeat and download calls are left out: they speak of the
    // account's songs and services, which this engine knows nothing of.
    fn download(
        &self,
        _track_id: &TrackId,
        _progress: Fraction,
    ) -> futures::future::BoxFuture<'static, Result<()>> {
        Box::pin(async { Err(anyhow::anyhow!("an outside song is never downloaded")) })
    }
}

/// The outside engine's events, each naming the outside song it is about.
struct RoutedEvents {
    service: &'static str,
    inner: Box<dyn PlaybackEvents>,
    /// The song the engine last said it was loading. The engine refuses only its current load,
    /// and says so before it announces the next one, so a refusal that names no song belongs to
    /// this one even when a newer load was already asked for.
    loading: Option<(TrackId, crate::PlayRequest)>,
}

#[async_trait]
impl PlaybackEvents for RoutedEvents {
    async fn next(&mut self) -> Option<PlaybackEvent> {
        loop {
            let event = self.inner.next().await?;
            if let Some(event) = outward(self.service, event, self.loading.as_ref()) {
                if let PlaybackEvent::Loading {
                    id: Some(id),
                    request,
                    ..
                } = &event
                {
                    self.loading = Some((id.clone(), *request));
                }
                return Some(event);
            }
        }
    }
}

/// What an event of the outside engine means to the app, or `None` when it means nothing.
///
/// A refusal of the engine as a whole, such as a song that wants a signed-in listener, is about
/// the song that was asked for and no other: it fails that song, so the listener hears why and
/// the queue moves on, and it never stops the signed-in account's own songs. A command from
/// another app of the service has no place here.
fn outward(
    service: &str,
    event: PlaybackEvent,
    asked: Option<&(TrackId, crate::PlayRequest)>,
) -> Option<PlaybackEvent> {
    let out = |id: Option<TrackId>| {
        id.and_then(|id| Some(TrackId::outside(service, id.into_provider()?)))
    };
    Some(match event {
        PlaybackEvent::Loading { id, at, request } => PlaybackEvent::Loading {
            id: out(id),
            at,
            request,
        },
        PlaybackEvent::Playing { id, request, at } => PlaybackEvent::Playing {
            id: out(id),
            request,
            at,
        },
        PlaybackEvent::Paused { id, request, at } => PlaybackEvent::Paused {
            id: out(id),
            request,
            at,
        },
        PlaybackEvent::Position { id, request, at } => PlaybackEvent::Position {
            id: out(id),
            request,
            at,
        },
        PlaybackEvent::Seeked { id, request, at } => PlaybackEvent::Seeked {
            id: out(id),
            request,
            at,
        },
        PlaybackEvent::Length { id, duration } => PlaybackEvent::Length {
            id: out(id),
            duration,
        },
        PlaybackEvent::Downloaded { id } => PlaybackEvent::Downloaded { id: out(id) },
        PlaybackEvent::Ended { id, request } => PlaybackEvent::Ended {
            id: out(id),
            request,
        },
        PlaybackEvent::SteppedBack { id } => PlaybackEvent::SteppedBack { id: out(id) },
        PlaybackEvent::Unavailable {
            id,
            timed_out,
            request,
        } => PlaybackEvent::Unavailable {
            request,
            id: out(id).or_else(|| asked.map(|(id, _)| id.clone())),
            timed_out,
        },
        PlaybackEvent::Throttled { id } => PlaybackEvent::Throttled {
            id: out(id).or_else(|| asked.map(|(id, _)| id.clone())),
        },
        PlaybackEvent::Gated | PlaybackEvent::Unsubscribed { .. } | PlaybackEvent::Blocked => {
            PlaybackEvent::Unavailable {
                id: Some(asked?.0.clone()),
                request: asked?.1,
                timed_out: false,
            }
        }
        PlaybackEvent::OutputChanged { heard } => PlaybackEvent::OutputChanged {
            heard: heard.and_then(|(id, at)| Some((out(Some(id))?, at))),
        },
        PlaybackEvent::Signal { id, track } => PlaybackEvent::Signal {
            id: out(Some(id))?,
            track,
        },
        PlaybackEvent::Commanded(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(id: &str) -> TrackId {
        TrackId::Provider(id.to_owned())
    }

    #[test]
    fn events_name_the_outside_song() {
        let issued = crate::PlayRequest::fresh();
        let at = Duration::from_secs(12);
        let expected = Some(TrackId::outside("youtube", "dQw4w9WgXcQ"));
        for (event, want) in [
            (
                PlaybackEvent::Playing {
                    id: Some(video("dQw4w9WgXcQ")),
                    request: issued,
                    at,
                },
                PlaybackEvent::Playing {
                    id: expected.clone(),
                    request: issued,
                    at,
                },
            ),
            (
                PlaybackEvent::Paused {
                    id: Some(video("dQw4w9WgXcQ")),
                    request: issued,
                    at,
                },
                PlaybackEvent::Paused {
                    id: expected.clone(),
                    request: issued,
                    at,
                },
            ),
            (
                PlaybackEvent::Position {
                    id: Some(video("dQw4w9WgXcQ")),
                    request: issued,
                    at,
                },
                PlaybackEvent::Position {
                    id: expected.clone(),
                    request: issued,
                    at,
                },
            ),
            (
                PlaybackEvent::Seeked {
                    id: Some(video("dQw4w9WgXcQ")),
                    request: issued,
                    at,
                },
                PlaybackEvent::Seeked {
                    id: expected,
                    request: issued,
                    at,
                },
            ),
        ] {
            assert_eq!(outward("youtube", event, None), Some(want));
        }
    }

    /// A song that wants a signed-in listener fails on its own, rather than refusing every song
    /// of the signed-in account the way the account's own engine refusing would.
    #[test]
    fn a_refusal_fails_only_the_song_asked_for() {
        let asked = TrackId::outside("youtube", "abc");
        let issued = crate::PlayRequest::fresh();
        for refusal in [
            PlaybackEvent::Gated,
            PlaybackEvent::Blocked,
            PlaybackEvent::Unsubscribed { upgrade: "" },
        ] {
            let event = outward("youtube", refusal, Some(&(asked.clone(), issued)));
            assert!(matches!(
                event,
                Some(PlaybackEvent::Unavailable { id: Some(ref id), timed_out: false, request }) if *id == asked && request == issued
            ));
        }
        assert!(outward("youtube", PlaybackEvent::Gated, None).is_none());
    }

    #[test]
    fn the_engine_takes_only_its_own_services_songs() {
        let player = RoutedPlayer {
            service: "youtube",
            inner: Box::new(Silent),
        };
        assert_eq!(
            player.inside(&TrackId::outside("youtube", "abc")).unwrap(),
            video("abc")
        );
        assert!(player.inside(&video("abc")).is_err());
        assert!(player.inside(&TrackId::outside("other", "abc")).is_err());
    }

    /// A refusal is pinned on the load the engine announced before it, never on one asked for
    /// since: the engine refuses only its current load, so a refusal of A read after B was asked
    /// for still fails A, and B fails only on its own refusal.
    #[test]
    fn a_refusal_belongs_to_the_load_announced_before_it() {
        let loading = |id: &str| PlaybackEvent::Loading {
            id: Some(video(id)),
            request: crate::PlayRequest::fresh(),
            at: Duration::ZERO,
        };
        let mut events = RoutedEvents {
            service: "youtube",
            inner: Box::new(Scripted(
                vec![
                    loading("a"),
                    PlaybackEvent::Gated,
                    loading("b"),
                    PlaybackEvent::Blocked,
                ]
                .into(),
            )),
            loading: None,
        };
        let failed = |event: Option<PlaybackEvent>| match event {
            Some(PlaybackEvent::Unavailable { id: Some(id), .. }) => id,
            other => panic!("expected a failure, got {other:?}"),
        };
        futures::executor::block_on(async {
            events.next().await;
            assert_eq!(
                failed(events.next().await),
                TrackId::outside("youtube", "a")
            );
            events.next().await;
            assert_eq!(
                failed(events.next().await),
                TrackId::outside("youtube", "b")
            );
        });
    }

    /// Hands out a fixed run of engine events, then ends.
    struct Scripted(std::collections::VecDeque<PlaybackEvent>);

    #[async_trait]
    impl PlaybackEvents for Scripted {
        async fn next(&mut self) -> Option<PlaybackEvent> {
            self.0.pop_front()
        }
    }

    /// A segue preload reaches the guest engine as a plain fetch ahead, so its decoder never
    /// crosses into a song that was not yet heard when the switch went off.
    #[test]
    fn the_guest_engine_never_lines_up_a_gapless_join() {
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let player = RoutedPlayer {
            service: "youtube",
            inner: Box::new(Recording(asked.clone())),
        };
        player
            .preload(&TrackId::outside("youtube", "next"), true)
            .unwrap();
        player
            .preload(&TrackId::outside("youtube", "later"), false)
            .unwrap();
        assert_eq!(
            *asked.lock().unwrap(),
            vec![(video("next"), false), (video("later"), false)]
        );
    }

    /// Records every preload it is asked for, with its segue flag.
    struct Recording(Arc<std::sync::Mutex<Vec<(TrackId, bool)>>>);

    impl Player for Recording {
        fn load(&self, _: &TrackId, _: Duration, _: bool) -> Result<crate::PlayRequest> {
            Ok(crate::PlayRequest::fresh())
        }
        fn load_paused_at(&self, _: &TrackId, _: Duration) -> Result<crate::PlayRequest> {
            Ok(crate::PlayRequest::fresh())
        }
        fn preload(&self, id: &TrackId, segue: bool) -> Result<()> {
            self.0.lock().unwrap().push((id.clone(), segue));
            Ok(())
        }
        fn play(&self) {}
        fn pause(&self) {}
        fn seek(&self, _: Duration) {}
        fn set_gain(&self, _: f32) {}
    }

    struct Silent;

    impl Player for Silent {
        fn load(&self, _: &TrackId, _: Duration, _: bool) -> Result<crate::PlayRequest> {
            Ok(crate::PlayRequest::fresh())
        }
        fn load_paused_at(&self, _: &TrackId, _: Duration) -> Result<crate::PlayRequest> {
            Ok(crate::PlayRequest::fresh())
        }
        fn preload(&self, _: &TrackId, _: bool) -> Result<()> {
            Ok(())
        }
        fn play(&self) {}
        fn pause(&self) {}
        fn seek(&self, _: Duration) {}
        fn set_gain(&self, _: f32) {}
    }
}
