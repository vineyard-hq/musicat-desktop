# Privacy Policy

This app is the native Musicat client, built on Sonora. It signs in to a Musicat account through
the system browser and keeps that account's playlists and library with the Musicat API. It talks to other
services only as this page lists.

Musicat does not send a listener's playlists, listening history or sign-in to any outside service
without the listener choosing it. On its own the app reaches Musicat's sign-in service and the
Musicat API, YouTube Music as a guest, without any Google account, to fill Home, Browse, search,
song, album, artist and playlist pages and playback (see [Browsing and search](#browsing-and-search)),
and the lyrics sources of tracks from other services and local files. Everything else on this page happens only after the listener does
something that needs it.

## The Musicat account

Musicat signs in only through the browser, to account.vinn.network, and asks the Musicat API at
musicat-api.vinn.network who signed in. A run can point at another application or API with the
`MUSICAT_CLIENT_ID` and `MUSICAT_API_URL` environment variables, which are read while the app runs
and never built in. An API address other than https is refused unless it is on this computer.

Continue in browser on the sign-in screen opens the system browser at Musicat's sign-in service,
account.vinn.network, where the listener signs in. The app never sees the password. The browser
comes back to a temporary listener on this computer alone (127.0.0.1), which closes as soon as the
sign-in ends. The app asks the sign-in service for the account's name, username and email, and for
a refresh token so the sign-in lasts beyond the run. It then gives the access token to the Musicat
API, which answers with the Musicat account it belongs to.

The access token and the account's name, username, email and Musicat account id are held in memory
for the run. The refresh token is kept in the operating system's keychain, in an entry of this
Musicat install alone, with the sign-in service, the client and the Musicat API it was issued for,
the Musicat account id and the account's subject at the sign-in service. When Musicat starts, and
whenever an access token is about to run out, it trades the refresh token with the sign-in service
for a new one, and keeps the refresh token the service hands back. If the sign-in service or the
Musicat API turns the sign-in away, the kept sign-in is removed and the listener signs in again.
If either cannot be reached, it stays for a later try.

The Musicat API keeps the sign-in service and the account's subject there, the account's
playlists and the account's library (below), and nothing else. A playlist's name and an id the app makes up are sent when it is made.
Adding, removing or reordering songs rewrites the playlist, and the app sends its whole list of
songs. For each song it sends the service, its id there, the title, artists, album, length and
cover address. Only YouTube Music and SoundCloud songs can be kept in a playlist, and only the
YouTube Music ones play. The playlists come back from the Musicat API when the listener opens them.
Playing a YouTube Music song from one asks YouTube Music for its stream as a guest, as under
[Browsing and search](#browsing-and-search). A Musicat playlist is private to the account: the
playlist itself, its id and the account's token are never sent to YouTube Music.

The library holds the account's liked songs, saved albums and followed artists, kept on the
self-hosted Musicat API and scoped to the account, so another account never sees them. Liking a
song, saving an album or following an artist sends the Musicat API its source (`youtube_music`),
its id there and the title, artists, album, length and cover address the listener saw, with
YouTube's own id for each credited artist when the song or album carried one, and
unliking, unsaving or unfollowing removes it again. The app reads the library back from the API
when it starts or the listener refreshes it, a page at a time, newest first. Before it saves
one, the app may ask YouTube Music as a guest for that item's details, as under
[Browsing and search](#browsing-and-search). Saving a song can use the track data the app is
already showing instead. An album or artist lookup sends YouTube Music that item's id and may
fetch the metadata of related tracks too. These guest requests never carry the account or its
library, and nothing is written to a Google account: no like, save or follow reaches YouTube or
YouTube Music. The app offers the library only when `GET /me` from the
API reports `library_sync`. Against an older Musicat API without it, playlists work as before and
the like, save and follow buttons are hidden, so nothing is sent or kept.

Signing out removes the kept sign-in from this computer's keychain and ends the account for the
rest of the run. It sends nothing to the sign-in service or the Musicat API, so it does not revoke
tokens or end the sign-in service's own session in the browser, which the browser keeps as it does
for any website. The app's local log notes that a browser sign-in started, succeeded, was kept, was
cancelled or failed and why, without naming who signed in.

Manage account under Settings → Account opens https://account.vinn.network/if/user/#/settings in
the browser, where the email, password and sign-in methods are changed. The app sends nothing of
its own there.

## The legacy Musicat server

Earlier builds signed in with an email and password, or an invite code, to a Musicat server run on
Supabase, and played, uploaded and looked up the songs of its shared library there. This build no
longer signs in to that server, sends it nothing and offers none of those features.

## Browsing and search

The Musicat account has no catalogue of its own. What Musicat shows beyond the account's playlists
comes from YouTube Music, which is always on as a source and cannot be turned off; an earlier build's
saved choice to leave it out is ignored.

Musicat reaches YouTube Music as a guest, with no Google account, no cookies from the listener's
browser and nothing from the Musicat account. Home loads on its own when the listener opens it, with
no search. Browse genres, a full search (Enter on the search screen, or handed over from the quick
search), and the song, album, artist and public playlist pages each ask YouTube Music for what they
show, sending the search text or the id of the page opened. A full search returns songs, albums,
artists and playlists together in the one set of results. The suggestions shown while typing, on the
search screen or in the quick search, do not ask YouTube Music.

Because there is no Google account, Home and the other recommendations are what YouTube Music offers a
guest. They are not drawn from a Google account's history, likes or subscriptions, and Musicat does
not send its own listening history or playlists to shape them. YouTube Music still receives the
request as any guest client does, including the computer's network address, and what it returns
can vary with the region and language of the request.

Playing or queueing one of these songs asks YouTube Music, again as a guest, for that one song's
stream, just before it plays or is fetched ahead. Starting a radio from a song sends YouTube Music
that song's id to ask for the songs that follow it. Such a song is not reported as played to
YouTube. Only when the listener puts one in a Musicat playlist does the Musicat API receive it, as
under [The Musicat account](#the-musicat-account), with YouTube's own id for each credited artist when
the song carried one. It is kept on that playlist's entry for the signed-in account.

## Updates and the installation count

This build does not look for updates and does not report its installation. Sonora's updater and
installation counter are switched off in Musicat, because both are Sonora's services.

## Lyrics

A track of the legacy Musicat server's library is never looked up in any lyrics source, and since
that server is no longer asked, such a track shows no lyrics.

For tracks from other services and local files, lyrics are on by default. While they are on, Musicat looks up lyrics for every track that plays and for the next one in the queue, whether or not the lyrics are on screen. Each enabled source receives the track's title and artist, and some also receive its album and length. Tracks from local files are looked up too.

The sources on by default are:

- lrc.red, listed as "Apple Music" in the settings, which receives title, artist, album and length
- LRCLIB, which receives title and artist
- YouTube Music, searched as a guest with title and artist, even without a YouTube account
- Spotify, searched with title and artist through the signed-in account, only when a Spotify account is signed in

Kugou and NetEase are off by default. When turned on, they receive the title and artist. Subsonic, Jellyfin and Plex servers are asked only for lyrics of their own tracks.

Lyrics can be turned off entirely, per source, or for local files alone in the settings. Offline mode stops all online lookups.

## Streaming and third-party services

When you use Spotify, Apple Music, YouTube Music, Deezer, Tidal, Subsonic, Jellyfin, Plex or another online integration, Musicat communicates with that service as needed to provide what you asked for. Data handled by those services is subject to their own privacy policies and terms.

Some services are told what you play. Apple Music receives a report for every catalog track played. Subsonic, Jellyfin and Plex servers receive now-playing and stop reports with the playback position. To check that the network is up, Musicat opens a connection to the current service's host.

Plex and Jellyfin receive the computer's hostname as the device name with their requests, along with a random identifier Musicat keeps on the device. Plex sees the same identifier for every Plex account on the device, and Jellyfin gets a new one at each sign-in.

Signing in to YouTube Music, Apple Music, Deezer or Plex opens the service's own sign-in page in a separate window that keeps no cookies or data after it closes. To play YouTube tracks, Musicat may load a YouTube page in a hidden window of the same kind, where Google's own scripts check that playback comes from a real client.

## Protected playback

Apple Music tracks are encrypted, and playing them needs Google's Widevine module. When no browser on the device already has a copy, Musicat asks before downloading it from Google (update.googleapis.com), then shows Google's terms from the download and installs the module only once the user accepts them. Google receives the operating system and processor architecture. After Musicat installs the module, it asks Google for a newer version each time it starts.

Spotify plays through Spotify's own player program. Musicat asks before downloading it from Spotify (soloist-builds.spotifycdn.com) and afterwards downloads new versions without asking.

## Spotify Connect

When a Spotify account is signed in, Musicat shows up as a Spotify Connect device by default, so Spotify's apps can see what it plays and control it. To do this, Musicat sends Spotify a device name and a device identifier.

With the default naming, the device name contains the computer's hostname, as in "Sonora (my-laptop)". Every device signed in to the same Spotify account shows this name in its device list. The name can be changed to "Sonora" alone or to a custom name, and Spotify Connect can be turned off, in the settings.

The device identifier is created once and kept on the device, so Spotify sees the same identifier every time Musicat starts. Starting, joining or managing a Jam sends this identifier to Spotify too.

When Spotify's player is paired with an account, it announces itself on the local network.

## Google Cast

While YouTube Music is the current service, Musicat looks for Google Cast devices on the local network and asks each one it finds whether it can play YouTube. Casting to a device gives that device and YouTube a random identifier that Musicat keeps on the device. This is controlled by the same setting as Spotify Connect and is on by default.

## Sessions

Sessions let people listen together through a Sessions server. Musicat has no Sessions server of
its own yet and the settings offer no choice of one, so Sessions are unavailable in released
builds, which also ignore the `SONORA_SESSION_SERVER` environment variable. Only a development
build reads that variable and sends sessions to the server it names. A server chosen in the settings of an older build, Sonora's official one at
sessions.sonorahq.org or the listener's own, is no longer used. Nothing is sent until the listener
starts or joins a session.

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

## Authentication credentials

Authentication credentials used by Musicat are stored locally on the user's device.

Musicat does not transmit Spotify, Apple Music, YouTube Music, Deezer, Tidal, or other provider credentials to Musicat-operated servers.

Credentials are sent only to the relevant third-party service when required for authentication or API requests.

## Local data

Musicat stores application data locally on the user's device, including settings, playback state, provider credentials, local-library information, and other application state required for the application to function correctly.

By default, Musicat keeps the tracks you play on disk, so playing them again downloads nothing. This cache takes up to 2 GB, which can be changed in the settings, and Spotify keeps up to 1 GB more of its own files. Tracks you download are kept until you remove them. Played and downloaded tracks are encrypted with a key held in the operating system's keychain, or in a key file only the user can read when no keychain is available. Downloads from Subsonic, Jellyfin and Plex servers are the exception and are kept as ordinary audio files. Spotify's files stay encrypted under Spotify's own key. Turning off "Keep played tracks" deletes the played tracks and leaves downloads alone.

Earlier builds also kept and downloaded songs of the legacy Musicat server's library under the account that played them. This build no longer plays them or asks that server about them.

Musicat also keeps your Home page and the playlists you open whole, as text, so a revisit or a restart shows them at once while they are asked for again. Home, its Quick picks included, and the playlists you opened show from this copy while your account signs back in or is offline, and the copy is checked against the account once it has signed in. They are filed under the signed-in account and the service, and another account never reads them. Home is kept for 14 days, and up to 100 playlists for 30 days after you last opened them, together at most 32 MB of each. Editing, deleting or leaving a playlist drops its copy. Signing out drops that account's copies, and Clear in Settings → Playback drops them all. No pictures or audio are kept this way.

## Logs

Musicat may write diagnostic logs locally on the user's device.

These logs are not uploaded to Musicat-operated servers.

Users may choose to share logs manually when reporting bugs or requesting support.

## Changes to this policy

Material changes to this policy are published in the Musicat Native repository.

## Contact

Questions about this app can be raised
in the Musicat Native repository: https://github.com/vincentt-cmd/musicat-native
