# Musicat desktop architecture

Musicat is a Rust desktop app built with [GPUI](https://github.com/zed-industries/zed).
Your Musicat account holds your playlists and library. The player browses and streams
YouTube Music and SoundCloud as a guest. Only the Musicat account requires sign-in.

## Where to start

| To change | Start in |
| --- | --- |
| Startup and service registration | [`desktop/src/main.rs`](../crates/desktop/src/main.rs) |
| Screens, player controls and reusable widgets | [`views`](../crates/views/src) and [`ui`](../crates/ui/src) |
| Sign-in and session restoration | [`identity`](../crates/identity/src) and [`state/src/session.rs`](../crates/state/src/session.rs) |
| Playlists and library sync | [`musicat/src/api.rs`](../crates/musicat/src/api.rs) and [`library.rs`](../crates/musicat/src/api/library.rs) |
| Search suggestions and ranking | [`powerbar.rs`](../crates/views/src/shared/powerbar.rs) and [`search.rs`](../crates/state/src/search.rs) |
| Catalogue search, recommendations and streams | [`youtube`](../crates/youtube/src) and [`soundcloud`](../crates/soundcloud/src) |
| Queue order and playback | [`logic`](../crates/logic/src), [`state`](../crates/state/src), [`engine`](../crates/engine/src) and [`sound`](../crates/sound/src) |
| Playback and history sync | [`music/src/sync.rs`](../crates/music/src/sync.rs), [`musicat/src/api/sync.rs`](../crates/musicat/src/api/sync.rs), [`state/src/history/sync.rs`](../crates/state/src/history/sync.rs) and [`state/src/playback/sync.rs`](../crates/state/src/playback/sync.rs) |

See [Crate layout](../AGENTS.md#crate-layout) for the full dependency map.

## From sign-in to playback

1. **Sign in.** The app opens the system browser. A temporary listener on this computer
   receives the result. The client gets the account from `GET /me` and keeps a refresh token
   in the operating system’s keychain for the next launch.
2. **Browse.** Home comes from YouTube Music. Quick search and the results page show
   YouTube Music categories as they arrive. When **Include SoundCloud songs** is on under
   General → Library, a typed search asks SoundCloud for songs only. Artists, albums and
   playlists come from YouTube Music and the library, and a
   SoundCloud song never adds its uploader or a single as a card of its own. Its credits
   still open the uploader. Both views include SoundCloud songs if they answer by
   the time YouTube Music finishes, and wait for them only if YouTube Music has no songs.
   Typing asks after a 150 ms pause. Enter takes over the quick search's request for the same
   query instead of sending another, and a complete answer is reused from memory for five
   minutes, for the same signed-in client only, and forgotten on sign-out.
   The command line still waits for both catalogues. Public SoundCloud links resolve directly, including
   `soundcloud.com/<user>/likes`. Open an artist, set or likes list and choose **Create playlist**
   to copy playable tracks into Musicat. Uploads and likes are read for up to 128 pages.
   A playlist holds up to 5,000 songs, so a larger import stops before anything is written.
   Neither guest receives Musicat credentials.
   The Musicat API accepts both sources in playlists. Hearts, follows and cross-device
   playback sync are limited to YouTube Music by the current API.
3. **Play.** A view requests playback through `state::Playback`. On a Musicat account, the
   account-scoped YouTube Music guest engine (`scoped_guest_playback`) plays from the
   account’s encrypted vault shelf when cached or downloaded, and streams anonymously when
   online. When offline, `BrowserProvider::offline_playback` opens a no-network scoped
   engine that plays only that account’s kept tracks. SoundCloud tracks keep their outside IDs
   through the queue and playlist edits. The outside playback route unwraps only their
   own IDs for a separate instance of the shared engine. It prefers clear AAC 160 HLS,
   then other clear formats of the same track. HLS seeks use segment timestamps,
   with bounded prefetch and an in-memory cache. No SoundCloud download is kept.
   A song pin plays the selected recording first, then adds related tracks. Each load
   returns a request ID so a delayed end event cannot advance a replay of the same song.
4. **Sign out.** After confirmation, [`Session`](../crates/state/src/session.rs) sets the
   queue aside for that account and returns to the welcome screen. The app blocks further
   writes from both playback engines. Cleanup continues even if keychain removal fails.
   A locked vault clears the account’s audio on unlock. The browser session stays signed in.
   If the same account signs back in during cleanup, it cannot play audio awaiting
   removal. Cache access resumes once the old cache is cleared. Download access resumes
   once the old downloads are cleared.

## Automatic queues

The YouTube Music provider reads explicit content types from watch endpoints before
the catalogue parser can infer a type. Other providers and older saved entries default to
`Unspecified`. An unclassified YouTube recommendation is `Unknown`. The play order saves
content type alongside each occurrence's queue kind and origin.

Playback applies the preference to radio, autoplay and similar tracks, including the radio
started by selecting a search result. The selection itself plays immediately. Deliberate
album and playlist starts and hand-queued entries keep their order. Filtering precedes
deduplication. A depleted page can fetch up to three additional pages per request.

With music videos excluded (the default), Musicat checks unknown recommendations
against its local cache. If `GET /me` reports `track_classification`, the client
automatically checks up to 50 unresolved IDs per page with Musicat. It skips
unconfirmed tracks. Turning on **Include music videos in automatic queues** skips
these lookups.

## Offline playback, downloads and storage isolation

A signed-in Musicat session advertises `Keeps`, `Downloads` and `DownloadGap` (starting at
2 seconds between guest-backed downloads, one at a time). Cached tracks and downloads stay
encrypted in the vault under `musicat-account/<account id>`, with download lists in
`state.sqlite` keyed to the same account scope, isolated from YouTube Music and other
Musicat accounts. Both downloaded songs and fully cached played tracks (`cached_offline`)
play offline. On a Musicat session, storage usage,
`clear_cache` (and turning off Keep played tracks) and `remove_all` downloads operate under
`StorageScope::Account`, leaving other accounts and services untouched.

At startup, Musicat retries reading the cleanup directory before unlocking encrypted audio.
If the directory or an audio request is unreadable, the app cannot tell which shelves
must be cleared, so all encrypted audio stays locked. A damaged list-only request can
delay download lists but does not prevent the vault from unlocking.

Before opening the same profile in an older build, let the current build finish any
pending download or sign-out cleanup. Older builds can ignore these requests and play
audio that the account asked to remove. Returning to a newer build can then replay a
pending clear against downloads added during the downgrade.

After a sign-out, first restart the current build with the keychain available and confirm
Musicat stays signed out. A sign-out interrupted before publication may restore the original
account. In that case, sign out again and verify the result before downgrading. A pending
credential uses a format older builds cannot restore. If keychain access fails or Musicat
reports a sign-out error, resolve it before switching builds.

Then quit the current build and check the same instance’s folders, including
hidden files. The directory `state.sqlite.download-purges` beside `state.sqlite` should have
no `.audio`, `.pinned` or `.json` requests. Check both the `downloads` folder beside the
database and the `vault` folder in the instance’s cache directory for `.owed-clears` and
`.owed-clears-v2`. If either file or a pending request remains, reopen the current build
and let it retry. Leave those files intact. An unreadable directory cannot confirm cleanup.

If Musicat cannot read or verify a saved credential, it keeps the session and credential
in place. Restoring keychain access can resolve a temporary read failure. A malformed
credential or one belonging to another service requires separate recovery before sign-out.

### Recover a saved sign-in

Changing the API address can make Desktop start signed out even though the old
credential is still in the keychain. Desktop cannot use that credential to identify
offline downloads or verify who owns the data to erase. An empty account screen
does not confirm sign-out. Cleanup requests already recorded can still retry.

Before signing in again, disconnect from the network. Restart the same profile with
the build that saved the credential, or run the current build with
`MUSICAT_API_URL` set to the exact address you used before. Keep the original client ID.
If the saved credential is still usable, you can access the account’s downloads in
offline mode. If you meant to sign out, complete sign-out there and check that
cleanup finishes. Signing out removes the account’s downloads.

The default profile has one keychain entry. Once a new sign-in replaces it,
switching the address back cannot recover the previous credential. To reconnect
to the current service, quit Desktop, remove the override and restart the updated build online.

## Playlists and library

A playlist stores each song once, identified by its service and track ID. Saving the queue
keeps the current song and upcoming tracks in order, skips suggestions and takes the first
occurrence of each song. Track edits, metadata updates, deletions and cover changes send
the revision the client read. If another device changed the playlist (`409`), the write
fails without overwriting and refreshes the list; if it was deleted elsewhere (`404`), the
client removes it locally along with its pin and cached copy.

Owner-only playlist editing and deletion (`PATCH`/`DELETE /playlists/:id`) appear only on
owned Musicat playlists when `GET /me` reports `playlist_management` (names up to 200 and
descriptions up to 500 UTF-16 units). Optional private covers require both
`playlist_management` and `playlist_covers` (see [`covers.rs`](../crates/musicat/src/api/covers.rs)):
the client centre-crops a local image (up to 40 MiB) to a 200–1024 px square WebP within
2 MiB with metadata stripped. It validates the temporary upload URL, sends the WebP
without account credentials or redirects and attaches the upload to the playlist at
the current revision. When saving details and a cover together, details patch first and the cover step
uses the returned revision. Private covers are fetched from `GET /playlists/:id/cover`
into a private per-session temporary cache that purges on sign-out, session replacement or
exit; missing or failed covers fall back to the track mosaic. Musicat sidebar pins are
scoped by account ID in [`pins.rs`](../crates/state/src/pins.rs) and [`settings.rs`](../crates/state/src/settings.rs).

The client shows like, save and follow controls when the account reports `library_sync`.
Playlists still work without it. Saved items retain display metadata and artist credits,
including artist IDs when available. Use those IDs for links. Never split an artist name
on commas to infer separate credits.

## Profile and lyrics

The [profile page](../crates/views/src/screens/profile) holds edits in memory for the current
run. Changes to the profile never update the account.

The [Musicat lyrics source](../crates/musicat/src/lyrics.rs) intercepts tracks from the retired
shared library so their metadata never reaches outside lyrics services.

## Playback and history sync

On startup, Desktop shows the account’s saved queue while it checks which songs are
still playable. If the connection fails, Desktop retries the checks and missing song
details when the network returns. This local restore works with cross-device sync off.

When `GET /me` reports `playback_sync`, the Musicat session registers `HistorySync` and
`PlaybackSync`. **Sync playback and history** in **Settings → Account** defaults to on and
applies only to this device; turning it off cancels active sync tasks and switches history
to local-only mode without deleting remote data.

- **Listening history.** A play counts once it reaches the same listening threshold
  used for scrobbling. Desktop syncs up to 5,000 recent plays per account (`GET`/`POST`/`DELETE /history`)
  with server generation tokens. Eligible plays, single deletes and clears go through a
  per-account SQLite outbox in `state.sqlite` and retry with backoff (5 s–300 s), on
  reconnect and across restarts, reconciling `409` stale-generation conflicts before
  retrying. Pre-existing local plays are never uploaded.
- **Playback state.** Uses a persistent random UUID v4 device ID in `state.sqlite` and
  compare-and-swap revisions (`GET`/`PUT`/`PATCH /playback`). On sign-in, reconnect or
  enabling sync, the app checks for a checkpoint from another device saved within the
  last 24 hours. It offers **Continue on this device** once per checkpoint, provided
  playback hasn’t started here. Accepting restores the queue (up to 20 past and 200
  chosen upcoming tracks) and seek position, paused. Once playback starts, the app sends a
  full `PUT` on play start, track change or debounced (1.5 s) queue edits, and position
  `PATCH` every ~25 s while playing and on pause or seek. If a position update conflicts
  with another device’s progress, the client keeps the other device’s position.
- **Queue sync.** This device adds only chosen YouTube Music tracks. It omits
  local files, streams, suggestions, playlist origins, private artwork URLs and
  remote-controlled playback. When resuming another device’s queue, it sends back
  even unplayable entries until you change the synced songs or replace the queue.

## Shared playback

When `GET /me` reports `listen_together: true`, a signed-in user can share playback
and a queue. Leaving restores the active provider’s saved queue. See [Listen together](LISTEN-TOGETHER.md)
for connection and recovery behaviour.

## Local development

Debug builds use a separate `dev` profile. No sign-in configuration is needed by default.
Desktop sends account requests to `https://api.musicat.studio`. To test a local API,
set `MUSICAT_API_URL=http://127.0.0.1:3000` before launch. Only loopback addresses allow HTTP.
Unset the variable and restart to return to the default. Desktop only reuses a saved
sign-in when the issuer, client ID and API address all match.
The issuer stays fixed in [`config.rs`](../crates/identity/src/config.rs), even when you
override the client ID with `MUSICAT_CLIENT_ID`. The API must accept the same issuer and client ID.
