<div align="center">

# Musicat

[Run locally](#run-locally) · [Changelog](CHANGELOG.md) · [Roadmap](docs/ROADMAP.md)

[![CI](https://img.shields.io/github/actions/workflow/status/vineyard-hq/musicat-desktop/ci.yml?branch=main&style=flat-square&label=CI)](https://github.com/vineyard-hq/musicat-desktop/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-GPL--3.0--or--later-534dff?style=flat-square)](COPYING)

**Play local files, YouTube Music and SoundCloud on Windows, macOS and Linux.**

</div>

## Run locally

| Platform | Before you build |
| --- | --- |
| Windows | Install [Rust](https://rustup.rs/) and the **Desktop development with C++** workload in Visual Studio Build Tools. Open Developer PowerShell. |
| macOS | Install Xcode and [Rust](https://rustup.rs/). |
| Linux | Run `nix develop` in the repository root to load Rust and the native dependencies. |

Run this command from the repository root to use your usual Musicat profile.
For a separate development profile, omit `--release`.

```sh
cargo run --locked --release --package musicat-desktop
```

If an update leaves you signed out, [check your saved sign-in](docs/ARCHITECTURE.md#recover-a-saved-sign-in)
before signing in again.

## Linux

<details>
<summary>Packages for audio and YouTube Music sign-in</summary>

Install the ALSA plugin for your sound server. For YouTube Music sign-in,
install WebKitGTK to use the in-app browser or paste cookies instead.

| Distribution | PipeWire | PulseAudio | WebKitGTK 4.1 |
| --- | --- | --- | --- |
| Arch | `pipewire-alsa` | `pulseaudio-alsa` | `webkit2gtk-4.1` |
| Debian and Ubuntu | `pipewire-alsa` | `libasound2-plugins` | `libwebkit2gtk-4.1-0` |
| Fedora | `pipewire-alsa` | `alsa-plugins-pulseaudio` | `webkit2gtk4.1` |

</details>

## Contributing

[Contributing guide](.github/CONTRIBUTING.md) · [Architecture](docs/ARCHITECTURE.md) · [Build and test](AGENTS.md#building-and-checks) · [Translations](docs/TRANSLATIONS.md)

## License

Musicat is based on [Sonora](https://github.com/sonorahq/sonora), Copyright (C) 2026 Sonora
Contributors, and is licensed under the [GNU General Public License, version 3 or later](COPYING).
See [third-party notices](docs/THIRD-PARTY.md) for the licences of bundled fonts, icons and dependencies.
