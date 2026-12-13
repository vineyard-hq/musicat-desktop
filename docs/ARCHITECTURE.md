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
occurrence of each song. Edits send the ordered list with the revision the client read.
If another device changed the playlist, the edit fails to avoid overwriting that change.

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
