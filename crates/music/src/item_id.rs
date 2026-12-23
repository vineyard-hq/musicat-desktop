//! What the id of an album, artist, playlist or genre names: something the signed-in provider
//! keeps, or something of the music folder. Inside the app such an id is always this type, and
//! only storage, listen-together sessions, navigation and JSON see its text form.

use std::fmt;
use std::sync::{Arc, LazyLock};

use crate::{
    LOCAL_ALBUM_PREFIX, LOCAL_ARTIST_PREFIX, LOCAL_GENRE_PREFIX, LOCAL_PLAYLIST_PREFIX,
    LOCAL_TRACK_PREFIX, TrackId,
};

/// The byte ahead of the text of an id the signed-in provider handed out.
const PROVIDER: char = 'p';
/// The byte ahead of the text of an id the local provider minted.
const LOCAL: char = 'l';
/// Reserved namespace in the Musicat catalogue, disjoint from account UUIDs and video ids.
const SOUNDCLOUD: &str = "soundcloud:";
/// Reserved namespace for what is read through the account connected beside the Musicat account,
/// such as a private YouTube playlist. No account UUID or YouTube id holds a colon, and the same
/// playlist read as a guest keeps its bare id, so the two never share a page, a cache entry or a
/// pin.
const LINKED: &str = "linked:";

/// The empty provider id, shared so a default id allocates nothing.
static EMPTY: LazyLock<Arc<str>> = LazyLock::new(|| Arc::from(PROVIDER.to_string()));

/// The id of an album, artist, playlist or genre, read once from its text form. A provider's id
/// is opaque and kept as it came. A music folder id keeps the whole text the local provider
/// minted, prefix included, since only that provider reads it back.
///
/// The text is shared, so a clone copies no bytes. Whose id it is rides in one byte ahead of the
/// text, which keeps an id two words wide like the text alone, since a library holds one in each
/// of its tracks. Nothing outside this type sees that byte.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ItemId(Arc<str>);

/// An empty provider id, which names nothing. It is what a stored record without an id reads as.
impl Default for ItemId {
    fn default() -> Self {
        Self(EMPTY.clone())
    }
}

impl ItemId {
    /// A public SoundCloud artist or set, including a profile's list of likes.
    pub fn soundcloud(id: &str) -> Self {
        Self::provider(format!("{SOUNDCLOUD}{id}"))
    }

    /// Reads the guest service's opaque id at a MusicApi or storage boundary.
    pub fn soundcloud_id(&self) -> Option<&str> {
        self.as_str().strip_prefix(SOUNDCLOUD)
    }

    /// A playlist read through the account connected beside the one the app runs on, by the id
    /// that account's service knows it by.
    pub fn linked(id: &str) -> Self {
        Self::provider(format!("{LINKED}{id}"))
    }

    /// The connected account's own id of the playlist, at a MusicApi or storage boundary. `None`
    /// for anything that is not read through the connected account.
    pub fn linked_id(&self) -> Option<&str> {
        self.as_str().strip_prefix(LINKED)
    }

    /// Whether this is read through the account connected beside the one the app runs on, which
    /// makes it something to look at and play, and never to change, pin or share.
    pub fn is_linked(&self) -> bool {
        self.linked_id().is_some()
    }

    /// Wraps an id the signed-in provider handed out.
    pub fn provider(id: impl AsRef<str>) -> Self {
        Self::tagged(PROVIDER, id.as_ref())
    }

    /// Wraps an id the local provider minted.
    pub fn local(id: impl AsRef<str>) -> Self {
        Self::tagged(LOCAL, id.as_ref())
    }

    /// Reads an id back from the text form storage, Sessions, navigation and the command line
    /// keep. Everywhere else an id is made by the provider that owns it.
    pub fn read(text: &str) -> Self {
        match minted_locally(text) {
            true => Self::local(text),
            false => Self::provider(text),
        }
    }

    /// A track's id where a collection's is expected, as for the seed of a track's radio. A
    /// station and a song of an unrelated service have none.
    pub fn of_track(id: &TrackId) -> Option<Self> {
        match id {
            TrackId::Provider(id) => Some(Self::provider(id)),
            TrackId::Local(_) => Some(Self::local(id.to_string())),
            TrackId::Outside(song) if song.service == crate::SOUNDCLOUD => {
                Some(Self::provider(id.membership_key().to_string()))
            }
            TrackId::Station(_) | TrackId::Outside(_) => None,
        }
    }

    /// The text the provider that owns the item knows it by, which is what its `MusicApi` takes.
    pub fn as_str(&self) -> &str {
        &self.0[1..]
    }

    /// The text as an owned shared string, for a caller that keeps it as text.
    pub fn text(&self) -> Arc<str> {
        Arc::from(self.as_str())
    }

    pub fn is_local(&self) -> bool {
        self.0.starts_with(LOCAL)
    }

    pub fn is_empty(&self) -> bool {
        self.as_str().is_empty()
    }

    /// Hands the shared text to `share`, which may point it at a copy held elsewhere.
    pub(crate) fn share_text(&mut self, share: impl FnOnce(&mut Arc<str>)) {
        share(&mut self.0);
    }

    fn tagged(tag: char, id: &str) -> Self {
        let mut text = String::with_capacity(id.len() + 1);
        text.push(tag);
        text.push_str(id);
        Self(Arc::from(text))
    }
}

impl fmt::Debug for ItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.is_local() {
            true => "Local",
            false => "Provider",
        };
        f.debug_tuple(kind).field(&self.as_str()).finish()
    }
}

/// The text form storage, Sessions and navigation read back with [`ItemId::read`].
impl fmt::Display for ItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl serde::Serialize for ItemId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for ItemId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|text| Self::read(&text))
    }
}

/// Whether text read from storage or navigation is an id the local provider minted. This is the
/// one place the text form of a collection id is read.
fn minted_locally(id: &str) -> bool {
    [
        LOCAL_TRACK_PREFIX,
        LOCAL_ALBUM_PREFIX,
        LOCAL_ARTIST_PREFIX,
        LOCAL_PLAYLIST_PREFIX,
        LOCAL_GENRE_PREFIX,
    ]
    .iter()
    .any(|prefix| id.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_linked_id_keeps_its_meaning_through_its_text() {
        let private = ItemId::linked("PLprivate123");
        assert!(private.is_linked());
        assert_eq!(private.linked_id(), Some("PLprivate123"));

        // routes, kept pages and the command line carry the text and read it back
        let read = ItemId::read(&private.to_string());
        assert_eq!(read, private);
        assert_eq!(read.linked_id(), Some("PLprivate123"));
        let stored: ItemId =
            serde_json::from_str(&serde_json::to_string(&private).unwrap()).unwrap();
        assert_eq!(stored, private);

        // the same playlist read as a guest is another item
        let public = ItemId::provider("PLprivate123");
        assert_ne!(public, private);
        assert!(!public.is_linked());
        assert!(!ItemId::soundcloud("sets:1").is_linked());
        assert!(!ItemId::local(format!("{LOCAL_PLAYLIST_PREFIX}mix")).is_linked());
        assert_eq!(private.soundcloud_id(), None);
        assert!(!private.is_local());
    }
}
