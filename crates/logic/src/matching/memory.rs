//! What the listener already decided about recordings, passed in as plain data, and the songs
//! one import has already matched.

use std::collections::{HashMap, HashSet};

use music::TrackId;
use music::import::{SourceKey, SourceRecording};

use super::catalog::{Answer, Candidate, Catalog, Lookup, Request};

/// The listener's earlier decisions, by the [`SourceKey`]s of the recordings they were made
/// for. A confirmed pick is used without searching; a rejected song is never proposed again for
/// that recording.
#[derive(Clone, Debug, Default)]
pub struct Memory {
    confirmed: HashMap<SourceKey, Candidate>,
    rejected: HashMap<SourceKey, HashSet<TrackId>>,
    /// The ISRC keys each confirmed song is confirmed under, so a pick reached by a weaker key
    /// is never handed to a recording whose own ISRC differs from every one it was chosen for.
    isrcs: HashMap<TrackId, HashSet<SourceKey>>,
}

/// The songs an import has matched confidently so far, with the keys of the recording that took
/// each, so a repeat of that recording may land on it again and a different one may not.
#[derive(Clone, Debug, Default)]
pub(crate) struct Taken(HashMap<TrackId, Vec<SourceKey>>);

impl Memory {
    /// Remembers that the listener confirmed `pick` for the recording `key` names. It undoes an
    /// earlier rejection of the same song under the same key; a later rejection still wins.
    pub fn confirm(&mut self, key: SourceKey, pick: Candidate) {
        if let Some(id) = &pick.track.id
            && let Some(rejected) = self.rejected.get_mut(&key)
        {
            rejected.remove(id);
        }
        if matches!(key, SourceKey::Isrc(_)) {
            // the key no longer names the song confirmed under it before
            if let Some(id) = self
                .confirmed
                .get(&key)
                .and_then(|old| old.track.id.as_ref())
                && let Some(isrcs) = self.isrcs.get_mut(id)
            {
                isrcs.remove(&key);
            }
            if let Some(id) = &pick.track.id {
                self.isrcs
                    .entry(id.clone())
                    .or_default()
                    .insert(key.clone());
            }
        }
        self.confirmed.insert(key, pick);
    }

    /// Remembers that the listener rejected the song `id` for the recording `key` names.
    pub fn reject(&mut self, key: SourceKey, id: TrackId) {
        self.rejected.entry(key).or_default().insert(id);
    }

    /// The confirmed pick for `source`, by its strongest key that has one, unless the listener
    /// rejected that song for `source` since, under any of its keys. A pick without an id names
    /// no song and is never used. A pick reached by the source's id or text is not used either
    /// when it was chosen only for recordings whose ISRCs differ from the source's own, since
    /// two ISRCs are two recordings however alike their names.
    pub fn confirmed(&self, source: &SourceRecording) -> Option<&Candidate> {
        let keys = source.keys();
        let own = source.isrc.clone().map(SourceKey::Isrc);
        keys.iter()
            .filter_map(|key| self.confirmed.get(key).map(|pick| (key, pick)))
            .find(|(key, pick)| {
                pick.track.id.as_ref().is_some_and(|id| {
                    !self.rejected_under(&keys, id)
                        && (matches!(key, SourceKey::Isrc(_))
                            || !self.chosen_for_other_isrcs(id, own.as_ref()))
                })
            })
            .map(|(_, pick)| pick)
    }

    /// Whether the song `id` was confirmed only for recordings with ISRCs other than `own`, the
    /// ISRC key of the recording asking, which has to have one for that to say anything.
    fn chosen_for_other_isrcs(&self, id: &TrackId, own: Option<&SourceKey>) -> bool {
        let Some(own) = own else {
            return false;
        };
        self.isrcs
            .get(id)
            .is_some_and(|isrcs| !isrcs.is_empty() && !isrcs.contains(own))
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
        self.confirmed.retain(|_, pick| pick.track.id.is_some());
        let ids: Vec<TrackId> = self
            .confirmed
            .values()
            .filter_map(|pick| pick.track.id.clone())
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
        self.confirmed.retain(|_, pick| {
            pick.track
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

    /// An update of a list whose row names a newer recording under the same text, with another
    /// ISRC: the pick confirmed for the old recording is not handed to it by the text key, while
    /// a row with the same ISRC, or with none, still gets it.
    #[test]
    fn a_pick_confirmed_for_another_isrc_is_not_reached_by_text() {
        let mut old = SourceRecording::new(0, "Song");
        old.artists = vec![Credit::primary("Artist")];
        old.isrc = music::import::Isrc::new("USAAA0000001");
        let pick = Candidate::song(Track {
            id: Some(TrackId::Provider("pick".to_owned())),
            ..Track::default()
        });
        let mut memory = Memory::default();
        // kept under every key of the recording, as the store does
        for key in old.keys() {
            memory.confirm(key, pick.clone());
        }
        let mut newer = old.clone();
        newer.isrc = music::import::Isrc::new("USAAA0000002");
        assert!(memory.confirmed(&newer).is_none());
        assert_eq!(memory.confirmed(&old), Some(&pick));
        let mut unnamed = old.clone();
        unnamed.isrc = None;
        assert_eq!(memory.confirmed(&unnamed), Some(&pick));
        // a pick chosen for a recording without an ISRC still serves one with any
        let mut plain = SourceRecording::new(0, "Other");
        plain.artists = vec![Credit::primary("Artist")];
        let mut memory = Memory::default();
        memory.confirm(plain.keys()[0].clone(), pick.clone());
        let mut coded = plain.clone();
        coded.isrc = music::import::Isrc::new("USAAA0000003");
        assert_eq!(memory.confirmed(&coded), Some(&pick));
        // and a song confirmed later for the newer ISRC as well serves both
        let mut memory = Memory::default();
        for key in old.keys().into_iter().chain(newer.keys()) {
            memory.confirm(key, pick.clone());
        }
        assert_eq!(memory.confirmed(&newer), Some(&pick));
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
