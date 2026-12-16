//! The worker's persistent answer cache: one complete NDJSON answer per song key in SQLite,
//! bounded in entries and bytes, written only by compare-and-swap so a stale revalidation never
//! overwrites a newer or corrected answer.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use axum::body::Bytes;
use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};
use sha2::{Digest as _, Sha256};
use tokio::sync::Mutex;

use crate::server::RESPONSE_LIMIT;

/// How many answers are kept before the least recently checked ones are dropped.
const MAX_ENTRIES: usize = 4096;
/// How many bytes of answers are kept before the least recently checked ones are dropped.
const MAX_BYTES: u64 = 512 * 1024 * 1024;
/// How long a call waits for its turn at the database before giving up.
const WAIT: Duration = Duration::from_secs(2);
/// How long SQLite itself waits on a lock held by another connection.
const BUSY: Duration = Duration::from_secs(1);

/// The cache key of one lookup, chosen by the caller.
pub type Key = [u8; 32];

/// The persistent answer cache. Clones share one connection.
#[derive(Clone)]
pub struct Store {
    connection: Arc<Mutex<Connection>>,
    limits: Limits,
}

/// One cached answer: the complete NDJSON body including its closing `Done` line, the SHA-256
/// of the key, freshness policy and body, and the check and content times in seconds since
/// the Unix epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub body: Bytes,
    pub checked: i64,
    pub changed: i64,
    /// Seconds a useful result stays fresh. None marks a complete miss.
    pub fresh_for: Option<u32>,
    pub revision: [u8; 32],
}

/// How much the store keeps before evicting.
#[derive(Debug, Clone, Copy)]
struct Limits {
    entries: usize,
    bytes: u64,
}

impl Store {
    /// Opens or creates the cache at `path`, blocking the caller. Call it once at startup.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(
            path,
            Limits {
                entries: MAX_ENTRIES,
                bytes: MAX_BYTES,
            },
        )
    }

    fn open_with(path: &Path, limits: Limits) -> Result<Self> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            let mut directory = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                directory.mode(0o700);
            }
            directory
                .recursive(true)
                .create(parent)
                .context("cannot create the lyrics cache folder")?;
        }
        // Create the file privately even under a permissive umask. SQLite inherits the
        // database permissions for its sidecars. Leave existing paths under operator control.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)
                .context("cannot create the lyrics cache")?;
        }
        let mut connection = Connection::open(path).context("cannot open the lyrics cache")?;
        connection
            .busy_timeout(BUSY)
            .context("cannot set the lyrics cache busy timeout")?;
        let journal = connection
            .query_row("PRAGMA journal_mode = WAL", [], |row| {
                row.get::<_, String>(0)
            })
            .context("cannot set the lyrics cache journal")?;
        if journal.eq_ignore_ascii_case("wal") {
            connection.pragma_update(None, "synchronous", "NORMAL")?;
        }
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS answers (
                     key BLOB PRIMARY KEY NOT NULL,
                     body BLOB NOT NULL,
                     size INTEGER NOT NULL,
                     revision BLOB NOT NULL,
                     fresh_for INTEGER,
                     checked INTEGER NOT NULL,
                     changed INTEGER NOT NULL
                 ) WITHOUT ROWID;
                 CREATE INDEX IF NOT EXISTS answers_checked ON answers (checked, size, fresh_for);",
            )
            .context("cannot create the lyrics cache tables")?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("cannot start a lyrics cache transaction")?;
        evict(&transaction, limits, None)?;
        transaction
            .commit()
            .context("cannot trim the lyrics cache")?;
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            limits,
        })
    }

    /// A corrupt row is a miss. Only a transaction that rechecks the row can replace it.
    pub async fn get(&self, key: Key) -> Result<Option<Entry>> {
        self.run(move |connection| read(connection, &key)).await
    }

    /// Stores `body` under `key` if the kept answer is still the one the caller saw. `expected`
    /// is the `(revision, checked)` the caller read, or `None` to insert only when nothing is
    /// kept. A missing or damaged row counts as nothing kept. When the body is unchanged only
    /// the check time moves, except to repair a future timestamp after a clock correction.
    pub async fn put(
        &self,
        key: Key,
        expected: Option<([u8; 32], i64)>,
        body: Bytes,
        now: u64,
        fresh_for: Option<u32>,
    ) -> Result<bool> {
        if body.len() > RESPONSE_LIMIT {
            bail!("lyrics cache answer is over the response limit");
        }
        if fresh_for == Some(0) {
            bail!("invalid lyrics cache lifetime");
        }
        let checked = i64::try_from(now).context("lyrics cache time is out of range")?;
        let limits = self.limits;
        self.run(move |connection| {
            let revision = digest(&key, &body, fresh_for);
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .context("cannot start a lyrics cache transaction")?;
            let kept = read(&transaction, &key)?;
            if kept.as_ref().map(|entry| (entry.revision, entry.checked)) != expected {
                return Ok(false);
            }
            if let Some(entry) = &kept && entry.revision == revision {
                transaction.execute("UPDATE answers SET checked = ?2, changed = min(changed, ?2) WHERE key = ?1", params![key, checked])
                    .context("cannot update the lyrics check time")?;
                transaction.commit().context("cannot commit the lyrics check")?;
                return Ok(true);
            }
            let changed = match kept {
                Some(entry) if entry.body == body => entry.changed.min(checked),
                _ => checked,
            };
            transaction
                .execute(
                    "INSERT OR REPLACE INTO answers (key, body, size, revision, checked, changed, fresh_for)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        &key[..],
                        &body[..],
                        body.len() as i64,
                        &revision[..],
                        checked,
                        changed,
                        fresh_for,
                    ],
                )
                .context("cannot save a lyrics cache entry")?;
            evict(&transaction, limits, Some(&key))?;
            transaction
                .commit()
                .context("cannot commit a lyrics cache entry")?;
            Ok(true)
        })
        .await
    }

    /// The caller bounds pending jobs. Keep the connection locked on the blocking thread
    /// even if a reader times out, so abandoned work cannot queue there.
    async fn run<T, F>(&self, job: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let mut connection = tokio::time::timeout(WAIT, self.connection.clone().lock_owned())
            .await
            .context("lyrics cache wait timed out")?;
        tokio::task::spawn_blocking(move || job(&mut connection))
            .await
            .context("lyrics cache task failed")?
    }
}

/// Reads and checks the row for `key`: its size, its digest and its times must agree.
fn read(connection: &Connection, key: &Key) -> Result<Option<Entry>> {
    let row = connection
        .query_row(
            "SELECT body, revision, checked, changed, fresh_for FROM answers
             WHERE key = ?1 AND typeof(body) = 'blob' AND length(body) = size AND size BETWEEN 1 AND ?2
               AND typeof(revision) = 'blob' AND length(revision) = 32
               AND typeof(checked) = 'integer' AND typeof(changed) = 'integer'
               AND changed BETWEEN 0 AND checked
               AND (fresh_for IS NULL OR (typeof(fresh_for) = 'integer' AND fresh_for BETWEEN 1 AND 4294967295))",
            params![key, RESPONSE_LIMIT as i64],
            |row| {
                Ok(Entry {
                    body: Bytes::from(row.get::<_, Vec<u8>>(0)?),
                    revision: row.get(1)?,
                    checked: row.get(2)?,
                    changed: row.get(3)?,
                    fresh_for: row.get(4)?,
                })
            },
        )
        .optional()
        .context("cannot read a lyrics cache entry")?;
    Ok(row.filter(|entry| digest(key, &entry.body, entry.fresh_for) == entry.revision))
}

/// Evict misses before useful answers, then the least recently checked in each group.
fn evict(connection: &Connection, limits: Limits, keep: Option<&Key>) -> Result<()> {
    // Scan the covering index, never the payloads. Prefer the latest write in its group.
    connection
        .execute(
            "DELETE FROM answers WHERE key IN (
            SELECT key FROM (
                SELECT key, row_number() OVER recent AS position,
                       sum(size) OVER recent AS bytes
                FROM answers
                WINDOW recent AS (ORDER BY fresh_for IS NOT NULL DESC, key IS ?1 DESC, checked DESC, key)
            ) WHERE position > ?2 OR bytes > ?3
        )",
            params![keep, limits.entries as i64, limits.bytes as i64],
        )
        .context("cannot trim the lyrics cache")?;
    Ok(())
}

/// Bind the stored answer and its policy to this recording, independently of check times.
fn digest(key: &Key, body: &[u8], fresh_for: Option<u32>) -> [u8; 32] {
    Sha256::new()
        .chain_update(key)
        .chain_update(fresh_for.unwrap_or_default().to_be_bytes())
        .chain_update(body)
        .finalize()
        .into()
}

#[cfg(test)]
impl Store {
    /// Holds the connection, as a long write would, until the guard is dropped.
    pub(crate) async fn hold(&self) -> tokio::sync::OwnedMutexGuard<Connection> {
        self.connection.clone().lock_owned().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: Key = [1; 32];

    #[tokio::test]
    async fn a_check_keeps_the_change_time_and_a_late_refresh_loses_to_a_correction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/cache.sqlite");
        let store = Store::open(&path).unwrap();
        let body = Bytes::from_static(b"synthetic");
        assert!(store.put(KEY, None, body.clone(), 10, None).await.unwrap());
        let first = store.get(KEY).await.unwrap().unwrap();
        let seen = Some((first.revision, first.checked));
        assert!(store.put(KEY, seen, body.clone(), 20, None).await.unwrap());
        let checked = store.get(KEY).await.unwrap().unwrap();
        assert_eq!((checked.checked, checked.changed), (20, 10));
        assert_eq!(checked.revision, first.revision);
        let seen = Some((checked.revision, checked.checked));
        let corrected = Bytes::from_static(b"corrected");
        assert!(
            store
                .put(KEY, seen, corrected.clone(), 30, Some(60))
                .await
                .unwrap()
        );
        assert!(!store.put(KEY, seen, body.clone(), 31, None).await.unwrap());
        assert!(!store.put(KEY, None, body, 32, None).await.unwrap());
        drop(store);
        let kept = Store::open(&path).unwrap().get(KEY).await.unwrap().unwrap();
        assert_eq!(kept.body, corrected);
        assert_eq!((kept.checked, kept.changed), (30, 30));
    }

    #[tokio::test]
    async fn either_limit_evicts_the_least_recently_checked() {
        for (entries, bytes) in [(2, 100), (10, 4)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("cache.sqlite");
            let store = Store::open_with(&path, Limits { entries, bytes }).unwrap();
            let body = Bytes::from_static(b"ok");
            for index in 1..=3 {
                store
                    .put([index; 32], None, body.clone(), u64::from(index), Some(60))
                    .await
                    .unwrap();
            }
            assert!(store.get([1; 32]).await.unwrap().is_none());
            assert!(store.get([2; 32]).await.unwrap().is_some());
            assert!(store.get([3; 32]).await.unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn a_misfiled_answer_is_a_miss_and_can_be_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.sqlite");
        let store = Store::open(&path).unwrap();
        let body = Bytes::from_static(b"ok");
        store.put(KEY, None, body.clone(), 10, None).await.unwrap();
        let other = [2u8; 32];
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE answers SET key = ?1", [other])
            .unwrap();
        assert!(store.get(other).await.unwrap().is_none());
        assert!(store.put(other, None, body, 20, None).await.unwrap());
    }
}
