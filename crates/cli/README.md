# cli

Musicat's command line: control a running Musicat from a terminal or a script. 
It is the same `musicat` binary the app starts from, so there is nothing else to install.

```sh
musicat toggle
musicat current | jq .track.title
musicat search crescent shaped depression | fzf | awk '{print $NF}' | xargs musicat play-next
```

## Commands

| Command | What it does |
|---|---|
| `musicat` | Start Musicat, or bring the running one to the front |
| `musicat <file\|link>...` | Play files, or open a provider's link, as a file manager's "Open With" does |
| `musicat play` / `pause` / `toggle` | Resume, pause, or switch between the two |
| `musicat play <file\|link>...` | Play now; the rest of the queue carries on after |
| `musicat play -s <query> [-t TYPE]` | Find the best hit of a search and play it now |
| `musicat next` / `prev` | Skip to the next track, or go back to the previous one |
| `musicat seek <0-100\|TIME\|±STEP>` | Jump to a percent of the current track, a time such as `1:30`, or a step such as `+10` |
| `musicat current` | Print what plays now as JSON, or `null` when nothing is loaded |
| `musicat queue` | Print the queue: what played, what plays and what follows, without changing it |
| `musicat queue remove <uid>` | Remove the upcoming queue row with that id |
| `musicat queue move <uid> <gap>` | Move an upcoming row to a gap, counting from 0 |
| `musicat queue clear` | Drop everything queued after the current track |
| `musicat lyrics` | Print the lyrics of the current track, without looking any up |
| `musicat like [on\|off\|toggle]` | Print or change whether the current track is a favorite |
| `musicat playlist list` | List your playlists |
| `musicat playlist create <name> [--tracks ID...] [--local]` | Create a playlist, optionally with tracks |
| `musicat playlist rename <id> <name>` | Rename a playlist |
| `musicat playlist public <id> on\|off` | Change a playlist's visibility |
| `musicat playlist add <id> <track>...` | Add tracks to a playlist |
| `musicat playlist remove <id> <track>...` | Remove tracks from a playlist |
| `musicat playlist delete <id>` | Delete a playlist |
| `musicat watch [--position]` | Print what plays again on every change, one line of JSON each, until stopped |
| `musicat volume [N\|+N\|-N]` | Print the volume, set it from 0 to 100, or step it |
| `musicat mute [on\|off\|toggle]` | Print or change whether playback is muted |
| `musicat shuffle [on\|off\|toggle]` | Print shuffle, or switch it |
| `musicat repeat [off\|all\|one]` | Print repeat, or set it |
| `musicat add <file\|link>...` | Queue after the tracks queued by hand |
| `musicat add --at N <file\|link>...` | Queue at position `N`: 1 plays next, 2 leaves one track ahead |
| `musicat play-next <file\|link>...` | Queue right after the current track |
| `musicat add -s <query> [-t TYPE]` | Queue the best hit of a search, the one `search` lists first |
| `musicat play -s <query> --local` | Search the local library instead of the current provider; `add` and `play-next` take `--local` too |
| `musicat search <query> [-t TYPE] [-n N]` | Search the current provider |
| `musicat providers` | List the providers and which one is current |
| `musicat provider [slug]` | Print the current provider, or switch to one that has an account |
| `musicat completions <shell>` | Print a completion script for bash, zsh, fish, elvish or PowerShell |
| `musicat -v` | Print the version |

`TYPE` is `song`, `album`, `artist` or `playlist`; `-s` takes a song unless told otherwise. `musicat <command> --help` describes each one.

`--local` (`-l`) finds the best match in the local library with the same ranking the search page uses, and asks no provider. An album, artist or playlist queues all of its local songs. With no match, the command prints `nothing found for '<query>'`, exits with 1 and leaves playback as it is.

`like` prints `on` or `off`; `--json` prints the state as a boolean. `on` and `off` are
idempotent, and `toggle` flips the current track's favorite state. The same state appears in
`musicat current` as `liked`.

`mute` prints `on` or `off`; `--json` prints a boolean. Muting remembers the current volume for
unmute, and a volume change while muted clears that remembered level.

While YouTube Cast is active, playback commands control the Cast device. A selection that
includes SoundCloud tracks or local files is rejected before any item is queued or skipped.

### Playlists

`musicat playlist list --json` prints each playlist's `id`, which the other actions take. Track
arguments are provider track ids, the `id` field of `musicat search --json`. An action answers once
Musicat accepts the change; the app posts a toast when the provider finishes it, as it does for
edits made in the UI. Use `--local` on `create` to make the playlist in the local library.

### Queueing

`play`, `add` and `play-next` take files and links together, and play or queue them in the order
given. `play` puts them right after the current track and skips to them, as `play-next` and then
`next` would, so the queue carries on once they end:

- A relative path is taken from the folder the command runs in. A file that does not exist is
  refused before anything is sent.
- The Musicat account accepts YouTube Music links and public SoundCloud links for tracks,
  albums, playlists, artists and likes. SoundCloud uses guest access automatically.
- Everything is fetched before anything is queued. When one item fails, nothing is queued and the
  command says which item it was.
- `add --at N` puts the items at a 1-based position in the upcoming queue: `1` is the same as
  `play-next`, `2` leaves one upcoming track ahead, and a position past the end appends. Suggested
  tracks do not count, so a position never lands among them. It works with `-s` too, as in
  `musicat add -s "one more time" --at 2`.

`musicat queue --json` gives every row a `uid`, the id `queue remove` and `queue move` take. Keep
the `uid` instead of a row number: positions change as tracks play. A gap counts from the current
track, so `0` puts the row next and a gap past the end appends. While another device has playback
its queue is the one on show, with no `uid`, and queue edits are refused.

### Seeking

`seek` takes a bare number as a percent, as it always has, a time as `1:30` or `1:02:03`, and a
step from where the track plays as `+10`, `-10` or `-1:30`, in seconds. A step stays inside the
track, so `-10` near the start goes back to it. Bound to keys, as in Hyprland:

```
bind = SUPER, right, exec, musicat seek +10
bind = SUPER, left, exec, musicat seek -10
```

### Searching

The words of a query need no quotes, `musicat search one more time` works as it is. Quote them
when they hold characters the shell reads first, such as `'`, `?`, `&` or `!`:

```sh
musicat play -s "What's Up?"
```

`search` ranks the provider's answers against your library the way the search page does. When a public
link is available, the row ends with it. Use `add --search` or `play-next --search` to queue
the best match even when its link is missing.

```
type    title          by         length  link
song    One More Time  Daft Punk  5:20    https://music.youtube.com/watch?v=…
album   Discovery      Daft Punk          https://music.youtube.com/browse/…
```

Hits without a link or playable id to act on, such as an artist no provider id names, are left out.
With `--json`, every hit also carries its provider `id`, which the `playlist` commands take; `link`
is empty when no public link is cached.

### Output

Text is for reading: a bare word for a single value, a table with a header for a list. `current`
is JSON either way.

`--json` prints any answer as one line of JSON for a script, without an envelope:

```sh
musicat volume --json          # 80
musicat providers --json       # [{"slug":"musicat-account","stored":true,"current":true},…]
musicat search daft punk --json | jq -er '.[0].link | select(length > 0)'
```

`current` answers:

```json
{
  "state": "playing",
  "track": {
    "id": "…",
    "title": "One More Time",
    "artists": ["Daft Punk"],
    "album": "Discovery",
    "cover": "https://…",
    "duration": 320
  },
  "position": 75,
  "volume": 80,
  "shuffle": false,
  "repeat": "off",
  "provider": "musicat-account",
  "liked": true,
  "origin": { "kind": "album", "id": "…", "name": "Discovery" },
  "audio": {
    "codec": "opus",
    "sample_rate": 48000,
    "bit_depth": null,
    "bitrate": 160,
    "output_device": "Speakers"
  }
}
```

`queue` answers a read-only snapshot in play order, without mutating playback or fetching
anything from a provider. Each track carries `id`, `title`, `artists`, `album`, `cover` and
`duration`, and a `kind`: `context` for the collection being played, `queued` for a track added
by hand, or `suggested` for a recommendation, when that is known. While another device is
steered over YouTube Cast, only the tracks whose metadata Musicat has already read are
listed. At most 100 previous and 100 upcoming tracks are listed (`wire::QUEUE_LIMIT`), most
recent previous and next upcoming first in play order, with `truncated` set when either was cut:

```sh
musicat queue
musicat queue --json | jq '.upcoming[].track.title'
```

```json
{"previous":[],"current":{"track":{"id":"…","title":"One More Time","artists":["Daft Punk"],"album":"Discovery","cover":"https://…","duration":320},"kind":"context","uid":"musicat-4514d84b51f6a941"},"upcoming":[],"truncated":false}
```

An empty queue prints `Queue is empty.` as text, and the same shape with empty lists and a
`null` current as JSON.

`state` is `playing`, `paused`, `loading` or `idle`. Times are whole seconds, the volume a percent.
`provider` is the slug `musicat providers` lists, `local` for a file. `origin` is what the track was
queued from, `null` when it was queued on its own; its `kind` is `album`, `playlist`, `artist`,
`radio`, `liked` or `local`.

`audio` says how the track reaches the output, and whatever Musicat does not know in it is `null`:

- `codec` is `flac`, `alac`, `pcm`, `aac`, `vorbis`, `mp3` or `opus`, as the stream or the file
  arrives. A lossless one has a `bit_depth`, a lossy one a `bitrate` in kilobits a second.
- `sample_rate` is the rate the track decodes to in hertz, before Musicat resamples it to the
  device's.
- `output_device` is the device's name in the app's output picker, `null` while no output is
  open: after the only one was unplugged, and for a moment while Musicat reopens one.

The whole of `audio` is `null` while another device plays and while no player is up for the track.
Its figures are `null` until the track's decoder opens, which `watch` then prints as another line.
A track that follows another without a gap may have them from its first line, and a track whose
source says nothing of its encoding never gets a `codec`.

```sh
musicat current --json | jq -r '.audio.output_device'
musicat watch | jq --unbuffered -r '.audio.codec // ""'
```

### Watching

`watch` prints what plays as `current` does, then again on every change of the track, the state,
the volume, shuffle, repeat or the `audio`, one line of JSON each, for a status bar to follow
without asking every second. `--position` also prints a line every second while a track plays, for a
clock.

```sh
musicat watch | jq --unbuffered -r '.track.title // ""'
musicat watch --position > nowplaying.json    # read by a stream overlay
```

A line is `null` while nothing is loaded. It runs until stopped, and ends with code 0 when Musicat
quits. With nothing reading its lines any more, as after `| head -1`, it ends at its next line, as
`tail -f` does, so within a second with `--position` and at the next change without.

### Exit codes

| Code | Meaning |
|---|---|
| 0 | Done |
| 1 | Musicat refused the command, or did not answer |
| 2 | The command line is wrong; nothing was sent |
| 3 | Musicat is not running |

A command never starts Musicat: with none running it exits with 3. The one exception is
`musicat play <files>` with local files only, which starts Musicat with them as `musicat <files>`
does. `play` with a link or a search, `add` and every other command still exit with 3.

### Completions

```sh
musicat completions bash > ~/.local/share/bash-completion/completions/musicat
musicat completions zsh > "${fpath[1]}/_musicat"
musicat completions fish > ~/.config/fish/completions/musicat.fish
```

## How it works

A command starts a second, short-lived `musicat` process. It reads the command line, sends the
command to the running Musicat over the instance socket, prints the answer and exits. It never
opens a window, a log file or a runtime, except for `musicat play <files>` with none running,
which goes on as a plain `musicat <files>` launch.

```
musicat next                                     running Musicat
───────────                                     ──────────────
cli::parse  → CommandType::Remote               single::serve reads one line
single::connect, wire::exchange   ── request ─▶ state::Control::answer
                                                  → Playback, Queue, Session, Library
print, exit with its code         ◀── reply ───
```

The socket is the one that keeps Musicat to a single instance. It lives where only your account
can reach it:

| Platform | Socket |
|---|---|
| Linux | `$XDG_RUNTIME_DIR/musicat.sock` |
| macOS | the per-user temporary folder |
| Windows | the named pipe `musicat.sock`, open to your account only |

A debug build uses `musicat-dev.sock`, so it never talks to an installed Musicat.

### Protocol

One line of JSON each way: the request, then the reply. A watch is the one exception: its reply
comes again on every change, on the same connection, until the command line hangs up.

```
→ {"v":4,"body":{"playback":"next"}}
→ {"v":4,"body":{"playback":{"volume":{"by":5}}}}
→ {"v":4,"body":{"queue":"snapshot"}}
→ {"v":4,"body":{"queue":{"add":[{"search":{"text":"one more time","kind":"song"}}]}}}
→ {"v":4,"body":{"watch":{"position":false}}}
← {"v":4,"body":"done"}
← {"v":4,"body":{"value":{"volume":80}}}
← {"v":4,"body":{"failed":{"no-account":"YouTube Music"}}}
→ {"v":4,"body":"quit"}
← {"v":4,"body":{"failed":"quit-cancelled"}}
← {"v":4,"body":{"failed":"timed-out"}}
```

The `quit` command waits for pending playlist removals. If a write fails or times out,
Musicat stays open and replies with `quit-cancelled`. The command exits with a nonzero status.

`v` is `wire::VERSION`. A line of another version is refused before its body is read, so an older
or newer Musicat never misreads a command. Bump it on any change an older Musicat would misread.
The types of `body` are `commands::Request` and `wire::Reply`; they are the contract, so a field
is added, never renamed or removed, without a bump.

A line that does not start with `{` is the older hand-off of files and links, one per line, which
a file manager's launch still uses.

## Layout

| File | What it holds |
|---|---|
| `args.rs` | The clap command line, kept apart from the protocol types and turned into a `CommandType` |
| `commands.rs` | `CommandType`, and the `Request` sent over the socket |
| `wire.rs` | The envelope, `Reply`, the answer types and `Failure` |
| `run.rs` | Sending a request, printing the answer, exit codes |
| `item.rs` | Telling paths from links, and `file://` URIs |

Outside this crate:

- `crates/state/src/control.rs` carries a `Request` out against the app's state.
- `crates/desktop/src/single.rs` is the socket, `crates/desktop/src/console.rs` the Windows
  console, and `main.rs` calls `cli::parse` before anything else starts.

The crate knows nothing of GPUI or of the app's state, so it can be built and read on its own.

### Adding a command

1. Add the variant to its group in `commands.rs`, with a `///` naming the command it stands for.
2. Add the subcommand to `Sub` in `args.rs` and map it in `into_command`.
3. Carry it out in `state::Control`. Go through `Playback` for anything that plays, read the
   `shown_*` values, and answer only once the work is done.
4. If it answers with something new, add a `wire::Value` and print it in `run::show` and
   `run::json`.
5. List it in the table above.

## Backlog

- **Messages through Fluent.** Errors, table headers, statuses and `--help` are in English in
  the code for now. They move to `assets/i18n/en-US/main.ftl`, in the language the running
  Musicat uses or, for `--help` with none running, the system's.

`lyrics` answers what Musicat already holds for the track shown, on the steered device while
another is steered over YouTube Cast, and never looks anything up. Its `state` is `ready`,
`loading`, `missing`, `instrumental`, `failed`, `disabled` when lyrics are off in the settings, or
`idle` when nothing is loaded; only `ready` has `lines`. A synced text gives each line the time it
starts at in milliseconds (`start_ms`, `null` for plain lyrics), and `current` and `next` are the
line sung now and the one after it, picked from the playback position when the command runs.
Before the first line `current` is `null`, and after the last `next` is. A line carries its
`romanized` form when its script has one. At most 500 lines are listed (`wire::LYRICS_LIMIT`),
with `truncated` set when there were more; `current` and `next` are picked before the cut. The
text form prints one line each, with its time when synced and its romanization under it:

```sh
musicat lyrics
musicat lyrics --json | jq -r .current.text
```

```json
{"state":"ready","source":"lrclib","instrumental":false,"synced":true,"current":{"start_ms":62500,"text":"…","romanized":null},"next":{"start_ms":65000,"text":"…","romanized":null},"lines":[{"start_ms":62500,"text":"…","romanized":null}],"truncated":false}
```
