//! Where a Musicat sign-in is kept between runs: one entry of this instance's own in the OS
//! keychain, holding the refresh token beside the issuer, client and API it was issued for and
//! the account it signs in to. A test instance keeps one entry for each issuer, client and API
//! it is run against, since builds of different branches may sign in to different services and
//! would otherwise take turns replacing each other's sign-in.
//!
//! Every change to the entry goes through one lock that also counts sign-ins and sign-outs, its
//! epoch. A refresh notes the epoch before it goes out and writes its rotated token back only if
//! the epoch is still the same, so a refresh that lands after a sign-out never brings the
//! sign-in back.

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
use keyring_core as keyring;
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use anyhow::{Context as _, Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::Config;

/// What the keychain entry is called after the instance's own name.
const ENTRY: &str = "musicat-account";
/// How many bytes of the service's digest name a test instance's entry for it.
const SLOT_BYTES: usize = 6;

/// A kept sign-in: the refresh token and everything it is bound to.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Record {
    pub(crate) issuer: String,
    pub(crate) client_id: String,
    pub(crate) api: String,
    /// The account's id in the Musicat API.
    pub(crate) id: String,
    /// The account's subject at the issuer.
    pub(crate) subject: String,
    pub(crate) refresh_token: String,
    /// Set before publishing a clear. A crash before keychain deletion must not
    /// make the old credential eligible for automatic or offline restore.
    #[serde(default)]
    pub(crate) signing_out: bool,
}

/// A guarded entry cannot deserialize as a sign-in in an older client. Only
/// the exact unpublished staging file permits rollback to the original record.
#[derive(Serialize, Deserialize)]
struct Guarded {
    staged: PathBuf,
    original: Record,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Saved {
    Guarded(Guarded),
    SignIn(Record),
}

/// Prints no field, so a record never carries its token or account into a log.
impl fmt::Debug for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Record").finish_non_exhaustive()
    }
}

impl Record {
    /// Whether the record was issued for the issuer, client and API `config` names. One kept
    /// for another of them is of no use to this run and is left alone.
    pub(crate) fn binds(&self, config: &Config) -> bool {
        self.issuer == config.issuer && self.client_id == config.client_id && self.api == config.api
    }
}

/// The keychain entry a sign-in is kept in, shared by every clone of a [`Config`].
#[derive(Clone)]
pub(crate) struct Store(Arc<Shelf>);

/// The entry's lock, its epoch, and the turn that lets one refresh go out at a time.
pub(crate) struct Shelf {
    backend: Backend,
    held: Mutex<Held>,
    /// Taken for the whole of a refresh, so two never spend the same refresh token.
    pub(crate) turn: tokio::sync::Mutex<()>,
}

enum Backend {
    /// This instance's entry in the OS keychain, by the name it is kept under.
    Keychain(String),
    /// An entry in memory, for tests that must not touch the person's keychain.
    #[cfg(test)]
    Memory,
}

#[derive(Default)]
struct Held {
    /// Moves on with every sign-in kept and every sign-out.
    epoch: u64,
    #[cfg(test)]
    memory: Option<Vec<u8>>,
    #[cfg(test)]
    reject_rollback: bool,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0.backend {
            Backend::Keychain(_) => "Store::Keychain",
            #[cfg(test)]
            Backend::Memory => "Store::Memory",
        })
    }
}

impl Store {
    /// This instance's keychain entry for the issuer, client and API given. Every config of
    /// the run that names the same entry shares it, and its epoch.
    pub(crate) fn keychain(issuer: &str, client_id: &str, api: &str) -> Self {
        static KEYCHAIN: OnceLock<Mutex<HashMap<String, Store>>> = OnceLock::new();
        let current = instance::Instance::current();
        let name = entry_name(current.folder(), current.is_own(), issuer, client_id, api);
        KEYCHAIN
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(name.clone())
            .or_insert_with(|| Self::new(Backend::Keychain(name)))
            .clone()
    }

    /// An entry of its own in memory.
    #[cfg(test)]
    pub(crate) fn memory() -> Self {
        Self::new(Backend::Memory)
    }

    fn new(backend: Backend) -> Self {
        Self(Arc::new(Shelf {
            backend,
            held: Mutex::default(),
            turn: tokio::sync::Mutex::new(()),
        }))
    }

    pub(crate) fn shelf(&self) -> &Shelf {
        &self.0
    }

    /// The epoch now. A sign-in noted under an older one has been replaced or signed out.
    pub(crate) fn epoch(&self) -> u64 {
        self.held().epoch
    }

    /// The kept record and the epoch it was read under. An entry that cannot be read as a
    /// record counts as none.
    pub(crate) fn read(&self) -> Result<(u64, Option<Record>)> {
        let mut held = self.held();
        let Some(bytes) = self.load(&held)? else {
            return Ok((held.epoch, None));
        };
        let Ok(saved) = serde_json::from_slice::<Saved>(&bytes) else {
            log::warn!("identity: the kept sign-in cannot be read");
            return Ok((held.epoch, None));
        };
        let record = match saved {
            Saved::SignIn(record) => record,
            // An interrupted retry from an earlier build may contain an already
            // signed-out record. Never flatten it into a legacy-readable login.
            Saved::Guarded(guard) if guard.original.signing_out => return Ok((held.epoch, None)),
            Saved::Guarded(guard) => {
                // The journal publishes by renaming this file. No later cleanup phase
                // recreates it. A replacement login replaces the entire keychain entry.
                match std::fs::symlink_metadata(&guard.staged) {
                    Ok(meta) if meta.is_file() => {
                        self.save(&mut held, &serde_json::to_vec(&guard.original)?)?;
                        guard.original
                    }
                    Ok(_) => anyhow::bail!("invalid sign-out staging file"),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Ok((held.epoch, None));
                    }
                    Err(error) => return Err(error).context("cannot check sign-out publication"),
                }
            }
        };
        Ok((held.epoch, (!record.signing_out).then_some(record)))
    }

    /// Sign-out must distinguish a missing credential from a failed read or malformed record.
    pub(crate) fn read_for_cleanup(&self) -> Result<Option<Record>> {
        self.load(&self.held())?
            .map(|bytes| Self::cleanup_record(&bytes))
            .transpose()
    }

    fn cleanup_record(bytes: &[u8]) -> Result<Record> {
        match serde_json::from_slice(bytes).context("cannot read the kept sign-in")? {
            Saved::SignIn(record) => Ok(record),
            Saved::Guarded(guard) => Ok(Record {
                signing_out: true,
                ..guard.original
            }),
        }
    }

    /// Serialize the last owner check and journal rename with refresh and replacement.
    /// Keep the original bytes in the keychain until the normal sign-out removes them.
    pub(crate) fn publish_sign_out(
        &self,
        config: &Config,
        owner: Option<&str>,
        staged: &mut tempfile::TempPath,
        publish: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let mut held = self.held();
        let Some(original) = self.load(&held)? else {
            anyhow::ensure!(owner.is_none(), "saved sign-in changed during sign-out");
            publish()?;
            held.epoch += 1;
            return Ok(());
        };
        let saved: Saved =
            serde_json::from_slice(&original).context("cannot read the kept sign-in")?;
        let (record, committed) = match saved {
            Saved::SignIn(record) => (record, false),
            Saved::Guarded(guard) => {
                let committed = guard.original.signing_out || !guard.staged.try_exists()?;
                (guard.original, committed)
            }
        };
        anyhow::ensure!(
            record.binds(config) && Some(record.id.as_str()) == owner,
            "saved sign-in changed during sign-out"
        );
        // Retrying keychain deletion must not replace evidence of the first
        // publication with the temporary path of a later attempt.
        if committed {
            publish()?;
            held.epoch += 1;
            return Ok(());
        }
        let guard = Guarded {
            staged: staged.to_path_buf(),
            original: record,
        };
        self.save(&mut held, &serde_json::to_vec(&guard)?)?;
        if let Err(error) = publish() {
            if let Err(rollback) = self.save(&mut held, &original) {
                // The surviving guard relies on this exact file to prove that
                // publication failed. Dropping it would look like a committed clear.
                staged.disable_cleanup(true);
                return Err(rollback)
                    .context("cannot restore the saved sign-in after a rejected clear");
            }
            return Err(error);
        }
        held.epoch += 1;
        Ok(())
    }

    /// Keeps a new sign-in only if no sign-out or replacement has overtaken it.
    pub(crate) fn replace(&self, record: &Record, epoch: u64) -> Result<Option<u64>> {
        self.save_current(record, epoch, true)
    }

    /// A refresh keeps the epoch of the sign-in that requested it.
    pub(crate) fn write(&self, record: &Record, epoch: u64) -> Result<Option<u64>> {
        self.save_current(record, epoch, false)
    }

    fn save_current(&self, record: &Record, epoch: u64, replace: bool) -> Result<Option<u64>> {
        let mut held = self.held();
        if held.epoch != epoch {
            return Ok(None);
        }
        let bytes = serde_json::to_vec(record).context("cannot write the kept sign-in")?;
        self.save(&mut held, &bytes)?;
        if replace {
            held.epoch += 1;
        }
        Ok(Some(held.epoch))
    }

    /// Removes the kept record and moves the epoch on, so no refresh still under way writes
    /// it back. Passing an epoch removes it only if nothing has moved that epoch since, and
    /// answers whether it did.
    pub(crate) fn erase(&self, under: Option<u64>) -> Result<bool> {
        let mut held = self.held();
        if under.is_some_and(|under| under != held.epoch) {
            return Ok(false);
        }
        // the epoch moves even if the keychain fails, since the sign-out has happened
        held.epoch += 1;
        self.remove(&mut held)?;
        Ok(true)
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.0
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn load(&self, _held: &Held) -> Result<Option<Vec<u8>>> {
        match self.0.backend {
            Backend::Keychain(ref name) => match entry(name)?.get_secret() {
                Ok(bytes) => Ok(Some(bytes)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(error) => Err(anyhow!(error)).context("cannot read the keychain"),
            },
            #[cfg(test)]
            Backend::Memory => Ok(_held.memory.clone()),
        }
    }

    fn save(&self, _held: &mut Held, bytes: &[u8]) -> Result<()> {
        match self.0.backend {
            Backend::Keychain(ref name) => entry(name)?
                .set_secret(bytes)
                .map_err(|error| anyhow!(error))
                .context("cannot write to the keychain"),
            #[cfg(test)]
            Backend::Memory => {
                if _held.reject_rollback && serde_json::from_slice::<Record>(bytes).is_ok() {
                    anyhow::bail!("injected keychain rollback failure");
                }
                _held.memory = Some(bytes.to_vec());
                Ok(())
            }
        }
    }

    fn remove(&self, _held: &mut Held) -> Result<()> {
        match self.0.backend {
            Backend::Keychain(ref name) => match entry(name)?.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(error) => Err(anyhow!(error)).context("cannot remove from the keychain"),
            },
            #[cfg(test)]
            Backend::Memory => {
                _held.memory = None;
                Ok(())
            }
        }
    }
}

/// This instance's keychain entry by the name `entry_name` gave it, apart from the vault key
/// and from every other instance.
#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd")))]
fn entry(name: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(name, instance::Instance::current().folder())
        .map_err(|error| anyhow!(error))
        .context("cannot open the keychain entry")
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
fn entry(name: &str) -> Result<keyring::Entry> {
    use keyring::api::CredentialStoreApi as _;

    // Match keyring 3's service, username and target so upgrades and rollbacks
    // address the same item, even when other collections contain similar entries.
    let modifiers = HashMap::from([("target", "default")]);
    dbus_secret_service_keyring_store::Store::new()
        .and_then(|store| {
            store.build(
                name,
                instance::Instance::current().folder(),
                Some(&modifiers),
            )
        })
        .map_err(|error| anyhow!(error))
        .context("cannot open the keychain entry")
}

/// The name of the entry a sign-in to the issuer, client and API given is kept under. The
/// person's own Musicat keeps one entry under the name it always had, so an update never signs
/// anyone out. A test instance keeps one for each service, named after a digest of it.
fn entry_name(folder: &str, own: bool, issuer: &str, client_id: &str, api: &str) -> String {
    if own {
        return format!("{folder}://{ENTRY}");
    }
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    for part in [issuer, client_id, api] {
        context.update(part.as_bytes());
        // a separator no part can hold, so moving text between parts changes the digest
        context.update(&[0]);
    }
    let slot: String = context.finish().as_ref()[..SLOT_BYTES]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{folder}://{ENTRY}/{slot}")
}

#[cfg(test)]
mod tests {
    use super::{Record, Store, entry_name};

    /// The person's own Musicat keeps its sign-in where it always did, while a test instance
    /// keeps one sign-in for each service, so builds that sign in to different services stop
    /// replacing each other's.
    #[test]
    fn a_test_instance_keeps_one_sign_in_for_each_service() {
        let own = entry_name("own", true, "https://a", "client", "https://api");
        assert_eq!(own, "own://musicat-account");
        assert_eq!(
            entry_name("own", true, "https://b", "other", "https://api"),
            own
        );

        let current = entry_name("dev", false, "https://a", "client", "https://api");
        assert_eq!(
            current,
            entry_name("dev", false, "https://a", "client", "https://api")
        );
        assert!(current.starts_with("dev://musicat-account/"));
        for other in [
            entry_name("dev", false, "https://b", "client", "https://api"),
            entry_name("dev", false, "https://a", "other", "https://api"),
            entry_name("dev", false, "https://a", "client", "https://elsewhere"),
            // text moved from one part to the next names another service
            entry_name("dev", false, "https://a", "clienthttps://api", ""),
            entry_name("review", false, "https://a", "client", "https://api"),
        ] {
            assert_ne!(other, current);
        }
    }

    fn record(token: &str) -> Record {
        Record {
            issuer: "issuer".to_owned(),
            client_id: "client".to_owned(),
            api: "api".to_owned(),
            id: "account-1".to_owned(),
            subject: "subject-1".to_owned(),
            refresh_token: token.to_owned(),
            signing_out: false,
        }
    }

    #[test]
    fn a_committed_sign_out_cannot_restore_even_before_keychain_deletion() {
        let store = Store::memory();
        let entry = record("old");
        let config = super::Config {
            issuer: entry.issuer.clone(),
            client_id: entry.client_id.clone(),
            api: entry.api.clone(),
            wait: std::time::Duration::ZERO,
            store: store.clone(),
        };
        let epoch = store.replace(&entry, 0).unwrap().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut staged = tempfile::NamedTempFile::new_in(dir.path())
            .unwrap()
            .into_temp_path();
        assert!(
            store
                .publish_sign_out(&config, Some("other"), &mut staged, || panic!(
                    "wrong owner"
                ))
                .is_err()
        );
        assert!(
            store
                .publish_sign_out(&config, Some(&entry.id), &mut staged, || anyhow::bail!(
                    "rename failed"
                ))
                .is_err()
        );
        assert_eq!(store.read().unwrap().1.unwrap().refresh_token, "old");
        assert_eq!(store.epoch(), epoch);

        let source = staged.to_path_buf();
        store
            .publish_sign_out(&config, Some(&entry.id), &mut staged, || {
                std::fs::rename(source, dir.path().join("request.audio"))?;
                Ok(())
            })
            .unwrap();
        let guarded = store.held().memory.clone().unwrap();
        assert!(serde_json::from_slice::<Record>(&guarded).is_err());
        assert!(store.read().unwrap().1.is_none());
        assert!(store.read_for_cleanup().unwrap().unwrap().signing_out);
        // Simulate interruption during a retry by leaving its stage in place.
        let mut retry = tempfile::NamedTempFile::new_in(dir.path())
            .unwrap()
            .into_temp_path();
        store
            .publish_sign_out(&config, Some(&entry.id), &mut retry, || Ok(()))
            .unwrap();
        assert!(store.read().unwrap().1.is_none());
        assert_eq!(store.held().memory.as_ref(), Some(&guarded));
        assert!(
            store
                .write(&record("late refresh"), epoch)
                .unwrap()
                .is_none()
        );
        store
            .replace(&record("new"), store.epoch())
            .unwrap()
            .unwrap();
        assert_eq!(store.read().unwrap().1.unwrap().refresh_token, "new");
    }

    #[test]
    fn failed_rename_and_keychain_rollback_preserve_the_unpublished_stage() {
        let store = Store::memory();
        let entry = record("original");
        let config = super::Config {
            issuer: entry.issuer.clone(),
            client_id: entry.client_id.clone(),
            api: entry.api.clone(),
            wait: std::time::Duration::ZERO,
            store: store.clone(),
        };
        store.replace(&entry, 0).unwrap().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut stage = tempfile::NamedTempFile::new_in(dir.path())
            .unwrap()
            .into_temp_path();
        let path = stage.to_path_buf();
        store.held().reject_rollback = true;
        assert!(
            store
                .publish_sign_out(&config, Some(&entry.id), &mut stage, || anyhow::bail!(
                    "rename failed"
                ))
                .is_err()
        );
        drop(stage);
        assert!(path.is_file());
        assert!(store.read().is_err());
        store.held().reject_rollback = false;
        assert_eq!(store.read().unwrap().1.unwrap().refresh_token, "original");
    }

    #[test]
    fn interrupted_retry_never_exposes_a_legacy_readable_token() {
        let store = Store::memory();
        let mut original = record("already signed out");
        original.signing_out = true;
        let guard = super::Guarded {
            staged: std::env::current_exe().unwrap(),
            original,
        };
        let bytes = serde_json::to_vec(&guard).unwrap();
        store.held().memory = Some(bytes.clone());
        assert!(store.read().unwrap().1.is_none());
        assert_eq!(store.held().memory.as_ref(), Some(&bytes));
    }

    #[test]
    fn interruption_before_publication_restores_only_the_guarded_credential() {
        let store = Store::memory();
        // A regular file stands in for a synced stage that was never renamed.
        let guard = super::Guarded {
            staged: std::env::current_exe().unwrap(),
            original: record("original"),
        };
        store.held().memory = Some(serde_json::to_vec(&guard).unwrap());
        let (epoch, restored) = store.read().unwrap();
        assert_eq!(restored.unwrap().refresh_token, "original");
        let bytes = store.held().memory.clone().unwrap();
        assert_eq!(
            serde_json::from_slice::<Record>(&bytes)
                .unwrap()
                .refresh_token,
            "original"
        );
        store.held().memory = Some(serde_json::to_vec(&guard).unwrap());
        store
            .replace(&record("replacement"), epoch)
            .unwrap()
            .unwrap();
        assert_eq!(
            store.read().unwrap().1.unwrap().refresh_token,
            "replacement"
        );
    }

    #[test]
    fn cleanup_distinguishes_absent_and_unreadable_credentials() {
        let store = Store::memory();
        assert!(store.read_for_cleanup().unwrap().is_none());
        store.held().memory = Some(b"{".to_vec());
        assert!(store.read_for_cleanup().is_err());
        assert!(store.held().memory.is_some());
    }

    /// A refresh that read the record before a sign-out cannot write its rotated token after
    /// it, and neither can one that read it before another sign-in replaced it.
    #[test]
    fn a_write_under_an_old_epoch_changes_nothing() {
        let store = Store::memory();
        let kept = store
            .replace(&record("refresh-1"), store.epoch())
            .unwrap()
            .unwrap();
        assert_eq!(store.write(&record("refresh-2"), kept).unwrap(), Some(kept));

        assert!(store.erase(None).unwrap());
        assert_eq!(store.write(&record("refresh-3"), kept).unwrap(), None);
        assert!(store.read().unwrap().1.is_none());

        let again = store
            .replace(&record("refresh-4"), store.epoch())
            .unwrap()
            .unwrap();
        assert!(!store.erase(Some(kept)).unwrap());
        let (epoch, read) = store.read().unwrap();
        assert_eq!(
            (epoch, read.unwrap().refresh_token.as_str()),
            (again, "refresh-4")
        );
    }

    #[test]
    fn a_printed_record_carries_no_token() {
        assert!(!format!("{:?}", record("refresh-1")).contains("refresh-1"));
    }
}
