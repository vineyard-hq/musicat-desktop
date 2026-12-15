//! What the listener already decided about recordings, passed in as plain data, and the songs
//! one import has already matched.

use std::collections::{HashMap, HashSet};

use music::TrackId;
use music::import::{Isrc, SourceKey, SourceRecording};

use super::catalog::{Answer, Candidate, Catalog, Lookup, Request};

/// The listener's earlier decisions, by the [`SourceKey`]s of the recordings they were made
/// for. A confirmed pick is used without searching; a rejected song is never proposed again for
/// that recording.
#[derive(Clone, Debug, Default)]
pub struct Memory {
    confirmed: HashMap<SourceKey, Confirmed>,
    rejected: HashMap<SourceKey, HashSet<TrackId>>,
}

/// A pick the listener confirmed, with the ISRC of the recording it was confirmed for when that
/// recording had one, so the decision is never reused for a recording with another ISRC.
#[derive(Clone, Debug)]
struct Confirmed {
    pick: Candidate,
    isrc: Option<Isrc>,
}

/// The songs an import has matched confidently so far, with the keys of the recording that took
/// each, so a repeat of that recording may land on it again and a different one may not.
#[derive(Clone, Debug, Default)]
pub(crate) struct Taken(HashMap<TrackId, Vec<SourceKey>>);

impl Memory {
    /// Remembers that the listener confirmed `pick` for the recording `key` names, a recording
    /// whose ISRC is not known. It undoes an earlier rejection of the same song under the same
    /// key; a later rejection still wins.
    pub fn confirm(&mut self, key: SourceKey, pick: Candidate) {
        self.confirm_for(key, pick, None);
    }

    /// Like [`Memory::confirm`], for a recording whose ISRC was `isrc`, so the decision is never
    /// reused for a recording with another one.
    pub fn confirm_for(&mut self, key: SourceKey, pick: Candidate, isrc: Option<Isrc>) {
        if let Some(id) = &pick.track.id
            && let Some(rejected) = self.rejected.get_mut(&key)
        {
            rejected.remove(id);
        }
        self.confirmed.insert(key, Confirmed { pick, isrc });
    }

    /// Remembers that the listener rejected the song `id` for the recording `key` names.
    pub fn reject(&mut self, key: SourceKey, id: TrackId) {
        self.rejected.entry(key).or_default().insert(id);
    }

    /// The confirmed pick for `source`, by its strongest key that has one, unless the listener
    /// rejected that song for `source` since, under any of its keys. A pick without an id names
    /// no song and is never used. Nor is a decision made for a recording whose ISRC differs
    /// from the source's, when both are known, since two ISRCs are two recordings however alike
    /// their id or names.
    pub fn confirmed(&self, source: &SourceRecording) -> Option<&Candidate> {
        let keys = source.keys();
        keys.iter()
            .filter_map(|key| self.confirmed.get(key))
            .find(|confirmed| {
                let other = matches!(
                    (&confirmed.isrc, &source.isrc),
                    (Some(then), Some(now)) if then != now
                );
                !other
                    && confirmed
                        .pick
                        .track
                        .id
                        .as_ref()
                        .is_some_and(|id| !self.rejected_under(&keys, id))
            })
            .map(|confirmed| &confirmed.pick)
    }

    /// Whether the song `id` was rejected for `source` under any of its keys.
    pub fn rejects(&self, source: &SourceRecording, id: &TrackId) -> bool {
        self.rejected_under(&source.keys(), id)
    }

    /// Whether the song `id` was rejected under any of `keys`.
    pub(crate) fn rejected_under(&self, keys: &[SourceKey], id: &TrackId) -> bool {
        keys.iter().any(|key| {
            self.rejected
                .get(key)
                .is_some_and(|rejected| rejected.contains(id))
        })
    }

    /// Checks in one lookup that every confirmed pick still plays, and forgets those that do
    /// not, so their recordings are searched again. Call it once before an import.
    pub async fn check_playable(&mut self, catalog: &dyn Catalog) -> Result<(), Lookup> {
        self.confirmed
            .retain(|_, confirmed| confirmed.pick.track.id.is_some());
        let ids: Vec<TrackId> = self
            .confirmed
            .values()
            .filter_map(|confirmed| confirmed.pick.track.id.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        let Answer::Tracks(tracks) = Request::Tracks(ids).send(catalog).await? else {
            return Ok(());
        };
        let playable: HashSet<TrackId> = tracks
            .into_iter()
            .filter(|track| track.playable)
            .filter_map(|track| track.id)
            .collect();
        self.confirmed.retain(|_, confirmed| {
            confirmed
                .pick
                .track
                .id
                .as_ref()
                .is_some_and(|id| playable.contains(id))
        });
        Ok(())
    }
}

impl Taken {
    /// Whether `id` was taken by a recording other than the one `keys` name.
    pub fn by_other(&self, id: &TrackId, keys: &[SourceKey]) -> bool {
        self.0
            .get(id)
            .is_some_and(|owner| !owner.iter().any(|key| keys.contains(key)))
    }

    /// Records that the recording `keys` name took `id`, unless another took it first.
    pub fn take(&mut self, id: TrackId, keys: Vec<SourceKey>) {
        self.0.entry(id).or_insert(keys);
    }
}

#[cfg(test)]
mod tests {
    use music::Track;
    use music::import::Credit;

    use super::*;

    #[test]
    fn a_confirmed_pick_rejected_later_is_not_used() {
        let mut source = SourceRecording::new(0, "Song");
        source.artists = vec![Credit::primary("Artist")];
        source.isrc = music::import::Isrc::new("USAAA0000001");
        let keys = source.keys();
        assert!(keys.len() > 1);
        let id = TrackId::Provider("pick".to_owned());
        let pick = Candidate::song(Track {
            id: Some(id.clone()),
            ..Track::default()
        });
        let mut memory = Memory::default();
        memory.confirm(keys[0].clone(), pick);
        assert!(memory.confirmed(&source).is_some());
        memory.reject(keys[keys.len() - 1].clone(), id);
        assert!(memory.confirmed(&source).is_none());
    }

    #[test]
    fn a_pick_without_an_id_is_never_confirmed() {
        let mut source = SourceRecording::new(0, "Song");
        source.artists = vec![Credit::primary("Artist")];
        let mut memory = Memory::default();
        memory.confirm(source.keys()[0].clone(), Candidate::song(Track::default()));
        assert!(memory.confirmed(&source).is_none());
        assert!(memory.confirmed.len() == 1);
        futures::executor::block_on(memory.check_playable(&Nothing)).unwrap();
        assert!(memory.confirmed.is_empty());
    }

    #[test]
    fn the_later_of_a_confirmation_and_a_rejection_wins() {
        let mut source = SourceRecording::new(0, "Song");
        source.artists = vec![Credit::primary("Artist")];
        let key = source.keys()[0].clone();
        let id = TrackId::Provider("pick".to_owned());
        let pick = Candidate::song(Track {
            id: Some(id.clone()),
            ..Track::default()
        });
        let mut memory = Memory::default();
        memory.reject(key.clone(), id.clone());
        memory.confirm(key.clone(), pick);
        assert!(memory.confirmed(&source).is_some());
        assert!(!memory.rejects(&source, &id));
        memory.reject(key, id.clone());
        assert!(memory.confirmed(&source).is_none());
        assert!(memory.rejects(&source, &id));
    }

    fn recording(title: &str, id: &str, isrc: Option<&str>) -> SourceRecording {
        let mut source = SourceRecording::new(0, title);
        source.artists = vec![Credit::primary("Artist")];
        source.id = Some(music::import::RecordingId::new(
            music::import::SourceKind::Spotify,
            id,
        ));
        source.isrc = isrc.and_then(Isrc::new);
        source
    }

    fn pick(id: &str) -> Candidate {
        Candidate::song(Track {
            id: Some(TrackId::Provider(id.to_owned())),
            ..Track::default()
        })
    }

    /// Kept under every key of the recording with its ISRC, as the store does.
    fn confirm_all(memory: &mut Memory, source: &SourceRecording, pick: &Candidate) {
        for key in source.keys() {
            memory.confirm_for(key, pick.clone(), source.isrc.clone());
        }
    }

    /// An update of a list whose row names a newer recording under the same id and text, with
    /// another ISRC: the decision made for the old recording is not reused, while a row with the
    /// same ISRC, or with none on either side, still gets it.
    #[test]
    fn a_decision_made_for_another_isrc_is_not_reused() {
        let old = recording("Song", "p", Some("USAAA0000001"));
        let x = pick("x");
        let mut memory = Memory::default();
        confirm_all(&mut memory, &old, &x);
        // the ISRCs agree
        assert_eq!(memory.confirmed(&old), Some(&x));
        // they differ
        let newer = recording("Song", "p", Some("USAAA0000002"));
        assert!(memory.confirmed(&newer).is_none());
        // the row has none
        assert_eq!(memory.confirmed(&recording("Song", "p", None)), Some(&x));
        // the decision was made for a row with none
        let plain = recording("Plain", "q", None);
        let mut memory = Memory::default();
        confirm_all(&mut memory, &plain, &x);
        assert_eq!(
            memory.confirmed(&recording("Plain", "q", Some("USAAA0000003"))),
            Some(&x)
        );
    }

    /// The same ISRC confirmed later for another pick under another id and text never frees the
    /// first decision for a row of the first id that now has another ISRC.
    #[test]
    fn a_later_decision_for_the_same_isrc_keeps_the_first_one_tied_to_it() {
        let (x, y) = (pick("x"), pick("y"));
        let mut memory = Memory::default();
        confirm_all(
            &mut memory,
            &recording("Song", "p", Some("USAAA0000001")),
            &x,
        );
        confirm_all(
            &mut memory,
            &recording("Other", "q", Some("USAAA0000001")),
            &y,
        );
        assert!(
            memory
                .confirmed(&recording("Song", "p", Some("USAAA0000002")))
                .is_none()
        );
        // the row as it was still finds its own decision, by its id first
        assert_eq!(
            memory.confirmed(&recording("Song", "p", Some("USAAA0000001"))),
            Some(&x)
        );
    }

    /// A pick confirmed for a row without an ISRC is its own decision, and serves a later row
    /// reached by the same text even though the same song was confirmed with an ISRC elsewhere.
    #[test]
    fn a_decision_made_without_an_isrc_is_reused_whatever_else_the_pick_was_chosen_for() {
        let x = pick("x");
        let mut memory = Memory::default();
        confirm_all(
            &mut memory,
            &recording("Elsewhere", "e", Some("USAAA0000009")),
            &x,
        );
        let mut plain = recording("Song", "p", None);
        plain.id = None;
        confirm_all(&mut memory, &plain, &x);
        let mut later = recording("Song", "r", Some("USAAA0000004"));
        later.id = None;
        assert_eq!(memory.confirmed(&later), Some(&x));
    }

    /// A catalog that answers nothing and fails every lookup, for a memory with nothing to check.
    struct Nothing;

    #[async_trait::async_trait]
    impl Catalog for Nothing {
        fn has_soundcloud(&self) -> bool {
            false
        }

        async fn songs(&self, _: &str) -> Result<Vec<Candidate>, Lookup> {
            Err(Lookup::Failed)
        }

        async fn videos(&self, _: &str) -> Result<Vec<Candidate>, Lookup> {
            Err(Lookup::Failed)
        }

        async fn albums(&self, _: &str) -> Result<Vec<music::Album>, Lookup> {
            Err(Lookup::Failed)
        }

        async fn album_tracks(&self, _: &music::ItemId) -> Result<Vec<Candidate>, Lookup> {
            Err(Lookup::Failed)
        }

        async fn soundcloud(&self, _: &str) -> Result<Vec<Candidate>, Lookup> {
            Err(Lookup::Failed)
        }

        async fn tracks(&self, _: &[TrackId]) -> Result<Vec<Track>, Lookup> {
            Err(Lookup::Failed)
        }
    }
}
