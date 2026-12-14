# Listen together

Listening along with other Musicat accounts. One listener starts a session and shares its
six-digit code; anyone who joins plays, pauses, seeks, skips and queues for everyone. Each app
streams from its own provider, and the listen together server
([musicat-sessions](https://github.com/vineyard-hq/musicat-sessions)) keeps the rooms in step.
The client lives in `crates/state/src/listening/`.

## When it shows

Only when the Musicat API reports `listen_together: true` in `GET /me`. The `musicat` crate then
registers `music::features::ListenTogether` on the session, and `Listening::available` checks for
it. An API without a listen together server, or an older one, never shows the control.

## Connecting

1. `ListenTogether::ticket` asks the API for a ticket (`POST /listen-together/tickets`) with the
   signed-in profile's name and, when the provider's artwork is public, its picture.
2. The link opens the WebSocket the API named and sends `hello` with the ticket, then `create` or
   `join`. The server knows the app only as the Musicat account the ticket names.
3. Every reconnect takes a fresh ticket; the server accepts each one once.

In a debug build, `MUSICAT_LISTEN_TOGETHER_URL` points the link at another server, such as one run
locally. The ticket still comes from the API, so that server needs the API's secret.

## Keeping in step

`mirror.rs` holds the room revision by revision. `publish` turns what the listener changed here
into commands named by the room's entry ids (`start`, `advance`, `set`, `enqueue`, `remove`,
`reorder`, `context`), so a pause is one small command and two listeners queueing at once both
keep their songs. Nothing more goes out until every command is answered. A `rejected` command, or
a change someone else made meanwhile, puts playback here back to the room once the answers are
in. A skipped revision asks for the whole room again, and a command unanswered for ten seconds
drops the link, which reconnects to the room as it stands.

Only the host says that a song played out, or while the host is away, the first member still
connected. The server refuses a second announcement of the same end as stale.

## Personal playback

- Starting a session shares what plays here. Joining one never does: playback here stops, the
  queue empties, and the room's state is adopted. An idle room stays idle until someone picks a
  song.
- While in a session the listener's own queue and place are put aside, the queue is not saved for
  the next launch, and cross-device playback sync neither reads nor writes.
- Leaving, being removed, or the session ending stops the session's songs and brings the listener's
  own queue back, paused where it was. Cross-device sync then starts over from the server.
- Listening history and scrobbling carry on as the listener set them.

## Bounds

Both sides check what crosses the wire. Local files and radio addresses are never sent; song ids
that read as paths are refused on arrival; text is cut to 300 characters; covers go only when the
provider's artwork is public and arrive only as plain `https` addresses without credentials. The
link's channels are bounded, frames are capped at 512 KiB, and a server silent for 20 seconds or a
write taking 10 counts as a lost connection, retried eight times with growing waits.

## Checking against the server

`contracts/listen-together.json` holds example messages. `crates/state/src/listening/wire.rs`
tests that every server reply reads and that requests are written the way the server reads them.
musicat-sessions tests the same file from its side; the two copies must stay identical.

## Not done yet

- The members list does not show who is away, and the queue does not show who added a song,
  although the server sends both.
- A song this provider lacks holds this member until the room moves on.
- The session's queue cannot be kept after leaving; the listener's own queue always comes back.
