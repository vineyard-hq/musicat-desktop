//! SoundCloud api-v2 wire models, public playability filtering, and mapping to `music` types.

use std::sync::Arc;
use std::time::Duration;

use music::{
    Album, ArtistRef, ItemId, Playlist, ReleaseDate, ReleaseType, SavedArtist, Track, TrackId,
    TrackMeta, calendar,
};
use reqwest::Url;
use serde::Deserialize;

/// Prefix for synthetic playlists backed by a user's public SoundCloud likes.
pub(super) const LIKES_PREFIX: &str = "likes:";
/// Prefix for a track the artist uploaded outside their sets, standing among their releases
/// as a single of its own. With the guest namespace it reads as SoundCloud's own track URN.
pub(super) const SINGLE_PREFIX: &str = "tracks:";
const PREVIEW_TOLERANCE_MS: u64 = 5_000;
/// Words a title names another version of the song with.
const VERSIONS: [&str; 20] = [
    "remix",
    "mix",
    "edit",
    "version",
    "live",
    "acoustic",
    "instrumental",
    "cover",
    "rework",
    "vip",
    "dub",
    "remaster",
    "demo",
    "piano",
    "extended",
    "radio",
    "stripped",
    "reprise",
    "orchestral",
    "unplugged",
];
/// Words a note in brackets after an old upload's title promotes it with, rather than naming a
/// version of the song.
const PROMOTIONS: [&str; 12] = [
    "free",
    "download",
    "dl",
    "itunes",
    "buy",
    "available",
    "spotify",
    "beatport",
    "bandcamp",
    "premiere",
    "out",
    "now",
];
const ARTWORK_SUFFIX: &str = "-t500x500";

/// A paginated SoundCloud api-v2 collection response.
#[derive(Debug, Deserialize)]
pub(super) struct WireCollection {
    pub collection: Vec<serde_json::Value>,
    pub next_href: Option<String>,
}

/// One entry in `/users/{id}/track_likes`.
#[derive(Debug, Deserialize)]
pub(super) struct WireLikeEntry {
    pub created_at: Option<String>,
    // Explicit null is a removed track. An absent field is a malformed page.
    #[serde(deserialize_with = "Option::deserialize")]
    pub track: Option<WireTrack>,
}

/// A full track or an unhydrated track stub inside a set.
#[derive(Debug, Deserialize)]
pub(crate) struct WireTrack {
    pub kind: Option<String>,
    pub track_authorization: Option<String>,
    pub id: Option<u64>,
    pub title: Option<String>,
    pub permalink_url: Option<String>,
    pub duration: Option<u64>,
    pub full_duration: Option<u64>,
    pub artwork_url: Option<String>,
    pub(super) user: Option<WireUser>,
    pub genre: Option<String>,
    /// What the uploader wrote about the track, as plain text or, on older uploads, a little
    /// HTML.
    pub description: Option<String>,
    /// The uploader's tags, separated by spaces, a tag of several words in double quotes.
    pub tag_list: Option<String>,
    pub comment_count: Option<u64>,
    /// Where the levels the web player draws under the track are kept.
    pub waveform_url: Option<String>,
    pub release_date: Option<String>,
    pub display_date: Option<String>,
    pub created_at: Option<String>,
    pub playback_count: Option<u64>,
    pub streamable: Option<bool>,
    pub public: Option<bool>,
    pub sharing: Option<String>,
    pub secret_token: Option<String>,
    pub policy: Option<String>,
    pub state: Option<String>,
    pub media: Option<WireMedia>,
    pub(super) publisher_metadata: Option<WirePublisher>,
}

#[derive(Debug, Deserialize)]
pub(super) struct WirePublisher {
    pub artist: Option<String>,
    pub album_title: Option<String>,
    pub explicit: Option<bool>,
    pub isrc: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct WireMedia {
    pub transcodings: Option<Vec<crate::playback::Transcoding>>,
}

/// A SoundCloud user (artist or playlist curator).
#[derive(Debug, Deserialize)]
pub(super) struct WireUser {
    pub id: Option<u64>,
    pub username: Option<String>,
    pub full_name: Option<String>,
    pub permalink_url: Option<String>,
    pub avatar_url: Option<String>,
    pub description: Option<String>,
    pub followers_count: Option<u64>,
    pub likes_count: Option<u64>,
    pub visuals: Option<WireVisuals>,
}

#[derive(Debug, Deserialize)]
pub(super) struct WireVisuals {
    pub enabled: Option<bool>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub visuals: Vec<WireVisual>,
}

#[derive(Debug, Deserialize)]
pub(super) struct WireVisual {
    pub visual_url: Option<String>,
}

/// A SoundCloud playlist or album set.
#[derive(Debug, Deserialize)]
pub(super) struct WireSet {
    #[serde(default, deserialize_with = "optional_numeric_id")]
    pub id: Option<u64>,
    pub title: Option<String>,
    pub permalink_url: Option<String>,
    pub description: Option<String>,
    pub artwork_url: Option<String>,
    pub calculated_artwork_url: Option<String>,
    pub(super) user: Option<WireUser>,
    pub tracks: Option<Vec<WireTrack>>,
    pub track_count: Option<u32>,
    pub is_album: Option<bool>,
    pub set_type: Option<String>,
    pub release_date: Option<String>,
    pub display_date: Option<String>,
    pub created_at: Option<String>,
    pub last_modified: Option<String>,
    pub label_name: Option<String>,
    pub public: Option<bool>,
    pub sharing: Option<String>,
    pub secret_token: Option<String>,
}

impl WireTrack {
    pub(super) fn numeric_id(&self) -> Option<u64> {
        self.id.filter(|&id| id > 0)
    }

    pub(super) fn is_public(&self) -> bool {
        is_public_record(
            self.public,
            self.sharing.as_deref(),
            self.secret_token.as_deref(),
        )
    }

    /// Whether this track is explicitly marked public and carries no private share token.
    pub(super) fn is_explicitly_public(&self) -> bool {
        self.is_public()
            && (self.public == Some(true)
                || trimmed(self.sharing.as_deref())
                    .is_some_and(|value| value.eq_ignore_ascii_case("public")))
    }

    /// Whether this entry has not been explicitly marked private, blocked, preview-only or
    /// unstreamable.
    pub(super) fn may_be_playable_metadata(&self) -> bool {
        self.is_public()
            && self.streamable != Some(false)
            && self.policy_allowed()
            && self.state_finished()
            && !self.is_preview_truncated()
            && self.duration != Some(0)
    }

    /// Whether a stub entry inside a set could still turn into a playable public track.
    pub(super) fn stub_may_be_playable(&self) -> bool {
        self.numeric_id().is_some() && self.may_be_playable_metadata()
    }

    /// Whether this track includes every metadata field required to decide public playability.
    fn has_required_metadata(&self) -> bool {
        self.media
            .as_ref()
            .and_then(|media| media.transcodings.as_ref())
            .is_some()
            && trimmed(self.title.as_deref()).is_some()
            && self.sharing.as_deref() == Some("public")
            && self.streamable == Some(true)
            && matches!(self.policy.as_deref(), Some("ALLOW" | "MONETIZE"))
            && self.duration.is_some_and(|duration| duration > 0)
    }

    /// Whether this entry is an eligible track whose required metadata is still incomplete and
    /// must be hydrated via `/tracks?ids=`.
    pub(super) fn needs_hydration(&self) -> bool {
        self.stub_may_be_playable() && !self.has_required_metadata()
    }

    /// Whether this full track is public, unblocked, non-preview and has a clear stream.
    pub(crate) fn is_playable_public(&self) -> bool {
        let Some(id) = self.numeric_id() else {
            return false;
        };
        self.may_be_playable_metadata()
            && self.has_required_metadata()
            && self
                .media
                .as_ref()
                .and_then(|media| media.transcodings.as_ref())
                .is_some_and(|rows| rows.iter().any(|t| t.encoding_for(id).is_some()))
    }

    /// Maps a playable public track into a [`Track`] carrying SoundCloud outside provenance.
    pub(super) fn to_track(&self) -> Option<Track> {
        if !self.is_playable_public() {
            return None;
        }
        let numeric_id = self.numeric_id()?;
        let name = trimmed(self.title.as_deref())?.to_owned();
        let publisher = self.publisher_metadata.as_ref();
        let user = self.user.as_ref();
        let (artists, artist_refs) = track_artists(publisher, user);
        let album = publisher
            .and_then(|meta| trimmed(meta.album_title.as_deref()))
            .unwrap_or_default();
        let cover = artwork_url(self.artwork_url.as_deref())
            .or_else(|| artwork_url(user.and_then(|u| u.avatar_url.as_deref())));
        let duration_ms = self
            .duration
            .filter(|&ms| ms > 0)
            .or(self.full_duration)
            .unwrap_or(0);
        let release_date = first_release_date(&[
            self.release_date.as_deref(),
            self.display_date.as_deref(),
            self.created_at.as_deref(),
        ]);
        let genres = trimmed(self.genre.as_deref())
            .map(|genre| vec![genre.to_owned()])
            .unwrap_or_default();
        let meta = TrackMeta {
            playcount: self.playback_count,
            isrc: publisher
                .and_then(|meta| trimmed(meta.isrc.as_deref()))
                .map(str::to_owned),
            ..TrackMeta::default()
        }
        .into();

        Some(Track {
            id: Some(TrackId::outside(music::SOUNDCLOUD, numeric_id.to_string())),
            name,
            playable: true,
            artists: artists.into(),
            artist_refs: Arc::from(artist_refs),
            album: album.into(),
            cover: cover.map(Into::into),
            duration: Duration::from_millis(duration_ms),
            release_date,
            explicit: publisher.and_then(|meta| meta.explicit).unwrap_or(false),
            genres,
            meta,
            ..Track::default()
        })
    }

    /// The track as a single among its artist's releases: a release of its own that holds it
    /// alone, for a track uploaded outside the artist's sets.
    pub(super) fn to_single(&self) -> Option<Album> {
        let track = self.to_track()?;
        let id = single_album_id(self.numeric_id()?);
        let cover = track.cover.as_deref().map(str::to_owned);
        Some(Album {
            id: ItemId::soundcloud(&id),
            name: track.name,
            artists: track.artists.to_string(),
            artist_refs: track.artist_refs.to_vec(),
            cover: cover.clone(),
            cover_large: cover,
            release_type: ReleaseType::Single,
            year: track.release_date.map_or(0, |date| date.year() as i32),
            track_count: 1,
            release_date: track.release_date,
            ..Album::default()
        })
    }

    /// The title of the release the publisher says the track came out on.
    pub(super) fn album_title(&self) -> Option<&str> {
        trimmed(self.publisher_metadata.as_ref()?.album_title.as_deref())
    }

    /// A row the service will not play, kept in its place for an import with whatever it says
    /// about itself: its id, title, artists, explicit flag and length when it gives them, the
    /// whole song's length rather than a snippet's.
    pub(super) fn unplayable(&self) -> Track {
        let (artists, artist_refs) =
            track_artists(self.publisher_metadata.as_ref(), self.user.as_ref());
        Track {
            id: self
                .numeric_id()
                .map(|id| TrackId::outside(music::SOUNDCLOUD, id.to_string())),
            name: trimmed(self.title.as_deref())
                .unwrap_or_default()
                .to_owned(),
            playable: false,
            artists: artists.into(),
            artist_refs: Arc::from(artist_refs),
            duration: Duration::from_millis(
                self.full_duration
                    .filter(|full| *full > 0)
                    .or(self.duration)
                    .unwrap_or(0),
            ),
            explicit: self
                .publisher_metadata
                .as_ref()
                .and_then(|meta| meta.explicit)
                .unwrap_or(false),
            ..Track::default()
        }
    }

    fn policy_allowed(&self) -> bool {
        self.policy.as_deref().map(str::trim).is_none_or(|policy| {
            policy.is_empty()
                || policy.eq_ignore_ascii_case("ALLOW")
                || policy.eq_ignore_ascii_case("MONETIZE")
        })
    }

    fn state_finished(&self) -> bool {
        self.state
            .as_deref()
            .map(str::trim)
            .is_none_or(|state| state.is_empty() || state.eq_ignore_ascii_case("finished"))
    }

    fn is_preview_truncated(&self) -> bool {
        matches!(
            (self.duration, self.full_duration),
            (Some(duration), Some(full))
                if duration > 0 && full > 0 && duration.saturating_add(PREVIEW_TOLERANCE_MS) < full
        )
    }
}

impl WireUser {
    pub(super) fn numeric_id(&self) -> Option<u64> {
        self.id.filter(|&id| id > 0)
    }

    pub(super) fn display_name(&self) -> Option<String> {
        trimmed(self.username.as_deref())
            .or_else(|| trimmed(self.full_name.as_deref()))
            .map(str::to_owned)
    }

    pub(super) fn artist_ref(&self) -> Option<ArtistRef> {
        let id = self.numeric_id()?.to_string();
        let name = self.display_name()?;
        Some(ArtistRef {
            name,
            id: Some(ItemId::soundcloud(&id)),
            channel: false,
        })
    }

    pub(super) fn to_saved_artist(&self) -> Option<SavedArtist> {
        let id = self.numeric_id()?.to_string();
        let name = self.display_name()?;
        Some(SavedArtist {
            id: ItemId::soundcloud(&id),
            name,
            cover: artwork_url(self.avatar_url.as_deref()),
            added_at: None,
        })
    }

    pub(super) fn banner_url(&self) -> Option<String> {
        let visuals = self.visuals.as_ref()?;
        if visuals.enabled == Some(false) {
            return None;
        }
        visuals
            .visuals
            .iter()
            .find_map(|item| http_url(item.visual_url.as_deref()))
    }

    /// Builds the synthetic public likes playlist summary for this user.
    pub(super) fn to_likes_playlist(
        &self,
        fallback_id: Option<u64>,
        cover_override: Option<String>,
        track_count: u32,
        modified_at: Option<i64>,
    ) -> Option<Playlist> {
        let user_id = self.numeric_id().or(fallback_id)?;
        let owner = self.display_name()?;
        let raw_id = likes_playlist_id(user_id);
        let cover = cover_override.or_else(|| artwork_url(self.avatar_url.as_deref()));
        Some(Playlist {
            id: ItemId::soundcloud(&raw_id),
            name: format!("♥ {owner}"),
            description: None,
            owner,
            owner_id: user_id.to_string(),
            owned: false,
            collaborative: false,
            blend: false,
            public: true,
            cover,
            cover_origin: music::CoverOrigin::Provider,
            track_count,
            modified_at,
            read_only: true,
            left_out: 0,
            incomplete: false,
            revision: None,
        })
    }
}

impl WireSet {
    pub(super) fn numeric_id(&self) -> Option<u64> {
        self.id.filter(|&id| id > 0)
    }

    pub(super) fn is_public(&self) -> bool {
        is_public_record(
            self.public,
            self.sharing.as_deref(),
            self.secret_token.as_deref(),
        )
    }

    pub(super) fn is_album_release(&self) -> bool {
        self.is_album.unwrap_or(false)
            || release_type_from_set_type(self.set_type.as_deref()).is_some()
    }

    fn track_slice(&self) -> &[WireTrack] {
        self.tracks.as_deref().unwrap_or_default()
    }

    /// Whether a summary set has at least one playable or potentially playable track, or omits
    /// its track listing altogether.
    pub(super) fn has_potentially_playable_tracks(&self) -> bool {
        let tracks = self.track_slice();
        if tracks.is_empty() {
            return true;
        }
        tracks
            .iter()
            .any(|track| track.is_playable_public() || track.needs_hydration())
    }

    pub(super) fn cover_url(&self, fallback_track_cover: Option<&str>) -> Option<String> {
        if !self.is_public() {
            return None;
        }
        artwork_url(self.artwork_url.as_deref())
            .or_else(|| artwork_url(self.calculated_artwork_url.as_deref()))
            .or_else(|| fallback_track_cover.map(str::to_owned))
            .or_else(|| {
                self.track_slice()
                    .iter()
                    .filter(|track| track.is_explicitly_public())
                    .find_map(|track| artwork_url(track.artwork_url.as_deref()))
            })
            .or_else(|| artwork_url(self.user.as_ref().and_then(|u| u.avatar_url.as_deref())))
    }

    pub(super) fn to_album(
        &self,
        fallback_id: Option<u64>,
        fallback_cover: Option<&str>,
    ) -> Option<Album> {
        if !self.is_public() {
            return None;
        }
        let id = self.numeric_id().or(fallback_id)?.to_string();
        let name = trimmed(self.title.as_deref())?.to_owned();
        let artist_ref = self.user.as_ref().and_then(WireUser::artist_ref);
        let (artists, artist_refs) = match artist_ref {
            Some(artist) => (artist.name.clone(), vec![artist]),
            None => (String::new(), Vec::new()),
        };
        let cover = self.cover_url(fallback_cover);
        let release_date = first_release_date(&[
            self.release_date.as_deref(),
            self.display_date.as_deref(),
            self.created_at.as_deref(),
        ]);
        let year = release_date.map(|date| date.year() as i32).unwrap_or(0);
        let release_type =
            release_type_from_set_type(self.set_type.as_deref()).unwrap_or(ReleaseType::Album);
        let track_count = self
            .track_count
            .unwrap_or_else(|| self.track_slice().len().min(u32::MAX as usize) as u32);
        Some(Album {
            id: ItemId::soundcloud(&id),
            name,
            artists,
            artist_refs,
            cover: cover.clone(),
            cover_large: cover,
            release_type,
            year,
            track_count,
            release_date,
            label: trimmed(self.label_name.as_deref())
                .unwrap_or_default()
                .to_owned(),
            copyrights: Vec::new(),
            added_at: None,
        })
    }

    pub(super) fn to_playlist(
        &self,
        fallback_id: Option<u64>,
        fallback_cover: Option<&str>,
    ) -> Option<Playlist> {
        if !self.is_public() {
            return None;
        }
        let id = self.numeric_id().or(fallback_id)?.to_string();
        let name = trimmed(self.title.as_deref())?.to_owned();
        let owner = self
            .user
            .as_ref()
            .and_then(WireUser::display_name)
            .unwrap_or_default();
        let owner_id = self
            .user
            .as_ref()
            .and_then(WireUser::numeric_id)
            .map(|uid| uid.to_string())
            .unwrap_or_default();
        let cover = self.cover_url(fallback_cover);
        let track_count = self
            .track_count
            .unwrap_or_else(|| self.track_slice().len().min(u32::MAX as usize) as u32);
        let modified_at = self
            .last_modified
            .as_deref()
            .and_then(calendar::seconds)
            .or_else(|| self.created_at.as_deref().and_then(calendar::seconds));
        Some(Playlist {
            id: ItemId::soundcloud(&id),
            name,
            description: trimmed(self.description.as_deref()).map(str::to_owned),
            owner,
            owner_id,
            owned: false,
            collaborative: false,
            blend: false,
            public: true,
            cover,
            cover_origin: music::CoverOrigin::Provider,
            track_count,
            modified_at,
            read_only: true,
            left_out: 0,
            incomplete: false,
            revision: None,
        })
    }
}

/// Builds the raw synthetic playlist id for a user's likes.
pub(super) fn likes_playlist_id(user_id: u64) -> String {
    format!("{LIKES_PREFIX}{user_id}")
}

/// Builds the raw id of the single a loose upload stands as.
pub(super) fn single_album_id(track_id: u64) -> String {
    format!("{SINGLE_PREFIX}{track_id}")
}

/// A title as two uploads of one song, or a set and the release a track names, share it:
/// lowercase, with its words one space apart.
pub(super) fn plain(title: &str) -> String {
    title
        .split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether `title` names a version of a song other than the song itself, such as a remix.
pub(super) fn versioned(title: &str) -> bool {
    words(title).any(|word| VERSIONS.contains(&word.as_str()))
}

/// The words of `text`, lowercase.
fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|letter: char| !letter.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
}

/// `title` without a promotional note in brackets at its end, such as an old upload's
/// "(NOW on ITUNES!!)". Any other note, such as "(Demo)", is part of the title, and a title
/// that is nothing but the note stays whole.
pub(super) fn bare(title: &str) -> &str {
    let title = title.trim_end();
    let open = match title.chars().last() {
        Some(')') => '(',
        Some(']') => '[',
        _ => return title,
    };
    let Some(at) = title.rfind(open) else {
        return title;
    };
    let note = &title[at..];
    if versioned(note) || !words(note).any(|word| PROMOTIONS.contains(&word.as_str())) {
        return title;
    }
    match title[..at].trim_end() {
        "" => title,
        rest => rest,
    }
}

/// Applies album metadata and 1-based track numbering to a track loaded from an album set.
pub(super) fn shelve_track(track: &mut Track, album: &Album, position: usize) {
    track.track_number = (position + 1).min(u32::MAX as usize) as u32;
    track.disc_number = 1;
    if track.album.is_empty() {
        track.album = album.name.as_str().into();
    }
    if track.album_artist.is_empty() && !album.artists.is_empty() {
        track.album_artist = album.artists.as_str().into();
    }
    if track.album_id.is_none() {
        track.album_id = Some(album.id.clone());
    }
    if track.cover.is_none() {
        track.cover = album.cover.as_deref().map(Into::into);
    }
}

/// Upgrades a SoundCloud CDN artwork or avatar URL to the `-t500x500` square variant.
pub(super) fn artwork_url(raw: Option<&str>) -> Option<String> {
    sized(raw, ARTWORK_SUFFIX)
}

/// A SoundCloud CDN artwork or avatar URL at the square `size`, such as `t120x120`, for a
/// picture shown small.
pub(super) fn sized_artwork_url(raw: &str, size: &str) -> Option<String> {
    sized(Some(raw), &format!("-{size}"))
}

/// A SoundCloud CDN picture at the variant `suffix` names, or `None` for any other address.
fn sized(raw: Option<&str>, suffix: &str) -> Option<String> {
    let raw = trimmed(raw)?;
    let mut url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "https" | "http") {
        return None;
    }
    url.set_scheme("https").ok()?;
    if !is_sndcdn_host(url.host_str()) || !crate::trusted(&url, url.host_str()?) {
        return None;
    }
    if let Some(rewritten) = rewrite_artwork_path(url.path(), suffix) {
        url.set_path(&rewritten);
    }
    Some(url.into())
}

pub(super) fn trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn optional_numeric_id<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(
        match Option::<serde_json::Value>::deserialize(deserializer)? {
            Some(serde_json::Value::Number(number)) => number.as_u64().filter(|&id| id > 0),
            _ => None,
        },
    )
}

fn is_public_record(
    public: Option<bool>,
    sharing: Option<&str>,
    secret_token: Option<&str>,
) -> bool {
    if public == Some(false) {
        return false;
    }
    if trimmed(secret_token).is_some() {
        return false;
    }
    sharing
        .map(str::trim)
        .is_none_or(|value| value.is_empty() || value.eq_ignore_ascii_case("public"))
}

fn track_artists(
    publisher: Option<&WirePublisher>,
    user: Option<&WireUser>,
) -> (String, Vec<ArtistRef>) {
    let publisher_artist = publisher.and_then(|meta| trimmed(meta.artist.as_deref()));
    let user_name = user.and_then(WireUser::display_name);
    let user_id = user
        .and_then(WireUser::numeric_id)
        .map(|id| ItemId::soundcloud(&id.to_string()));
    let Some(name) = publisher_artist
        .map(str::to_owned)
        .or_else(|| user_name.clone())
    else {
        return (String::new(), Vec::new());
    };
    let artist_ref = ArtistRef {
        name: name.clone(),
        id: user_id.filter(|_| {
            user_name
                .as_ref()
                .is_some_and(|user| user.eq_ignore_ascii_case(&name))
        }),
        channel: false,
    };
    (name, vec![artist_ref])
}

fn first_release_date(candidates: &[Option<&str>]) -> Option<ReleaseDate> {
    candidates
        .iter()
        .copied()
        .flatten()
        .find_map(ReleaseDate::parse)
}

fn release_type_from_set_type(set_type: Option<&str>) -> Option<ReleaseType> {
    match set_type?.trim().to_ascii_lowercase().as_str() {
        "album" => Some(ReleaseType::Album),
        "ep" => Some(ReleaseType::Ep),
        "single" => Some(ReleaseType::Single),
        "compilation" => Some(ReleaseType::Compilation),
        _ => None,
    }
}

fn http_url(raw: Option<&str>) -> Option<String> {
    let raw = trimmed(raw)?;
    let url = Url::parse(raw).ok()?;
    (is_sndcdn_host(url.host_str()) && crate::trusted(&url, url.host_str()?)).then(|| url.into())
}

fn is_sndcdn_host(host: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    host.eq_ignore_ascii_case("sndcdn.com") || host.to_ascii_lowercase().ends_with(".sndcdn.com")
}

fn rewrite_artwork_path(path: &str, suffix: &str) -> Option<String> {
    let (stem, ext) = path.rsplit_once('.')?;
    if ext.is_empty() || ext.len() > 5 || !ext.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return None;
    }
    let (prefix, variant) = stem.rsplit_once('-')?;
    if variant.contains('/') || !is_artwork_variant(variant) {
        return None;
    }
    Some(format!("{prefix}{suffix}.{ext}"))
}

fn is_artwork_variant(variant: &str) -> bool {
    let lower = variant.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "large" | "crop" | "original" | "small" | "tiny" | "mini" | "badge"
    ) {
        return true;
    }
    lower
        .strip_prefix('t')
        .and_then(|rest| rest.split_once('x'))
        .is_some_and(|(w, h)| {
            !w.is_empty()
                && !h.is_empty()
                && w.bytes().all(|byte| byte.is_ascii_digit())
                && h.bytes().all(|byte| byte.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playable_track_json() -> serde_json::Value {
        serde_json::json!({
            "id": 201247503,
            "title": "Warm",
            "duration": 130713,
            "full_duration": 130755,
            "artwork_url": "https://i1.sndcdn.com/artworks-000113748616-uncngu-large.jpg",
            "genre": "warmth ",
            "display_date": "2015-04-17T14:06:58Z",
            "playback_count": 8714987,
            "public": true,
            "sharing": "public",
            "state": "finished",
            "streamable": true,
            "policy": "ALLOW",
            "publisher_metadata": {
                "artist": "Joey Pecoraro",
                "isrc": "TCACH1586482",
                "explicit": false
            },
            "user": {
                "id": 2053164,
                "username": "Joey Pecoraro",
                "full_name": "Michigan",
                "avatar_url": "https://i1.sndcdn.com/avatars-abc-large.jpg"
            },
            "media": {
                "transcodings": [
                    {
                        "url": "https://api-v2.soundcloud.com/media/soundcloud:tracks:201247503/abc/stream/hls",
                        "preset": "aac_160k",
                        "snipped": false,
                        "format": {
                            "protocol": "hls",
                            "mime_type": "audio/mp4; codecs=\"mp4a.40.2\""
                        }
                    }
                ]
            }
        })
    }

    #[test]
    fn missing_renditions_require_hydration_but_an_empty_list_is_definitive() {
        for (media, missing) in [
            (serde_json::json!({}), true),
            (serde_json::json!({"transcodings":null}), true),
            (serde_json::json!({"transcodings":[]}), false),
        ] {
            let mut row = playable_track_json();
            row["media"] = media;
            let track: WireTrack = serde_json::from_value(row).unwrap();
            assert_eq!(track.needs_hydration(), missing);
            assert!(!track.is_playable_public());
        }
    }

    #[test]
    fn maps_playable_track_with_outside_provenance_and_high_res_artwork() {
        let wire: WireTrack = serde_json::from_value(playable_track_json()).unwrap();
        let track = wire.to_track().unwrap();
        assert_eq!(
            track.id,
            Some(TrackId::outside(music::SOUNDCLOUD, "201247503"))
        );
        assert_eq!(track.name, "Warm");
        assert!(track.playable);
        assert_eq!(&*track.artists, "Joey Pecoraro");
        assert_eq!(track.artist_refs.len(), 1);
        assert_eq!(track.artist_refs[0].id, Some(ItemId::soundcloud("2053164")));
        assert_eq!(
            track.cover.as_deref(),
            Some("https://i1.sndcdn.com/artworks-000113748616-uncngu-t500x500.jpg")
        );
        assert_eq!(track.duration, Duration::from_millis(130_713));
        assert_eq!(track.release_date, ReleaseDate::from_parts(2015, 4, 17));
        assert_eq!(track.genres, ["warmth"]);
        assert_eq!(track.meta.playcount, Some(8_714_987));
        assert_eq!(track.meta.isrc.as_deref(), Some("TCACH1586482"));
    }

    #[test]
    fn filters_out_previews_encrypted_only_blocked_and_private_tracks() {
        type Case = (&'static str, fn(&mut serde_json::Value));
        let cases: [Case; 9] = [
            ("missing policy", |v| {
                v.as_object_mut().unwrap().remove("policy");
            }),
            ("snip policy", |v| v["policy"] = "SNIP".into()),
            ("block policy", |v| v["policy"] = "BLOCK".into()),
            ("not streamable", |v| v["streamable"] = false.into()),
            ("private sharing", |v| v["sharing"] = "private".into()),
            ("public false", |v| v["public"] = false.into()),
            ("secret token", |v| v["secret_token"] = "s-abc".into()),
            ("preview truncated", |v| {
                v["duration"] = 30_000.into();
                v["full_duration"] = 240_000.into();
            }),
            ("encrypted and abr only", |v| {
                v["media"]["transcodings"] = serde_json::json!([
                    {
                        "url": "https://api-v2.soundcloud.com/media/1/stream/hls",
                        "snipped": false,
                        "format": { "protocol": "cbc-encrypted-hls", "mime_type": "audio/mp4" }
                    },
                    {
                        "url": "https://api-v2.soundcloud.com/media/1/stream/hls",
                        "snipped": false,
                        "format": { "protocol": "ctr-encrypted-hls", "mime_type": "audio/mp4" }
                    },
                    {
                        "url": "https://api-v2.soundcloud.com/media/1/stream/hls",
                        "snipped": false,
                        "format": { "protocol": "hls", "mime_type": "audio/mpegurl" }
                    },
                    {
                        "url": "https://api-v2.soundcloud.com/media/1/preview/progressive",
                        "snipped": true,
                        "format": { "protocol": "progressive", "mime_type": "audio/mpeg" }
                    }
                ]);
            }),
        ];

        for (label, mutate) in cases {
            let mut value = playable_track_json();
            mutate(&mut value);
            let wire: WireTrack = serde_json::from_value(value).unwrap();
            assert!(wire.to_track().is_none(), "expected rejection for {label}");
        }
    }

    #[test]
    fn a_row_it_cannot_play_keeps_the_whole_songs_length_and_its_explicit_flag() {
        let mut value = playable_track_json();
        value["policy"] = "SNIP".into();
        value["duration"] = 30_000.into();
        value["full_duration"] = 240_000.into();
        value["publisher_metadata"]["explicit"] = true.into();
        let wire: WireTrack = serde_json::from_value(value).unwrap();
        let track = wire.unplayable();
        assert_eq!(track.duration, Duration::from_secs(240));
        assert!(track.explicit);
    }

    #[test]
    fn rewrites_sndcdn_artwork_variants_only() {
        assert_eq!(
            artwork_url(Some("http://i1.sndcdn.com/artworks-abc-t200x200.png")).as_deref(),
            Some("https://i1.sndcdn.com/artworks-abc-t500x500.png")
        );
        assert_eq!(
            artwork_url(Some(
                "https://a1.sndcdn.com/images/default_avatar_large.png"
            ))
            .as_deref(),
            Some("https://a1.sndcdn.com/images/default_avatar_large.png")
        );
        assert_eq!(
            artwork_url(Some("https://example.com/art-large.jpg")).as_deref(),
            None
        );
        assert_eq!(artwork_url(Some("javascript:alert(1)")), None);
    }

    #[test]
    fn rejects_untrusted_transcoding_locators_and_accepts_valid_alternates() {
        let mut track = playable_track_json();
        let formats = track["media"]["transcodings"].as_array_mut().unwrap();
        let valid = formats[0].clone();
        formats[0]["url"] = "https://evil.example/media".into();
        let wire: WireTrack = serde_json::from_value(track.clone()).unwrap();
        assert!(wire.to_track().is_none());
        track["media"]["transcodings"]
            .as_array_mut()
            .unwrap()
            .push(valid);
        let wire: WireTrack = serde_json::from_value(track).unwrap();
        assert!(wire.to_track().is_some());
    }

    #[test]
    fn set_cover_excludes_private_fallback_artwork() {
        let mut set: WireSet = serde_json::from_value(serde_json::json!({
            "id": 90, "title": "Set", "sharing": "public",
            "user": {"avatar_url": "https://i1.sndcdn.com/avatars-183-large.jpg"},
            "tracks": [
                {"sharing": "private", "artwork_url": "https://i1.sndcdn.com/private.jpg"},
                {"public": true, "secret_token": "s-secret", "artwork_url": "https://i1.sndcdn.com/secret.jpg"},
                {"artwork_url": "https://i1.sndcdn.com/unknown.jpg"},
                {"sharing": "public", "artwork_url": "https://i1.sndcdn.com/artworks-public-large.jpg"}
            ]
        })).unwrap();
        assert_eq!(
            set.cover_url(None).as_deref(),
            Some("https://i1.sndcdn.com/artworks-public-t500x500.jpg")
        );
        set.tracks.as_mut().unwrap().pop();
        assert_eq!(
            set.cover_url(None).as_deref(),
            Some("https://i1.sndcdn.com/avatars-183-t500x500.jpg")
        );
    }

    #[test]
    fn rejects_mismatched_track_id_locators_and_retains_opaque_or_same_id_fallbacks() {
        for foreign in [
            "https://api-v2.soundcloud.com/media/soundcloud:tracks:999/abc/stream/hls",
            "https://api-v2.soundcloud.com/media/soundcloud%3Atracks%3A999/abc/stream/hls",
            "https://api-v2.soundcloud.com/media/999/stream/hls",
            "https://api-v2.soundcloud.com/tracks/999/stream",
        ] {
            let mut track = playable_track_json();
            let valid = track["media"]["transcodings"][0].clone();
            track["media"]["transcodings"][0]["url"] = foreign.into();
            let wire: WireTrack = serde_json::from_value(track.clone()).unwrap();
            assert!(
                wire.to_track().is_none(),
                "expected rejection for {foreign}"
            );

            track["media"]["transcodings"]
                .as_array_mut()
                .unwrap()
                .push(valid);
            let with_fallback: WireTrack = serde_json::from_value(track).unwrap();
            assert!(
                with_fallback.to_track().is_some(),
                "expected fallback acceptance for {foreign}"
            );
        }

        for valid in [
            "https://api-v2.soundcloud.com/media/soundcloud%3Atracks%3A201247503/abc/stream/hls",
            "https://api-v2.soundcloud.com/media/opaque-locator/stream/hls",
        ] {
            let mut track = playable_track_json();
            track["media"]["transcodings"][0]["url"] = valid.into();
            let wire: WireTrack = serde_json::from_value(track).unwrap();
            assert!(wire.to_track().is_some(), "expected acceptance for {valid}");
        }
    }

    #[test]
    fn wire_set_distinguishes_missing_tracks_from_empty_array_for_summaries() {
        let omitted: WireSet = serde_json::from_value(serde_json::json!({
            "id": 92,
            "title": "Summary Set",
            "public": true,
            "sharing": "public"
        }))
        .unwrap();
        assert!(omitted.tracks.is_none());
        assert!(omitted.has_potentially_playable_tracks());
        assert_eq!(omitted.to_playlist(None, None).unwrap().track_count, 0);
        assert_eq!(omitted.to_album(None, None).unwrap().track_count, 0);

        let null_tracks: WireSet = serde_json::from_value(serde_json::json!({
            "id": 93,
            "title": "Null Tracks Set",
            "public": true,
            "sharing": "public",
            "tracks": null
        }))
        .unwrap();
        assert!(null_tracks.tracks.is_none());
        assert!(null_tracks.has_potentially_playable_tracks());

        let empty: WireSet = serde_json::from_value(serde_json::json!({
            "id": 94,
            "title": "Empty Set",
            "public": true,
            "sharing": "public",
            "tracks": []
        }))
        .unwrap();
        assert!(empty.tracks.as_deref().is_some_and(<[WireTrack]>::is_empty));
        assert!(empty.has_potentially_playable_tracks());
    }

    #[test]
    fn playlist_modified_at_falls_back_to_created_at_when_invalid() {
        let playlist_with = |last_modified: serde_json::Value| -> Playlist {
            let set: WireSet = serde_json::from_value(serde_json::json!({
                "id": 91,
                "title": "Dated Set",
                "public": true,
                "sharing": "public",
                "last_modified": last_modified,
                "created_at": "2024-01-02T03:04:05Z",
                "tracks": []
            }))
            .unwrap();
            set.to_playlist(None, None).unwrap()
        };

        let created = calendar::seconds("2024-01-02T03:04:05Z");
        let modified = calendar::seconds("2024-06-07T08:09:10Z");
        assert!(created.is_some());
        assert_eq!(
            playlist_with(serde_json::json!("2024-06-07T08:09:10Z")).modified_at,
            modified
        );
        assert_eq!(playlist_with(serde_json::json!("")).modified_at, created);
        assert_eq!(
            playlist_with(serde_json::json!("not-a-date")).modified_at,
            created
        );
        assert_eq!(playlist_with(serde_json::Value::Null).modified_at, created);
    }
}
