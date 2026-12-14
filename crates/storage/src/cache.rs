use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use anyhow::{Context as _, Result};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension as _, params};

use crate::{File, Pooled};

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS snapshots (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL,
        saved_at INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS local_files (
        path TEXT PRIMARY KEY,
        parent TEXT NOT NULL,
        mtime INTEGER NOT NULL,
        size INTEGER NOT NULL,
        track TEXT NOT NULL
    );
    DROP TABLE IF EXISTS local_folders;
    CREATE TABLE IF NOT EXISTS local_dirs (
        path TEXT PRIMARY KEY,
        parent TEXT NOT NULL,
        mtime INTEGER NOT NULL,
        cover TEXT,
        portrait TEXT,
        banner TEXT
    );
    CREATE TABLE IF NOT EXISTS lyrics (
        key TEXT PRIMARY KEY,
        version INTEGER NOT NULL,
        stored INTEGER NOT NULL,
        value TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS lyrics_stored ON lyrics (stored DESC);
    CREATE TABLE IF NOT EXISTS artist_pages (
        key TEXT PRIMARY KEY,
        scope TEXT NOT NULL,
        version INTEGER NOT NULL,
        read_at INTEGER NOT NULL,
        used_at INTEGER NOT NULL,
        value TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS artist_pages_used ON artist_pages (used_at DESC);
    CREATE INDEX IF NOT EXISTS artist_pages_scope ON artist_pages (scope);";

const READ: &str = "SELECT value FROM snapshots WHERE key = ?";
/// The largest `saved_at` under the prefix range `?1`..`?2`, or `NULL` when none exist. Every
/// prefix query reads a key range so it walks the primary key instead of the whole table.
const MAX_SAVED_AT: &str = "SELECT MAX(saved_at) FROM snapshots WHERE key >= ?1 AND key < ?2";
const WRITE: &str = "INSERT INTO snapshots (key, value, saved_at) VALUES (?, ?, ?)
     ON CONFLICT(key) DO UPDATE SET value = excluded.value, saved_at = excluded.saved_at
     WHERE NOT ? OR excluded.saved_at > snapshots.saved_at";
const WRITE_OVERRIDE: &str = "INSERT INTO snapshots (key, value, saved_at) VALUES (?, ?, ?)
     ON CONFLICT(key) DO UPDATE SET value = excluded.value,
         saved_at = max(snapshots.saved_at, excluded.saved_at)";
/// Drops the snapshots under the prefix range `?1`..`?3` saved before `?2`.
const TRIM_SNAPSHOTS_OLD: &str =
    "DELETE FROM snapshots WHERE key >= ?1 AND key < ?3 AND saved_at < ?2";
/// Drops all but the `?2` snapshots under the prefix range `?1`..`?3` saved last.
const TRIM_SNAPSHOTS_COUNT: &str = "DELETE FROM snapshots WHERE key >= ?1 AND key < ?3
     AND key NOT IN (SELECT key FROM snapshots WHERE key >= ?1 AND key < ?3
     ORDER BY saved_at DESC, key LIMIT ?2)";
/// Drops the snapshots under the prefix range `?1`..`?3` saved longest ago until the rest hold
/// at most `?2` bytes of text, counted as UTF-8 bytes rather than characters.
const TRIM_SNAPSHOTS_BYTES: &str = "DELETE FROM snapshots WHERE key IN (SELECT key FROM
     (SELECT key, SUM(length(CAST(value AS BLOB))) OVER (ORDER BY saved_at DESC, key) AS held
      FROM snapshots WHERE key >= ?1 AND key < ?3) WHERE held > ?2)";
/// Drops all but the most recently stored lyrics, walking `lyrics_stored` rather than sorting.
const TRIM_LYRICS: &str = "DELETE FROM lyrics WHERE key NOT IN
     (SELECT key FROM lyrics ORDER BY stored DESC LIMIT ?)";

/// Drops the artist pages not opened since `?1` or kept in a format other than `?2`.
const TRIM_ARTIST_PAGES_UNUSED: &str =
    "DELETE FROM artist_pages WHERE used_at < ?1 OR version <> ?2";
/// Drops all but the `?` artist pages opened most recently.
const TRIM_ARTIST_PAGES_COUNT: &str = "DELETE FROM artist_pages WHERE key NOT IN
     (SELECT key FROM artist_pages ORDER BY used_at DESC, key LIMIT ?)";
/// Drops the artist pages opened longest ago until the rest hold at most `?` bytes of text.
const TRIM_ARTIST_PAGES_BYTES: &str = "DELETE FROM artist_pages WHERE key IN (SELECT key FROM
     (SELECT key, SUM(length(value)) OVER (ORDER BY used_at DESC, key) AS held
      FROM artist_pages) WHERE held > ?)";

/// How much of what an artist page showed is kept, and for how long once nobody opens it.
#[derive(Clone, Copy, Debug)]
pub struct ArtistPageLimits {
    pub pages: usize,
    pub unused_secs: i64,
    pub bytes: usize,
}

/// The cache every part of the app shares, so they share its connections too.
static STANDARD: LazyLock<Cache> = LazyLock::new(|| {
    let dir = dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(instance::Instance::current().folder());
    Cache::at(dir.join("cache.sqlite"))
});

/// Stores data Musicat can fetch or reconstruct in the cache directory.
/// Calls borrow independent SQLite connections and use write-ahead logging where available.
#[derive(Clone)]
pub struct Cache {
    file: Arc<File>,
}

impl Cache {
    /// `$XDG_CACHE_HOME/musicat-prototype/cache.sqlite` and equivalent on Windows. Every caller gets the same
    /// one, so the file is prepared once and its connections are shared.
    pub fn standard() -> Self {
        STANDARD.clone()
    }

    pub fn at(path: PathBuf) -> Self {
        Self {
            file: Arc::new(File::new(path, SCHEMA, Some(migrate), "the cache")),
        }
    }

    /// The value under `key` as `read` makes of it. `read` sees the text where sqlite holds it,
    /// so a snapshot of many megabytes is never copied before it is parsed.
    pub fn read<T>(&self, key: &str, read: impl FnOnce(&str) -> T) -> Result<Option<T>> {
        let connection = self.open()?;
        connection
            .prepare_cached(READ)
            .context("cannot read a cached value")?
            .query_row(params![key], |row| Ok(read(row.get_ref(0)?.as_str()?)))
            .optional()
            .context("cannot read a cached value")
    }

    /// The value under each of `keys`, in order, as `read` makes of it, read over one connection
    /// and from one snapshot of the file.
    pub fn read_all<T>(
        &self,
        keys: &[String],
        mut read: impl FnMut(&str) -> T,
    ) -> Result<Vec<Option<T>>> {
        let connection = self.open()?;
        let transaction = connection
            .unchecked_transaction()
            .context("cannot read cached values")?;
        let mut statement = transaction
            .prepare_cached(READ)
            .context("cannot read cached values")?;
        let values = keys
            .iter()
            .map(|key| {
                statement
                    .query_row(params![key], |row| Ok(read(row.get_ref(0)?.as_str()?)))
                    .optional()
                    .context("cannot read a cached value")
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(values)
    }

    /// The largest `saved_at` timestamp among snapshots under `prefix`, if any. The prefix is
    /// matched as written, never as a pattern.
    pub fn max_saved_at(&self, prefix: &str) -> Result<Option<i64>> {
        let connection = self.open()?;
        connection
            .prepare_cached(MAX_SAVED_AT)
            .context("cannot read the latest cached timestamp")?
            .query_row(params![prefix, prefix_end(prefix)], |row| row.get(0))
            .context("cannot read the latest cached timestamp")
    }

    pub fn write(&self, key: &str, value: &str, saved_at: i64) -> Result<()> {
        self.write_snapshot(key, value, saved_at, false)
    }

    /// Writes a snapshot only if its load started after any snapshot already stored for the key.
    pub fn write_newer(&self, key: &str, value: &str, started_at: i64) -> Result<()> {
        self.write_snapshot(key, value, started_at, true)
    }

    /// Writes every `(key, value)` of `entries` in one transaction, each only if its load started
    /// after any snapshot already stored for the key, as [`Self::write_newer`] does.
    pub fn write_all_newer(&self, entries: &[(String, String)], started_at: i64) -> Result<()> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start writing cached values")?;
        {
            let mut write = transaction
                .prepare_cached(WRITE)
                .context("cannot write a cached value")?;
            for (key, value) in entries {
                write
                    .execute(params![key, value, started_at, true])
                    .context("cannot write a cached value")?;
            }
        }
        transaction.commit().context("cannot save cached values")
    }

    /// Writes every `(key, value)` of `entries` in one transaction, replacing any stored value
    /// while keeping the larger `saved_at` so a backward clock step cannot roll a key's timestamp
    /// back below what was already stored.
    pub fn write_all_override(&self, entries: &[(String, String)], saved_at: i64) -> Result<()> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start writing cached values")?;
        {
            let mut write = transaction
                .prepare_cached(WRITE_OVERRIDE)
                .context("cannot write a cached value")?;
            for (key, value) in entries {
                write
                    .execute(params![key, value, saved_at])
                    .context("cannot write a cached value")?;
            }
        }
        transaction.commit().context("cannot save cached values")
    }

    fn write_snapshot(&self, key: &str, value: &str, saved_at: i64, ordered: bool) -> Result<()> {
        let connection = self.open()?;
        connection
            .prepare_cached(WRITE)
            .context("cannot write a cached value")?
            .execute(params![key, value, saved_at, ordered])
            .context("cannot write a cached value")?;
        Ok(())
    }

    /// Drops every key under `prefix`, which is how a whole provider is forgotten at once.
    pub fn forget(&self, prefix: &str) -> Result<()> {
        let connection = self.open()?;
        connection
            .execute(
                "DELETE FROM snapshots WHERE key LIKE ? || '%'",
                params![prefix],
            )
            .context("cannot drop cached values")?;
        Ok(())
    }

    /// Drops the snapshots under `prefix` saved before `before`, then all but the `count` saved
    /// last, then the oldest until the rest hold at most `bytes` of text. The prefix is matched
    /// as written, never as a pattern.
    pub fn trim(&self, prefix: &str, before: i64, count: usize, bytes: usize) -> Result<()> {
        let end = prefix_end(prefix);
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start trimming cached values")?;
        transaction
            .execute(TRIM_SNAPSHOTS_OLD, params![prefix, before, end])
            .context("cannot drop old cached values")?;
        transaction
            .execute(TRIM_SNAPSHOTS_COUNT, params![prefix, count as i64, end])
            .context("cannot drop cached values over the count")?;
        transaction
            .execute(TRIM_SNAPSHOTS_BYTES, params![prefix, bytes as i64, end])
            .context("cannot drop cached values over the size")?;
        transaction
            .commit()
            .context("cannot save trimmed cached values")
    }

    /// Drops every key that starts with `prefix` as written, unlike [`Self::forget`], which
    /// reads `_` and `%` in it as patterns.
    pub fn forget_exactly(&self, prefix: &str) -> Result<()> {
        let connection = self.open()?;
        connection
            .execute(
                "DELETE FROM snapshots WHERE key >= ?1 AND key < ?2",
                params![prefix, prefix_end(prefix)],
            )
            .context("cannot drop cached values")?;
        Ok(())
    }

    /// The lyrics stored under `key` by format `version`, as the json they were written in.
    pub fn lyrics(&self, key: &str, version: u32) -> Result<Option<String>> {
        let connection = self.open()?;
        connection
            .prepare_cached("SELECT value FROM lyrics WHERE key = ? AND version = ?")
            .context("cannot read cached lyrics")?
            .query_row(params![key, version], |row| row.get(0))
            .optional()
            .context("cannot read cached lyrics")
    }

    /// Stores `entries` as `(key, stored_at, json)` in one transaction, then drops all but the
    /// `keep` most recently stored. An entry never replaces one stored after it, so an old
    /// answer moved in late cannot overwrite a newer one.
    pub fn keep_lyrics(
        &self,
        version: u32,
        entries: impl IntoIterator<Item = (String, i64, String)>,
        keep: usize,
    ) -> Result<()> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start writing lyrics")?;
        {
            let mut insert = transaction
                .prepare(
                    "INSERT INTO lyrics (key, version, stored, value) VALUES (?, ?, ?, ?)
                     ON CONFLICT(key) DO UPDATE SET version = excluded.version,
                         stored = excluded.stored, value = excluded.value
                     WHERE excluded.stored >= lyrics.stored",
                )
                .context("cannot prepare a lyrics write")?;
            for (key, stored, value) in entries {
                insert
                    .execute(params![key, version, stored, value])
                    .context("cannot write cached lyrics")?;
            }
        }
        transaction
            .execute(TRIM_LYRICS, params![keep as i64])
            .context("cannot trim cached lyrics")?;
        transaction.commit().context("cannot save cached lyrics")
    }

    /// Deletes every sheet stored by a format other than `version`, which a reader would skip
    /// anyway.
    pub fn drop_lyrics_except(&self, version: u32) -> Result<()> {
        let connection = self.open()?;
        connection
            .execute("DELETE FROM lyrics WHERE version <> ?", params![version])
            .context("cannot drop outdated cached lyrics")?;
        Ok(())
    }

    /// What an artist page kept under `key` in format `version`, as `(read_at, text)`, marking it
    /// opened at `now` so it is kept the longest.
    pub fn artist_page(&self, key: &str, version: u32, now: i64) -> Result<Option<(i64, String)>> {
        let connection = self.open()?;
        let found = connection
            .prepare_cached("SELECT read_at, value FROM artist_pages WHERE key = ? AND version = ?")
            .context("cannot read a cached artist page")?
            .query_row(params![key, version], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()
            .context("cannot read a cached artist page")?;
        if found.is_some() {
            connection
                .execute(
                    "UPDATE artist_pages SET used_at = ? WHERE key = ?",
                    params![now, key],
                )
                .context("cannot mark a cached artist page opened")?;
        }
        Ok(found)
    }

    /// Keeps `value`, read at `read_at`, under `key` for `scope` in format `version`, unless what
    /// is kept was read later, then drops what `limits` leave no room for.
    pub fn keep_artist_page(
        &self,
        key: &str,
        scope: &str,
        version: u32,
        read_at: i64,
        value: &str,
        limits: ArtistPageLimits,
    ) -> Result<()> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start keeping an artist page")?;
        transaction
            .execute(
                "INSERT INTO artist_pages (key, scope, version, read_at, used_at, value)
                 VALUES (?1, ?2, ?3, ?4, ?4, ?5)
                 ON CONFLICT(key) DO UPDATE SET scope = excluded.scope,
                     version = excluded.version, read_at = excluded.read_at,
                     used_at = max(artist_pages.used_at, excluded.used_at), value = excluded.value
                 WHERE excluded.read_at >= artist_pages.read_at",
                params![key, scope, version, read_at, value],
            )
            .context("cannot keep an artist page")?;
        transaction
            .execute(
                TRIM_ARTIST_PAGES_UNUSED,
                params![read_at - limits.unused_secs, version],
            )
            .and_then(|_| {
                transaction.execute(TRIM_ARTIST_PAGES_COUNT, params![limits.pages as i64])
            })
            .and_then(|_| {
                transaction.execute(TRIM_ARTIST_PAGES_BYTES, params![limits.bytes as i64])
            })
            .context("cannot trim artist pages")?;
        transaction.commit().context("cannot save an artist page")
    }

    /// Drops what an artist page kept under `key`, as when the artist is gone or relinked.
    pub fn drop_artist_page(&self, key: &str) -> Result<()> {
        let connection = self.open()?;
        connection
            .execute("DELETE FROM artist_pages WHERE key = ?", params![key])
            .context("cannot drop a cached artist page")?;
        Ok(())
    }

    /// Drops every artist page kept for `scope`, or for every scope when it is `None`.
    pub fn forget_artist_pages(&self, scope: Option<&str>) -> Result<()> {
        let connection = self.open()?;
        match scope {
            Some(scope) => {
                connection.execute("DELETE FROM artist_pages WHERE scope = ?", params![scope])
            }
            None => connection.execute("DELETE FROM artist_pages", []),
        }
        .context("cannot drop cached artist pages")?;
        Ok(())
    }

    /// A connection with every cache table in place, lent from the pool until it is dropped. The
    /// local scan index reaches for this directly, the way local playlists do with
    /// [`crate::Database`].
    pub fn open(&self) -> Result<Pooled> {
        self.file.pooled()
    }
}

/// The first value past every key that starts with `prefix`: the prefix with its last character
/// raised by one, which sorts after all of them because UTF-8 keeps code point order. An empty
/// prefix, or one of nothing but the last code point, has no such text, so it answers an empty
/// blob, which sqlite sorts after every text.
fn prefix_end(prefix: &str) -> Value {
    let mut end: Vec<char> = prefix.chars().collect();
    while let Some(last) = end.pop() {
        let raised = (u32::from(last) + 1..=u32::from(char::MAX)).find_map(char::from_u32);
        if let Some(raised) = raised {
            end.push(raised);
            return Value::Text(end.into_iter().collect());
        }
    }
    Value::Blob(Vec::new())
}

/// Adds the banner column to an older folder index and drops its rows so the next scan lists
/// every folder once to pick up existing artist banners.
fn migrate(connection: &Connection) -> Result<()> {
    let has_banner: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('local_dirs') WHERE name = 'banner')",
        [],
        |row| row.get(0),
    )?;
    if !has_banner {
        connection.execute_batch(
            "BEGIN;
             ALTER TABLE local_dirs ADD COLUMN banner TEXT;
             DELETE FROM local_dirs;
             COMMIT;",
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: ArtistPageLimits = ArtistPageLimits {
        pages: 2,
        unused_secs: 100,
        bytes: 10,
    };

    fn cache(name: &str) -> Cache {
        let path = std::env::temp_dir().join(format!(
            "musicat-cache-test-{name}-{}.sqlite",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        Cache::at(path)
    }

    /// Artist pages stay within every limit at once: the most recently opened are kept, one not
    /// opened for too long goes, and the text kept stays under its budget.
    #[test]
    fn artist_pages_keep_only_what_their_limits_allow() {
        let cache = cache("artist-limits");
        cache
            .keep_artist_page("a", "s", 1, 10, "aaa", LIMITS)
            .unwrap();
        cache
            .keep_artist_page("b", "s", 1, 20, "bbb", LIMITS)
            .unwrap();
        // opening `a` again makes `b` the one to go when `c` arrives
        assert!(cache.artist_page("a", 1, 30).unwrap().is_some());
        cache
            .keep_artist_page("c", "s", 1, 31, "ccc", LIMITS)
            .unwrap();
        assert!(cache.artist_page("b", 1, 32).unwrap().is_none());
        // too much text pushes out the one opened longest ago
        cache
            .keep_artist_page("d", "s", 1, 40, "dddddddd", LIMITS)
            .unwrap();
        assert!(cache.artist_page("d", 1, 41).unwrap().is_some());
        assert!(cache.artist_page("c", 1, 42).unwrap().is_none());
        // a page nobody opened for longer than the limit goes on the next write
        cache
            .keep_artist_page("e", "t", 1, 200, "e", LIMITS)
            .unwrap();
        assert!(cache.artist_page("d", 1, 201).unwrap().is_none());
    }

    /// An answer read earlier never replaces one read later, another format reads as absent, and
    /// forgetting a scope leaves the others.
    #[test]
    fn artist_pages_keep_the_latest_read_and_forget_by_scope() {
        let cache = cache("artist-scope");
        let roomy = ArtistPageLimits {
            pages: 10,
            unused_secs: 1000,
            bytes: 1000,
        };
        cache
            .keep_artist_page("a", "s", 1, 20, "new", roomy)
            .unwrap();
        cache
            .keep_artist_page("a", "s", 1, 10, "old", roomy)
            .unwrap();
        assert_eq!(
            cache.artist_page("a", 1, 21).unwrap(),
            Some((20, "new".to_owned()))
        );
        assert!(cache.artist_page("a", 2, 22).unwrap().is_none());
        cache.keep_artist_page("b", "t", 1, 23, "b", roomy).unwrap();
        cache.forget_artist_pages(Some("s")).unwrap();
        assert!(cache.artist_page("a", 1, 24).unwrap().is_none());
        assert!(cache.artist_page("b", 1, 24).unwrap().is_some());
    }

    #[test]
    fn snapshots_override_preserves_a_future_timestamp() {
        let cache = cache("snapshots-newer-override");
        cache.write("a", "old", 200).unwrap();
        cache
            .write_all_override(&[("a".to_owned(), "explicit".to_owned())], 50)
            .unwrap();
        cache.write_newer("a", "stale", 150).unwrap();
        assert_eq!(
            cache.read("a", str::to_owned).unwrap().as_deref(),
            Some("explicit")
        );
    }

    #[test]
    fn max_saved_at_matches_exact_prefix() {
        let cache = cache("snapshots-max-saved-at");
        assert_eq!(cache.max_saved_at("p_/").unwrap(), None);
        cache.write("p_/a", "1", 100).unwrap();
        cache.write("p_/b", "2", 300).unwrap();
        cache.write("px/c", "3", 999).unwrap();
        assert_eq!(cache.max_saved_at("p_/").unwrap(), Some(300));
        assert_eq!(cache.max_saved_at("other/").unwrap(), None);
    }

    /// A prefix query walks the primary key rather than every snapshot in the cache.
    #[test]
    fn prefix_queries_search_the_key_index() {
        let cache = cache("snapshots-prefix-index");
        let connection = cache.open().unwrap();
        let plan: String = connection
            .query_row(
                &format!("EXPLAIN QUERY PLAN {MAX_SAVED_AT}"),
                params!["p/", prefix_end("p/")],
                |row| row.get(3),
            )
            .unwrap();
        assert!(plan.contains("SEARCH"), "{plan}");
        cache.write("p\u{10FFFF}", "1", 1).unwrap();
        cache.write("p\u{10FFFF}x", "2", 2).unwrap();
        cache.write("q", "3", 3).unwrap();
        assert_eq!(cache.max_saved_at("p\u{10FFFF}").unwrap(), Some(2));
        cache.forget_exactly("p\u{10FFFF}").unwrap();
        assert_eq!(cache.max_saved_at("").unwrap(), Some(3));
    }
}
