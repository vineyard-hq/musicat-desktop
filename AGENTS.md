# Musicat Desktop

A native music player based on Sonora. The binary is `musicat`, built by the `musicat-desktop`
package in `crates/desktop`.

Built with Rust and [GPUI](https://github.com/zed-industries/zed), Zed's UI framework.
Cargo workspace, edition 2024, resolver 3.

## Crate layout

```
crates/
  desktop/    binary: main, window, actions, asset registry, HTTP client shim, tray, dock
  cli/        command-line arguments and commands for a running player
  views/      screens, shells (Workspace, FullscreenView) and app chrome
  state/      GPUI entities holding app state, and all async orchestration
  logic/      what the app decides about listening: play order, station rules, home shelves and
              the Quick picks mix, lyrics lookup and playlist import matching (no GPUI)
  music/      provider traits and models, kept tracks and the helpers every provider shares
              (no GPUI)
  sound/      the real-time sound path: decoders, progressive download, equalizer, analysers,
              paced output queue, output devices (no models, no GPUI)
  engine/     the one playback engine every provider plays through
  youtube/ soundcloud/ local/
              one crate per provider
  scrobble/   scrobbling to Last.fm, Libre.fm, ListenBrainz, Maloja and teal.fm
  lyrics/     LRC and TTML parsing, romanisation and the ranking of what every source found
  lyric-sources/
              the lyrics sources the worker asks, never the app: LRCLIB, NetEase, Kugou, lrc.red,
              QQ Music and Kuwo
  lyrics-worker/
              the headless `musicat-lyrics-worker` binary: asks every lyrics source about one song
              and streams each answer back
  import-sources/
              the services lists are imported from without playing them: Spotify, Deezer, Apple Music
  artwork/    public cover lookup and upload for a track whose own art cannot be shared
  identity/   browser sign-in, account lookup and keychain storage (no GPUI)
  musicat/    the Musicat account: playlists, library and playback sync and online lyrics, with a
              guest session for browsing and playback
  probe/      ignored live tests against real accounts, and the lyrics probing examples
  storage/    the state.sqlite and cache.sqlite paths, schema and connection setup
  instance/   which Musicat this process is: the folder, instance pipe and keychain names
  ui/         design system: theme, metrics, layout ladder and reusable elements
  router/     Destination enum, navigation history, Link trait
  input/      text input element, global actions and keybindings
  i18n/       Fluent localization: the `t!` macro, locale selection, embedded .ftl
  icons/      the icon packs: registry, active pack, path resolution, AssetSource
  embed/      build-script helper that walks a folder and writes include_bytes! literals
  webview/    a native browser window over a throwaway session, for cookie sign-ins and PO tokens
```

Dependency direction is strict. Do not create a back edge:

```
desktop → views → state → logic → lyrics → music → sound
          desktop → providers → engine → music, sound
          desktop → musicat → identity, music
          desktop → identity → instance
          desktop → cli
          desktop → import-sources → music
          lyrics-worker → lyric-sources, youtube → lyrics
          providers, state, views → lyrics
          state → artwork → music
          state, views → scrobble → music
          state, local → storage
          state → webview
          all ui-side crates → ui, router, input → ui → gpui
          every ui-side crate → i18n, icons → gpui
          every crate that names a folder, the pipe or the keychain → instance (no dependencies)
```

- `state` and `views` see only the traits and models of `music`, never a provider crate, so a
  change to a provider rebuilds that provider and `desktop` alone. Only `desktop/src/main.rs` names
  a concrete provider. Scrobbling, lyrics and cover lookup are not providers, so `state` and
  `views` reach them as the `scrobble`, `lyrics` and `artwork` crates.
- A provider never depends on another provider. For example, `desktop` passes a guest
  YouTube Music session to `musicat` through the shared `ProviderSession` type. Put shared
  code in `music`, in `lyrics` when it reads or ranks lyrics, or in `sound` for the sound path.
- `music` never depends on `gpui`. `ui` never knows about `music`, `state` or playback. Widgets
  that need app state live in `views/src/chrome/`.
- `logic` never depends on `gpui` or a UI crate either. The Android app
  links it next to `music`, so a rule both apps follow goes there and `state` wraps it in an
  entity that redraws, saves and posts toasts.
- `engine` is the one playback engine and `sound::stream` the one progressive download. A
  provider implements `engine::Fetch` and `stream::Body` rather than writing its own. The engine
  applies loudness normalisation, so a provider only reports a track's level through
  `Fetch::loudness`.
- `sound` and `engine` are built at `opt-level = 3` in debug builds, `ui` and `views` at 2 and
  every other crate at the default. Generic code compiles in the crate that names its types, so
  a provider hands the engine a `sound::decode::Decoded` over a `decode::Media`, never a decoder
  type of its own, and anything that touches every sample lives in `sound` behind a non-generic
  function.

## Rules

- **Reuse before you build.** Check `crates/ui/src/lib.rs`, `crates/views/src/shared/` and
  `crates/views/src/chrome/` first, and extend an element with a builder method rather than
  writing a sibling.
- **Preserve lyrics timing and credits.** Verify each source’s endpoint and access terms before
  relying on it. Match the exact recording and preserve native timing, source attribution and
  owner corrections. Never commit credentials or raw copyrighted lyrics.
- **Never hardcode a color, radius or size.** Read them from `cx.theme()` and `theme.metrics`. A
  literal `px(…)` is allowed only for a local, non-scaling detail declared as a module `const`. A
  new color token goes into `Theme`, every `Theme::*()` constructor, `ThemeOverrides` and
  `apply_color!`.
- **Never write a bare breakpoint.** Use the `ui::Room` ladder, and classify width with
  `Chrome::room` or `Chrome::content`, never the raw viewport. A view whose layout depends on
  width observes `Chrome::entity(cx)`.
- **Every user-facing string comes from Fluent.** Add the key to the matching `.ftl` file under `assets/i18n/en-US/`. Other locales may lag. Never call `t!` in a constructor: store the key and resolve it in `render`. Counts use Fluent selectors. Log messages and `.context(…)` stay in English.
- **Every interactive element is announced by screen readers.** A node reaches the
  accessibility tree only with both `.id()` and `.role()`; pair every role with an
  `aria_label` resolved from Fluent in `render` (icon-only buttons take their name from the
  tooltip). Keep ids stable across frames and unique within a list: wrap rows in
  `div().id(("kind", stable_id))`, never a bare row index. A row carries only its index from 0
  (`ui::InSet::set_index`); a list that announces a total puts it on the list node around its
  rows (`set_size`), never on a row, and never over descendants that are not its rows. Windows
  and Linux add one to the index and read the total off the nearest ancestor that has one; macOS
  reads neither. Extend `crates/ui/tests/a11y_tree.rs` with every new primitive.
- **Network work runs on tokio.** Anything touching `MusicApi` or sockets goes inside
  `Io::global(cx).spawn`, awaited from `cx.spawn` and applied in `this.update` ending with
  `cx.notify()`. Store the returned `Task` in a field and never detach a data load. Network-backed
  features belong in a `state` entity, not a view. An entity that caches provider data clears on
  `SessionEvent::SignedOut`.
- **Never drive a player from a view.** Go through `state::Playback`.
- **Animations glide on their own.** gpui keeps whatever an animation moves through layout off
  the pixel grid until it settles, text included, and lands it on the grid once it stops. Move
  things through layout (`left`, `top`, sizes), since a prepaint offset stays on whole pixels.
  Never smooth a motion with `pixel_snap(false)`, a whole-pixel layout plus a `layer_translate`
  remainder or a minimum width. A spring scroll is the exception, since its offset is applied
  after layout: the lyrics sheet scrolls by whole pixels and draws the remainder with
  `layer_translate`. `pixel_snap(false)` stays for text that draws unhinted on purpose, as the
  karaoke verse does.
- **Assets are picked up from their folder.** Drop an icon into `assets/icons/<pack>/` or a face
  into `assets/fonts/`. Call sites spell `"icons/<name>.svg"` and resolve it with `icons::path` at
  render.
- **Generated files are regenerated, never edited.** App icons come from
  `scripts/generate-icons.py`, `docs/THIRD-PARTY.md` from `scripts/generate-notices.py`, the
  translation table in `docs/TRANSLATIONS.md` from `scripts/i18n-coverage.py`.
- Put unit tests in `#[cfg(test)] mod tests` at the end of the file they cover.
  Extend `crates/ui/tests/a11y_tree.rs` for each new accessibility primitive.

## Design

- **Meaning lives in types.** Whatever an id, key or token says about the thing it names is a
  type or a field, never a pattern in its text. A song, file or station is a `TrackId`, an album,
  artist, playlist or genre an `ItemId`, and anything else gets an enum or a struct of its own
  (`state::Subject`, `station::Next`, `ui::DragOrigin`, `PinTarget { kind, id }`). Code asks
  the type: `id.is_local()`, `Shelf::of(&id)`, `match`. Text exists only at a boundary (storage,
  listen-together sessions, router destinations, the command line, JSON) and is read back once
  there by the type's own reader: `TrackId::from`, `ItemId::read`, `state::pinned_item`,
  `state::pinned_track`. A value made inside the app is built with its constructor
  (`ItemId::provider`, `ItemId::local`, `Shelf::id`), never from text. A provider crate reads its
  service's own formats (YouTube browse ids, video ids and playlist ids) and keeps
  two facts in two fields rather than joining them into one string to split later. In `state`,
  `views` and `logic`, `starts_with`, `strip_prefix` or `split_once` on an id is a bug.
- **Optional capabilities are features.** `MusicApi` holds what every provider does. Whatever
  only some providers do is a trait of its own in `music::features`, with no `MusicApi`
  supertrait, so a provider can implement it on a separate struct in its own file. The provider
  registers it in `Features` at sign-in with an explicit type, `.with::<dyn SmartPlaylists>(…)`,
  since an inferred concrete type lands under another key and `get` answers `None`. `state` and
  `views` ask `features_of(shelf).get::<dyn X>()`, and a view draws a control behind a plain
  `if …has::<dyn X>()`. A new capability adds a trait and the registrations of the providers that
  have it, and touches neither `ProviderSession`, `MusicApi` nor any other provider. A provider
  that cannot do something leaves the feature out rather than stubbing it with `bail!`.
- **Capabilities needed before sign-in are typed `MusicProvider` methods.** `Features` exists
  only once a session does, so whatever is asked before one, such as playing files without a
  library or watching the music folders, is a `MusicProvider` method returning
  `Option<Arc<dyn X>>` with a default of `None`, where `X` is a trait in `music`
  (`playback_factory`, `folder_watcher`). A provider that has it overrides the method. Anything
  asked of a signed-in session still belongs in `Features`.
- **One reason to change.** A provider crate changes when its service does, `state` when app
  behaviour does, `views` when drawing does, and `logic` holds the rules both apps share. A type
  answers questions about itself (`Origin::shelf`, `Subject::is_song`, `MusicProvider::kind`)
  instead of every caller deriving the answer.
- **UI is composed from elements.** Whatever a screen places is an element: a
  `#[derive(IntoElement)]` struct with builder methods and `impl RenderOnce`, shaped like
  `ui/src/button.rs` down to the `mem::take` and `refine` of caller styles. Its constructor takes only what it cannot exist without, and every option
  is a builder method. State that outlives a frame lives in an `Entity` with `impl Render`, or
  per element in `window.use_keyed_state`. When screens repeat the same calls in `render` to keep
  something in step, that sequence becomes one element that owns it, the way `shared::page::Page` owns
  the scroller, the frame and the table viewport of every page. Behaviour that draws nothing is a
  method on the type it acts on, through an extension trait when that type lives in another
  crate (`table.play(row)` from `TrackTable`). A module holds one job and is named after it.
  Free functions are for pure maths and formatting, and for private helpers below the element
  that uses them.

## Building and checks

```sh
nix develop                    # or direnv allow
cargo run --locked --package musicat-desktop
RUSTC_WRAPPER= dx serve --hot-patch --package musicat-desktop --features hot-reload   # hot reload
cargo fmt
cargo check --workspace
cargo test --workspace
cargo clippy --workspace --all-targets
```

The devShell brings cargo, clippy and rustfmt of the pinned `rust-toolchain.toml`. The flake's
default package compiles the working tree. CI caches the `stable` branch, the `nightly` branch and
main on musicat.cachix.org.

Debug builds use the isolated `dev` profile. Set `MUSICAT_INSTANCE=<name>` to choose
another profile. `default` uses the installed app’s data and a single saved sign-in.
Other profiles keep sign-ins separate by connection settings. Always get folder,
pipe and keychain names from `instance::Instance`.

Linking uses the toolchain's default linker, rust-lld on `x86_64-unknown-linux-gnu`. To link with
mold instead, set `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold"` in
your own environment and keep it out of the repository, since packagers build without mold.
`dx serve --hot-patch` patches a running debug build in about a second on every save. The first
build is a full one into its own `desktop-dev` profile. `RUSTC_WRAPPER=` keeps sccache out, since a
sccache server of another version fails the build. A changed struct layout, a dependency, gpui or
`Cargo.toml` needs a restart, `r` in the dx console.

Clippy is clean, `--all-targets` included, and stays that way. Boxed callback fields get a
module-local `type` alias rather than a `type_complexity` warning. The only clippy `#[allow]`s are
`reversed_empty_ranges` on the `clamp_range("abc", &(2..1))` test in `crates/ui/src/input/mod.rs`
and `too_many_arguments` on `audio_loop` in `crates/engine/src/lib.rs`.

## Patching gpui

`gpui` comes from `vineyard-hq/gpui`, pinned by `rev` to a commit on its
`musicat/upstream-motion-blur-hover` branch. `master` is behind that branch and lacks the pin. To
change gpui, clone that repository into the ignored `vendor/gpui` (never a submodule), branch off
`musicat/upstream-motion-blur-hover`, and point Cargo at it while you work:

```toml
[patch."https://github.com/vineyard-hq/gpui"]
gpui = { path = "vendor/gpui/crates/gpui" }
gpui_platform = { path = "vendor/gpui/crates/gpui_platform" }
```

Run `cargo fmt` and `cargo clippy` inside `vendor/gpui` too. Open the pull request against
`musicat/upstream-motion-blur-hover`. Once it is merged, drop the `[patch]`, move both `rev`s to
the merge commit and let `Cargo.lock` follow. A `[patch]` is never committed.

## Code style

- Every type and every function whose behaviour is not obvious from its name carries a `///`
  comment saying what it is for and what a caller has to know. One or two plain sentences.
- `use gpui::prelude::*;` then explicit imports. Traits are imported anonymously
  (`use ui::ActiveTheme as _;`).
- Module order: `use` block, `const`s, types, impls, private free helpers at the bottom.
- In render, prefer `.when()`, `.when_some()` and `.map()` over branching. Two-arm boolean choices
  use `match flag { true => …, false => … }`. Use let-else and return early.
- `anyhow::Result` at boundaries with lowercase `.context("cannot …")`. Logs are prefixed by
  subsystem (`"playback: …"`).
- Dependencies go in the root `[workspace.dependencies]`. `gpui` and `gpui_platform` are pinned to
  one git rev and move together.

## Commits

Conventional Commits: `type(scope): description`, imperative, lowercase, no trailing period, no
body. The scope is the crate changed, such as `views`, `state`, `logic`, `musicat`, `soundcloud`,
`import-sources` or `desktop` for the binary, or the area when a change is not one crate:
`lyrics`, `playback`, `player`, `settings`, `nix`.

## Pull requests

One heading, one list and, for a visual change, screenshots. Nothing else:

```markdown
## Summary

- add playlist create, rename, delete, visibility, and track mutation support
- add album and playlist queue actions
```

Bullets are lowercase, imperative, one line each, and describe behaviour rather than files.

A pull request that noticeably changes what the user sees gets screenshots of the result. That
means a new screen or element, a reworked layout, a theme change, or anything else a reviewer
would only judge by looking at it. When the change alters something that already exists, show it
before and after. The images go below the list with no heading. A small spacing nudge or a change
nobody can see needs none.

## Changelog

`CHANGELOG.md` follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Add to
`## [Unreleased]` as features land, under `Added`, `Changed` or `Fixed`. Each entry is one short
line saying what someone using Musicat can now do. Leave out implementation details and any work
no user can observe.
