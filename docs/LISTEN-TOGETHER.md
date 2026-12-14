# Listen together

One listener starts a session and shares its six-digit code. Anyone who joins can play,
pause, seek, skip and queue songs for everyone. Each app streams from its own provider
and shares playback controls and queue changes with the other listeners.
The client lives in `crates/state/src/listening/`.

## When it shows

Only when the Musicat API reports `listen_together: true` in `GET /me`. The `musicat` crate then
registers `music::features::ListenTogether` on the session, and `Listening::available` checks for
it. If the flag is missing or false, Desktop hides the control.

## Connecting

1. `ListenTogether::ticket` asks the API for a ticket (`POST /listen-together/tickets`) with the
   signed-in profile's name and, when the provider's artwork is public, its picture. Both are
   cleaned first by `music::features::listener_name` and `shared_picture`, the rules the API and
   the server hold them to, so a profile never stops a ticket.
2. The link opens the WebSocket the API named and sends `hello` with the ticket, then `create` or
   `join`. The server knows the app only as the Musicat account the ticket names.
3. Every reconnect takes a fresh ticket; the server accepts each one once. A ticket goes only to a
   `wss://` address, or `ws://` on this computer (`ListenTicket::safe_url`), and one that comes
   back after another account signed in is dropped. A link let go of while it connects, as on
   signing out, sends neither the ticket nor `create` or `join`; one let go of after that sends a
   `leave` behind them.
4. A dropped connection takes its seat back with `resume`, naming the seat and the token its
   last `joined` carried, never with `join`. The server makes a new token every time the seat is
   taken and tells it to this app alone, and the app keeps it out of its logs. A seat the host
   removed meanwhile, one let go after its minute of grace, one taken over from another device,
   or a code that now names another session is refused as `gone`: the app gives the session up
   and brings the listener's own queue back rather than joining afresh. Joining by code is only
   ever the listener's own decision.

For a local test, set `MUSICAT_API_URL` to the test API before starting a debug
build, then sign in with a test account. By default, Desktop uses the WebSocket
address returned with the ticket.

To override that address, also set `MUSICAT_LISTEN_TOGETHER_URL` before launch.
This changes only the destination. Desktop still gets the ticket from the configured
API. Use a trusted test endpoint that shares the test API’s ticket secret. Never
put the secret in Desktop or send a production ticket to a test endpoint.

## Keeping in step

`mirror.rs` holds the room revision by revision. `publish` turns what the listener changed here
into commands named by the room's entry ids (`start`, `advance`, `set`, `enqueue`, `remove`,
`reorder`, `context`), so a pause is one small command and two listeners queueing at once both
keep their songs. Nothing more goes out until every command is answered. A `rejected` command, or
a change someone else made meanwhile, puts playback here back to the room once the answers are
in, and so does a room the commands left otherwise than this app meant. Songs the listener queued
or took out while the answers were on their way are queued or taken out again on the room as it
is then, and go out next, even when the room stops meanwhile or changes again before they do. A
song taken out here takes out only the entry it was, never a copy someone else queued since. Skipping to the next copy of the song playing moves the room to that
entry, and a `context` names the entry it was built for, so one racing another member's start is
refused as stale. With more than 100 songs queued here, the room's entries past what it takes are
never taken out, and a song the full room refuses says so. The collection after them is capped on
its own, so a full hand queue never clears it, and a song queued here past a full room is taken
out here with the same notice rather than wait unshared to play later. A song queued between
two others names the entry it follows, and more songs than one command carries go in parts that
land in order. A file or station playing here never pauses or seeks the room's song, while the
room's last song playing out here moves the room on. A skipped revision asks for the whole room
again, and a command or a read of the whole room unanswered for ten seconds drops the link, which
reconnects to the room as it stands. A `joined` or `snapshot` that leaves out the queue or the collection is not taken
over the room held here; the link reconnects instead.

A command that was on its way when the link dropped may or may not have been applied, and the
server keeps no record of it, so it is never sent again: the app takes the room from `joined` as
it stands and changes it from there. Queue edits made here after it, which never went out, are
made again on that room and sent, as are edits made while the room's song waits to load here.

Only the host says that a song played out, or while the host is away, the first member still
connected. The server refuses a second announcement of the same end as stale.

## Personal playback

- Starting a session shares what plays here. Joining one never does: playback here stops, the
  queue empties, and the room's state is adopted. An idle room stays idle until someone picks a
  song.
- While in a session the listener's own queue and place are put aside, the queue is not saved for
  the next launch, and cross-device playback sync neither reads nor writes.
- Leaving, being removed, or the session ending stops the session's songs, calls off whatever was
  under way for them, and brings the listener's own queue back whole, history and suggestions
  included, paused where it was, to the account and provider it was taken from. Local files that
  account deleted meanwhile stay out of it, and when the song that played went with its file, the
  next one waits paused at its beginning. A queue that never showed before joining, as when its
  songs could not be checked, stays saved for the account rather than saved over as empty. An Undo on a queue toast from before joining or
  leaving does nothing afterwards. After a switch to the session's provider, that
  provider's own saved queue comes back instead. Cross-device sync then starts over from the
  server.
- Signing out leaves the session, and drops a start or join on its way, without bringing the
  queue back: it waits for its own account. The sign-out that a switch to the session's provider
  begins with is not a reason to leave.
- Listening history and scrobbling carry on as the listener set them.

## Bounds

Both sides check what crosses the wire. Local files and radio addresses are never sent; song ids
that read as paths are refused on arrival; text is cut to 300 characters; covers go only when the
provider's artwork is public and arrive only as `https` addresses of printable ASCII without
credentials. Members' names and pictures are checked the same way as they are read. A command
carries at most 24 songs and fits in the server's 128 KiB frame; the link reads frames up to
1 MiB, which a whole room of the longest songs with a full session fits in. The contract names
these limits for both sides. The link's channels are bounded, and a server silent for 20 seconds
or a write taking 10 counts as a lost connection, retried eight times with growing waits. Leave,
end, kick and resync go on a lane of their own, ahead of commands backed up behind a slow write.

Leaving is best effort. A leave the app sends while letting go of the link, as on leaving, signing
out, quitting or joining another session, goes out once any write under way finishes and within
two seconds after; if it never arrives, the server frees the seat after its minute of grace. A
host who joins another session leaves this one, which passes the host role on, as quitting does.
Ending is confirmed: the host's session stays until the server answers `ended`, an end asked for
while the link is down goes out once the seat is taken back, a repeated end waits for the one
already out, and one unanswered for ten seconds reconnects and
is sent again, until the session ends, the server refuses it, or the connection is given up. An
end that goes out three times unanswered, whether its answer timed out or its link closed first,
and however often the seat is taken back meanwhile, is given up; a connection that never seats
the app spends none of those three: the app leaves, says the end was not confirmed, and the listener's own queue comes
back.

The app reads its own copy of each song, the current one first and the rest 25 at a time, for the
album and artists to link to and, where the provider's artwork is private, the cover. Only there
does the current song wait for it, at most two seconds, and then play without a cover until it
comes. A read that failed is tried again after a wait
that grows with each failure, and copies are kept only for songs the room still holds.

## Checking the protocol

`contracts/listen-together.json` holds example messages. `crates/state/src/listening/wire.rs`
tests that every server reply reads and that requests are written the way the server reads them.
Keep the examples in sync with the shared protocol when changing message formats.

## Not done yet

- The members list does not show who is away, and the queue does not show who added a song,
  although the server sends both.
- A song this provider lacks holds this member until the room moves on.
- The session's queue cannot be kept after leaving; the listener's own queue always comes back.
