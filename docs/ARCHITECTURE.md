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

See [Crate layout](../AGENTS.md#crate-layout) for the full dependency map.

## From sign-in to playback

1. **Sign in.** The app opens the system browser. A temporary listener on this computer
   receives the result. The client gets the account from `GET /me` and keeps a refresh token
   in the operating system’s keychain for the next launch.
2. **Browse.** The Musicat session uses a guest YouTube Music session for Home, search,
   artist and album pages, public playlists and radio. It sends Musicat playlist IDs only
   to Musicat. The guest session never receives the Musicat access token.
3. **Play.** A view requests playback through `state::Playback`. The playback engine
   streams the selected YouTube Music track. SoundCloud entries in saved playlists
   can be moved or removed but cannot be played.
4. **Sign out.** The app returns to the welcome screen and sets the queue aside for that
   account. The browser session stays signed in.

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

## Local development

The default build needs no sign-in configuration. To override the client ID or API address
for one run, set `MUSICAT_CLIENT_ID` or `MUSICAT_API_URL` before launch. The client requires
HTTPS except on loopback. Debug builds use a separate `dev` profile.

See [Privacy](PRIVACY.md) for what the app sends and what stays on the device.
