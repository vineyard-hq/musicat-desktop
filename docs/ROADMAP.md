# Musicat desktop roadmap

The goal is a desktop player you can use every day. Check these flows in a test
profile and an installed build. Record the build and any failures.

## What to check

- **Sign-in.** Sign in through the browser. Restart and check that your account reopens.
- **Search.** Search for an artist, filter by song and play a result without a Google account.
- **Mini player.** Play a song with timed lyrics and press Alt+Shift+O outside a text
  field. Seek in the main window and check that the lyrics follow. Close the mini
  player and confirm playback continues.
- **Playlists.** Import a public SoundCloud set and check the song order. Save a queue
  with a repeated song. Check that a Musicat playlist keeps one copy and a YouTube
  Music playlist keeps both. Neither should include upcoming suggestions.
- **Library.** Like a song, save an album and follow an artist. Check all three on another device.
- **Offline playback.** Download a playlist, edit it and let downloads finish. Clear the
  playback cache and play the updated playlist offline.
- **Sync.** Play a YouTube Music song at least 30 seconds long until it appears in history.
  Sign in on another device. Check history and use **Continue on this device**.
  The queue should open paused at the saved position.
- **[Listen together](LISTEN-TOGETHER.md).** Join from a second device, then leave.
  Check that its own queue returns.
- **Account switching.** Confirm the sign-out warning. Switch accounts and check that
  each has its own library, pins and queue.

## Earlier builds

In December 2026 the desktop client supported artist profiles, shared uploads and
offline downloads for the old Musicat catalogue. That catalogue has since been retired.
The earlier tests left gaps in signed-in artist pages, cache cleanup, changes to
downloaded playlists and installed builds.
