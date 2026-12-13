//! Where a Musicat sign-in is kept between runs: one entry of this instance's own in the OS
//! keychain, holding the refresh token beside the issuer, client and API it was issued for and
//! the account it signs in to.
//!
//! Every change to the entry goes through one lock that also counts sign-ins and sign-outs, its
//! epoch. A refresh notes the epoch before it goes out and writes its rotated token back only if
//! the epoch is still the same, so a refresh that lands after a sign-out never brings the
//! sign-in back.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use anyhow::{Context as _, Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::Config;

/// What the keychain entry is called after the instance's own name.
const ENTRY: &str = "musicat-account";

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
    /// This instance's entry in the OS keychain.
    Keychain,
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
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0.backend {
            Backend::Keychain => "Store::Keychain",
            #[cfg(test)]
            Backend::Memory => "Store::Memory",
        })
    }
}

impl Store {
    /// This instance's keychain entry. Every config of the run shares it, and its epoch.
    pub(crate) fn keychain() -> Self {
        static KEYCHAIN: OnceLock<Store> = OnceLock::new();
        KEYCHAIN
            .get_or_init(|| Self::new(Backend::Keychain))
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
        staged: &Path,
        publish: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let mut held = self.held();
        let Some(original) = self.load(&held)? else {
            anyhow::ensure!(owner.is_none(), "saved sign-in changed during sign-out");
            publish()?;
            held.epoch += 1;
            return Ok(());
        };
        let record = Self::cleanup_record(&original)?;
        anyhow::ensure!(
            record.binds(config) && Some(record.id.as_str()) == owner,
            "saved sign-in changed during sign-out"
        );
        let guard = Guarded {
            staged: staged.to_owned(),
            original: record,
        };
        self.save(&mut held, &serde_json::to_vec(&guard)?)?;
        if let Err(error) = publish() {
            self.save(&mut held, &original)
                .context("cannot restore the saved sign-in after a rejected clear")?;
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
            Backend::Keychain => match entry()?.get_secret() {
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
            Backend::Keychain => entry()?
                .set_secret(bytes)
                .map_err(|error| anyhow!(error))
                .context("cannot write to the keychain"),
            #[cfg(test)]
            Backend::Memory => {
                _held.memory = Some(bytes.to_vec());
                Ok(())
            }
        }
    }

    fn remove(&self, _held: &mut Held) -> Result<()> {
        match self.0.backend {
            Backend::Keychain => match entry()?.delete_credential() {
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

/// This instance's keychain entry, apart from the vault key and from every other instance.
fn entry() -> Result<keyring::Entry> {
    let name = instance::Instance::current().folder();
    keyring::Entry::new(&format!("{name}://{ENTRY}"), name)
        .map_err(|error| anyhow!(error))
        .context("cannot open the keychain entry")
}

#[cfg(test)]
mod tests {
    use super::{Record, Store};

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
        let staged = std::env::current_exe()
            .unwrap()
            .with_extension("missing-signout-stage");
        assert!(
            store
                .publish_sign_out(&config, Some("other"), &staged, || panic!("wrong owner"))
                .is_err()
        );
        assert!(
            store
                .publish_sign_out(&config, Some(&entry.id), &staged, || anyhow::bail!(
                    "rename failed"
                ))
                .is_err()
        );
        assert_eq!(store.read().unwrap().1.unwrap().refresh_token, "old");
        assert_eq!(store.epoch(), epoch);

        store
            .publish_sign_out(&config, Some(&entry.id), &staged, || Ok(()))
            .unwrap();
        let guarded = store.held().memory.clone().unwrap();
        assert!(serde_json::from_slice::<Record>(&guarded).is_err());
        assert!(store.read().unwrap().1.is_none());
        assert!(store.read_for_cleanup().unwrap().unwrap().signing_out);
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
