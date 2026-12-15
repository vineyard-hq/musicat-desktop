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
  copy an earlier entry later in the same list. The last 30 entries were added in a second round
  to stand for traps the first set lacked: a Japanese or English version beside the original
  (`version_trap`), one concert or one performer of a much-recorded work (`classical`, `live`),
  remixes with other guests, acts named with a comma, a plus sign or an ampersand, and Greek
  songs that Deezer writes in Greek script or romanised.
- `answers.jsonl`: one recorded request per line, with the first page the live catalog gave:
  YouTube Music songs, videos and albums searched as a guest, the track lists of the first three
  album hits, and SoundCloud's guest track search. An album track list is recorded the way the
  app reads it: every video row an entry asking for that album could accept by title is swapped
  for its catalog song through `swap_playable`, which keeps the row's title and album and takes
  the song's id and length. A row still a video after the swap is recorded with the kind
  `video` and replays as an official video, which is never confident; every row keeps whether it
  can be played (`unplayable`). Search answers were not recorded again, so the playability flag
  is known for album rows only. It holds every search of every ladder tier
  for every entry, not only those the default policy reaches, so strategies compare over the
  same inputs. Recorded by `crates/probe/examples/match_bench.rs`, then trimmed by its
  `MODE=trim`: every request is kept, but a candidate is left out when no entry asking for it
  could accept its title under a title test far looser than the matcher's. The replay of every
  compared strategy was checked to give the same outcomes before and after the trim.
- `labels.jsonl`: for each entry, the acceptable answers, or `absent`: 291 labels, 18 of them
  absent and 23 marked `unsure` with a `reason`.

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

## Corrections in the second round

The second round was checked against each release's own track list and the uploader, not
against what the matcher decides.

- "Shallow": the radio edit was removed from the acceptable answers. "Here Comes the Sun": the
  two 2019 mixes were removed. "Creep" with swapped columns: a listener's SoundCloud upload was
  removed. "Осень" and "Полковнику никто не пишет": SoundCloud rips whose album named a download
  site were removed, and the second is marked unsure. "Dynamite" against its instrumental is
  marked unsure.
- Album rows: once album track lists were recorded through the swap, every acceptable id that
  was an album row's video moved to `video`, and the song the swap gave for it became acceptable
  in its place (166 ids moved, 7 songs added). Five entries whose only right answer was such a
  video (among them "First Love" and "Hotline Bling") now have only a `video` answer.
- The 30 new entries were labelled from the intended release on Deezer and the uploader on
  YouTube Music. "FAKE LOVE" in Japanese stands for a release with two recordings, the Japanese
  version and its remix, of which only the remix is acceptable. Karajan's fifth symphony has no
  acceptable answer, since the compilation does not say which of his recordings it holds. For
  "Clair de lune" and Vivaldi's "Spring" the right recordings are in the catalog but under a
  title the matcher reads as another one; they count as missed, not absent.

## Limitations

- Labels were made from metadata, not by listening. Two uploads with the same title, artist and
  length can still differ (a different master, a re-recording, an edit), and a remaster may
  have been accepted where a listener would hear a different mix. Every label with doubt is
  marked `unsure: true` with a reason, and those should be spot-checked first.
- One person made the labels; there was no second labeller.
- YouTube Music album track lists name the official video's id rather than the song's for a
  guest. The import must therefore swap album rows the way the recorder does, and must keep a
  row's video kind: a row still a video after the swap is an official video and never a
  confident match. `swap_playable` keeps the album row's own title, so a row titled "(feat.
  DaBaby)" can carry the song id the swap found for the plain video. A swapped song inherits the
  label of the video it replaced; all but 7 of them were already acceptable from search answers.
- Several "unavailable" Deezer sessions turned out to be on YouTube Music after all; their labels
  follow the catalog, not the category.
- The dataset is 291 entries, not the 500 to 700 the proposal aimed for, because the metadata
  lookups were capped at 500 requests in the first round and 300 in the second. Six Greek
  entries were found in the second round; most Greek lookups still found nothing on Deezer.
- The answers are a snapshot of December 2026. The live catalogs change, so a re-recording will
  differ.
- Large playlists, partial source retrieval and retrieval completeness are not measured here;
  they belong to the source readers, not the matcher.
