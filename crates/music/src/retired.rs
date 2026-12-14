//! What the providers Musicat no longer has left on this device, and the sweep that removes it
//! after an upgrade: their sign-ins, their cached and downloaded tracks, Spotify's Soloist player
//! and the Widevine module. What counts is decided by a fixed list of slugs, never by what is
//! not recognised, so a remaining provider's, the Musicat account's or the vault key's files are
//! never touched.

use std::path::{Path, PathBuf};

use crate::credentials;

/// The slugs of the providers Musicat no longer has. Every account of one kept its folders under
/// its slug, or under its slug with a suffix as in `plex-19a3f2b1c4d`.
const SLUGS: &[&str] = &[
    "apple", "deezer", "jellyfin", "plex", "spotify", "subsonic", "tidal",
];
/// Spotify's headless player, whose binary, pairing keys and audio were kept apart.
const PLAYER: &str = "soloist";
/// The folder the Widevine module was fetched into.
const CDM: &str = "widevine";

/// Whether `slug`, or the account slug it is one of, belongs to a retired provider.
pub fn is_retired(slug: &str) -> bool {
    SLUGS.contains(&credentials::kind(slug))
}

/// The retired data still on disk in this instance's folders, which the sweep could not remove
/// or has not reached yet.
pub fn folders() -> Vec<PathBuf> {
    Places::current().leftovers()
}

/// Removes every retired folder in this instance's folders and answers the ones it could not.
/// A folder that is already gone counts as removed, so a second run finds nothing. It touches
/// the disk, so call it off the main thread.
pub fn sweep() -> Vec<PathBuf> {
    Places::current().sweep()
}

/// The folders of one instance that retired data can be in.
struct Places {
    /// The cache root, which held Soloist's audio, the Widevine module and the sign-ins of
    /// builds older than the accounts folder.
    cache: PathBuf,
    /// The data root, which held Soloist's binary.
    data: PathBuf,
    /// The folder of every provider's sign-ins.
    accounts: PathBuf,
    /// The vault's cache of played tracks, one folder per provider and scope.
    vault: PathBuf,
    /// The downloads, one folder per provider and scope.
    downloads: PathBuf,
}

impl Places {
    fn current() -> Self {
        let instance = instance::Instance::current();
        Self {
            cache: credentials::root(),
            data: dirs::data_local_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join(instance.folder()),
            accounts: credentials::accounts(),
            vault: crate::vault::standard_root(),
            downloads: crate::vault::pinned_root(),
        }
    }

    /// The retired folders on disk, each once. On Windows the cache and data roots are one
    /// folder, so Soloist's folder there is named twice.
    fn leftovers(&self) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = [&self.accounts, &self.vault, &self.downloads]
            .into_iter()
            .flat_map(|root| retired_in(root))
            .chain(SLUGS.iter().map(|slug| self.cache.join(slug)))
            .chain([
                self.cache.join(PLAYER),
                self.data.join(PLAYER),
                self.cache.join(CDM),
            ])
            .filter(|folder| is_folder(folder))
            .collect();
        found.sort();
        found.dedup();
        found
    }

    fn sweep(&self) -> Vec<PathBuf> {
        let mut kept = Vec::new();
        for folder in self.leftovers() {
            match std::fs::remove_dir_all(&folder) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    log::warn!("retired: cannot remove a retired folder: {}", error.kind());
                    kept.push(folder);
                }
            }
        }
        if kept.is_empty() {
            log::debug!("retired: nothing left of the retired providers");
        }
        kept
    }
}

/// The folders directly under `root` named by a retired provider's slug.
fn retired_in(root: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_str().is_some_and(is_retired))
        .map(|entry| entry.path())
        .collect()
}

/// Whether `path` is a real folder. A link is left alone, since what it points at was never
/// Musicat's to remove.
fn is_folder(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sweep_removes_only_retired_data_and_finds_nothing_the_second_time() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let places = Places {
            cache: root.join("cache"),
            data: root.join("data"),
            accounts: root.join("data/accounts"),
            vault: root.join("cache/vault"),
            downloads: root.join("data/downloads"),
        };
        let retired = [
            "data/accounts/spotify/soloist",
            "data/accounts/plex-19a3f2b1c4d",
            "data/accounts/subsonic",
            "cache/vault/deezer",
            "cache/vault/jellyfin-0a1b2c3d4e5f6a7b",
            "data/downloads/subsonic/.index",
            "data/downloads/plex-9f8e7d6c5b4a3921",
            "cache/tidal",
            "cache/soloist",
            "cache/widevine/4.10",
            "data/soloist",
        ];
        let kept = [
            "data/accounts/youtube",
            "data/accounts/musicat",
            "cache/vault/youtube",
            "cache/vault/musicat-account",
            "cache/vault/musicat-account-0a1b2c3d4e5f6a7b",
            "cache/vault/.forgotten-0a1b2c3d4e5f6a7b",
            "data/downloads/youtube",
            "data/downloads/soundcloud",
            "data/downloads/musicat-account-0a1b2c3d4e5f6a7b",
            "data/downloads/local",
            "cache/youtube",
            "cache/artwork",
            "data/spotify-export",
        ];
        for folder in retired.iter().chain(&kept) {
            std::fs::create_dir_all(root.join(folder)).unwrap();
            std::fs::write(root.join(folder).join("file"), b"").unwrap();
        }
        std::fs::write(root.join("data/vault.key"), b"").unwrap();
        std::fs::write(root.join("data/accounts/spotify.json"), b"").unwrap();

        assert!(places.sweep().is_empty());
        for folder in retired {
            assert!(!root.join(folder).exists(), "{folder} stayed");
        }
        for folder in kept {
            assert!(root.join(folder).join("file").exists(), "{folder} went");
        }
        assert!(root.join("data/vault.key").exists());
        assert!(root.join("data/accounts/spotify.json").exists());
        assert!(places.leftovers().is_empty());
        assert!(places.sweep().is_empty());
    }
}
