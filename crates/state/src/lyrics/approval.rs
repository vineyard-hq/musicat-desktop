//! A separate, bounded set of owner snapshots. Never mix them into recording-keyed
//! automatic caches, which can cover several encodings of a song.
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use gpui::{Context, Task};
use lyrics::romanize::Scripts;
use music::LyricsHit;
use music::lyrics_wire::{Approval, ApprovalRequest, ONLINE};

use super::{Lyrics, sync};

/// Only known corrections may hold back a ready automatic sheet. A cold or legacy
/// server never delays it. A slow transfer gets another chance on a kept replay.
const PROOF_TIME: Duration = Duration::from_secs(3);
const KEEP: usize = 8;

type Asset = [u8; 32];
type Selection = (Vec<LyricsHit>, bool, Scripts);

/// A late network reply may update the cache but cannot start a second wait.
#[derive(Default, PartialEq, Eq)]
enum Proof {
    #[default]
    Unused,
    Waiting,
    Finished,
}

#[derive(Default)]
pub(super) struct Checks {
    recent: VecDeque<(Asset, Arc<Vec<Approval>>)>,
    check: Option<Task<()>>,
    deadline: Option<Task<()>>,
    play: Option<u64>,
    proof: Proof,
    pub(super) fallback: Option<Selection>,
    pub(super) authoritative: bool,
}

impl Checks {
    pub(super) fn waiting(&self) -> bool {
        self.proof == Proof::Waiting
    }

    fn begin_proof(&mut self) -> bool {
        if self.proof != Proof::Unused {
            return false;
        }
        self.proof = Proof::Waiting;
        true
    }

    /// A reply can stage a later play even when the current play has locked.
    fn resolve(&mut self, locked: bool, approved: Option<LyricsHit>) -> Option<Selection> {
        if self.proof == Proof::Finished {
            return None;
        }
        self.proof = Proof::Finished;
        self.deadline = None;
        let fallback = self.fallback.take();
        if locked {
            return None;
        }
        if let Some(hit) = approved {
            self.authoritative = true;
            return Some((vec![hit], false, Scripts::NONE));
        }
        fallback
    }

    /// Replace the query and its fallback, but let a corrected duration use only
    /// the time left on the original play. Cancellation cannot renew that budget.
    pub(super) fn restart(&mut self, play: Option<u64>) {
        self.check = None;
        self.fallback = None;
        self.authoritative = false;
        match play {
            Some(id) if self.play == Some(id) => return,
            Some(id) => {
                self.play = Some(id);
                self.proof = Proof::Unused;
            }
            None => self.proof = Proof::Finished,
        }
        self.deadline = None;
    }

    /// Only a fresh, complete response can authorize this play. Retain previous
    /// versions solely for the proof wait and to reject stale replicas.
    fn remember(&mut self, asset: Asset, entries: Vec<Approval>) -> Option<Arc<Vec<Approval>>> {
        if entries.is_empty() {
            return None;
        }
        if let Some(index) = self.recent.iter().position(|(key, _)| *key == asset) {
            if self.recent[index]
                .1
                .iter()
                .any(|old| !entries.iter().any(|new| new.supersedes(old)))
            {
                return None;
            }
            self.recent.remove(index);
        }
        self.recent.push_front((asset, Arc::new(entries)));
        self.recent.truncate(KEEP);
        self.held(asset)
    }

    pub(super) fn known(&self, asset: Asset) -> bool {
        self.held(asset).is_some()
    }

    /// Keep withdrawals as version fences, but never wait to match one.
    fn held(&self, asset: Asset) -> Option<Arc<Vec<Approval>>> {
        self.recent
            .iter()
            .find(|(key, entries)| {
                *key == asset && entries.iter().any(|entry| entry.hit().is_some())
            })
            .map(|(_, entries)| entries.clone())
    }
}

impl Lyrics {
    pub(super) fn cancel_approval(&mut self, cx: &mut Context<Self>) {
        self.approvals.check = None;
        self.finish_approval(None, cx);
    }

    fn finish_approval(&mut self, approved: Option<LyricsHit>, cx: &mut Context<Self>) {
        if let Some((hits, instrumental, scripts)) = self.approvals.resolve(self.locked, approved) {
            self.lock(hits, instrumental, scripts, cx);
        }
    }

    fn await_proof(&mut self, cx: &mut Context<Self>) {
        if !self.approvals.begin_proof() {
            return;
        }
        self.approvals.deadline = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PROOF_TIME).await;
            this.update(cx, |this, cx| this.finish_approval(None, cx))
                .ok();
        }));
    }

    /// Recheck independently of the ordinary winning sheet, including on repeats.
    /// The engine can take up a play after its listing changes. Wait for that exact
    /// request and recheck it after hashing, including a seek that opened another range.
    pub(super) fn check_approval(&mut self, cx: &mut Context<Self>) {
        let asset = self.public_asset(cx);
        self.approvals
            .restart(asset.map(|_| self.playback.read(cx).lyrics_play_id()));
        let Some(asset) = asset else {
            return;
        };
        let Some(duration) = self.following_query.as_ref().map(|query| query.duration) else {
            return;
        };
        let Some(id) = self.following() else { return };
        let Some(provider) = self.asked(id, cx).into_iter().find(|p| p.name() == ONLINE) else {
            return;
        };
        if self.approvals.known(asset) {
            self.await_proof(cx);
        }
        let io = self.io.clone();
        self.approvals.check = Some(cx.spawn(async move |this, cx| {
            let Ok(Some(request)) = this.update(cx, |this, cx| {
                (this.public_asset(cx) == Some(asset)).then(|| {
                    io.spawn(async move { provider.approvals(ApprovalRequest::new(asset)).await })
                })
            }) else {
                return;
            };
            let result = sync::wait_for(request).await;
            let Ok(Some(entries)) = this.update(cx, |this, cx| {
                if this.public_asset(cx) != Some(asset) {
                    this.finish_approval(None, cx);
                    return None;
                }
                let entries = result
                    .ok()
                    .and_then(|entries| this.approvals.remember(asset, entries));
                if entries.is_none() || this.locked {
                    this.finish_approval(None, cx);
                    return None;
                }
                this.await_proof(cx);
                entries
            }) else {
                return;
            };
            let (request, audio) = loop {
                let Ok(Some(heard)) = this.update(cx, |this, cx| {
                    if this.public_asset(cx) != Some(asset)
                        || this.locked
                        || !this.approvals.waiting()
                    {
                        return None;
                    }
                    let playback = this.playback.read(cx);
                    Some(playback.lyrics_request().zip(playback.lyrics_audio(cx)))
                }) else {
                    return;
                };
                if let Some(heard) = heard {
                    break heard;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
            };
            let timer = cx.background_executor().timer(PROOF_TIME);
            let _ = futures::future::select(Box::pin(audio.finished()), timer).await;
            let approved = cx
                .background_executor()
                .spawn(async move {
                    let mut hit = Approval::select(&entries, asset, audio.version()?)?
                        .hit()?
                        .clone();
                    lyrics::prepare_approval(&mut hit.lyrics, duration);
                    Some(hit)
                })
                .await;
            this.update(cx, |this, cx| {
                let playback = this.playback.read(cx);
                let valid = playback.lyrics_request() == Some(request)
                    && playback.lyrics_audio(cx).is_some()
                    && this.public_asset(cx) == Some(asset);
                this.finish_approval(approved.filter(|_| valid), cx);
            })
            .ok();
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(version: u32, withdrawn: bool) -> Vec<Approval> {
        let kind = if withdrawn { "automatic" } else { "reply" };
        let line = serde_json::json!({"type":kind,"source":"Kugou","hits":[{
            "title":"Example","artist":"Sample","trust":1,"instrumental":false,"writers":["Writer"],
            "lyrics":{"Plain":{"text":"approved"}}}],"approval":{"version":version,
            "scope":"c42692b7e20e28a6c4195a63363748843e61f83c1addc547016c79b965e8cd93"}});
        Approval::read(format!("{line}\n").as_bytes()).unwrap()
    }

    #[test]
    fn expiry_without_a_fallback_still_spends_the_only_wait_for_this_play() {
        let mut checks = Checks::default();
        checks.restart(Some(7));
        assert!(checks.begin_proof());
        checks.restart(Some(7)); // The decoder corrected the duration.
        assert!(checks.waiting());
        assert!(!checks.begin_proof());
        assert!(checks.resolve(false, None).is_none());
        assert!(checks.remember([1; 32], fixture(1, false)).is_some());
        assert!(!checks.begin_proof());
        assert!(!checks.waiting());
        checks.restart(Some(7));
        assert!(!checks.begin_proof());
        checks.restart(Some(8));
        assert!(checks.begin_proof());
        checks.restart(None);
        checks.restart(Some(8));
        assert!(!checks.begin_proof());
    }

    #[test]
    fn a_late_approval_waits_for_a_verified_replay_and_a_withdrawal_fences_old_replies() {
        let mut checks = Checks::default();
        let asset = [1; 32];
        assert!(checks.remember(asset, fixture(1, false)).is_some());
        assert!(checks.remember(asset, Vec::new()).is_none());
        let pick = |checks: &Checks, audio| {
            Approval::select(&checks.held(asset)?, asset, audio)?
                .hit()
                .cloned()
        };
        let approved = pick(&checks, [2; 32]).unwrap();
        assert!(checks.resolve(true, Some(approved.clone())).is_none());
        assert!(!checks.authoritative);
        checks.restart(Some(2));
        checks.fallback = Some((vec![], true, Scripts::NONE));
        let (_, instrumental, _) = checks.resolve(false, pick(&checks, [3; 32])).unwrap();
        assert!(instrumental);
        checks.restart(Some(3));
        checks.fallback = Some((vec![], true, Scripts::NONE));
        let (hits, instrumental, _) = checks.resolve(false, pick(&checks, [2; 32])).unwrap();
        assert!(!instrumental && checks.authoritative);
        assert_eq!(hits[0].candidate, approved.candidate);
        assert!(checks.remember(asset, fixture(2, true)).is_none());
        assert!(checks.remember(asset, fixture(1, false)).is_none());
        assert!(!checks.known(asset));
        assert!(checks.remember(asset, fixture(3, false)).is_some());
        assert!(checks.known(asset));
    }
}
