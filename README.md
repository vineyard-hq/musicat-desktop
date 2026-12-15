<div align="center">

# Musicat

[Run locally](#run-locally) · [Changelog](CHANGELOG.md) · [Roadmap](docs/ROADMAP.md)

[![CI](https://img.shields.io/github/actions/workflow/status/vineyard-hq/musicat-desktop/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/vineyard-hq/musicat-desktop/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-GPL--3.0--or--later-534dff?style=flat-square)](COPYING)

**A desktop music player for Windows, macOS and Linux.**

</div>

## Run locally

| Platform | Before you build |
| --- | --- |
| Windows | Install [Rust](https://rustup.rs/) and the **Desktop development with C++** workload in Visual Studio Build Tools. Open Developer PowerShell. |
| macOS | Install Xcode and [Rust](https://rustup.rs/). |
| Linux | Run `nix develop` in the repository root to load Rust and the native dependencies. |

Run this command from the repository root.

```sh
cargo run --locked --release --package musicat-desktop
```

If your account disappears after an update, **check for offline downloads or an
unfinished sign-out before signing in again**. A new sign-in can replace the old
credential. See [Recover a saved sign-in](docs/ARCHITECTURE.md#recover-a-saved-sign-in).

To reconnect, use a build that targets `https://api.musicat.studio`, remove any
outdated `MUSICAT_API_URL` override and restart. Sign in through your browser if prompted.

## Linux

Musicat plays through ALSA, so on a desktop running a sound server it needs the ALSA plugin for
that server:

| Sound server | Arch | Debian and Ubuntu | Fedora |
| --- | --- | --- | --- |
| PipeWire | `pipewire-alsa` | `pipewire-alsa` | `pipewire-alsa` |
| PulseAudio | `pulseaudio-alsa` | `libasound2-plugins` | `alsa-plugins-pulseaudio` |

Signing in to YouTube Music in a browser window needs WebKitGTK 4.1: `webkit2gtk-4.1` on Arch,
`libwebkit2gtk-4.1-0` on Debian and Ubuntu, and `webkit2gtk4.1` on Fedora. Without it, paste your
cookies instead.

## Contributing

Read the [contributing guide](.github/CONTRIBUTING.md), then see the
[desktop architecture](docs/ARCHITECTURE.md) and [build and test commands](AGENTS.md#building-and-checks).
For language support, see [translation coverage](docs/TRANSLATIONS.md).

## License

Musicat is based on [Sonora](https://github.com/sonorahq/sonora), Copyright (C) 2026 Sonora
Contributors, and is licensed under the [GNU General Public License, version 3 or later](COPYING).
See [third-party notices](docs/THIRD-PARTY.md) for the licences of bundled fonts, icons and dependencies.
