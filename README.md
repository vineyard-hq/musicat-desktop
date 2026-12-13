<div align="center">

# Musicat

[Run locally](#run-locally) · [Changelog](CHANGELOG.md) · [Privacy](docs/PRIVACY.md) · [Roadmap](docs/ROADMAP.md)

[![CI](https://img.shields.io/github/actions/workflow/status/vineyard-hq/musicat-desktop/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/vineyard-hq/musicat-desktop/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-GPL--3.0--or--later-534dff?style=flat-square)](COPYING)

**A desktop music player for Windows, macOS and Linux.**

Search YouTube Music, build playlists and follow along with synced lyrics.

</div>

Sign in to Musicat in your browser. You can listen without a Google account.
Your playlists, liked songs, saved albums and followed artists go with your Musicat account.
Your queue stays on this computer.

## Run locally

| Platform | Before you build |
| --- | --- |
| Windows | Install [Rust](https://rustup.rs/) and the **Desktop development with C++** workload in Visual Studio Build Tools. Open Developer PowerShell. |
| macOS | Install Xcode and [Rust](https://rustup.rs/). |
| Linux | Run `nix develop` in the repository root to load Rust and the native dependencies. |

Run this command from the repository root.

```sh
cargo run --locked --release --package sonora
```

The Cargo package is named `sonora`. When Musicat opens, choose **Continue in browser**.
No API key is required.

## Contributing

Read the [contributing guide](.github/CONTRIBUTING.md), then see the
[desktop architecture](docs/ARCHITECTURE.md) and [build and test commands](AGENTS.md#building-and-checks).
For language support, see [translation coverage](docs/TRANSLATIONS.md).

## License

Musicat is based on [Sonora](https://github.com/sonorahq/sonora), Copyright (C) 2026 Sonora
Contributors, and is licensed under the [GNU General Public License, version 3 or later](COPYING).
See [third-party notices](docs/THIRD-PARTY.md) for the licences of bundled fonts, icons and dependencies.
