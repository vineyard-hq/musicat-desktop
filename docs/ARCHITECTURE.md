# Musicat desktop architecture

Musicat is a Rust app built with [GPUI](https://github.com/zed-industries/zed).
[Views](../crates/views/src) show the player and send actions to [state](../crates/state/src).
[`Playback`](../crates/state/src/playback.rs) coordinates the queue and playback.
[Logic](../crates/logic/src) decides what plays next. Providers use the same
[engine](../crates/engine/src) and [audio pipeline](../crates/sound/src).

See [startup](../crates/desktop/src/main.rs) for how the app fits together and
[crate layout](../AGENTS.md#crate-layout) for dependency rules.

The [mini player](../crates/views/src/mini_player.rs) shares playback with the
main window. Closing the [mini player window](../crates/desktop/src/mini_player.rs)
leaves the song playing.

## Accounts and search

Sign in to Musicat in your browser. Desktop saves the sign-in in your system keychain.
Desktop connects to YouTube Music and SoundCloud as a guest. Neither receives your Musicat credentials.

You can connect a YouTube account beside your Musicat account in **Settings → Account**.
[The connection](../crates/youtube/src/linked.rs) keeps its own cookies in the instance's
accounts folder, apart from any other sign-in. They are sent to YouTube with each request made
as that account, and Musicat never uploads them to its own service or syncs them. It belongs to
the Musicat account that made it: another Musicat account on the same device never sees it, and
signing in as one removes it. Desktop only reads through it and songs keep streaming as a guest.
Signing out of Musicat keeps the connection for the next sign-in to the same account unless
**Sign out of YouTube when I sign out of Musicat** is on. A playlist of that account lists only
songs of the public catalogue, as a guest's search would find them. To find the song a video
plays as, Desktop searches YouTube for the video's title and artists as a guest. A row nothing
public plays, as a file the account uploaded or a video with no such song, is never listed,
played or kept: the page only says how many there are.

[Search](../crates/state/src/search.rs) sends your query to YouTube Music and, when
**Include SoundCloud songs** is on in **Settings → General → Library**, to SoundCloud
for songs. Public SoundCloud links still open with this setting off.

Automatic queues exclude music videos by default. If Desktop cannot identify a
recommendation locally, it may send the video ID to Musicat for classification.
It skips unconfirmed songs. **Include music videos in automatic queues** turns off
these checks. Songs you choose yourself always bypass the filter.

## Playlists and library

Musicat playlists can mix YouTube Music and SoundCloud songs. Saving the queue keeps
the current song and upcoming choices in order, skipping local files, stations and
upcoming suggestions. Musicat playlists keep the first copy of each song.
YouTube Music playlists allow repeats.
If edits conflict, Desktop refreshes the playlist so you can review it and retry.

An [import](../crates/state/src/imports.rs) reads a public link from its own service
without an account, or a CSV or M3U file on this computer. Desktop searches YouTube Music
for each song and can fall back to SoundCloud, even with **Include SoundCloud songs** off.
For a song it cannot place, it may ask the source for more details and look the song up
at Deezer and MusicBrainz. Musicat receives the playlist’s name and the songs added to it.
Progress and review choices stay in `state.sqlite`.

You can like songs, save albums and follow artists from YouTube Music. Saving a song sends Musicat
its ID and title, plus available artist credits, album, duration and artwork link.
Artist links use the IDs in the credits. Your YouTube library stays unchanged.

For a [private playlist cover](../crates/musicat/src/api/covers.rs), Desktop crops
the image to a square and removes metadata. It uploads the WebP without your account
credentials and clears temporary cover files when the session ends.

Sidebar pins stay on this computer, separate for each account. [Profile edits](../crates/views/src/screens/profile)
last until you quit. Desktop keeps metadata from the retired Musicat catalogue out
of online lyrics lookups.

## Lyrics

Desktop uses only `api.musicat.studio` for online lyrics. A different sign-in API
disables online lyrics in Desktop. Lookups use `POST /lyrics` and include
the title, artist, album, duration and YouTube video ID when available. Musicat may
share these details with lrc.red, KuGou, NetEase, LRCLIB and YouTube Music.
During the private trial, QQ Music and Kuwo may also receive them.
While you are signed in, lookups and update checks also carry your Musicat sign-in,
which lets your account run up to eight at a time. Signed out, they go as a guest.
Selection is automatic, so older source lists and rankings no longer
limit which services receive a lookup. Desktop reads embedded lyrics locally. Turn
off **Look up lyrics for local files** to keep local track metadata out of online
lyrics requests.

When Desktop has a complete saved response, it can send an opaque recording
handle and `If-None-Match` to `GET /lyrics` on the same API. A matching ETag
lets it reuse the lyrics without downloading them again. If the handle expires,
Desktop can repeat the original lookup.

While lyrics are enabled and the network is available, Desktop checks one saved
response at a time on `api.musicat.studio`. It resumes after reconnecting. The
cursor and account scope stay on the device. Each background check sends the
handle and validator with `Lyrics-Background: 1`, plus your sign-in while you are
signed in. If a check returns 404, Desktop
keeps the sheet and asks again on a later play. A foreground lookup, prefetch or
Copy Lyrics request interrupts the scan.

Downloaded songs keep a separate copy in `state.sqlite`, including the native
timing, voices, sources and credits. Clearing or evicting the disposable cache
leaves these copies available offline. A completed download can also use the
usual metadata lookup in the background to fill a missing copy or recover an
expired handle. If an older standalone download lacks song details, Desktop learns
them from playback or Copy Lyrics before it can check that download in the
background. Desktop skips local files, stations and private uploads. Removing
the last download of a song or clearing downloads removes its permanent copy.
Disabling lyrics stops lookups and hides the lyrics without removing downloads.

Desktop prepares lyrics for the next playable song. On a cold lookup the player
gives word timing up to 1.3 seconds, including time already spent looking ahead,
before showing an available fallback. An excellent automatic match can appear immediately. Once lyrics
appear, they stay in place for that play. Later results can improve the cached
lyrics for the next play.

For eligible public YouTube playback, Desktop checks a common list of corrections
at `GET /lyrics/approved` while online. Only a listed song prompts a guest
`POST /lyrics/approved` with the public song fingerprint. Desktop checks the complete
encoded audio locally. Neither request sends audio, its fingerprint, personal timing
or account information. These checks skip local files, uploads and remote playback.

A matching correction keeps the original source and credits, even if another source
offers finer timing. A correction learned after lyrics appear can take effect on a
later play. For a known correction Desktop allows up to three seconds for the audio
check. Every play needs a fresh reply. If that check fails, automatic selection
continues. A different encoding, an incomplete download or a seek that fetched a separate
range can prevent a match. Offline playback still uses the saved lyrics.

The timing control moves synchronized lyrics earlier or later in 100 ms steps,
up to ten seconds either way. A positive adjustment delays the lyrics. Desktop
saves the adjustment for that song on this device, separately from cached and
downloaded lyrics. Reset removes the adjustment. The panels and mini player
apply it to the playback clock, and clicking a line seeks to its adjusted time.
The original words, timestamps and credits stay intact.

While playing a supported public YouTube track on this device, you can report
a wrong song, incorrect words or a timing problem. Opening the form records
the current position, adjustment and displayed lyrics on this device. Only
**Send report** contacts `api.musicat.studio` for this purpose. For a saved
sheet Desktop can first request the source reply once by handle, so the service
can verify the exact candidate. The report includes the issue,
position, adjustment, timing mode and fingerprints identifying the public song,
encoded audio and exact lyrics candidate. The song fingerprint can be matched
to a known video. Desktop sends no audio, lyrics text, account or file path.
Reports are unavailable for local files, remote playback and sheets whose
origin Desktop cannot verify. A seek that needs a separate audio download
also disables reporting for that load. Retrying sends the same report.
A report never changes the lyrics automatically.

## Discord artwork

Desktop uses public cover links when available. For local files and private
artwork, two independent options are off by default.

- **Find covers online** first asks the Cover Art Archive for the MusicBrainz
  release or release group a local file's tags name. Otherwise it searches
  Deezer, iTunes and MusicBrainz by artist and album or song title. Desktop may
  fetch the image from the Cover Art Archive.
- **Upload covers** sends a resized image to your chosen host. Anyone with the
  link can view it. Enable **Use the official cover server** to send it to Musicat.
  Without that setting or a custom address, Desktop skips the upload.

If both options are on, Desktop tries the upload first.

## Playback and history sync

Desktop restores each account’s queue locally, even with sync off. It retries missing
song details when the connection returns.

**Settings → Account → Sync playback and history** is on by default. Turning it off
affects only this device and leaves existing plays in your account.

- [History](../crates/state/src/history/sync.rs) counts a play once it meets the
  [scrobbling threshold](../crates/scrobble/src/lib.rs). Songs under 30 seconds
  never count. By default, listen to half the song or four minutes, whichever comes
  first. Seeking ahead adds no listening time.
  Desktop syncs up to 5,000 recent YouTube Music plays with
  Musicat, including song details and listening times. It retries offline changes
  without uploading earlier local history.
- [Playback](../crates/state/src/playback/sync.rs) sends Musicat a random device ID,
  your chosen YouTube Music songs and your position. Desktop updates your position
  during playback and when you pause or seek. Local files, streams, suggestions,
  playlist origins and private artwork links stay out of the synced queue. When you
  resume another device’s queue, entries you cannot play may still sync until you edit it.

Before you start playback, **Continue on this device** can restore another device’s
queue and position from the last 24 hours. Playback stays paused until you press play.
[Listen together](LISTEN-TOGETHER.md) temporarily replaces your personal queue.

## Offline playback

Downloaded and fully cached YouTube Music songs play offline. Desktop encrypts the
audio separately for each Musicat account. Clearing the cache in **Settings → Storage**
keeps downloads. SoundCloud needs a connection.

Signing out removes that account’s downloads and cached audio from this computer.
The browser stays signed in. If the vault is locked, cleanup resumes when it unlocks.

### Recover a saved sign-in

**Before signing in again**, check that you opened the same profile with the same
sign-in settings. An empty account screen can mean Desktop cannot read the saved
sign-in. Signing in again can replace the default profile’s only saved credential.

1. Unlock your system keychain and disconnect from the network.
2. Restart the build and profile you used before. If you changed `MUSICAT_API_URL`
   or `MUSICAT_CLIENT_ID`, restore their previous values first.
3. Check your downloads offline. If you intended to sign out, do it here and let
   cleanup finish. Once a credential is replaced, changing settings back cannot recover it.

### Before using an older build

An older build can skip pending cleanup. A later upgrade could then remove new downloads.
After signing out, restart the current build with the keychain unlocked. If the account
returns, sign out again. Resolve any keychain or sign-out error before downgrading.

Quit Desktop and check the same profile, including hidden files.

- Beside `state.sqlite`, check `state.sqlite.download-purges` for `.audio`, `.pinned` or
  `.json` requests.
- Check `downloads` beside the database and `vault` in the cache directory for
  `.owed-clears` and `.owed-clears-v2`.

If any remain, leave them intact and reopen the current build to retry. If you cannot
read a folder, you cannot confirm cleanup.

## Settings file

Preferences live in `settings.toml` in the instance’s config folder, and runtime state such
as the window frame lives in `state.sqlite`. The file keeps only settings that differ from their
defaults, grouped into commented tables such as `[playback]` and `[lyrics]`, so a later default
reaches everyone who never changed it. A save edits the file already on disk, keeping your
comments, any default you wrote out and settings this build does not have, such as one only
another platform reads. Deleting a line restores that default. A file that does not read, or
writes a table such as `[playback]` as anything but a table, is left as it is and nothing saves
until it is fixed. Before each save, the previous valid file is copied to
`settings.backup.toml`. A link at either name is followed, but if links lead both names to the
same file, Musicat refuses to save rather than replace the only previous copy, and saves again
once one of them is a file of its own.
[`file.rs`](../crates/state/src/settings/file.rs) maps each setting to its table.

Home Manager merges `programs.musicat.settings` on activation. Both Home Manager and NixOS
apply those settings at launch. If only `settings.json` exists, Musicat migrates it first and
the declared settings take effect on the following launch. The merge keeps comments and
undeclared preferences. On Linux and macOS both writers lock the settings directory from
the disk check through replacement. Musicat retries a busy save and checks for external edits
again. The Nix helper skips a merge if the filesystem cannot lock the directory. Before it writes,
the helper runs the packaged `musicat --check-settings` on the merged file and on the file it would
back up. That hidden argument reads the file with the app's own reader before the instance, the log
or any window starts. A merge Musicat would refuse is not written, and a file it cannot read never
replaces `settings.backup.toml`. The flake's package marks that it has the check with
`share/musicat/settings-check`, and the helper never runs a package without it, since an older
Musicat would open the app instead. Such a package, including every one that keeps `settings.json`,
gets no merge, so after a rollback to one, check your opt-outs in the file it reads. A launch as
another instance through `MUSICAT_INSTANCE` leaves every settings file alone, while Home Manager
activation always merges into your own settings. It moves keys spelt the
`settings.json` way to their tables with a warning, through
[`legacy-keys.json`](../packaging/nix/legacy-keys.json), which mirrors `PLACES` in `file.rs`.
Change both together. `python3 packaging/nix/test-settings.py` checks that they match and tests the
merge.

The first launch that finds an older `settings.json` and no `settings.toml` moves the settings
over once and keeps the bytes it read as a new file, `settings.json.old`, which on Linux and
macOS only you can read. If that name is taken, Musicat adds a number. A `settings.json` that is a link, such as one into
the Nix store, is kept the same way, as a file holding what it pointed at. Once `settings.toml`
is written, Musicat removes `settings.json` only if it is still the file or link it read. If
another program replaced it in the meantime, that newer file stays as `settings.json`, or, where
putting it back would replace something newer still, under a hidden `.settings.json.` name the
log gives. If `settings.json` cannot be read or parsed, Musicat leaves it in
place, writes nothing and keeps settings from saving, even if `settings.toml` is deleted. Fix
the file and restart to try again. If `settings.toml` cannot be written, Musicat uses the
settings it read, leaves `settings.json` where it is and saves no changes, so a restart tries
the move again. Once `settings.toml` exists, Musicat
ignores `settings.json`. Older builds read only `settings.json`, so to go back to one, copy the
backup this move made back to `settings.json` first. That is `settings.json.old`, or the
numbered name the log gives when an earlier backup took it. If the move left `settings.json` in
place, it is already the file to use.

Before switching versions, close Musicat and keep copies of both profiles. If migration was
interrupted, also inspect hidden `.settings.json.*` files for newer edits. The last logged backup
may predate them. Before returning to a TOML build, reconcile changes made in the older JSON
profile with `settings.toml`. Verify privacy settings such as Discord presence, scrobbling and
SoundCloud search in the TOML file before relaunching. A newer JSON file alone cannot override it.

## Local development

Debug builds use a separate `dev` profile. To test account features locally, set
`MUSICAT_API_URL=http://127.0.0.1:3000` before launch and use a test account.
Desktop allows plain HTTP only on this computer. Unset the variable and restart
to return to the default.
