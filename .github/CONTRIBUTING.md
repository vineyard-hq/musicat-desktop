# Contributing to Musicat

Before you build a feature, read the [roadmap](../docs/ROADMAP.md) for current priorities and the
[architecture guide](../docs/ARCHITECTURE.md) for how the pieces fit. When unsure, open an issue
first.

## Building

The executable is `musicat`, built by the `musicat-desktop` package. Use Nix where available. The dev shell has everything:

```sh
nix develop          # or: direnv allow
cargo run --locked --package musicat-desktop
```

Without Nix you need [rustup](https://rustup.rs), which picks up `rust-toolchain.toml`, plus a
C++ compiler, `cmake`, `pkg-config`, `mold`, and the development packages for ALSA, D-Bus,
fontconfig, libxkbcommon, libxcb, libX11 and SQLite. Running it also needs a Vulkan driver. Install
those from your package manager.

For hot reload, start Musicat through `dx` from the dev shell instead of `cargo run`:

```sh
dx serve --hot-patch --package musicat-desktop --features hot-reload
```

Saving a file patches the running debug build, and every window renders again with the new code
while the app keeps its state. Changing the fields of a struct that is already alive needs a full
restart, so press `r` in the dx console. The `dx` version has to match the `subsecond` crate
that gpui pins, currently 0.7.10.

Run `cargo fmt`, `cargo test --workspace` and `cargo clippy --workspace --all-targets` before you
open a pull request.

### Search benchmarks

The first command replays fixed search cases offline and prints the rankings. The second
measures median and 95th-percentile ranking time after warmup on synthetic libraries of
10,000 and 50,000 tracks.

```sh
cargo test --locked -p state --lib search::tests::replay -- --nocapture --test-threads=1
cargo test --locked -p state --lib --config 'profile.test.package.state.opt-level=2' search::tests::timing -- --ignored --nocapture --test-threads=1
```

Compare the same queries on the same machine under similar load. Timings exclude network
and UI work. They are informational and have no pass threshold.

## Pull requests

Open them against `main`. Commits follow [Conventional Commits](https://www.conventionalcommits.org/)
with no body, and any major user-facing changes should be mentioned under `## [Unreleased]` in
`CHANGELOG.md`. Keep each entry to one short line about what users can now do, without
implementation details.

Screenshots are required for any non-trivial change to what users see: a new screen or element,
a reworked layout, a new setting, a theme change, or anything a reviewer would only judge by
looking at it. When you change something that already exists, show it before and after. A pull
request without them will not be reviewed until they are added. A small spacing nudge or a
change nobody can see needs none.

## Translations

English must be present for every key. Other locales can lag behind, since a missing key falls back to English.
It's okay to machine-translate a language you don't speak. Run `scripts/i18n-coverage.py` afterwards to refresh
the table in [docs/TRANSLATIONS.md](../docs/TRANSLATIONS.md). `scripts/i18n-coverage.py ko` lists the keys Korean still lacks, and any key it keeps that
English no longer has, grouped by file.

## Accessibility

Musicat must stay usable with screen readers. Every interactive element needs a stable id, an
AccessKit role, and an accessible name resolved from Fluent in `render`; icon-only buttons take
their name from their tooltip, and list rows expose position and size of set. Run
`cargo test -p ui --test a11y_tree` and extend it when you add a primitive: it runs in CI on
every pull request, so a missing role or name fails the build. Roles on composed views have no
headless coverage yet, so new screens need a manual pass with a screen reader before merge.

## AI

Use whatever tools you like, but you must understand, review and test what you submit. PR descriptions,
issues and replies in discussions must be your own words. A generated summary of a small change is fine,
and so is AI proofreading or translation of text you wrote. Contributions that ignore this may be closed
without comment.

## License

Musicat is based on [Sonora](https://github.com/sonorahq/sonora) and is GPL-3.0-or-later. Your
contributions are licensed under the same terms.
