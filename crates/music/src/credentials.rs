use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once, PoisonError};

use anyhow::{Context as _, Result};

/// The file every provider keeps its sign-in under, inside its own accounts folder.
pub const FILE: &str = "credentials.json";

/// What each provider used to keep beside its sign-in in the cache folder, by slug. These files
/// move into the accounts folder on the first launch that finds them there.
const MOVED: &[(&str, &[&str])] = &[
    ("apple", &[FILE, "bearer.json"]),
    ("deezer", &[FILE]),
    ("spotify", &[FILE, "device-id"]),
    ("subsonic", &[FILE]),
    ("tidal", &[FILE]),
    ("youtube", &[FILE, "cookies.json"]),
];

/// What joins a provider's slug to the suffix that names one of its further accounts, as in
/// `subsonic-19a3f2b1c4d`. No provider's own slug contains it.
const SLOT: char = '-';

/// Runs the move out of the cache folder once per process, before the first provider looks.
static MIGRATION: Once = Once::new();

/// The slugs [`fresh`] handed out in this process. A slot has no folder until it signs in, so
/// this is what keeps two empty slots from sharing a slug.
static TAKEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Sonora's cache root, `$XDG_CACHE_HOME/sonora`, falling back to the temp dir. It holds only
/// what Sonora can fetch again, since cleaners and the system are free to empty it.
pub fn root() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(instance::Instance::current().folder())
}

/// A provider's own accounts folder, named by its slug, under `$XDG_DATA_HOME/sonora/accounts`.
/// The first call in a process moves the sign-ins an older Sonora left in the cache folder.
pub fn dir(slug: &str) -> PathBuf {
    MIGRATION.call_once(migrate);
    accounts().join(slug)
}

/// The slugs of the providers Musicat no longer has, whose sign-ins may still be on disk. Every
/// account of one is a folder named by its slug or by its slug with a [`SLOT`] suffix.
const RETIRED: &[&str] = &[
    "apple", "deezer", "jellyfin", "plex", "spotify", "subsonic", "tidal",
];

/// Existing private folders from the retired player and the retired providers' sign-ins. Reveal
/// them only on request, without opening credentials or triggering the sign-in migration.
pub fn retired_player_folders() -> Vec<PathBuf> {
    player_folders(&accounts(), &root())
}

fn player_folders(accounts: &Path, cache: &Path) -> Vec<PathBuf> {
    let mut signed_in: Vec<PathBuf> = std::fs::read_dir(accounts)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| RETIRED.contains(&kind(name)))
        })
        .map(|entry| entry.path())
        .filter(|folder| folder.is_dir())
        .collect();
    // Soloist's pairing folder sits inside the Spotify sign-in, so it shows with that one
    signed_in.sort();
    let media = cache.join("soloist");
    if media.is_dir() {
        signed_in.push(media);
    }
    signed_in
}

/// The provider a slug belongs to. A provider's first account goes by the provider's own slug,
/// and every further account by that slug with a suffix, so this strips the suffix.
pub fn kind(slug: &str) -> &str {
    slug.split_once(SLOT).map_or(slug, |(kind, _)| kind)
}

/// The slugs of the further accounts of provider `kind` that have a sign-in kept on disk, oldest
/// first. The provider's first account, under its own slug, is not among them.
pub fn slots(kind: &str) -> Vec<&'static str> {
    MIGRATION.call_once(migrate);
    let prefix = format!("{kind}{SLOT}");
    let Ok(entries) = std::fs::read_dir(accounts()) else {
        return Vec::new();
    };
    let mut found: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.len() > prefix.len() && name.starts_with(&prefix))
        .filter(|name| accounts().join(name).join(FILE).is_file())
        .collect();
    found.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    found.into_iter().map(leak).collect()
}

/// A slug for one more account of provider `kind` that no account folder uses yet. Its suffix
/// counts milliseconds, so [`slots`] lists accounts in the order they were added.
pub fn fresh(kind: &str) -> &'static str {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    let mut taken = TAKEN.lock().unwrap_or_else(PoisonError::into_inner);
    let mut stamp = now;
    loop {
        let slug = format!("{kind}{SLOT}{stamp:x}");
        if !accounts().join(&slug).exists() && !taken.contains(&slug) {
            taken.push(slug.clone());
            return leak(slug);
        }
        stamp += 1;
    }
}

/// Writes a credential file readable by the owner alone, creating its folder first. The bytes
/// go to a temporary file beside it that is synced and then renamed over the old one, so a
/// crash leaves either the old sign-in or the new one and never half of either. It fails when
/// the system names no data folder, rather than leaving credentials in the shared temp dir.
pub fn write(path: &Path, contents: &[u8]) -> Result<()> {
    let private = dirs::data_local_dir().context("cannot find a private folder for credentials")?;
    if !path.starts_with(&private) {
        anyhow::bail!("cannot store credentials outside the private data folder");
    }
    let parent = path.parent().context("cannot find the credential folder")?;
    create_private(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent).context("cannot stage credentials")?;
    file.write_all(contents)
        .context("cannot write credentials")?;
    file.as_file()
        .sync_all()
        .context("cannot sync credentials")?;
    file.persist(path)
        .map_err(std::io::Error::from)
        .context("cannot install credentials")?;
    sync_folder(parent);
    Ok(())
}

/// Restricts an existing credential file to its owner. A missing file is left alone.
pub fn secure(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!(
                "credentials: cannot restrict credential storage: {}",
                error.kind()
            );
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Deletes a credential file, treating one that is already gone as success.
pub fn remove(path: &Path) {
    if let Err(error) = std::fs::remove_file(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!(
            "credentials: cannot remove credential storage: {}",
            error.kind()
        );
    }
}

/// The folder that holds every provider's accounts folder. It falls back to the temp dir like
/// the cache root, and [`write`] refuses to store anything under that fallback.
fn accounts() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(instance::Instance::current().folder())
        .join("accounts")
}

/// Moves every file in [`MOVED`] from the cache folder into the accounts folder. A file already
/// in the accounts folder wins unless the cached one is newer, as after a run of an older Sonora.
/// The cached copy is deleted once the accounts folder has a current one, and a file that cannot
/// move stays where it is for the next launch to try again.
fn migrate() {
    let (old, new) = (root(), accounts());
    for (slug, files) in MOVED {
        for name in *files {
            let from = old.join(slug).join(name);
            let Ok(cached) = std::fs::metadata(&from) else {
                continue;
            };
            let to = new.join(slug).join(name);
            let current = std::fs::metadata(&to)
                .and_then(|kept| Ok(kept.modified()? >= cached.modified()?))
                .unwrap_or(false);
            if !current {
                let moved = std::fs::read(&from)
                    .context("cannot read legacy credentials")
                    .and_then(|body| write(&to, &body));
                if moved.is_err() {
                    log::warn!("credentials: cannot migrate legacy credentials");
                    continue;
                }
                log::info!("credentials: migrated legacy credentials");
            }
            remove(&from);
        }
        std::fs::remove_dir(old.join(slug)).ok();
    }
}

/// Creates a credential folder and the folders above it that are missing, open to the owner
/// alone on unix. A folder that already exists is restricted to its owner too.
fn create_private(folder: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        builder.mode(0o700);
        builder
            .create(folder)
            .context("cannot create the credential folder")?;
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))
            .context("cannot restrict the credential folder")?;
    }
    #[cfg(not(unix))]
    builder
        .create(folder)
        .context("cannot create the credential folder")?;
    Ok(())
}

/// Syncs a folder so a rename inside it survives a crash. Only unix can open a folder for this,
/// and a failure costs at most the latest write, so it is logged rather than returned.
fn sync_folder(folder: &Path) {
    #[cfg(unix)]
    if let Err(error) = std::fs::File::open(folder).and_then(|opened| opened.sync_all()) {
        log::debug!(
            "credentials: cannot sync credential storage: {}",
            error.kind()
        );
    }
    #[cfg(not(unix))]
    let _ = folder;
}

/// Gives a slug the static lifetime every provider's slug has. A process makes only a handful of
/// them, one per account slot.
fn leak(slug: String) -> &'static str {
    Box::leak(slug.into_boxed_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_credential_location_does_not_disclose_the_path() {
        let error = write(Path::new("private-user/account-secret"), b"").unwrap_err();
        let message = format!("{error:#}");
        assert!(!message.contains("private-user"));
        assert!(!message.contains("account-secret"));
    }

    #[test]
    fn cleanup_offers_only_retired_folders_in_this_instance() {
        let dir = tempfile::tempdir().unwrap();
        let accounts = dir.path().join("accounts");
        let cache = dir.path().join("cache");
        for kept in ["youtube", "musicat", "soundcloud", "local"] {
            std::fs::create_dir_all(accounts.join(kept)).unwrap();
        }
        assert!(player_folders(&accounts, &cache).is_empty());
        let media = cache.join("soloist");
        std::fs::create_dir_all(&media).unwrap();
        let plex = accounts.join("plex-19a3f2b1c4d");
        std::fs::create_dir_all(&plex).unwrap();
        assert_eq!(
            player_folders(&accounts, &cache),
            [plex.clone(), media.clone()]
        );
        let spotify = accounts.join("spotify");
        std::fs::create_dir_all(spotify.join("soloist")).unwrap();
        assert_eq!(player_folders(&accounts, &cache), [plex, spotify, media]);
    }
}
