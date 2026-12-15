//! The `settings.json` an older Musicat kept, moved once into `settings.toml`. The bytes read are
//! kept as a new private file, `settings.json.old`, before `settings.toml` is written, so they
//! stay as a backup of what was moved even when the legacy file changes afterwards. The legacy
//! file is then taken away only when it is still what was read; anything that replaced it
//! meanwhile stays where it is.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use music::Quality;

use super::{Publish, Values, file, write_settings};

/// The file an older Musicat kept its preferences in, beside `settings.toml`.
pub(super) const LEGACY_FILE: &str = "settings.json";
/// What the legacy file is kept as once it has been moved over. A name already taken gets a
/// number after it, so an earlier backup is never replaced.
const IMPORTED_FILE: &str = "settings.json.old";
/// How many numbered backup names are tried before the legacy file is left where it is.
const BACKUP_NAMES: usize = 100;

/// What moving the legacy file over produced: the settled preferences, and the text
/// `settings.toml` holds now, or `None` when it could not be written. The legacy file then stays
/// where it is with no backup beside it, for the next launch to move over.
pub(super) struct Imported {
    pub values: Values,
    pub disk: Option<Vec<u8>>,
}

/// The legacy file as it was read: its bytes, and where it pointed when it was a link.
struct Legacy {
    bytes: Vec<u8>,
    link: Option<PathBuf>,
}

/// What became of the legacy file once `settings.toml` was written.
#[derive(Debug, PartialEq, Eq)]
enum Retired {
    /// It was still what was read, and is gone.
    Removed,
    /// Something replaced it after it was read, so that is back under its own name, untouched.
    Replaced,
    /// Something replaced it after it was read and could not be put back without replacing
    /// something newer still, so it waits under this name.
    Aside(PathBuf),
}

/// Moves the `settings.json` beside `path`, the settings file, over into it. `None` when there is
/// no legacy file. A legacy file that cannot be read, a link to a file that is gone included, or
/// that does not parse, stays where it is, nothing is written, and the error says why, so the
/// next launch tries again. Once its values read, they come back even when the backup or
/// `settings.toml` cannot be written, or a `settings.toml` appeared meanwhile, which is kept; the
/// legacy file then stays in place and nothing is left beside it.
pub(super) fn import(path: &Path) -> Result<Option<Imported>> {
    let old = path.with_file_name(LEGACY_FILE);
    // the link is noted before the read, so a link swapped in between is never taken for ours
    let link = fs::read_link(&old).ok();
    let bytes = match fs::read(&old) {
        Ok(bytes) => bytes,
        // a link whose target is missing, such as a store path not built yet, still names
        // settings to move over, and a fresh settings file would hide them for good
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && fs::symlink_metadata(&old).is_err() =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", old.display())),
    };
    move_over(path, &old, &Legacy { bytes, link }).map(Some)
}

/// Moves `legacy`, read from `old`, over into `path`. What is kept and removed is decided by what
/// was read, never by what `old` holds by now, since another program may have replaced it.
fn move_over(path: &Path, old: &Path, legacy: &Legacy) -> Result<Imported> {
    let values = read(&legacy.bytes)
        .with_context(|| format!("cannot read {}", old.display()))?
        .settled();
    let text = file::write(&values, "").context("cannot lay the settings out")?;
    let moved = file::read(&text)
        .map(Values::settled)
        .is_ok_and(|read| kept(&read) == kept(&values));
    anyhow::ensure!(
        moved,
        "cannot move {} over without losing a setting",
        old.display()
    );

    // the backup is durable before settings.toml exists, since from then on the legacy file is
    // never read again and a link may lose what it points at
    let backup = match keep(old, legacy) {
        Ok(backup) => backup,
        Err(error) => {
            log::error!(
                "settings: cannot back up {}, keeping it until a later launch: {error}",
                old.display()
            );
            return Ok(Imported { values, disk: None });
        }
    };
    if let Err(error) = write_settings(path, text.as_bytes(), Publish::New) {
        log::error!(
            "settings: cannot write {}, keeping {} until a later launch: {error:#}",
            path.display(),
            old.display()
        );
        // the legacy file stays, so a later launch makes the backup again
        if let Some(backup) = &backup
            && let Err(error) = fs::remove_file(backup)
        {
            log::warn!("settings: cannot remove {}: {error}", backup.display());
        }
        return Ok(Imported { values, disk: None });
    }
    match backup {
        Some(backup) => match retire(old, legacy) {
            Ok(Retired::Removed) => log::info!(
                "settings: moved {} over to {}, keeping the original as {}",
                old.display(),
                path.display(),
                backup.display()
            ),
            Ok(Retired::Replaced) => log::warn!(
                "settings: moved {} over to {}, kept as {}, and left the newer file in its place",
                old.display(),
                path.display(),
                backup.display()
            ),
            Ok(Retired::Aside(aside)) => log::warn!(
                "settings: moved {} over to {}, kept as {}, and left the newer file as {}",
                old.display(),
                path.display(),
                backup.display(),
                aside.display()
            ),
            Err(error) => log::warn!(
                "settings: moved {} over to {}, kept as {}, but cannot remove it: {error}",
                old.display(),
                path.display(),
                backup.display()
            ),
        },
        None => log::warn!(
            "settings: moved {} over to {} and left it in place, since every backup name is taken",
            old.display(),
            path.display()
        ),
    }
    Ok(Imported {
        values,
        disk: Some(text.into_bytes()),
    })
}

/// Logs a legacy file found beside a settings file that already reads, such as one an older
/// Musicat wrote after the move. It is left alone and never read.
pub(super) fn note_leftover(path: &Path) {
    let old = path.with_file_name(LEGACY_FILE);
    if fs::symlink_metadata(&old).is_ok() {
        log::info!(
            "settings: ignoring {}, since {} holds the settings",
            old.display(),
            path.display()
        );
    }
}

/// Reads the legacy file as every earlier Musicat did: an empty file is a fresh start, and a list
/// of lyrics sources or a stream level saved before Musicat offered them is brought up to date
/// once.
fn read(bytes: &[u8]) -> serde_json::Result<Values> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Values::default());
    }
    serde_json::from_slice::<Values>(bytes)
        .map(offer_new_lyrics)
        .map(keep_musicat_upload)
}

/// What of `values` the settings file keeps, to check that nothing is lost on the way over.
fn kept(values: &Values) -> Option<serde_json::Value> {
    let mut json = file::json(values).ok()?;
    let fields = json.as_object_mut()?;
    fields.retain(|key, _| !file::left_out(key));
    Some(json)
}

/// Keeps `legacy.bytes`, the text that was moved over, as a new private file under the first
/// free backup name beside `old`, and hands back that name. It is always a copy of what was read,
/// never a link to `old`, so whatever `old` holds or becomes later cannot change it. A name taken
/// meanwhile is skipped, never replaced. `None` when every name is taken by earlier backups,
/// which leaves a plain file itself as the backup; a link then fails, since it holds nothing that
/// lasts.
fn keep(old: &Path, legacy: &Legacy) -> std::io::Result<Option<PathBuf>> {
    for backup in backup_paths(old) {
        match copy(&backup, &legacy.bytes) {
            Ok(()) => {
                sync_folder(&backup);
                return Ok(Some(backup));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    match legacy.link {
        Some(_) => Err(std::io::Error::other("every backup name is taken")),
        None => Ok(None),
    }
}

/// Takes `old` away once its backup and `settings.toml` are written, but only while it is still
/// what was read: the same link, or a file holding the same bytes. It is first moved under a
/// fresh hidden name in the same folder, so nothing can replace it between the check and the
/// removal and a relative link still points where it did. Anything else found there was put
/// there after the read, and goes back under its own name without replacing a file newer still.
fn retire(old: &Path, legacy: &Legacy) -> std::io::Result<Retired> {
    let folder = old.parent().unwrap_or_else(|| Path::new("."));
    // the placeholder reserves a name no other program writes to, and the move replaces it; it
    // is kept before anything moves onto it, so no failure later can remove what was moved
    let aside = tempfile::Builder::new()
        .prefix(".settings.json.")
        .tempfile_in(folder)?
        .into_temp_path()
        .keep()
        .map_err(|error| error.error)?;
    if let Err(error) = fs::rename(old, &aside) {
        if let Err(error) = fs::remove_file(&aside) {
            log::debug!("settings: cannot remove {}: {error}", aside.display());
        }
        return Err(error);
    }
    settle(old, aside, legacy)
}

/// Decides what becomes of `aside`, where `old` was just moved: removed when it is still what
/// was read, otherwise put back under `old` when nothing is there, or left where it is. Whatever
/// fails, a file that is not what was read is never removed.
fn settle(old: &Path, aside: PathBuf, legacy: &Legacy) -> std::io::Result<Retired> {
    let same = match &legacy.link {
        Some(link) => fs::read_link(&aside).is_ok_and(|now| &now == link),
        None => {
            !fs::symlink_metadata(&aside).is_ok_and(|now| now.file_type().is_symlink())
                && fs::read(&aside).is_ok_and(|now| now == legacy.bytes)
        }
    };
    if same {
        fs::remove_file(&aside)?;
        sync_folder(old);
        return Ok(Retired::Removed);
    }
    // a hard link puts it back only where nothing is, unlike a move, which replaces
    match fs::hard_link(&aside, old) {
        Ok(()) => {
            if let Err(error) = fs::remove_file(&aside) {
                log::debug!("settings: cannot remove {}: {error}", aside.display());
            }
            sync_folder(old);
            Ok(Retired::Replaced)
        }
        Err(error) => {
            log::debug!("settings: cannot put a newer settings.json back: {error}");
            sync_folder(old);
            Ok(Retired::Aside(aside))
        }
    }
}

/// Writes `bytes` to a new file at `backup` and syncs it. On unix only the owner may read it from
/// the moment it exists, since an older Musicat kept scrobbling keys in the legacy file. A file
/// already there is never replaced.
fn copy(backup: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(backup)?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        _ = fs::remove_file(backup);
        return Err(error);
    }
    Ok(())
}

/// Syncs the folder holding `path`, so a new name in it survives a crash. Best effort.
fn sync_folder(path: &Path) {
    #[cfg(unix)]
    if let Some(folder) = path.parent()
        && let Err(error) = fs::File::open(folder).and_then(|folder| folder.sync_all())
    {
        log::debug!("settings: cannot sync {}: {error}", folder.display());
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// The names to keep the legacy file under, in the order they are tried.
fn backup_paths(old: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    (0..BACKUP_NAMES).map(|number| match number {
        0 => old.with_file_name(IMPORTED_FILE),
        number => old.with_file_name(format!("{IMPORTED_FILE}.{number}")),
    })
}

/// Puts a stream level saved before Musicat offered levels back to the default once, which plays
/// Musicat's upload as every earlier build did. A level picked afterwards is kept.
fn keep_musicat_upload(mut values: Values) -> Values {
    if !values.musicat_levels_offered {
        values.stream_quality = Quality::default().id().to_owned();
        values.musicat_levels_offered = true;
    }
    values
}

/// Offer Musicat lyrics once when upgrading a saved list, respecting later opt-outs.
fn offer_new_lyrics(mut values: Values) -> Values {
    if !values.musicat_lyrics_offered {
        values.musicat_lyrics_offered = true;
        if !values.lyrics_providers.iter().any(|name| name == "Musicat") {
            values.lyrics_providers.push("Musicat".to_owned());
        }
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTINGS: &str = "settings.toml";

    fn legacy(directory: &Path, text: &str) {
        fs::write(directory.join(LEGACY_FILE), text).unwrap();
    }

    /// The hidden names a move left behind in `directory`.
    fn set_aside(directory: &Path) -> Vec<PathBuf> {
        fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(".settings.json."))
            })
            .collect()
    }

    /// Links `link` to `target`, or `false` where this account may not make links.
    fn link(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(target, link);
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(target, link);
        match linked {
            Ok(()) => true,
            Err(error) => {
                // creating links needs a privilege some Windows accounts lack
                eprintln!("skipped, cannot create a link: {error}");
                false
            }
        }
    }

    #[test]
    fn an_old_settings_json_moves_over_once_and_stays_as_a_backup() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(SETTINGS);
        let original = r##"{
            "gapless": false,
            "stay_awake": true,
            "musicat_lyrics_offered": true,
            "musicat_levels_offered": true,
            "stream_quality": "high",
            "keybinds": {"play-pause": ["space"]},
            "local_folders": ["/music"],
            "appearance": {"font_size": 15.5, "transparent": true, "theme_overrides": {"background": "#000000"}},
            "unknown_key": 1
        }"##;
        legacy(directory.path(), original);

        let imported = import(&path).unwrap().expect("moved over");
        assert!(!imported.values.gapless);
        assert_eq!(imported.values.stream_quality, "high");
        assert_eq!(imported.values.appearance.font_size, 15.5);
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(imported.disk.as_deref(), Some(text.as_bytes()));
        assert!(text.starts_with(file::HEADER), "{text}");
        assert!(text.contains("[playback]\ngapless = false"), "{text}");
        assert!(text.contains("[window]\ntransparent = true"), "{text}");
        assert!(text.contains("background = \"#000000\""), "{text}");
        assert!(!text.contains("stay_awake"), "{text}");
        assert!(!text.contains("offered"), "{text}");

        assert!(!directory.path().join(LEGACY_FILE).exists());
        let backup = fs::read_to_string(directory.path().join(IMPORTED_FILE)).unwrap();
        assert_eq!(backup, original);
        assert_eq!(set_aside(directory.path()), Vec::<PathBuf>::new());
        assert!(import(&path).unwrap().is_none());
    }

    #[test]
    fn a_settings_json_replaced_after_it_was_read_is_backed_up_as_read_and_left_alone() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(SETTINGS);
        let old = directory.path().join(LEGACY_FILE);
        let read = r#"{"gapless": false}"#;
        // another program replaced the file between the read and the move
        fs::write(&old, r#"{"gapless": true, "stay_awake": true}"#).unwrap();
        let legacy = Legacy {
            bytes: read.as_bytes().to_vec(),
            link: None,
        };

        let imported = move_over(&path, &old, &legacy).unwrap();
        assert!(!imported.values.gapless);
        assert!(imported.disk.is_some());
        let backup = directory.path().join(IMPORTED_FILE);
        assert_eq!(fs::read_to_string(&backup).unwrap(), read);
        assert_eq!(
            fs::read_to_string(&old).unwrap(),
            r#"{"gapless": true, "stay_awake": true}"#
        );
        assert_eq!(set_aside(directory.path()), Vec::<PathBuf>::new());

        // the backup shares nothing with the file left in place
        fs::write(&old, "changed again").unwrap();
        assert_eq!(fs::read_to_string(&backup).unwrap(), read);
    }

    #[test]
    fn a_settings_json_still_as_read_is_removed() {
        let directory = tempfile::tempdir().unwrap();
        let old = directory.path().join(LEGACY_FILE);
        fs::write(&old, "read").unwrap();
        let legacy = Legacy {
            bytes: b"read".to_vec(),
            link: None,
        };

        assert_eq!(retire(&old, &legacy).unwrap(), Retired::Removed);
        assert!(fs::symlink_metadata(&old).is_err());
        assert_eq!(set_aside(directory.path()), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_newer_settings_json_that_cannot_be_put_back_stays_aside() {
        let directory = tempfile::tempdir().unwrap();
        let old = directory.path().join(LEGACY_FILE);
        let aside = directory.path().join(".settings.json.moved");
        // what was moved aside is newer than what was read, and something newer still took the
        // name meanwhile, so putting it back fails
        fs::write(&aside, "newer").unwrap();
        fs::write(&old, "newest").unwrap();
        let legacy = Legacy {
            bytes: b"read".to_vec(),
            link: None,
        };

        assert_eq!(
            settle(&old, aside.clone(), &legacy).unwrap(),
            Retired::Aside(aside.clone())
        );
        assert_eq!(fs::read_to_string(&aside).unwrap(), "newer");
        assert_eq!(fs::read_to_string(&old).unwrap(), "newest");
    }

    #[test]
    fn a_settings_json_that_cannot_be_moved_aside_leaves_nothing_behind() {
        let directory = tempfile::tempdir().unwrap();
        let old = directory.path().join(LEGACY_FILE);
        let legacy = Legacy {
            bytes: b"read".to_vec(),
            link: None,
        };

        assert!(retire(&old, &legacy).is_err());
        assert_eq!(set_aside(directory.path()), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_link_swapped_after_it_was_read_is_put_back() {
        let directory = tempfile::tempdir().unwrap();
        let old = directory.path().join(LEGACY_FILE);
        let first = directory.path().join("first.json");
        let second = directory.path().join("second.json");
        fs::write(&first, "first").unwrap();
        fs::write(&second, "second").unwrap();
        if !link(&second, &old) {
            return;
        }
        let legacy = Legacy {
            bytes: b"first".to_vec(),
            link: Some(first.clone()),
        };

        let retired = retire(&old, &legacy).unwrap();
        match retired {
            Retired::Replaced => assert_eq!(fs::read_link(&old).unwrap(), second),
            // a platform that cannot hard link a link keeps it aside instead
            Retired::Aside(aside) => assert_eq!(fs::read_link(aside).unwrap(), second),
            Retired::Removed => panic!("removed a link it never read"),
        }
        assert_eq!(fs::read_to_string(&first).unwrap(), "first");
        assert_eq!(fs::read_to_string(&second).unwrap(), "second");
    }

    #[test]
    fn an_earlier_backup_is_never_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(SETTINGS);
        fs::write(directory.path().join(IMPORTED_FILE), "earlier").unwrap();
        legacy(directory.path(), r#"{"gapless": false}"#);

        import(&path).unwrap().expect("moved over");
        let earlier = fs::read_to_string(directory.path().join(IMPORTED_FILE)).unwrap();
        assert_eq!(earlier, "earlier");
        let numbered = directory.path().join(format!("{IMPORTED_FILE}.1"));
        assert_eq!(
            fs::read_to_string(numbered).unwrap(),
            r#"{"gapless": false}"#
        );
    }

    #[test]
    fn a_broken_settings_json_stays_and_nothing_is_written() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(SETTINGS);
        legacy(directory.path(), "{\n  \"gapless\": false,\n  broken");

        let error = import(&path).err().expect("refused");
        assert!(format!("{error:#}").contains("line 3"), "{error:#}");
        assert!(directory.path().join(LEGACY_FILE).exists());
        assert!(!directory.path().join(IMPORTED_FILE).exists());
        assert!(!path.exists());
    }

    #[test]
    fn panels_set_empty_in_settings_json_move_over() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(SETTINGS);
        legacy(directory.path(), r#"{"panels": {}}"#);

        let imported = import(&path).unwrap().expect("moved over");
        assert_eq!(imported.values.panels, Some(Default::default()));
        assert!(fs::read_to_string(&path).unwrap().contains("[panels]"));
        assert!(directory.path().join(IMPORTED_FILE).exists());
    }

    #[test]
    fn an_empty_settings_json_moves_over_as_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(SETTINGS);
        legacy(directory.path(), "\u{feff}\n  \n");

        let imported = import(&path).unwrap().expect("moved over");
        assert_eq!(fs::read_to_string(&path).unwrap(), file::HEADER);
        let defaults = Values::default().settled();
        assert_eq!(kept(&imported.values), kept(&defaults));
        assert!(directory.path().join(IMPORTED_FILE).exists());
    }

    #[test]
    fn settings_saved_before_musicat_lyrics_and_levels_are_brought_up_to_date_once() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(SETTINGS);
        legacy(
            directory.path(),
            r#"{"lyrics_providers": ["LrcLib"], "stream_quality": "high"}"#,
        );

        let imported = import(&path).unwrap().expect("moved over");
        assert_eq!(imported.values.lyrics_providers, ["LrcLib", "Musicat"]);
        assert_eq!(imported.values.stream_quality, Quality::default().id());

        let mut values = file::read(&fs::read_to_string(&path).unwrap())
            .unwrap()
            .settled();
        assert_eq!(values.lyrics_providers, ["LrcLib", "Musicat"]);
        values.lyrics_providers.retain(|name| name != "Musicat");
        let text = file::write(&values, &fs::read_to_string(&path).unwrap()).unwrap();
        let values = file::read(&text).unwrap().settled();
        assert_eq!(values.lyrics_providers, ["LrcLib"]);
    }

    #[test]
    fn a_linked_settings_json_is_kept_as_the_bytes_it_pointed_at() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(SETTINGS);
        let target = directory.path().join("store-settings.json");
        let original = r#"{"gapless": false}"#;
        fs::write(&target, original).unwrap();
        if !link(&target, &directory.path().join(LEGACY_FILE)) {
            return;
        }

        import(&path).unwrap().expect("moved over");
        // the place the link pointed at changes, as a store path does once it is collected
        fs::remove_file(&target).unwrap();
        let backup = directory.path().join(IMPORTED_FILE);
        let metadata = fs::symlink_metadata(&backup).unwrap();
        assert!(!metadata.file_type().is_symlink());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(fs::read_to_string(&backup).unwrap(), original);
        assert!(fs::symlink_metadata(directory.path().join(LEGACY_FILE)).is_err());
        assert_eq!(set_aside(directory.path()), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_link_to_a_missing_settings_json_is_moved_over_once_it_is_there() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(SETTINGS);
        let target = directory.path().join("store-settings.json");
        if !link(&target, &directory.path().join(LEGACY_FILE)) {
            return;
        }

        assert!(import(&path).is_err());
        assert!(!path.exists());
        assert!(fs::symlink_metadata(directory.path().join(LEGACY_FILE)).is_ok());

        fs::write(&target, r#"{"gapless": false}"#).unwrap();
        let imported = import(&path).unwrap().expect("moved over");
        assert!(!imported.values.gapless);
        assert!(imported.disk.is_some());
    }

    #[test]
    fn a_linked_settings_json_that_cannot_be_backed_up_is_not_moved_over() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(SETTINGS);
        let target = directory.path().join("store-settings.json");
        fs::write(&target, r#"{"gapless": false}"#).unwrap();
        if !link(&target, &directory.path().join(LEGACY_FILE)) {
            return;
        }
        let old = directory.path().join(LEGACY_FILE);
        for backup in backup_paths(&old) {
            fs::write(backup, "earlier").unwrap();
        }

        let imported = import(&path).unwrap().expect("read");
        assert!(!imported.values.gapless);
        assert!(imported.disk.is_none());
        assert!(!path.exists());
        assert!(fs::symlink_metadata(&old).is_ok());
        for backup in backup_paths(&old) {
            assert_eq!(fs::read_to_string(backup).unwrap(), "earlier");
        }
    }

    #[test]
    fn a_settings_toml_that_appears_during_the_move_is_kept() {
        let directory = tempfile::tempdir().unwrap();
        // another Musicat wrote settings.toml after this one found none
        let path = directory.path().join(SETTINGS);
        fs::write(&path, "[playback]\nnormalisation = true\n").unwrap();
        legacy(directory.path(), r#"{"gapless": false}"#);

        let imported = import(&path).unwrap().expect("read");
        assert!(imported.disk.is_none());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[playback]\nnormalisation = true\n"
        );
        assert!(directory.path().join(LEGACY_FILE).exists());
        assert!(!directory.path().join(IMPORTED_FILE).exists());
    }

    #[test]
    fn a_settings_file_that_cannot_be_written_keeps_the_legacy_file() {
        let directory = tempfile::tempdir().unwrap();
        // a folder where the settings file should be makes the write fail
        let path = directory.path().join(SETTINGS);
        fs::create_dir(&path).unwrap();
        legacy(directory.path(), r#"{"gapless": false}"#);

        let imported = import(&path).unwrap().expect("read");
        assert!(!imported.values.gapless);
        assert!(imported.disk.is_none());
        assert!(directory.path().join(LEGACY_FILE).exists());
        assert!(!directory.path().join(IMPORTED_FILE).exists());
    }
}
