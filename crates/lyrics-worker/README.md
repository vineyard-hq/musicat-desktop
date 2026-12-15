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
final `done` event distinguishes completion from a dropped connection. The worker
reserves space for that event inside the API's 4 MiB response limit. It skips
any reply too large for the remaining space and caps each trial reply at 512 KiB.

Set `MUSICAT_LYRICS_TRIAL=1` on the private worker to include QQ Music and Kuwo.
Leave it unset or set it to `0` for the five core sources. Only the worker calls
these unofficial guest endpoints. It sends search terms and recording identifiers
over HTTPS. The trial requires no accounts or credentials.

Both sources start alongside the core word-timed sources. Each has four concurrent
slots and three seconds per lookup, including queue time. They never delay the
start of the line and plain fallbacks. The worker cancels outstanding trials when
the last core source finishes. Missing trial replies have no effect on whether
Desktop considers the core lookup complete. An empty trial answer alone cannot
turn a core outage into a confirmed miss. Late results can improve the next play.
The sheet already on screen stays in place.

## Timing experiment

Run these from the repository root with the development API selected.

```sh
cargo run --locked -p probe --example lyrics_replay -- record 10
cargo run --locked -p probe --example lyrics_replay -- replay 10 --verbose
cargo run --locked -p probe --example lyrics_replay -- record 50
cargo run --locked -p probe --example lyrics_replay -- replay 50
cargo run --locked -p probe --example lyrics_replay -- replay 50 --core-only
cargo run --locked -p probe --example lyrics_replay -- replay 50 --deadline 1000
```

The three sample sizes (10, 50 and 250) overlap. Recording resumes completed tracks
from the same database. Use a separate `--db` path per API or experiment. The recorder
uses a lock file beside the database. Always use the same path to a database, since
an alias such as a symlink can create a separate lock. Replay stays offline and
rejects mixed API recordings.

Compare the same recording with and without `--core-only` to measure the trial.
The core replay finishes at the last core reply if all five arrived. If any are
missing it keeps the recorded finish time because the stream gives no failure
timestamps. Both replays share the same network conditions and resource contention.

Both replays count the same tracks. Only unrecorded tracks and interrupted recordings
(`partial`) are excluded. A finished stream with no qualifying reply counts as
`unanswered`, for example when `--core-only` removes the only source that found a sheet.
Failed and timed out streams keep earlier replies. Their finish time is unknown, so
replay estimates fallback display using the deadline. An empty result never counts
as displaying the final pick.

Recordings contain lyrics. Keep them local. The trial probe defaults to
`lyrics-replay/replay.sqlite.v2` to keep the older probe's database separate.
Older probes cannot replay trial sources. Use a fresh path for trial recordings
and keep the original database for older builds. Git ignores both defaults and
their sidecars under `target` and a custom `CARGO_TARGET_DIR`. When using
`--db`, choose a location outside the checkout or check it with `git check-ignore`.
Display times are estimates from arrival times, with
no rendering or romanization cost. An excellent result passes timing and recording
checks. Accuracy against the audio still needs listening tests.

## Screening a catalogue offline

Before adding a source to the worker, compare one set of separately measured
answers with an existing recording. Use the same sample size for both commands.

```sh
cargo run --locked -p probe --example lyrics_replay -- replay 50 --db target/baseline.sqlite
cargo run --locked -p probe --example lyrics_replay -- replay 50 --db target/baseline.sqlite --candidate target/trial.jsonl --verbose
```

Keep the candidate file under an ignored directory with the recording. It
contains lyrics. Supply one JSON object per sample key, including misses and
failures. Each row is limited to 1 MiB. To bound repeated timestamps before
parsing LRC, the probe also charges each line's byte length once per opening
square bracket against a separate 1 MiB limit per sheet.

```jsonl
{"key":"one","outcome":"hit","ms":240,"title":"Song","artist":"Band","album":"Record","duration_ms":180000,"format":"lrc","lyrics":"[00:01.00]Example"}
{"key":"two","outcome":"miss","ms":294}
{"key":"three","outcome":"failed"}
```

Use the catalogue's own metadata and raw `ttml` or `lrc`. Omit unknown album
or recording duration. Never substitute the query's duration or the last vocal
stamp. Measure `ms` from lookup start through the reply, including any search.
Keep attribution and the original responses privately with the experiment.
The probe prints no candidate lyrics and gives the source no trust bonus.
Local TTML and offline samples can include Better Lyrics Composer songwriter
credits. The worker keeps its existing credits and reply budget.
Without a recording duration a candidate can improve a fallback, but it
cannot qualify for immediate display as an excellent match.

The comparison holds recorded arrivals fixed. It inserts matching, eligible
sheets in arrival order after ties, up to the last core reply and before three
seconds. The candidate gets one share of the worker's 1 MiB trial budget
alongside the other optional sources. With a missing core reply the probe uses
the recorded finish or, if unknown, the last observed arrival. With neither
timestamp it excludes the candidate and keeps the track in the sample. The candidate
row in the source table counts only inserted sheets. The separate outcome
counts include misses, failures and exclusions on the replayed tracks.

Compare first display and final grades separately. The counter voice, background
and writer rows count sheets with each feature. A change of source alone earns
no improvement. The placeholder name can break alphabetical ties, so use grade
changes to judge gains. Direct queries omit relay latency and may look faster
than the same queries through the worker. The estimate holds existing replies
fixed, including their sizes. It cannot predict contention or audio alignment.
Confirm a promising candidate in a separate worker trial before enabling it.
