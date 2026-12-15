# Musicat lyrics worker

Desktop uses `POST https://api.musicat.studio/lyrics` for online lyrics. The public
Musicat API validates the lookup and relays the response from this private worker.
Keep the worker on an internal network. It has no user authentication.

## Local trial

Run `cargo run --locked -p lyrics-worker`. The default listener is
`127.0.0.1:8789`. Use `GET /health` to check the process without contacting any
lyrics sources. `MUSICAT_LYRICS_BIND` changes the listener.

Start the local Musicat API with `MUSICAT_LYRICS_URL=http://127.0.0.1:8789`.
Set `MUSICAT_API_URL` for the development player or probe to the **API** base URL.
Keep response buffering off on the route so early replies reach the player.

Each request carries recording metadata only. The [wire types](../music/src/lyrics_wire.rs)
define the JSON request and newline-delimited response. Each successful source
sends one reply, including empty results. A missing reply indicates failure. The
final `done` event distinguishes completion from a dropped connection.

## Timing experiment

Run these from the repository root with the development API selected.

```sh
cargo run --locked -p probe --example lyrics_replay -- record 10
cargo run --locked -p probe --example lyrics_replay -- replay 10 --verbose
cargo run --locked -p probe --example lyrics_replay -- record 50
cargo run --locked -p probe --example lyrics_replay -- replay 50 --deadline 750
```

The three sample sizes (10, 50 and 250) overlap. Recording resumes completed tracks
from the same database. Use a separate `--db` path per API or experiment. The recorder
uses a lock file beside the database. Always use the same path to a database, since
an alias such as a symlink can create a separate lock. Replay stays offline and
rejects mixed API recordings.

Recordings contain lyrics. Keep them local. Git ignores `lyrics-replay/replay.sqlite`
and its sidecars under both `target` and a custom `CARGO_TARGET_DIR`. When using
`--db`, choose a location outside the checkout or check it with `git check-ignore`.
Display times are estimates from arrival times, with
no rendering or romanization cost. An excellent result passes timing and recording
checks. Accuracy against the audio still needs listening tests.
