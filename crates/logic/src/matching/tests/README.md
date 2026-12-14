# Matching benchmark fixtures

The offline replay in `replay.rs` matches every recording of `dataset.jsonl` over the catalog
answers in `answers.jsonl` and scores the outcome against `labels.jsonl`. Everything here is
metadata: titles, artist names, album names, lengths, explicit flags, YouTube Music video types
and public ISRCs. No audio, artwork, lyrics, cookies, tokens or client ids.

## Files

- `dataset.jsonl`: one source recording per line, with the categories it stands for and a note
  on what makes it hard. The metadata was read from Deezer's public API (search and track
  endpoints, anonymously) and is real, including lengths, albums, ISRCs and explicit flags.
  `shape: full` rows keep everything a streaming service gives; `shape: csv` rows keep only
  what a file export gives, and some were damaged on purpose to stand for wrong metadata
  (misspellings, swapped columns, "Artist - Title" in the title column, a wrong album or length).
  Titles carry Deezer's own suffixes, such as `(2013 Remaster)`. The explicit flag comes from
  Deezer's `explicit_content_lyrics`: explicit (1, 4) is `yes`, not explicit or edited (0, 3) is
  `no`, and unknown or no advice (2, 5, 6) is `unknown`. `metadata: search` rows were
  read from a search result only, so they have no ISRC or guest credits. Entries with `repeats`
  copy an earlier entry later in the same list.
- `answers.jsonl`: one recorded request per line, with the first page the live catalog gave:
  YouTube Music songs, videos and albums searched as a guest, the track lists of the first three
  album hits, and SoundCloud's guest track search. It holds every search of every ladder tier
  for every entry, not only those the default policy reaches, so strategies compare over the
  same inputs. Recorded by `crates/probe/examples/match_bench.rs`, then trimmed by its
  `MODE=trim`: every request is kept, but a candidate is left out when no entry asking for it
  could accept its title under a title test far looser than the matcher's. The replay of every
  compared strategy was checked to give the same outcomes before and after the trim.
- `labels.jsonl`: for each entry, the acceptable answers, or `absent`: 261 labels, 18 of them
  absent and 19 marked `unsure` with a `reason`.

## How the labels were made

Labels were made before the matcher was run over the answers, and without looking at what it
decides. After the first run, each incorrect automatic match was checked against the evidence
again, and two labels and the explicit flag of 22 entries turned out wrong and were corrected:
see "Corrections after the first run" below.

1. For each entry, a small script with rules of its own (not the matcher's code) listed the
   recorded candidates whose core title equals the entry's, with the recording-changing words
   in their brackets (live, remix, acoustic, instrumental, karaoke, sped up, cover, session,
   edition and the like) compared as sets. It proposed as **acceptable** a YouTube Music song or
   album track by the same artist, with the same recording-changing words, an explicit flag that
   agrees with an explicit or clean source, and a length within 3 seconds; an official video
   (`MUSIC_VIDEO_TYPE_OMV`) under the same test as **video** (right, but not preferred); and a
   SoundCloud upload by the artist's own account under the same test as **soundcloud**.
2. Each proposal was then reviewed by hand beside the borderline candidates (same title and
   artist but 3 to 15 seconds off, a different version word, or another script), using the
   source's album, length and ISRC and the catalog's album track lists as independent evidence.
   Corrections were made by hand.
3. An entry with nothing acceptable is `absent`: the right outcome is a review or no match, and
   any confident pick counts as incorrect.

Rules that decide close cases:

- A remaster, an album copy, a single copy, a compilation copy and an "official audio" upload of
  the same recording are the same recording when the lengths agree within 3 seconds.
- A live, remixed, acoustic, instrumental, sped-up, karaoke or covered version is another
  recording, and so is a session recorded for one service.
- For an explicit source a clean edit is not acceptable, and for a clean source an explicit
  version is not. When the source does not say, both are.
- A title or artist written in another script or romanised is the same when the album or the
  length corroborates it.

## Corrections after the first run

- 22 entries read Deezer's `explicit_lyrics: false` as clean although Deezer only had no advice
  (`explicit_content_lyrics` 2 or 6). They are `unknown` now, which made both versions of "Live
  Your Life" acceptable.
- "I Will Always Love You" by Whitney Houston was labelled absent, but the soundtrack album's
  track list names the official video, 3 seconds longer, as its track. It is a `video` now.
- The swapped-column "No Surprises" row was matched to a listener's SoundCloud upload within a
  second of the album track. That upload is labelled acceptable now, as unsure.

## Limitations

- Labels were made from metadata, not by listening. Two uploads with the same title, artist and
  length can still differ (a different master, a re-recording, an edit), and a remaster may
  have been accepted where a listener would hear a different mix. Every label with doubt is
  marked `unsure: true` with a reason, and those should be spot-checked first.
- One person made the labels; there was no second labeller.
- YouTube Music album track lists often name the official video's id rather than the song's:
  over 80 labelled ids are such videos, some of them much longer than the album cut (the "Hello"
  video by Lionel Richie runs 327 seconds against 249). The labels accept them as the album
  track, since the catalog lists them so; whether playing one gives the album audio was not
  checked here.
- Several "unavailable" Deezer sessions turned out to be on YouTube Music after all; their labels
  follow the catalog, not the category.
- The dataset is 261 entries, not the 500 to 700 the proposal aimed for, because the metadata
  lookups were capped at 500 requests. Greek titles are missing: none of the Greek lookups found
  the intended recordings within that budget.
- The answers are a snapshot of December 2026. The live catalogs change, so a re-recording will
  differ.
- Large playlists, partial source retrieval and retrieval completeness are not measured here;
  they belong to the source readers, not the matcher.
