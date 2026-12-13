# Musicat desktop architecture

Musicat is a Rust desktop app built with [GPUI](https://github.com/zed-industries/zed).
Your Musicat account holds your playlists and library. The player browses and streams
YouTube Music as a guest. Only the Musicat account requires sign-in.

## Where to start

| To change | Start in |
| --- | --- |
| Startup and service registration | [`sonora/src/main.rs`](../crates/sonora/src/main.rs) |
| Screens, player controls and reusable widgets | [`views`](../crates/views/src) and [`ui`](../crates/ui/src) |
| Sign-in and session restoration | [`identity`](../crates/identity/src) and [`state/src/session.rs`](../crates/state/src/session.rs) |
| Playlists and library sync | [`musicat/src/api.rs`](../crates/musicat/src/api.rs) and [`library.rs`](../crates/musicat/src/api/library.rs) |
| Search, recommendations and streams | [`youtube`](../crates/youtube/src) |
| Queue order and playback | [`logic`](../crates/logic/src), [`state`](../crates/state/src), [`engine`](../crates/engine/src) and [`sound`](../crates/sound/src) |
| Playback and history sync | [`music/src/sync.rs`](../crates/music/src/sync.rs), [`musicat/src/api/sync.rs`](../crates/musicat/src/api/sync.rs), [`state/src/history/sync.rs`](../crates/state/src/history/sync.rs) and [`state/src/playback/sync.rs`](../crates/state/src/playback/sync.rs) |

See [Crate layout](../AGENTS.md#crate-layout) for the full dependency map.

## From sign-in to playback

1. **Sign in.** The app opens the system browser. A temporary listener on this computer
   receives the result. The client gets the account from `GET /me` and keeps a refresh token
   in the operating system’s keychain for the next launch.
2. **Browse.** The Musicat session uses a guest YouTube Music session for Home, search,
   artist and album pages, public playlists and radio. It sends Musicat playlist IDs only
   to Musicat. The guest session never receives the Musicat access token.
3. **Play.** A view requests playback through `state::Playback`. On a Musicat account, the
   account-scoped YouTube Music guest engine (`scoped_guest_playback`) plays from the
   account’s encrypted vault shelf when cached or downloaded, and streams anonymously when
   online. When offline, `BrowserProvider::offline_playback` opens a no-network scoped
   engine that plays only that account’s kept tracks. SoundCloud entries in saved playlists
   can be moved or removed but cannot be played.
4. **Sign out.** The app confirms on a Musicat account, returns to the welcome screen and
   sets the queue aside for that account. Explicit sign-out flips live and offline engine
   write fences, purges that account’s vault cache and downloads (recording owed clears when
   the vault is locked so they run on unlock), removes the keychain entry and arms SQLite
   fences to purge its kept pages, artist cache and download lists even if keychain removal
   fails. The browser session stays signed in.

## Offline playback, downloads and storage isolation

A signed-in Musicat session advertises `Keeps`, `Downloads` and `DownloadGap` (starting at
2 seconds between guest-backed downloads, one at a time). Cached tracks and downloads stay
encrypted in the vault under `musicat-account/<account id>`, with download lists in
`state.sqlite` keyed to the same account scope, isolated from YouTube Music and other
Musicat accounts. Both downloaded songs and fully cached played tracks (`cached_offline`)
play offline without touching the network. On a Musicat session, storage usage,
`clear_cache` (and turning off Keep played tracks) and `remove_all` downloads operate under
`StorageScope::Account`, leaving other accounts and services untouched.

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
2 MiB with metadata stripped, requests a single-use upload grant from the API, uploads the
WebP directly to the validated HTTPS `*.r2.cloudflarestorage.com` URL (or loopback with a
loopback API) without account credentials or redirects, and commits it against the current
revision. When saving details and a cover together, details patch first and the cover step
uses the returned revision. Private covers are fetched from `GET /playlists/:id/cover`
into a private per-session temporary cache that purges on sign-out, session replacement or
exit; missing or failed covers fall back to the track mosaic. Musicat sidebar pins are
scoped by account ID in [`pins.rs`](../crates/state/src/pins.rs) and [`settings.rs`](../crates/state/src/settings.rs).

The client shows like, save and follow controls when the account reports `library_sync`.
Playlists still work without it. Saved items retain display metadata and artist credits,
including artist IDs when available. Use those IDs for links. Never split an artist name
on commas to infer separate credits.

## Profile and lyrics

The [profile editor](../crates/views/src/shared/profile) holds edits in memory for the current
run. Changes to the profile preview never update the account. The friends demo uses sample data.

The [Musicat lyrics source](../crates/musicat/src/lyrics.rs) intercepts tracks from the retired
shared library so their metadata never reaches outside lyrics services.

## Playback and history sync

When `GET /me` reports `playback_sync`, the Musicat session registers `HistorySync` and
`PlaybackSync`. **Sync playback and history** in **Settings → Account** defaults to on and
applies only to this device; turning it off cancels active sync tasks and switches history
to local-only mode without deleting remote data.

- **Listening history.** Syncs up to 5,000 recent plays per account (`GET`/`POST`/`DELETE /history`)
  with server generation tokens. Eligible plays, single deletes and clears go through a
  per-account SQLite outbox in `state.sqlite` and retry with backoff (5 s–300 s), on
  reconnect and across restarts, reconciling `409` stale-generation conflicts before
  retrying. Pre-existing local plays are never uploaded.
- **Playback state.** Uses a persistent random UUID v4 device ID in `state.sqlite` and
  compare-and-swap revisions (`GET`/`PUT`/`PATCH /playback`). On sign-in, reconnect or
  toggle-on, a checkpoint from another device less than 24 hours old triggers an opt-in
  **Continue on this device** toast that restores the queue (up to 20 past and 200 chosen
  upcoming tracks) and seek position paused. Only intentional active playback writes back:
  full `PUT` on play start, track change or debounced (1.5 s) queue edits, and position
  `PATCH` every ~25 s while playing and on pause or seek. Periodic and pause writes yield
  on `409` conflicts instead of overwriting another device.
- **Exclusions.** Only eligible YouTube Music catalog tracks travel through sync; local
  files, radio stations, live streams, outside tracks, autoplay suggestions, playlist
  origins, private or credentialed artwork URLs and remote-steered sessions are excluded.

## Local development

The default build needs no sign-in configuration. To override the client ID or API address
for one run, set `MUSICAT_CLIENT_ID` or `MUSICAT_API_URL` before launch. The client requires
HTTPS except on loopback. Debug builds use a separate `dev` profile.

See [Privacy](PRIVACY.md) for what the app sends and what stays on the device.
