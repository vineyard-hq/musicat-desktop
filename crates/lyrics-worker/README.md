# Musicat lyrics worker

Desktop looks up and rechecks lyrics at `https://api.musicat.studio/lyrics`. The public
Musicat API validates the lookup and relays the response from this private worker.
Keep the worker on an internal network. It has no user authentication.

The API can send a proposed correction to the private `POST /studio/check` route.
It takes a JSON pair containing the recording request and one single-hit reply.
It checks the recording, timing and coverage with the player’s parser and returns
a validation problem or a grade with the zero-based indices of lanes where Desktop
will hide unreliable word timings. Count each main cue followed by its backing
lanes in source order. The check has no access to case history or audio, asks
no upstream service and writes nothing to the automatic cache. Never expose this
route to a browser or a public proxy.

## Local trial

Run `cargo run --locked -p lyrics-worker`. The default listener is
`127.0.0.1:8789`. Use `GET /health` to check the process without contacting any
lyrics sources. `MUSICAT_LYRICS_BIND` changes the listener.

Start the local Musicat API with `MUSICAT_LYRICS_URL=http://127.0.0.1:8789`.
Use a loopback harness to test a local API. Desktop disables online lyrics with a custom sign-in API.
Keep response buffering off on the route so early replies reach the player.

Each `POST /lyrics` carries recording metadata only. The [wire types](../music/src/lyrics_wire.rs)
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

## Reusing complete lookups

Set `MUSICAT_LYRICS_CACHE` to a SQLite file in a private directory on a persistent
volume to reuse answers across worker restarts. Leave it unset for timing experiments
or to disable disk storage. The database and its sidecars contain lyrics, credits
and matched recording metadata. Keep them out of logs, source control and public
backups. Restrict the directory to the worker. Stop the worker before clearing the
database and its sidecars. Desktop keeps its own offline copy.

The key hashes the exact validated request, catalogue list and cache version. Bump
the version when changing matching, ranking or wire semantics. A title variant, a
different album, a duration change of even one millisecond or another YouTube id
gets its own lookup. Identical metadata without a recording id cannot distinguish
two otherwise indistinguishable takes. No account or file identifier is needed.

Concurrent requests in one process share live replies, including those that arrived
before a caller joined. The last disconnect cancels an unfinished search. Only a
lookup with every core reply inside the relay budget can publish a revision.
It keeps original timestamps, voices, credits and alternatives, with the winning
source first. If a trial fails to answer, its previous reply stays when it fits
the relay budget. The SQLite revision and check time stay private to the worker.
When the worker serves an expired sheet, the closing line is
`{"type":"done","stale":true}`, even if a background search cannot start.
Live and fresh responses keep the original `{"type":"done"}` ending. Older clients
ignore the extra field and newer clients accept both endings. New snapshots reserve
space for the longer line. A live response that fits only with the ordinary ending
still streams in full and skips publication. A legacy expired response with no room for the marker
uses a live lookup. The guest POST has no HTTP validator or extra round trip.

On use, the worker checks excellent word timing again after a day and other usable
answers and instrumentals after an hour. It serves the saved answer immediately
and allows two background searches at a time. A short retry guard remembers the
last 256 background searches for up to a minute. A confirmed miss lasts five minutes,
then the next caller gets live replies. A failed, partial or inferior refresh leaves
the last good answer in place. A complete identical result advances the check time
without changing the content time. A late write cannot overwrite a newer revision.
The worker keeps at most 4,096 answers and 512 MiB of response data, evicting misses
first and then the least recently checked. SQLite indexes, free space and journals are extra.
A cache read that takes over 50 ms falls back to the live search.

## Checking for changes

With the cache enabled, the worker can return an opaque `Lyrics-Handle` header
on a POST. Desktop sends that handle in a request header on `GET /lyrics`.
Keep handles, validators and recording metadata out of URLs and logs.
Forward `If-None-Match`, `ETag` and `Vary: Lyrics-Handle` through any proxy and
disable response transformations. Both requests work without signing in.

The GET body contains the original reply lines in a fixed source order and
a fresh closing line. The strong ETag covers the exact recording request and
those bytes, including native timing, vocal parts and credits. Desktop can
construct a candidate tag from a complete fresh POST using the same ordering.
It keeps this body separately from the hits it ranks for playback. The worker
checks the current publication on every GET. It may include a retained trial
reply that the streamed lookup lacked.

A match returns `304 Not Modified` with the ETag and no body. Otherwise the
worker returns `200 OK` with the body and its ETag. An expired or missing
publication, an unknown handle or a worker without a cache returns `404`. A
cache read that fails or takes over 50 ms also returns `404` to an unmarked
request, whose client looks the song up anyway. Every `404`, `400` and `503`
from `GET` is bodyless with `Cache-Control: no-store` and gives no reason.
Handles live in a bounded
table in one worker process. Restarting it loses the handles but preserves
the SQLite answers. Desktop can recover with one ordinary POST. Without a
handle, including on older servers, lookups continue to use POST.
Neither the handle nor the ETag identifies an approved recording or tells
which candidate appeared first on screen.

Desktop checks a complete excellent answer on play after six hours, an instrumental
after fifteen minutes and a partial answer on the next play. A complete stale
delivery keeps the previous check time and allows a retry for the same recording on a play at least 75
seconds later. Consecutive stale replies extend the delay to fifteen minutes until a
fresh answer arrives. This requires a worker that marks stale deliveries. There is no
polling.

Desktop looks one playable track ahead once the current song has a sheet or its
1,300 ms cold budget expires. Playback takes over a matching lookup with its
elapsed time and best result so far. A complete, fresh prefetch can cover the next
play of the same recording within five minutes, even for a fallback or confirmed miss.
Only playback rechecks an overdue sheet. If a stale reply left no usable
sheet, Copy Lyrics can also retry after the cooldown.
File lyrics still get the first chance to display, and offline and local metadata
permissions still apply. The first automatic sheet stays locked through pauses
and seeks. A better answer can appear on a later play.

## Background maintenance

Desktop marks background revalidation and offline backfill with a single
`Lyrics-Background: 1` header on `GET` or `POST /lyrics`. Requests without it,
including those from older clients, are foreground. Any other value, or the field
more than once, returns `400` before the worker takes a slot or asks a source. The
API forwards only one valid marker. Keep it out of logs alongside handles and
recording metadata.

Every request shares the worker's 64 slots and holds one through cache validation,
blocking work and the body transfer, or until the client disconnects. A marked
request is admitted only while fewer than an eighth of all slots are taken, eight
by default and at least one. Otherwise it receives `503` at once without a log line,
and Desktop retries later. One atomic check admits it, so simultaneous attempts
cannot overshoot the limit. Foreground admission is unchanged: it may take any
free slot.

The threshold counts every slot in use, so background work starts only on a quiet
worker and at most an eighth of the slots are ever background. It never preempts
or cancels a request already running. A background `GET` or `POST` admitted
while the worker was quiet keeps its slot until its body is sent or its client
disconnects, even if listeners arrive meanwhile. A burst of background rechecks
alone therefore leaves at least seven eighths of the slots to listeners. This
does not guarantee a listener a slot: once foreground requests and admitted
background work fill all 64, a further listener receives `503` like any other.

A marked `GET` also receives a bodyless `503` with `Cache-Control: no-store` when
the cache read fails, takes over 50 ms or its check stops unexpectedly, since the
kept answer may still be there. Desktop then leaves its saved revision alone and
backs off rather than posting a new lookup. An unmarked `GET` gets `404` in that
case, as before. A marked request otherwise behaves like an unmarked one, with
the same handles, validators, stale marker and cache. There is no change feed,
cursor or listing endpoint, and each request names one recording.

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
