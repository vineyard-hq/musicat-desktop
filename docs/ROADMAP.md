# Musicat desktop roadmap

The goal is a desktop player you can use every day. See the [changelog](../CHANGELOG.md)
for individual changes and the [desktop architecture](ARCHITECTURE.md) for how the client works.

Run these checks in a test profile and again in an installed build. Record the build,
results and any gaps.

## What to check

| Action | Expected result |
| --- | --- |
| Sign in through the browser and restart Musicat | The app reopens your account without another prompt. |
| Type an artist’s name in the Search tab, press Enter and filter by song | The field shows up to seven suggestions. A song from the results plays without a Google sign-in. Back to Browse returns to the genre directory. |
| Import a public SoundCloud set | The playlist keeps playable songs in order and streams them online. |
| Download a YouTube Music playlist, then edit it and wait for the new songs to download | In Offline mode, the playlist reflects the edits and the downloaded songs play. Clearing the playback cache leaves downloads playable. |
| With sync enabled, choose a YouTube Music song at least 30 seconds long. Listen until it appears in history, then sign in on another device | The second device offers **Continue on this device**. Accepting loads the queue and position paused. The play appears in history. |
| Save the queue as a playlist and open it on a second device | The current song and upcoming songs appear in order, without duplicates or suggestions. |
| Like a song, save an album and follow an artist | The same account shows all three after a refresh on another device. Artist links open the credited artist when an ID is available. |
| When Listen together is available, join from a second device using the same provider and then leave | Both devices follow the shared queue. Leaving restores the second device’s own queue. |
| Sign out and switch accounts | Musicat asks before clearing downloads and cached data. The second account sees its own library, pins and queue. Signing back in on the original computer restores the first account’s queue. |

## Earlier builds

In December 2026 the desktop client supported artist profiles, shared uploads and
offline downloads for the old Musicat catalogue. That catalogue has since been retired.
The earlier tests left gaps in signed-in artist pages, cache cleanup, changes to
downloaded playlists and installed builds.
