//! Cross-device listening history and playback state sync against the Musicat API.
//!
//! Both [`HistorySync`] and [`PlaybackSync`] are registered on a session only when `GET /me`
//! reports `playback_sync: true`. Every request reuses [`ApiClient`] and the library's [`Song`]
//! wire format, refuses local files, radio stations, outside songs and malformed ids before
//! anything leaves the device, scrubs private or credentialed artwork URLs, and trims optional
//! metadata only on oversized songs so batch payloads stay within the API's body limits.

use std::net::IpAddr;
use std::time::Duration;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use music::Track;
use music::features::{HistorySync, PlaybackSync};
use music::sync::{
    HISTORY_BATCH_LIMIT, HISTORY_LIMIT, HistoryEntry, HistorySnapshot, PLAYBACK_PAST_LIMIT,
    PLAYBACK_UPCOMING_LIMIT, PlaybackPosition, PlaybackSnapshot, PlaybackWrite, StaleHistory,
    StalePlayback, Unread, format_utc_millis, parse_utc_millis,
};
use reqwest::{Method, RequestBuilder, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::library::Song;
use super::{ApiClient, Refusal, YOUTUBE_MUSIC, artwork, http, refusal_with};

/// Per-song JSON byte ceiling so a 100-entry history batch fits 512 KiB and a 221-entry playback
/// queue fits 1 MiB even with extreme metadata or escapable characters.
const MAX_SYNC_SONG_BYTES: usize = 4_400;
/// Artwork URL byte length above which an oversized song drops its cover before trimming credits.
const LARGE_ARTWORK_BYTES: usize = 1_024;

/// Implements [`HistorySync`] and [`PlaybackSync`] over the shared Musicat [`ApiClient`].
pub(super) struct SyncApi(ApiClient);

/// Answer to `GET /history`.
#[derive(Deserialize)]
struct HistoryResponse {
    generation: u64,
    items: Vec<WireHistoryItem>,
}

/// One play entry on the wire for `GET /history` and `POST /history`.
#[derive(Deserialize, Serialize)]
struct WireHistoryItem {
    id: String,
    played_at: String,
    track: Song,
}

/// Body of `POST /history`.
#[derive(Serialize)]
struct PushHistoryRequest {
    generation: u32,
    items: Vec<WireHistoryItem>,
}

/// Answer to `POST /history`, `DELETE /history/:uuid` and `DELETE /history`.
#[derive(Deserialize)]
struct GenerationResponse {
    generation: u64,
}

/// Answer to `GET /playback`.
#[derive(Deserialize)]
struct PlaybackResponse {
    // An explicit null means no checkpoint. A missing field is a malformed response.
    #[serde(deserialize_with = "Option::deserialize")]
    playback: Option<WirePlayback>,
}

/// Non-null playback payload inside `GET /playback`.
#[derive(Deserialize)]
struct WirePlayback {
    device_id: String,
    revision: u64,
    updated_at: String,
    current: Song,
    #[serde(default)]
    past: Vec<Song>,
    #[serde(default)]
    upcoming: Vec<Song>,
    position_ms: u64,
}

/// Body of `PUT /playback`.
#[derive(Serialize)]
struct PutPlaybackRequest {
    device_id: String,
    base_revision: u32,
    current: Song,
    past: Vec<Song>,
    upcoming: Vec<Song>,
    position_ms: u32,
}

/// Body of `PATCH /playback`.
#[derive(Serialize)]
struct PatchPlaybackRequest {
    device_id: String,
    base_revision: u32,
    position_ms: u32,
}

/// Answer to `PUT /playback` and `PATCH /playback`.
#[derive(Deserialize)]
struct RevisionResponse {
    revision: u64,
}

impl SyncApi {
    pub(super) fn new(client: ApiClient) -> Self {
        Self(client)
    }

    /// Builds an API request after confirming `/me.playback_sync` was true, refusing disabled
    /// accounts before anything leaves the device.
    fn request(&self, method: Method, path: &str) -> Result<RequestBuilder> {
        anyhow::ensure!(
            self.0.playback_sync(),
            "the musicat account does not keep cross-device playback sync"
        );
        Ok(http()?.request(method, self.0.url(path)))
    }

    /// Sends a sync request and maps refusals through `refuse`.
    async fn send<T: DeserializeOwned>(
        &self,
        request: RequestBuilder,
        refuse: fn(StatusCode, Refusal) -> anyhow::Error,
        context: &'static str,
    ) -> Result<T> {
        self.0.send_refusing(request, refuse).await.context(context)
    }

    /// Sends a history mutation and validates the returned positive generation.
    async fn send_generation(&self, request: RequestBuilder, context: &'static str) -> Result<u64> {
        let response: GenerationResponse = self.send(request, history_refused, context).await?;
        check_i32(response.generation, 1, "history generation").map(u64::from)
    }

    /// Sends a playback mutation and validates the returned positive revision.
    async fn send_revision(&self, request: RequestBuilder, context: &'static str) -> Result<u64> {
        let response: RevisionResponse = self.send(request, playback_refused, context).await?;
        check_i32(response.revision, 1, "playback revision").map(u64::from)
    }
}

#[async_trait]
impl HistorySync for SyncApi {
    fn syncs_track(&self, track: &Track) -> bool {
        Song::accepts(track)
    }

    async fn history(&self) -> Result<HistorySnapshot> {
        let request = self.request(Method::GET, "/history")?;
        let response: HistoryResponse = self
            .send(
                request,
                history_refused,
                "cannot read the musicat listening history",
            )
            .await?;
        let generation = u64::from(check_i32(response.generation, 1, "history generation")?);
        // A row another client wrote that this build cannot read is skipped rather than failing
        // the read, or one such play would stop every push and pull until it scrolls away.
        let items = response
            .items
            .into_iter()
            .filter(|item| item.track.source == super::YOUTUBE_MUSIC)
            .filter_map(WireHistoryItem::entry)
            .take(HISTORY_LIMIT)
            .collect();
        Ok(HistorySnapshot { generation, items })
    }

    async fn push_history(&self, generation: u64, items: &[HistoryEntry]) -> Result<u64> {
        let request = self.request(Method::POST, "/history")?;
        let generation = check_i32(generation, 1, "history generation")?;
        anyhow::ensure!(!items.is_empty(), "a history push needs at least one entry");
        anyhow::ensure!(
            items.len() <= HISTORY_BATCH_LIMIT,
            "a musicat history push holds at most {HISTORY_BATCH_LIMIT} entries"
        );
        let body = PushHistoryRequest {
            generation,
            items: items
                .iter()
                .map(WireHistoryItem::of)
                .collect::<Result<Vec<_>>>()?,
        };
        self.send_generation(
            request.json(&body),
            "musicat did not save the listening history",
        )
        .await
    }

    async fn delete_history_entry(&self, id: &str) -> Result<u64> {
        let id = sync_uuid(id, "history entry id")?;
        let request = self.request(Method::DELETE, &format!("/history/{id}"))?;
        self.send_generation(
            request,
            "musicat did not remove the listening history entry",
        )
        .await
    }

    async fn clear_history(&self) -> Result<u64> {
        let request = self.request(Method::DELETE, "/history")?;
        self.send_generation(request, "musicat did not clear the listening history")
            .await
    }
}

#[async_trait]
impl PlaybackSync for SyncApi {
    fn syncs_track(&self, track: &Track) -> bool {
        Song::accepts(track)
    }

    async fn playback(&self) -> Result<Option<PlaybackSnapshot>> {
        let request = self.request(Method::GET, "/playback")?;
        let response: PlaybackResponse = self
            .send(
                request,
                playback_refused,
                "cannot read the musicat playback state",
            )
            .await?;
        response.playback.map(WirePlayback::snapshot).transpose()
    }

    async fn put_playback(&self, update: &PlaybackWrite) -> Result<u64> {
        let request = self.request(Method::PUT, "/playback")?;
        let body = PutPlaybackRequest::of(update)?;
        self.send_revision(
            request.json(&body),
            "musicat did not save the playback state",
        )
        .await
    }

    async fn patch_playback(&self, update: &PlaybackPosition) -> Result<u64> {
        let request = self.request(Method::PATCH, "/playback")?;
        let body = PatchPlaybackRequest {
            device_id: sync_uuid(&update.device_id, "playback device id")?.to_string(),
            base_revision: check_i32(update.base_revision, 1, "playback base revision")?,
            position_ms: position_ms(update.position),
        };
        self.send_revision(
            request.json(&body),
            "musicat did not update the playback position",
        )
        .await
    }
}

impl WireHistoryItem {
    fn of(entry: &HistoryEntry) -> Result<Self> {
        let id = sync_uuid(&entry.id, "history entry id")?.to_string();
        let played_at = format_utc_millis(entry.played_at_ms)
            .context("history entry timestamp is out of range")?;
        Ok(Self {
            id,
            played_at,
            track: sync_song(&entry.track)?,
        })
    }

    fn entry(self) -> Option<HistoryEntry> {
        let id = Uuid::parse_str(&self.id).ok()?.to_string();
        let played_at_ms = parse_utc_millis(&self.played_at)?;
        let track = sync_read_track(&self.track, Some(played_at_ms / 1_000))?;
        Some(HistoryEntry {
            id,
            played_at_ms,
            track,
        })
    }
}

impl WirePlayback {
    fn snapshot(self) -> Result<PlaybackSnapshot> {
        let device_id = sync_uuid(&self.device_id, "playback device id")?.to_string();
        let revision = u64::from(check_i32(self.revision, 1, "playback revision")?);
        let updated_at_ms = parse_utc_millis(&self.updated_at)
            .context("the musicat api sent an unreadable playback timestamp")?;
        let current = sync_read_track(&self.current, None)
            .context("the musicat api sent an unplayable current track")?;
        // The checkpoint's identity and current song stay strict, but a queued song this build
        // cannot play is left out like any ineligible song. One from another source is kept
        // aside with its place, so continuing the checkpoint here does not erase it.
        let mut unread = Vec::new();
        let mut read_list = |songs: &[Song], limit: usize, before: usize| -> Vec<Track> {
            let mut tracks = Vec::new();
            for song in songs {
                if tracks.len() == limit {
                    break;
                }
                match sync_read_track(song, None) {
                    Some(track) => tracks.push(track),
                    None => {
                        if let Some(song) = sync_foreign_song(song.clone()) {
                            unread.push(Unread {
                                gap: before + tracks.len(),
                                row: serde_json::to_value(song).unwrap_or_default(),
                            });
                        }
                    }
                }
            }
            tracks
        };
        let past = read_list(&self.past, PLAYBACK_PAST_LIMIT, 0);
        let upcoming = read_list(&self.upcoming, PLAYBACK_UPCOMING_LIMIT, past.len() + 1);
        Ok(PlaybackSnapshot {
            device_id,
            revision,
            updated_at_ms,
            current,
            past,
            upcoming,
            position: Duration::from_millis(self.position_ms),
            unread,
        })
    }
}

impl PutPlaybackRequest {
    fn of(update: &PlaybackWrite) -> Result<Self> {
        let device_id = sync_uuid(&update.device_id, "playback device id")?.to_string();
        let base_revision = check_i32(update.base_revision, 0, "playback base revision")?;
        anyhow::ensure!(
            update.past.len() <= PLAYBACK_PAST_LIMIT,
            "musicat playback sync keeps at most {PLAYBACK_PAST_LIMIT} past songs"
        );
        anyhow::ensure!(
            update.upcoming.len() <= PLAYBACK_UPCOMING_LIMIT,
            "musicat playback sync keeps at most {PLAYBACK_UPCOMING_LIMIT} upcoming songs"
        );
        let mut past = update
            .past
            .iter()
            .map(sync_song)
            .collect::<Result<Vec<_>>>()?;
        let mut upcoming = update
            .upcoming
            .iter()
            .map(sync_song)
            .collect::<Result<Vec<_>>>()?;
        put_back(&update.unread, &mut past, &mut upcoming);
        Ok(Self {
            device_id,
            base_revision,
            current: sync_song(&update.current)?,
            past,
            upcoming,
            position_ms: position_ms(update.position),
        })
    }
}

/// Puts the rows of a continued checkpoint this build could not play back among the songs it
/// writes, then trims the window to the API's limits, dropping the oldest past songs first.
/// A row that is no longer an intact song from another source is left out.
fn put_back(unread: &[Unread], past: &mut Vec<Song>, upcoming: &mut Vec<Song>) {
    let readable_past = past.len();
    let mut rows: Vec<(usize, Song)> = unread
        .iter()
        .filter_map(|row| {
            let song = Song::deserialize(&row.row).ok()?;
            Some((row.gap, sync_foreign_song(song)?))
        })
        .collect();
    rows.sort_by_key(|(gap, _)| *gap);
    // Inserting from the last gap keeps every earlier gap's index, and rows sharing a gap keep
    // their order.
    for (gap, song) in rows.into_iter().rev() {
        match gap <= readable_past {
            true => past.insert(gap, song),
            false => {
                let at = (gap - readable_past - 1).min(upcoming.len());
                upcoming.insert(at, song);
            }
        }
    }
    if past.len() > PLAYBACK_PAST_LIMIT {
        past.drain(..past.len() - PLAYBACK_PAST_LIMIT);
    }
    upcoming.truncate(PLAYBACK_UPCOMING_LIMIT);
}

/// Keeps a wire song only when it is an intact song from a source this build does not play,
/// which another client may still play, held to the same artwork and size rules as a song this
/// device sends. A damaged song of this build's own source is not kept.
fn sync_foreign_song(mut song: Song) -> Option<Song> {
    let intact = song.source != YOUTUBE_MUSIC
        && !song.source.trim().is_empty()
        && !song.provider_id.trim().is_empty()
        && !song.title.trim().is_empty();
    if !intact {
        return None;
    }
    song.artwork_url = song.artwork_url.filter(|url| safe_artwork(url));
    fit_sync_song(&mut song);
    Some(song)
}

/// Turns a refusal on history routes into a caller-actionable error, marking 409 as
/// [`StaleHistory`].
fn history_refused(status: StatusCode, _: Refusal) -> anyhow::Error {
    // A refusal may echo listening data. Only the status belongs in sync diagnostics.
    let said = anyhow::anyhow!("the musicat history api answered {status}");
    refusal_with(status, said, |status, said| match status {
        StatusCode::CONFLICT => said.context(StaleHistory),
        _ => said,
    })
}

/// Turns a refusal on playback routes into a caller-actionable error, marking 409 as
/// [`StalePlayback`].
fn playback_refused(status: StatusCode, _: Refusal) -> anyhow::Error {
    let said = anyhow::anyhow!("the musicat playback api answered {status}");
    refusal_with(status, said, |status, said| match status {
        StatusCode::CONFLICT => said.context(StalePlayback),
        _ => said,
    })
}

/// Parses a UUID that will travel on the wire or inside a URL path, rejecting anything else
/// before a request is built.
fn sync_uuid(value: &str, what: &str) -> Result<Uuid> {
    Uuid::parse_str(value).with_context(|| format!("not a valid {what}"))
}

/// Checks that `value` fits in `min..=i32::MAX` for the API's 32-bit integer columns.
fn check_i32(value: u64, min: u64, what: &str) -> Result<u32> {
    anyhow::ensure!((min..=i32::MAX as u64).contains(&value), "invalid {what}");
    Ok(value as u32)
}

/// Clamps a duration to a non-negative 32-bit millisecond count so it fits the API's integer
/// column without overflowing.
fn position_ms(position: Duration) -> u32 {
    position.as_millis().min(i32::MAX as u128) as u32
}

/// Encodes a catalog song for sync, scrubbing unsafe artwork URLs and trimming optional fields
/// only when the serialized JSON exceeds [`MAX_SYNC_SONG_BYTES`].
fn sync_song(track: &Track) -> Result<Song> {
    let mut song = Song::of_track(track)?;
    song.artwork_url = song.artwork_url.filter(|url| safe_artwork(url));
    fit_sync_song(&mut song);
    Ok(song)
}

/// Converts a wire [`Song`] from a sync response into a playable catalog [`Track`], dropping any
/// artwork URL that fails [`safe_artwork`] and rejecting blank titles.
fn sync_read_track(song: &Song, added_at: Option<i64>) -> Option<Track> {
    let mut track = song.track(added_at)?;
    if track.name.trim().is_empty() {
        return None;
    }
    track.cover = track.cover.filter(|url| safe_artwork(url));
    Some(track)
}

/// Trims optional metadata on an oversized sync [`Song`] until its JSON fits within
/// [`MAX_SYNC_SONG_BYTES`], always keeping `source`, `provider_id`, `title` and `duration_ms`.
fn fit_sync_song(song: &mut Song) {
    if json_len(song) <= MAX_SYNC_SONG_BYTES {
        return;
    }
    if song
        .artwork_url
        .as_ref()
        .is_some_and(|url| url.len() > LARGE_ARTWORK_BYTES)
    {
        song.artwork_url = None;
    }
    while !song.artist_refs.is_empty() && json_len(song) > MAX_SYNC_SONG_BYTES {
        song.artist_refs.pop();
    }
    if json_len(song) > MAX_SYNC_SONG_BYTES {
        song.artwork_url = None;
    }
    trim_optional_text(song, |song| &mut song.album);
    trim_optional_text(song, |song| &mut song.artists);
}

/// Shrinks one optional text field on `song` along UTF-8 character boundaries until `song` fits
/// [`MAX_SYNC_SONG_BYTES`], dropping it to `None` if nothing remains.
fn trim_optional_text(song: &mut Song, field: fn(&mut Song) -> &mut Option<String>) {
    loop {
        let len = json_len(song);
        if len <= MAX_SYNC_SONG_BYTES {
            return;
        }
        let excess = len - MAX_SYNC_SONG_BYTES;
        let slot = field(song);
        let Some(text) = slot.as_deref() else {
            return;
        };
        if excess >= text.len() {
            *slot = None;
            return;
        }
        let max_bytes = text.len() - excess;
        let end = text
            .char_indices()
            .take_while(|&(index, ch)| index + ch.len_utf8() <= max_bytes)
            .last()
            .map_or(0, |(index, ch)| index + ch.len_utf8());
        let trimmed = text[..end].trim_end().to_owned();
        *slot = (!trimmed.is_empty()).then_some(trimmed);
        if slot.is_none() {
            return;
        }
    }
}

/// The exact compact JSON byte length `value` serializes to on the wire.
fn json_len(value: &impl Serialize) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

/// Whether `url` is a public HTTPS artwork address without credentials, custom ports, fragments,
/// local/IP hosts or secret-bearing query parameters.
fn safe_artwork(url: &str) -> bool {
    if !artwork(url) {
        return false;
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    if rest
        .split(['/', '\\', '?', '#'])
        .next()
        .unwrap_or_default()
        .contains('@')
    {
        return false;
    }
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.port().is_none()
        && parsed.fragment().is_none()
        && parsed.host_str().is_some_and(is_public_host)
        && !parsed
            .query_pairs()
            .any(|(key, _)| is_secret_query_key(&key))
}

/// Whether `host` is a public domain name rather than an IP literal or local/intranet host.
fn is_public_host(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if bare.is_empty() || bare.parse::<IpAddr>().is_ok() {
        return false;
    }
    let lower = bare.trim_end_matches('.').to_ascii_lowercase();
    lower.contains('.')
        && !lower.starts_with('.')
        && !lower.contains("..")
        && !matches!(
            lower.rsplit('.').next(),
            Some("localhost" | "local" | "internal" | "lan" | "arpa")
        )
}

/// Whether a URL query parameter name commonly carries a credential, token or session secret.
fn is_secret_query_key(key: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "token",
        "secret",
        "password",
        "apikey",
        "api_key",
        "api-key",
        "cookie",
        "session",
        "credential",
        "bearer",
        "signature",
        "authorization",
    ];
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "auth" | "key" | "p" | "pass" | "pwd" | "s" | "sig" | "t" | "u"
    ) || NEEDLES.iter().any(|needle| lower.contains(needle))
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};

    use music::{Features, ItemId, SignInFailure, SignInProblem, Throttled, TrackId};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::TcpListener;

    use super::super::tests::{CHANNEL, credit, song};
    use super::super::{ARTIST_LENGTH, ARTISTS, ARTWORK_LENGTH, TITLE_LENGTH, register_sync};
    use super::*;

    const ENTRY_ID: &str = "2f1c2a4e-8b0a-4d3e-9a43-0f6f1f0a9b11";
    const DEVICE_ID: &str = "7a9d3b10-5c21-4e8a-8f11-1c2d3e4f5a6b";
    const PLAYED_AT_MS: i64 = 1_797_119_101_045;
    const PLAYED_AT_ISO: &str = "2026-12-12T23:45:01.045Z";

    /// A song played from a playlist of the connected account is an ordinary catalogue song.
    /// What is sent of a play and of the queue is the song and nothing about where it was
    /// played from, so neither a linked id nor a private playlist's name reaches the server.
    #[test]
    fn a_play_from_a_connected_playlist_sends_the_song_alone() {
        let linked = ItemId::linked("PLprivate");
        let track = song(vec![credit("Artist", Some(ItemId::provider(CHANNEL)))]);
        let entry = HistoryEntry {
            id: ENTRY_ID.to_owned(),
            played_at_ms: PLAYED_AT_MS,
            track: track.clone(),
        };
        let history = PushHistoryRequest {
            generation: 1,
            items: vec![WireHistoryItem::of(&entry).unwrap()],
        };
        let playback = PutPlaybackRequest {
            device_id: DEVICE_ID.to_owned(),
            base_revision: 1,
            current: sync_song(&track).unwrap(),
            past: vec![sync_song(&track).unwrap()],
            upcoming: vec![sync_song(&track).unwrap()],
            position_ms: 0,
        };
        for sent in [
            serde_json::to_string(&history).unwrap(),
            serde_json::to_string(&playback).unwrap(),
        ] {
            assert!(!sent.contains(linked.linked_id().unwrap()), "{sent}");
            // the reserved text of a linked id, asked of the id itself
            assert!(!sent.contains(ItemId::linked("").as_str()), "{sent}");
            assert!(!sent.contains("playlist"), "{sent}");
        }
    }

    /// A playlist of the connected account can hold what only that account has: a file it
    /// uploaded, or a video nothing public was found for. Its id reads like any song's, so the
    /// kind its provider gave it is what keeps it off the server, in every form a song is sent.
    #[test]
    fn an_accounts_own_upload_is_never_sent_after_the_public_song_before_it() {
        let public = song(vec![credit("Artist", Some(ItemId::provider(CHANNEL)))]);
        let upload = Track {
            content_kind: music::ContentKind::Upload,
            name: "A private recording".to_owned(),
            ..public.clone()
        };
        let api = SyncApi::new(ApiClient::for_test(
            "http://127.0.0.1:1".to_owned(),
            "tok",
            true,
        ));
        for (track, sent) in [(&public, true), (&upload, false)] {
            assert_eq!(HistorySync::syncs_track(&api, track), sent);
            assert_eq!(PlaybackSync::syncs_track(&api, track), sent);
            assert_eq!(sync_song(track).is_ok(), sent);
            let entry = HistoryEntry {
                id: ENTRY_ID.to_owned(),
                played_at_ms: PLAYED_AT_MS,
                track: track.clone(),
            };
            assert_eq!(WireHistoryItem::of(&entry).is_ok(), sent);
            // a favorite and a row of a Musicat playlist
            assert_eq!(Song::of_track(track).is_ok(), sent);
            assert_eq!(super::super::Row::of(track).is_ok(), sent);
        }
    }

    #[test]
    fn desktop_contract_preserves_history_ids_and_milliseconds() {
        let contract = super::super::tests::desktop_contract();
        let mut play = contract["play"].clone();
        play["track"] = contract["track"].clone();
        let history = json!({"generation": 1, "items": [play]});
        let response: HistoryResponse = serde_json::from_value(history.clone()).unwrap();
        let entry = response.items.into_iter().next().unwrap().entry().unwrap();
        let push = PushHistoryRequest {
            generation: response.generation.try_into().unwrap(),
            items: vec![WireHistoryItem::of(&entry).unwrap()],
        };
        assert_eq!(serde_json::to_value(push).unwrap(), history);
    }

    struct Captured {
        method: String,
        path: String,
        authorization: Option<String>,
        body: String,
    }

    struct FakeServer {
        base: String,
        seen: Arc<Mutex<Vec<Captured>>>,
        replies: Arc<Mutex<VecDeque<(&'static str, Value)>>>,
    }

    impl FakeServer {
        async fn start(replies: Vec<(&'static str, Value)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
            let seen = Arc::new(Mutex::new(Vec::new()));
            let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
            let (seen_task, replies_task) = (seen.clone(), replies.clone());
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let (seen, replies) = (seen_task.clone(), replies_task.clone());
                    tokio::spawn(async move {
                        let mut reader = BufReader::new(&mut socket);
                        let mut first = String::new();
                        if reader.read_line(&mut first).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let mut parts = first.split_whitespace();
                        let method = parts.next().unwrap_or_default().to_owned();
                        let path = parts.next().unwrap_or_default().to_owned();
                        let mut headers = HashMap::new();
                        let mut line = String::new();
                        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                            let Some((name, value)) = line.trim_end().split_once(": ") else {
                                break;
                            };
                            headers.insert(name.to_ascii_lowercase(), value.to_owned());
                            line.clear();
                        }
                        let length = headers
                            .get("content-length")
                            .map_or(0, |value| value.parse().unwrap());
                        let mut body = vec![0; length];
                        reader.read_exact(&mut body).await.unwrap();
                        seen.lock().unwrap().push(Captured {
                            method,
                            path,
                            authorization: headers.remove("authorization"),
                            body: String::from_utf8(body).unwrap(),
                        });
                        let (status, json) = replies
                            .lock()
                            .unwrap()
                            .pop_front()
                            .unwrap_or_else(|| ("500 Internal Server Error", json!({})));
                        let payload = json.to_string();
                        let answer = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = socket.write_all(answer.as_bytes()).await;
                    });
                }
            });
            Self {
                base,
                seen,
                replies,
            }
        }

        fn client(&self, playback_sync: bool) -> ApiClient {
            ApiClient::for_test(self.base.clone(), "access-sync", playback_sync)
        }

        fn sync(&self) -> SyncApi {
            SyncApi::new(self.client(true))
        }

        fn requests(&self) -> Vec<Captured> {
            std::mem::take(&mut *self.seen.lock().unwrap())
        }

        fn enqueue(&self, status: &'static str, json: Value) {
            self.replies.lock().unwrap().push_back((status, json));
        }
    }

    fn catalog_track(video: &str) -> Track {
        Track {
            id: Some(TrackId::Provider(video.to_owned())),
            playable: true,
            name: "Track Title".to_owned(),
            artists: "Tyler, The Creator & Guest".into(),
            artist_refs: vec![
                credit("Tyler, The Creator", Some(ItemId::provider(CHANNEL))),
                credit("Guest", None),
            ]
            .into(),
            album: "Album Name".into(),
            cover: Some("https://i.ytimg.com/vi/aaaaaaaaaaa/hq.jpg".into()),
            duration: Duration::from_secs(215),
            ..Track::default()
        }
    }

    fn wire_song(id: &str, title: &str) -> Value {
        json!({ "source": "youtube_music", "provider_id": id, "title": title })
    }

    /// Sync features register only when `/me.playback_sync` is true, and accept only titled
    /// YouTube Music catalog tracks with an 11-char video id.
    #[test]
    fn registration_and_track_eligibility() {
        let disabled = register_sync(
            Features::default(),
            &ApiClient::for_test("http://127.0.0.1:1".to_owned(), "tok", false),
        );
        assert!(!disabled.has::<dyn HistorySync>() && !disabled.has::<dyn PlaybackSync>());
        let enabled = register_sync(
            Features::default(),
            &ApiClient::for_test("http://127.0.0.1:1".to_owned(), "tok", true),
        );
        assert!(enabled.has::<dyn HistorySync>() && enabled.has::<dyn PlaybackSync>());

        let api = SyncApi::new(ApiClient::for_test(
            "http://127.0.0.1:1".to_owned(),
            "tok",
            true,
        ));
        let valid = catalog_track("aaaaaaaaaaa");
        assert!(HistorySync::syncs_track(&api, &valid) && PlaybackSync::syncs_track(&api, &valid));

        for bad_id in [
            None,
            Some(TrackId::Local("C:/music/song.flac".into())),
            Some(TrackId::Station("https://radio.example/stream".to_owned())),
            Some(TrackId::outside("spotify", "aaaaaaaaaaa")),
            Some(TrackId::outside("soundcloud", "293:track/1")),
            Some(TrackId::outside("youtube", "aaaaaaaaaaa")),
            Some(TrackId::Provider("4uLU6hMCjMI75M1A2tKUQC".to_owned())),
            Some(TrackId::Provider("short".to_owned())),
        ] {
            let track = Track {
                id: bad_id,
                ..valid.clone()
            };
            assert!(!HistorySync::syncs_track(&api, &track));
            assert!(!PlaybackSync::syncs_track(&api, &track));
        }
        let untitled = Track {
            name: "   ".to_owned(),
            ..valid
        };
        assert!(!HistorySync::syncs_track(&api, &untitled));
    }

    /// History read, push, delete and clear round-trip over HTTP and surface 409 as typed
    /// [`StaleHistory`].
    #[tokio::test]
    async fn history_routes_round_trip_and_surface_typed_stale_conflict() {
        let valid_wire =
            serde_json::to_value(sync_song(&catalog_track("aaaaaaaaaaa")).unwrap()).unwrap();
        let server = FakeServer::start(vec![
            (
                "200 OK",
                json!({
                    "generation": 4,
                    "items": [
                        { "id": ENTRY_ID.to_ascii_uppercase(), "played_at": PLAYED_AT_ISO, "track": valid_wire },
                        {
                            "id": "00000000-0000-4000-8000-000000000001",
                            "played_at": PLAYED_AT_ISO,
                            "track": { "source": "soundcloud", "provider_id": "aaaaaaaaaaa", "title": "Foreign" }
                        }
                    ]
                }),
            ),
            ("200 OK", json!({ "generation": 5 })),
            ("409 Conflict", json!({ "error": "stale_generation" })),
            ("200 OK", json!({ "generation": 6 })),
            ("200 OK", json!({ "generation": 7 })),
        ])
        .await;
        let api = server.sync();

        let snapshot = api.history().await.unwrap();
        assert_eq!((snapshot.generation, snapshot.items.len()), (4, 1));
        assert_eq!(snapshot.items[0].id, ENTRY_ID);
        assert_eq!(snapshot.items[0].played_at_ms, PLAYED_AT_MS);
        assert_eq!(snapshot.items[0].track.added_at, Some(PLAYED_AT_MS / 1_000));
        assert_eq!(
            &*snapshot.items[0].track.artists,
            "Tyler, The Creator & Guest"
        );

        let entry = HistoryEntry {
            id: ENTRY_ID.to_owned(),
            played_at_ms: PLAYED_AT_MS,
            track: Track {
                cover: Some("file:///home/user/secret.jpg".into()),
                ..catalog_track("aaaaaaaaaaa")
            },
        };
        assert_eq!(
            api.push_history(4, std::slice::from_ref(&entry))
                .await
                .unwrap(),
            5
        );
        let stale = api
            .push_history(4, std::slice::from_ref(&entry))
            .await
            .unwrap_err();
        assert!(StaleHistory::of(&stale) && !StalePlayback::of(&stale));
        assert_eq!(
            api.delete_history_entry(&ENTRY_ID.to_ascii_uppercase())
                .await
                .unwrap(),
            6
        );
        assert_eq!(api.clear_history().await.unwrap(), 7);

        let requests = server.requests();
        assert_eq!(requests.len(), 5);
        assert_eq!(
            requests[0].authorization.as_deref(),
            Some("Bearer access-sync")
        );
        assert_eq!(
            (requests[0].method.as_str(), requests[0].path.as_str()),
            ("GET", "/history")
        );
        let pushed: Value = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(
            (
                pushed["generation"].as_u64(),
                pushed["items"][0]["id"].as_str()
            ),
            (Some(4), Some(ENTRY_ID))
        );
        assert_eq!(pushed["items"][0]["played_at"], PLAYED_AT_ISO);
        assert_eq!(pushed["items"][0]["track"]["provider_id"], "aaaaaaaaaaa");
        assert_eq!(pushed["items"][0]["track"]["artwork_url"], Value::Null);
        assert_eq!(
            (requests[3].method.as_str(), requests[3].path.as_str()),
            ("DELETE", format!("/history/{ENTRY_ID}").as_str())
        );
        assert_eq!(
            (requests[4].method.as_str(), requests[4].path.as_str()),
            ("DELETE", "/history")
        );
    }

    /// One unreadable history or queue row from another client is skipped, while a checkpoint
    /// whose current song cannot be read is still refused.
    #[tokio::test]
    async fn unreadable_rows_are_skipped_but_a_damaged_checkpoint_is_refused() {
        let server = FakeServer::start(vec![
            ("200 OK", json!({"generation": 2, "items": [
                {"id": ENTRY_ID, "played_at": PLAYED_AT_ISO, "track": wire_song("aaaaaaaaaaa", "Valid")},
                {"id": "invalid", "played_at": PLAYED_AT_ISO, "track": wire_song("bbbbbbbbbbb", "Other")}
            ]})),
            ("200 OK", json!({})),
            ("200 OK", json!({"playback": {
                "device_id": DEVICE_ID, "revision": 1, "updated_at": PLAYED_AT_ISO,
                "position_ms": 0, "current": wire_song("aaaaaaaaaaa", "Current"),
                "past": [{"source": "soundcloud", "provider_id": "123", "title": "Elsewhere"}],
                "upcoming": [wire_song("bbbbbbbbbbb", " "), wire_song("ccccccccccc", "Next")]
            }})),
            ("200 OK", json!({"playback": {
                "device_id": DEVICE_ID, "revision": 1, "updated_at": PLAYED_AT_ISO,
                "position_ms": 0, "current": wire_song("aaaaaaaaaaa", " "),
                "past": [], "upcoming": []
            }})),
        ]).await;
        let api = server.sync();
        let history = api.history().await.unwrap();
        assert_eq!(history.items.len(), 1);
        assert_eq!(history.items[0].id, ENTRY_ID);
        assert!(api.playback().await.is_err());
        let playback = api.playback().await.unwrap().unwrap();
        assert!(playback.past.is_empty());
        assert_eq!(playback.upcoming.len(), 1);
        assert_eq!(playback.upcoming[0].provider_id(), Some("ccccccccccc"));
        // Only the intact song from another source is kept aside, not the damaged one.
        assert_eq!(playback.unread.len(), 1);
        assert_eq!(playback.unread[0].gap, 0);
        assert_eq!(playback.unread[0].row["source"], "soundcloud");
        assert!(api.playback().await.is_err());
    }

    /// A continued checkpoint's foreign rows go back between the same songs, cross into the past
    /// as playback moves past them, and never push the window past the API's limits.
    #[test]
    fn unread_rows_return_to_their_place_within_the_limits() {
        let song = |id: &str| Song::deserialize(&wire_song(id, id)).unwrap();
        let foreign = |gap: usize, id: &str| Unread {
            gap,
            row: json!({"source": "soundcloud", "provider_id": id, "title": id}),
        };
        let ids = |songs: &[Song]| -> Vec<String> {
            songs.iter().map(|song| song.provider_id.clone()).collect()
        };
        // Read as: a, [x], current b, [y], c. Playback moved on to c, so b is past.
        let unread = [
            foreign(1, "x"),
            foreign(2, "y"),
            Unread {
                gap: 2,
                row: json!({"source": "youtube_music", "provider_id": "bad", "title": " "}),
            },
        ];
        let (mut past, mut upcoming) = (vec![song("a"), song("b")], Vec::new());
        put_back(&unread, &mut past, &mut upcoming);
        assert_eq!(ids(&past), ["a", "x", "b", "y"]);
        assert!(upcoming.is_empty());

        // A carried row's artwork is held to the public-only rule like any song sent.
        let private = Unread {
            gap: 0,
            row: json!({"source": "soundcloud", "provider_id": "z", "title": "z",
                "artwork_url": "https://i.example.com/a.jpg?token=secret"}),
        };
        let (mut past, mut upcoming) = (Vec::new(), Vec::new());
        put_back(&[private], &mut past, &mut upcoming);
        assert_eq!(past[0].artwork_url, None);

        let (mut past, mut upcoming) = (Vec::new(), vec![song("c"); PLAYBACK_UPCOMING_LIMIT]);
        put_back(&[foreign(1, "x")], &mut past, &mut upcoming);
        assert_eq!(upcoming.len(), PLAYBACK_UPCOMING_LIMIT);
        assert_eq!(upcoming[0].provider_id, "x");

        let (mut past, mut upcoming) = (vec![song("a"); PLAYBACK_PAST_LIMIT], Vec::new());
        put_back(
            &[foreign(0, "x"), foreign(20, "y")],
            &mut past,
            &mut upcoming,
        );
        assert_eq!(past.len(), PLAYBACK_PAST_LIMIT);
        assert_eq!(past[PLAYBACK_PAST_LIMIT - 1].provider_id, "y");
        assert!(past.iter().all(|song| song.provider_id != "x"));
    }

    /// Playback read, write and patch round-trip over HTTP and surface 409 as typed
    /// [`StalePlayback`].
    #[tokio::test]
    async fn playback_routes_round_trip_and_surface_typed_stale_conflict() {
        let server = FakeServer::start(vec![
            ("200 OK", json!({ "playback": null })),
            ("200 OK", json!({ "revision": 1 })),
            (
                "200 OK",
                json!({
                    "playback": {
                        "device_id": DEVICE_ID,
                        "revision": 1,
                        "updated_at": PLAYED_AT_ISO,
                        "current": wire_song("aaaaaaaaaaa", "Current"),
                        "past": [wire_song("bbbbbbbbbbb", "Past")],
                        "upcoming": [wire_song("ccccccccccc", "Next")],
                        "position_ms": 42_500
                    }
                }),
            ),
            ("200 OK", json!({ "revision": 2 })),
            ("409 Conflict", json!({ "error": "stale_revision" })),
            ("409 Conflict", json!({ "error": "device_mismatch" })),
        ])
        .await;
        let api = server.sync();

        assert_eq!(api.playback().await.unwrap(), None);
        let write = PlaybackWrite {
            device_id: DEVICE_ID.to_owned(),
            base_revision: 0,
            current: catalog_track("aaaaaaaaaaa"),
            past: vec![song(Vec::new())],
            upcoming: vec![Track {
                id: Some(TrackId::Provider("ccccccccccc".to_owned())),
                name: "Next".to_owned(),
                ..Track::default()
            }],
            position: Duration::from_millis(42_500),
            unread: Vec::new(),
        };
        assert_eq!(api.put_playback(&write).await.unwrap(), 1);

        let remote = api.playback().await.unwrap().unwrap();
        assert_eq!((remote.device_id.as_str(), remote.revision), (DEVICE_ID, 1));
        assert_eq!(remote.updated_at_ms, PLAYED_AT_MS);
        assert_eq!(remote.position, Duration::from_millis(42_500));
        assert_eq!(remote.current.provider_id(), Some("aaaaaaaaaaa"));
        assert_eq!((remote.past.len(), remote.upcoming.len()), (1, 1));

        let progress = PlaybackPosition {
            device_id: DEVICE_ID.to_owned(),
            base_revision: 1,
            position: Duration::from_millis(55_000),
        };
        assert_eq!(api.patch_playback(&progress).await.unwrap(), 2);
        let stale_put = api.put_playback(&write).await.unwrap_err();
        assert!(StalePlayback::of(&stale_put) && !StaleHistory::of(&stale_put));
        assert!(StalePlayback::of(
            &api.patch_playback(&progress).await.unwrap_err()
        ));

        let requests = server.requests();
        assert_eq!(requests.len(), 6);
        let put_body: Value = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(
            (
                put_body["device_id"].as_str(),
                put_body["base_revision"].as_u64()
            ),
            (Some(DEVICE_ID), Some(0))
        );
        assert_eq!(
            (
                put_body["position_ms"].as_u64(),
                put_body["current"]["provider_id"].as_str()
            ),
            (Some(42_500), Some("aaaaaaaaaaa"))
        );
        let patch_body: Value = serde_json::from_str(&requests[3].body).unwrap();
        assert_eq!(
            patch_body,
            json!({ "device_id": DEVICE_ID, "base_revision": 1, "position_ms": 55_000 })
        );
    }

    /// Invalid inputs, int32/timestamp overflows, over-limit batches, disallowed tracks, path
    /// traversal and disabled accounts are refused unsent before any HTTP request is made.
    #[tokio::test]
    async fn disallowed_payloads_and_limits_are_refused_unsent() {
        let server = FakeServer::start(Vec::new()).await;
        let api = server.sync();

        let valid = catalog_track("aaaaaaaaaaa");
        let entry = HistoryEntry {
            id: ENTRY_ID.to_owned(),
            played_at_ms: PLAYED_AT_MS,
            track: valid.clone(),
        };
        let over_i32 = i32::MAX as u64 + 1;
        let base_write = PlaybackWrite {
            device_id: DEVICE_ID.to_owned(),
            base_revision: 0,
            current: valid.clone(),
            past: Vec::new(),
            upcoming: Vec::new(),
            position: Duration::ZERO,
            unread: Vec::new(),
        };

        let bad_pushes = [
            (0, vec![entry.clone()]),
            (over_i32, vec![entry.clone()]),
            (1, Vec::new()),
            (1, vec![entry.clone(); HISTORY_BATCH_LIMIT + 1]),
            (
                1,
                vec![HistoryEntry {
                    id: "../me".to_owned(),
                    ..entry.clone()
                }],
            ),
            (
                1,
                vec![HistoryEntry {
                    played_at_ms: -1,
                    ..entry.clone()
                }],
            ),
        ];
        for (generation, items) in bad_pushes {
            assert!(api.push_history(generation, &items).await.is_err());
        }
        assert!(api.delete_history_entry("../me").await.is_err());

        let mut bad_writes = vec![
            PlaybackWrite {
                device_id: "not-a-uuid".to_owned(),
                ..base_write.clone()
            },
            PlaybackWrite {
                base_revision: over_i32,
                ..base_write.clone()
            },
            PlaybackWrite {
                past: vec![valid.clone(); PLAYBACK_PAST_LIMIT + 1],
                ..base_write.clone()
            },
            PlaybackWrite {
                upcoming: vec![valid.clone(); PLAYBACK_UPCOMING_LIMIT + 1],
                ..base_write.clone()
            },
        ];
        for bad_id in [
            TrackId::Local("/home/user/track.flac".into()),
            TrackId::Station("https://radio.example/live".to_owned()),
            TrackId::outside("spotify", "aaaaaaaaaaa"),
        ] {
            let track = Track {
                id: Some(bad_id),
                ..valid.clone()
            };
            assert!(
                api.push_history(
                    1,
                    &[HistoryEntry {
                        track: track.clone(),
                        ..entry.clone()
                    }]
                )
                .await
                .is_err()
            );
            bad_writes.push(PlaybackWrite {
                current: track.clone(),
                ..base_write.clone()
            });
            bad_writes.push(PlaybackWrite {
                past: vec![track.clone()],
                ..base_write.clone()
            });
            bad_writes.push(PlaybackWrite {
                upcoming: vec![track],
                ..base_write.clone()
            });
        }
        for write in bad_writes {
            assert!(api.put_playback(&write).await.is_err());
        }
        for (device_id, base_revision) in [("../me", 1), (DEVICE_ID, 0), (DEVICE_ID, over_i32)] {
            let patch = PlaybackPosition {
                device_id: device_id.to_owned(),
                base_revision,
                position: Duration::ZERO,
            };
            assert!(api.patch_playback(&patch).await.is_err());
        }

        let disabled = SyncApi::new(server.client(false));
        assert!(disabled.history().await.is_err());
        assert!(disabled.clear_history().await.is_err());
        assert!(disabled.playback().await.is_err());
        assert!(
            server.requests().is_empty(),
            "nothing should have been sent"
        );
    }

    /// 401 marks the shared client rejected with credential failure, 429 surfaces [`Throttled`],
    /// and out-of-range server generations are rejected.
    #[tokio::test]
    async fn sync_shares_auth_rejection_and_throttling_with_api_client() {
        let server = FakeServer::start(vec![
            (
                "429 Too Many Requests",
                json!({ "error": "private history" }),
            ),
            ("401 Unauthorized", json!({ "message": "private queue" })),
        ])
        .await;
        let client = server.client(true);
        let api = SyncApi::new(client.clone());

        assert!(client.alive());
        let throttled = api.history().await.unwrap_err();
        assert!(throttled.downcast_ref::<Throttled>().is_some());
        assert!(!format!("{throttled:#}").contains("private history"));
        assert!(client.alive());

        let rejected = api.playback().await.unwrap_err();
        assert!(!format!("{rejected:#}").contains("private queue"));
        assert_eq!(
            rejected.downcast_ref::<SignInFailure>(),
            Some(&SignInFailure(SignInProblem::Credentials))
        );
        assert!(!client.alive());

        for bad_gen in [0u64, i32::MAX as u64 + 1] {
            server.enqueue("200 OK", json!({ "generation": bad_gen, "items": [] }));
            assert!(!StaleHistory::of(
                &server.sync().history().await.unwrap_err()
            ));
        }
    }

    /// Sync strips file paths, non-HTTPS, credentialed, local/IP, custom-port, fragment and
    /// secret-query artwork URLs on both write and read, while keeping public YouTube CDN URLs
    /// and clamping duration/position to int32 bounds.
    #[test]
    fn sync_scrubs_private_or_secret_artwork_and_clamps_int32() {
        for kept in [
            "https://i.ytimg.com/vi/aaaaaaaaaaa/hq.jpg",
            "https://i.ytimg.com/vi/aaaaaaaaaaa/sddefault.jpg?sqp=-oaymwEWCJADEOEB&rs=AMzJL3abc",
            "https://lh3.googleusercontent.com/abc=w544-h544-l90-rj",
        ] {
            let track = Track {
                cover: Some(kept.into()),
                ..catalog_track("aaaaaaaaaaa")
            };
            let encoded = sync_song(&track).unwrap();
            assert_eq!(encoded.artwork_url.as_deref(), Some(kept), "{kept}");
            assert_eq!(
                sync_read_track(&encoded, None).unwrap().cover.as_deref(),
                Some(kept)
            );
        }

        for stripped in [
            "file:///home/user/secret.jpg",
            "http://i.ytimg.com/vi/aaaaaaaaaaa/hq.jpg",
            "https://user:pass@i.ytimg.com/vi/aaaaaaaaaaa/hq.jpg",
            "https://@i.ytimg.com/vi/aaaaaaaaaaa/hq.jpg",
            "https://i.ytimg.com/vi/aaaaaaaaaaa/hq.jpg#access_token=secret",
            "https://i.ytimg.com/vi/aaaaaaaaaaa/hq.jpg?token=secret",
            "https://plex.example.com/thumb.jpg?X-Plex-Token=abc",
            "https://subsonic.example.com/getCoverArt?u=alice&t=hash&s=salt",
            "https://jellyfin.example.com/Items/1/Images?api_key=secret",
            "https://127.0.0.1/art.jpg",
            "https://[::1]/art.jpg",
            "https://nas.local/art.jpg",
            "https://home.example.com:8096/art.jpg",
        ] {
            let track = Track {
                cover: Some(stripped.into()),
                ..catalog_track("aaaaaaaaaaa")
            };
            let mut encoded = sync_song(&track).unwrap();
            assert_eq!(encoded.artwork_url, None, "write should strip {stripped}");
            encoded.artwork_url = Some(stripped.to_owned());
            assert_eq!(
                sync_read_track(&encoded, None).unwrap().cover,
                None,
                "read {stripped}"
            );
        }

        assert_eq!(
            position_ms(Duration::from_millis(u64::MAX)),
            i32::MAX as u32
        );
        let huge_duration = Track {
            duration: Duration::from_millis(i32::MAX as u64 + 1),
            ..catalog_track("aaaaaaaaaaa")
        };
        assert_eq!(sync_song(&huge_duration).unwrap().duration_ms, None);
    }

    /// Extreme metadata and escapable characters are trimmed only on oversized sync songs while
    /// retaining title and video id, so 100 history entries fit 512 KiB and 221 playback songs
    /// fit 1 MiB.
    #[test]
    fn oversized_sync_payloads_fit_within_api_body_limits() {
        let normal = sync_song(&catalog_track("aaaaaaaaaaa")).unwrap();
        assert_eq!(normal.artist_refs.len(), 2);
        assert!(normal.artwork_url.is_some());
        assert_eq!(normal.album.as_deref(), Some("Album Name"));

        let extreme = Track {
            id: Some(TrackId::Provider("aaaaaaaaaaa".to_owned())),
            playable: true,
            name: "\"\\한".repeat(TITLE_LENGTH),
            artists: "한\"".repeat(TITLE_LENGTH).into(),
            artist_refs: vec![
                credit(
                    &"한\\\"".repeat(ARTIST_LENGTH),
                    Some(ItemId::provider(CHANNEL))
                );
                ARTISTS
            ]
            .into(),
            album: "한\\".repeat(TITLE_LENGTH).into(),
            cover: Some(
                format!(
                    "https://i.ytimg.com/vi/aaaaaaaaaaa/{}.jpg",
                    "a".repeat(ARTWORK_LENGTH - 50)
                )
                .into(),
            ),
            duration: Duration::from_secs(215),
            ..Track::default()
        };
        let encoded_extreme = sync_song(&extreme).unwrap();
        assert!(json_len(&encoded_extreme) <= MAX_SYNC_SONG_BYTES);
        assert_eq!(encoded_extreme.provider_id, "aaaaaaaaaaa");
        assert_eq!(encoded_extreme.title.encode_utf16().count(), TITLE_LENGTH);

        // Worst-case 3-byte UTF-8 across title, artists and album without cover or credits.
        let wide = Track {
            id: Some(TrackId::Provider("bbbbbbbbbbb".to_owned())),
            name: "한".repeat(TITLE_LENGTH),
            artists: "한".repeat(TITLE_LENGTH).into(),
            album: "한".repeat(TITLE_LENGTH).into(),
            ..Track::default()
        };
        let encoded_wide = sync_song(&wide).unwrap();
        assert!(json_len(&encoded_wide) <= MAX_SYNC_SONG_BYTES);
        assert_eq!(encoded_wide.title, "한".repeat(TITLE_LENGTH));

        let history_entry = HistoryEntry {
            id: ENTRY_ID.to_owned(),
            played_at_ms: PLAYED_AT_MS,
            track: extreme.clone(),
        };
        let history_body = PushHistoryRequest {
            generation: i32::MAX as u32,
            items: (0..HISTORY_BATCH_LIMIT)
                .map(|_| WireHistoryItem::of(&history_entry).unwrap())
                .collect(),
        };
        assert!(json_len(&history_body) <= 512 * 1024);

        let playback_body = PutPlaybackRequest::of(&PlaybackWrite {
            device_id: DEVICE_ID.to_owned(),
            base_revision: i32::MAX as u64,
            current: extreme.clone(),
            past: vec![wide; PLAYBACK_PAST_LIMIT],
            upcoming: vec![extreme; PLAYBACK_UPCOMING_LIMIT],
            position: Duration::from_millis(i32::MAX as u64),
            unread: Vec::new(),
        })
        .unwrap();
        assert!(json_len(&playback_body) <= 1024 * 1024);
    }
}
