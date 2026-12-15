//! The `settings.json` an older Musicat kept, moved once into `settings.toml`. The old file is
//! kept, byte for byte, as `settings.json.old` before `settings.toml` is written, so it is never
//! read again and stays as a backup of what was moved. A link is kept as a file holding what it
//! pointed at.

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

/// Moves the `settings.json` beside `path`, the settings file, over into it. `None` when there is
/// no legacy file. A legacy file that cannot be read, a link to a file that is gone included, or
/// that does not parse, stays where it is, nothing is written, and the error says why, so the
/// next launch tries again. Once its values read, they come back even when the backup or
/// `settings.toml` cannot be written, or a `settings.toml` appeared meanwhile, which is kept; the
/// legacy file then stays in place and nothing is left beside it.
pub(super) fn import(path: &Path) -> Result<Option<Imported>> {
    let old = path.with_file_name(LEGACY_FILE);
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
    let values = read(&bytes)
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
    let backup = match keep(&old, &bytes) {
        Ok(backup) => backup,
        Err(error) => {
            log::error!(
                "settings: cannot back up {}, keeping it until a later launch: {error}",
                old.display()
            );
            return Ok(Some(Imported { values, disk: None }));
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
        return Ok(Some(Imported { values, disk: None }));
    }
    match backup {
        Some(backup) => match fs::remove_file(&old) {
            Ok(()) => log::info!(
                "settings: moved {} over to {}, keeping the original as {}",
                old.display(),
                path.display(),
                backup.display()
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
    Ok(Some(Imported {
        values,
        disk: Some(text.into_bytes()),
    }))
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

/// Keeps the legacy file under the first free backup name, beside where it stays until the
/// caller removes it, and hands back that name. A file is linked there; a link, such as one into
/// the Nix store, is kept as a file holding `bytes`, the text that was moved over, since what it
/// points at can change or disappear. A name taken meanwhile is skipped, never replaced. `None`
/// when every name is taken by a plain file's earlier backups, which leaves the file itself as
/// the backup; a link then fails, since it holds nothing that lasts.
fn keep(old: &Path, bytes: &[u8]) -> std::io::Result<Option<PathBuf>> {
    let linked = fs::symlink_metadata(old)?.file_type().is_symlink();
    for backup in backup_paths(old) {
        let made = match linked {
            true => copy(&backup, bytes),
            false => match fs::hard_link(old, &backup) {
                // a file system without hard links gets a copy
                Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                    copy(&backup, bytes)
                }
                made => made,
            },
        };
        match made {
            Ok(()) => {
                sync_folder(&backup);
                return Ok(Some(backup));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    match linked {
        true => Err(std::io::Error::other("every backup name is taken")),
        false => Ok(None),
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
        assert!(import(&path).unwrap().is_none());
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
