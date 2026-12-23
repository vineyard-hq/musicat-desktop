use music::{Album, Playlist, SavedArtist, Track};
use state::{Hit, Leaving, Origin, Whence};
use ui::{DragOrigin, DragPayload, Pin, PinKind};

pub(crate) trait Pinned {
    fn pin(&self) -> Option<Pin>;
}

impl Pinned for Track {
    /// A song's pin, or `None` for a legacy radio station track.
    fn pin(&self) -> Option<Pin> {
        let pin = track_pin(self)?;
        // Drop prior queue or playlist attribution so a dragged song is credited fresh.
        let mut track = self.clone();
        if track.meta.added_by.is_some() {
            track.meta.edit(|meta| meta.added_by = None);
        }
        Some(pin.payload(Some(DragPayload::new(track))))
    }
}

/// Lightweight row identity for painting the table before a drag starts.
pub(crate) fn track_pin(track: &Track) -> Option<Pin> {
    let id = track.id.as_ref()?;
    if id.is_station() {
        return None;
    }
    Some(
        Pin::new(PinKind::Song, id.to_string(), track.name.clone())
            .cover(track.cover.as_deref().map(str::to_owned)),
    )
}

impl Pinned for Album {
    fn pin(&self) -> Option<Pin> {
        let cover = self.cover_large.clone().or_else(|| self.cover.clone());

        Some(Pin::new(PinKind::Album, self.id.to_string(), self.name.clone()).cover(cover))
    }
}

impl Pinned for Playlist {
    /// A playlist of the account connected beside the Musicat account has no pin, so it is
    /// neither pinned nor dragged to the sidebar: it is listed for as long as that account is
    /// connected, and never kept on its own.
    fn pin(&self) -> Option<Pin> {
        if self.id.is_linked() {
            return None;
        }
        Some(
            Pin::new(PinKind::Playlist, self.id.to_string(), self.name.clone())
                .cover(self.cover.clone()),
        )
    }
}

impl Pinned for SavedArtist {
    fn pin(&self) -> Option<Pin> {
        Some(
            Pin::new(PinKind::Artist, self.id.to_string(), self.name.clone())
                .cover(self.cover.clone()),
        )
    }
}

impl Pinned for Hit {
    fn pin(&self) -> Option<Pin> {
        let (kind, id, name, cover) = match self {
            Self::Song(track) => return track.pin(),
            Self::Artist(artist) => (
                PinKind::Artist,
                artist.id.clone()?,
                artist.name.clone(),
                artist.cover.clone(),
            ),
            Self::Album(album) => (
                PinKind::Album,
                album.id.clone(),
                album.name.clone(),
                album.cover.clone(),
            ),
            Self::Playlist(playlist) => (
                PinKind::Playlist,
                playlist.id.clone(),
                playlist.name.clone(),
                playlist.cover.clone(),
            ),
        };

        Some(Pin::new(kind, id.to_string(), name).cover(cover))
    }
}

/// The drag tag for a song picked up from `origin`: what a move takes it out of, the favorites
/// or a playlist, else `None`.
pub(crate) fn origin_tag(origin: &Origin) -> Option<DragOrigin> {
    let leaving = match origin.whence {
        Whence::Saved => Leaving::Liked,
        // a song picked up from a playlist of the connected account is copied wherever it is
        // dropped, since nothing can be taken out of that playlist
        Whence::Playlist if origin.id.is_linked() => return None,
        Whence::Playlist => Leaving::Playlist(origin.id.clone()),
        _ => return None,
    };
    Some(DragOrigin::new(leaving))
}

/// What a song dragged with `tag` leaves when it moves, as `origin_tag` put it.
pub(crate) fn leaving(tag: &DragOrigin) -> Option<Leaving> {
    tag.get::<Leaving>().cloned()
}

/// The full track carried by a dragged song pin, as [`Pinned::pin`] attached it.
pub(crate) fn carried_track(pin: &Pin) -> Option<&Track> {
    pin.payload.as_ref()?.get::<Track>()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use music::{Contributor, ItemId, Playlist, Track, TrackId};

    use super::{Pinned as _, carried_track};

    #[test]
    fn a_song_dragged_out_of_a_connected_playlist_leaves_it_where_it_is() {
        let linked = state::Origin::playlist(ItemId::linked("PLprivate"));
        assert!(super::origin_tag(&linked).is_none());
        let own = state::Origin::playlist(ItemId::provider("2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11"));
        assert!(super::origin_tag(&own).is_some());
    }

    #[test]
    fn a_playlist_of_the_connected_account_has_no_pin() {
        let playlist = |id: ItemId| Playlist {
            id,
            name: "Late nights".into(),
            ..Playlist::default()
        };
        // neither pinned from its menu nor dragged to the sidebar from a row, a card or its page
        assert!(playlist(ItemId::linked("PLprivate")).pin().is_none());
        assert!(playlist(ItemId::linked("LM")).pin().is_none());
        // the same playlist opened as a guest, and a Musicat playlist, pin as before
        assert!(playlist(ItemId::provider("PLprivate")).pin().is_some());
        let own = ItemId::provider("2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11");
        assert!(playlist(own).pin().is_some());
    }

    #[test]
    fn dragged_song_pin_clears_contributor_but_keeps_other_metadata() {
        let mut track = Track {
            id: Some(TrackId::Provider("p-1".into())),
            name: "Song".into(),
            playable: true,
            ..Track::default()
        };
        track.meta.edit(|meta| {
            meta.added_by = Some(Arc::new(Contributor {
                id: "u-1".into(),
                name: "Alice".into(),
                avatar: None,
            }));
            meta.isrc = Some("USRC17607839".into());
        });

        let pin = track.pin().expect("a song with an id produces a pin");
        let carried = carried_track(&pin).expect("a song pin carries its track");
        assert!(carried.meta.added_by.is_none());
        assert_eq!(carried.meta.isrc.as_deref(), Some("USRC17607839"));
    }
}
