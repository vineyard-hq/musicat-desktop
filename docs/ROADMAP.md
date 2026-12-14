# Musicat desktop roadmap

The goal is a desktop player you can use every day. See the [changelog](../CHANGELOG.md)
for individual changes and the [desktop architecture](ARCHITECTURE.md) for how the client works.

## Release priorities

1. **Check the app in a test profile.** Record what you tried, the build and the result.
   Flag anything you could not verify for the owner to review.
2. **Review [open pull requests](https://github.com/vineyard-hq/musicat-desktop/pulls).**
   Resolve correctness and security issues, check that `ci passed` is green on the latest
   commit and include screenshots for visible changes. Merge in dependency order with
   the owner’s approval.
3. **Check an installed build.** Run through the checks below in the installed app.
   Record any gaps the owner accepts before release.

## What to check

| Action | Expected result |
| --- | --- |
| Sign in through the browser and restart Musicat | The app reopens your account without another prompt. |
| Type an artist’s name in the Search tab, press Enter and filter by song | The field shows up to seven suggestions. A song from the results plays without a Google sign-in. Back to Browse returns to the genre directory. |
| Download a playlist, then edit it and wait for the new songs to download | In Offline mode, the playlist reflects the edits and the downloaded songs play. Clearing the playback cache leaves downloads playable. |
| With sync enabled, play a song on one device and sign in on another | The second device offers **Continue on this device**. Accepting loads the queue and position paused. The play appears in history. |
| Save the queue as a playlist and open it on a second device | The current song and upcoming songs appear in order, without duplicates or suggestions. |
| Like a song, save an album and follow an artist | The same account shows all three after a refresh on another device. Artist links open the credited artist when an ID is available. |
| Sign out and switch accounts | Musicat asks before clearing downloads and cached data. The second account sees its own library, pins and queue. Signing back in on the original computer restores the first account’s queue. |

## Earlier builds

In December 2026 the desktop client supported artist profiles, shared uploads and
offline downloads for the old Musicat catalogue. That catalogue has since been retired.
The earlier tests left gaps in signed-in artist pages, cache cleanup, changes to
downloaded playlists and installed builds.
