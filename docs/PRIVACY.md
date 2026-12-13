# Privacy

Musicat uses your account for playlists, your library and, when enabled,
[playback and history sync](#playback-and-history-sync). It sends
searches and playback requests directly to YouTube Music as a guest. You do not need a
Google account. Lyrics lookups are on by default, even when the lyrics panel is closed.

This page describes what the desktop app sends, when it sends it and what it keeps on
your computer.

## Your Musicat account

Choose **Continue in browser** to sign in at `account.vinn.network`. The desktop app
never sees your password. The browser returns a sign-in code to a temporary listener
on this computer. The listener closes when sign-in finishes. The app requests your name, username and email and
sends an access token to the Musicat API (`musicat-api.vinn.network`) to identify your account.

The app holds your access token and account details in memory. It stores a refresh token
in the operating system’s keychain with the account and app identifiers it belongs to.
It uses that token at startup and when your session needs renewing. If sign-in is rejected,
the app removes the saved sign-in. A network failure leaves it available for another try.

- **Manage account** in **Settings → Account** opens the account website in your browser
  to change your email, password or sign-in methods.
- **Log out** asks for confirmation. Logging out works offline and leaves your browser and other devices signed in.

Logging out clears that account’s downloads, download lists, cached audio, saved pages
and artist cache from this computer. If the audio vault is locked, Musicat clears the
account’s audio when it unlocks. If Musicat can’t remove the saved sign-in from the
keychain, cleanup still runs, but the app may sign you back in next time.

## Playlists and library

| Action | What the app sends to Musicat |
| --- | --- |
| Create a playlist | The name and a new playlist ID generated on your device. |
| Add, remove or reorder songs | The playlist ID, its revision and the complete ordered track list. |
| Open a playlist | Its ID. |
| Edit a playlist’s name or description | The playlist ID, its revision and only the fields you changed (or null to clear a description). |
| Set or remove a playlist cover | The playlist ID, its revision and WebP byte size to request an upload, the cropped square WebP image to a temporary upload URL at Cloudflare without account credentials, then the upload ID to attach it. Removing sends the playlist ID and revision. |
| Delete a playlist | The playlist ID and its revision. |
| Like a song, save an album or follow an artist | The item’s YouTube Music ID and details. Removing it sends its ID. |

Track details include the service, track ID, title, artists, album, duration and cover
address when available. Saved songs and albums can include IDs for credited artists.
The app may ask YouTube Music for an item’s details before saving it.

The app reads your library when you sign in or refresh it. If library sync is unavailable,
like, save and follow controls stay hidden. Playlists still work.

Playlist editing, deletion and optional private covers appear only on playlists your Musicat
account owns when your account reports support for them. Before uploading a cover, the app
centre-crops the chosen image locally to a square WebP (200–1024 px, at most 2 MiB) and
strips embedded metadata. Private covers are downloaded from the Musicat API with your
session token; playlists without a custom cover, or whose cover cannot be fetched, fall
back to a track mosaic.

Musicat does not send your private playlists, their IDs or your Musicat credentials to
YouTube Music. Likes, saves and follows apply only to your Musicat account.

## Playback and history sync

When your Musicat account supports playback sync, **Sync playback and history** in
**Settings → Account** is on by default. Turning it off applies to this device only: the
app stops reading and sending synced history and playback state, keeps listening history
local to this computer without deleting remote data, and leaves other devices, playlists
and library sync unchanged.

| Event | What the app sends to Musicat |
| --- | --- |
| Play a YouTube Music song | A play ID generated on your device, UTC timestamp and song details (batched up to 100 plays; up to 5,000 recent plays kept). |
| Remove a play or clear synced history | The play ID to remove, or a clear request for synced history. Undo re-adds a removed play if needed. |
| Start playing, switch tracks or edit the queue while playing | A random device ID stored on this computer, revision, current song, up to 20 past and 200 chosen upcoming songs, and playback position. |
| Play continuously, seek or pause after active playback | The device ID, revision and updated playback position (about every 25 seconds while playing, and on seek or pause). |
| Sign in, reconnect or turn sync on | Requests your synced history and latest playback checkpoint. |

Song details carry the catalog track ID, title, artists (with artist IDs when available),
album, duration and public HTTPS cover address only. Failed history uploads, removals and
clears wait in a per-account local queue on this computer and retry on backoff, reconnect
or restart.

If another device saved a checkpoint within the last 24 hours while this device is idle,
Musicat offers **Continue on this device** instead of changing your queue automatically.
Accepting loads that queue and position paused without overwriting the checkpoint until
you start playing here.

The app never sends local files, internet radio stations, live streams, songs from other
services (such as SoundCloud), radio or autoplay suggestions, playlist origins, pre-sync
local plays, private or credentialed cover URLs, or your computer’s hostname to Musicat
sync. Playback controlled by another device is not reported, and none of this data is sent
to YouTube Music.

## Browsing and search

YouTube Music receives requests from your device, including its network address.
The guest session uses neither your browser cookies nor your Google account. Region and
language can affect which recommendations you see.

| When | What YouTube Music receives |
| --- | --- |
| You open Home or browse genres | A request for recommendations or the selected genre. |
| You type in the title bar | The search text after a short pause. YouTube Music receives it as a guest request for suggestions, even before you press Enter. |
| You open a song, album, artist or public playlist | The item’s ID. |
| Musicat plays, preloads or downloads a song | Its video ID to request the stream as a guest (downloads run one at a time with a short pause between them). The player can read downloaded or fully cached audio without requesting the stream. |
| You start a radio station | The starting song’s ID to find related tracks. |

The app does not send your Musicat listening history to personalise these results or
report guest tracks as played. YouTube Music is always on. Picking a service marked
**Connection unavailable** in **Settings → General → Streaming services** saves a preference
on this computer without contacting that service.

## Music video filtering

Musicat uses content types already present in YouTube Music recommendations to filter
automatic queues. It keeps up to 4,096 song or video decisions on this device, keyed by
video ID. This cache is shared across accounts on the device.

If your server supports it, **Check unknown tracks with Musicat** in Playback settings
lets you opt in to sending unresolved YouTube video IDs to Musicat. This is off by default.
Requests use your account for authentication and rate limiting. The shared classification
cache contains no account references, titles, artists, artwork or listening history.
Confirmed results can be retained across requests. The server waits 24 hours before retrying an unresolved ID. Turning on **Include music videos in automatic queues** stops these lookups.

## Updates and installation count

Musicat does not check for app updates or report installations.

## Lyrics

Musicat looks up lyrics for the current and next track, including local files, when
lyrics are enabled. Tracks from the retired Musicat library are excluded from all lookups.

These sources are enabled by default.

- lrc.red, listed as "Apple Music" in the settings, which receives title, artist, album and length
- LRCLIB, which receives title and artist
- YouTube Music, searched as a guest with title and artist, even without a YouTube account
- Spotify, searched with title and artist through the signed-in account, only when a Spotify account is signed in

Kugou and NetEase are off by default. When turned on, they receive the title and artist. Subsonic, Jellyfin and Plex servers are asked only for lyrics of their own tracks.

Lyrics can be turned off entirely, per source, or for local files alone in the settings. Offline mode stops all online lookups.

## Other streaming services

The desktop client also contains integrations inherited from Sonora. The following
requests depend on an active connection to the service. Picking a service in Settings
does not establish that connection.

- Apple Music receives a playback report for each catalogue track.
- Subsonic, Jellyfin and Plex receive playback position when playback starts and stops.
  Plex and Jellyfin also receive the computer’s hostname and a device ID. Plex uses the
  same ID across accounts on this device. Jellyfin gets a new one at each sign-in.
- To check connectivity, the app connects to the current service’s host.
- Sign-in windows for YouTube Music, Apple Music, Deezer and Plex discard their cookies
  and data on close. For YouTube playback, the app may also open a hidden YouTube page
  so Google can check the playback request.

The app sends streaming credentials only to the service they belong to. Each service
has its own privacy policy and terms.

### Protected playback

Apple Music tracks are encrypted, and playing them needs Google's Widevine module. When no browser on the device already has a copy, Musicat asks before downloading it from Google (update.googleapis.com), then shows Google's terms from the download and installs the module only once the user accepts them. Google receives the operating system and processor architecture. After Musicat installs the module, it asks Google for a newer version each time it starts.

Spotify plays through Spotify's own player program. Musicat asks before downloading it from Spotify (soloist-builds.spotifycdn.com) and afterwards downloads new versions without asking.

### Spotify Connect

When a Spotify account is signed in, Musicat shows up as a Spotify Connect device by default, so Spotify's apps can see what it plays and control it. To do this, Musicat sends Spotify a device name and a device identifier.

With the default naming, the device name contains the computer's hostname, as in "Sonora (my-laptop)". Every device signed in to the same Spotify account shows this name in its device list. The name can be changed to "Sonora" alone or to a custom name, and Spotify Connect can be turned off, in the settings.

The device identifier is created once and kept on the device, so Spotify sees the same identifier every time Musicat starts. Starting, joining or managing a Jam sends this identifier to Spotify too.

When Spotify's player is paired with an account, it announces itself on the local network.

### Google Cast

Musicat’s guest session does not start Google Cast. A separate YouTube Music connection
can look for Cast devices on your network and ask whether they support YouTube. Casting
sends a random device ID to YouTube and the receiving device. The app stores the ID
locally. Cast shares the Spotify Connect setting, which defaults to on.

## Sessions

Sessions are unavailable in release builds. A debug build can connect to the address
set in `SONORA_SESSION_SERVER` when you start or join a session.

While in a session, the app sends the server and every other member:

- the display name of the signed-in account, and its profile picture link when the service's pictures are public
- which services the user is signed in to
- the playing track and up to 100 upcoming tracks, with their title, artists, album, length and ISRC, and their cover link when the service's covers are public
- whether playback is paused and where it is in the track

Local files are never shared with a session. Covers from Subsonic, Jellyfin and Plex are
never sent, since their links lead to the listener's own server.

## Shared links

Opening a spotify.link or Deezer short link (link.deezer.com, deezer.page.link or dzr.page.link), or a YouTube channel link written with an @ handle, makes Musicat fetch that link from its host to find out where it points. The host receives the request like it would from a web browser.

## SponsorBlock

SponsorBlock is off by default. When it is on, Musicat asks SponsorBlock (sponsor.ajay.app) which parts of a YouTube video to skip. The request carries only the first four characters of a hash of the video's ID, and SponsorBlock answers with every video it knows whose hash starts the same way. SponsorBlock can only narrow the video down to those, and it can tell which one it was when no other video shares the prefix.

## Discord rich presence

Discord rich presence is off by default. When it is turned on and Discord is running on the same
computer, the app sends Discord the title, artist and album of the playing track, a cover when one
can be shared, and when it started. Discord shows this on the user's profile. The status can carry
a button to the track on its service, which is left out when the service has no web link for it, as
for Musicat. The settings can hide the track details, so the status only says that music is
playing. The status currently connects through Sonora's Discord application, so Discord shows that
application's name and icon.

Discord can only show a cover it can download. When the track's own cover cannot be shared, as for
local files and Subsonic, Jellyfin or Plex tracks, nothing more is sent by default. Two
choices in the Discord settings change that:

- "Find covers online" searches public catalogs for a cover by the track's artist and album, or its title when it has no album: Deezer first, then iTunes, then MusicBrainz and the Cover Art Archive. Those services receive the title, artist and album.
- "Upload covers" uploads a copy of the cover, at most 512 pixels wide, to a cover server the listener sets. Sonora's cover server at covers.sonorahq.org is used only if the listener turns it on. The server keeps the picture for three hours and serves it to anyone with its link; the app uploads it again every two and a half hours while the status stays up.

## Scrobbling

Scrobbling is off until an account is linked in the settings. Musicat can scrobble to Last.fm, Libre.fm, ListenBrainz, a self-hosted Maloja server and teal.fm. A linked service receives the artist, title, album and length of each track played long enough to count, and when it was played. Last.fm, Libre.fm, ListenBrainz and teal.fm are also told which track is playing right now.

teal.fm has no server of its own to send listens to. Musicat signs in to the user's ATProto account, usually on Bluesky, with an app password and writes each listen and the current track as records in that account's repository. Those records are public, like posts, and teal.fm and any other ATProto app can read them. To find the account's server, Musicat looks the handle up on the handle's own domain, then on Bluesky's public API, and reads the account's identity document from the PLC directory or the domain of a `did:web` identity. To link each listen to a recording, Musicat also looks the track up on MusicBrainz by its ISRC, or by its title and artist.

The keys, tokens and app passwords that link these accounts are stored in Musicat's accounts folder next to the streaming sign-ins, in files on Linux and macOS only the user can read.

## About page

The About section of the settings loads contributors' profile pictures from GitHub when it is opened.

## Local data

Musicat stores settings, playback state, search history, service credentials and local
library information on this device.

- **Queue.** Signing out sets your queue aside on this computer. Signing back in restores
  it for your account and skips songs you can no longer play. Other accounts have their
  own queues.
- **Profile.** Your profile uses your library, local listening history and current song.
  Edits to your name, handle, bio, picture and card layout stay on this device until you
  quit. The friends demo uses sample data and sends nothing.

### Audio

By default, Musicat caches up to 2 GB of played tracks. You can also download songs,
albums and playlists. Downloads and fully cached tracks play offline.

In **Settings → Playback → Storage**, you can change the cache limit or turn off
**Keep played tracks** to clear cached audio. **Clear** removes cached audio and saved
pages but keeps downloads. **Remove all** deletes downloads. On a Musicat account, the
space shown and these controls apply only to that account on this computer.

Musicat encrypts cached audio and downloads with a key kept in the system keychain.
If no keychain is available, it uses a file readable only by your user account.
Download lists are stored separately in the local database under your account ID.
Downloads from Subsonic, Jellyfin and Plex are ordinary audio files. Spotify keeps up
to 1 GB separately and uses its own encryption.

If download list cleanup is interrupted, Musicat keeps the pending request beside its
local database and retries it on startup. Older downloads without a verified account
stay in their original folder. Signing in does not claim them, and clearing a Musicat
account leaves them there.

Audio from the retired Musicat library no longer plays. This build does not contact
that library.

### Home and playlists

The app can save a text copy of Home and playlists you open in full. It shows this copy
while refreshing the page or when offline. Each copy belongs to one account and service.
The app checks it against the account when sign-in finishes.

Musicat keeps up to eight Home feeds for 14 days and up to 100 playlists for 30 days
after you last open them. Each group has a 32 MB limit. Pages larger than 4 MB are
skipped. Copies contain no pictures or audio. Editing, deleting or leaving a playlist
removes its copy. Clearing the [audio cache](#audio) removes saved pages for the
current Musicat account. On other services, it clears saved pages across providers.

Private playlist covers are cached only for the active session in a private temporary
folder under the app’s cache directory (or the system temporary folder if unavailable),
keyed by playlist ID and revision. Signing out, switching sessions or quitting deletes
those files and blocks late writes. Sidebar pins for Musicat accounts are stored per
account on this computer so one account’s pins and covers never appear under another.

## Logs

Diagnostic logs stay on this computer unless you share them. The sign-in log records
whether sign-in succeeded, failed or was cancelled and why, without naming the account.

## Changes and contact

Changes to this policy appear in the [Musicat Desktop repository](https://github.com/vineyard-hq/musicat-desktop).
You can [open an issue](https://github.com/vineyard-hq/musicat-desktop/issues) with questions.
