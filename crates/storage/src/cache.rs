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
        value TEXT NOT NULL,
        target TEXT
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
/// Writes one sheet, never over one stored after it. Its target always follows the new value, so
/// a write without one leaves the row out of the background scan.
const WRITE_LYRICS: &str = "INSERT INTO lyrics (key, version, stored, value, target)
     VALUES (?1, ?2, ?3, ?4, ?5)
     ON CONFLICT(key) DO UPDATE SET version = excluded.version, stored = excluded.stored,
         value = excluded.value, target = excluded.target
     WHERE excluded.stored >= lyrics.stored";
/// Replaces the value of a sheet that is still there, of the same format and stored strictly
/// before `?3`, keeping its stored time so maintenance never makes a sheet look recently used.
const REFRESH_LYRICS: &str = "UPDATE lyrics SET value = ?4, target = ?5
     WHERE key = ?1 AND version = ?2 AND stored < ?3";
/// The first sheet past `?1` in key order that the background scan may visit. It walks the
/// primary key and reads only the key and its bounded target, never the value.
const NEXT_LYRICS_TARGET: &str = "SELECT key, target FROM lyrics
     WHERE key > ?1 AND version = ?2 AND target IS NOT NULL AND length(CAST(target AS BLOB)) <= ?3
     ORDER BY key LIMIT 1";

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
    /// `$XDG_CACHE_HOME/musicat/cache.sqlite` and equivalent on Windows. Every caller gets the same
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
        Ok(self.lyrics_entry(key, version)?.map(|(value, _)| value))
    }

    /// The sheet and whether it still needs a background target, read together.
    pub fn lyrics_entry(&self, key: &str, version: u32) -> Result<Option<(String, bool)>> {
        self.open()?
            .prepare_cached(
                "SELECT value, target IS NULL FROM lyrics WHERE key = ? AND version = ?",
            )
            .context("cannot read cached lyrics")?
            .query_row(params![key, version], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()
            .context("cannot read cached lyrics")
    }

    /// Enroll a pre-upgrade sheet only if it is still the one the player read. Neither
    /// its eviction order nor another account's existing enrollment changes.
    pub fn enroll_lyrics(&self, key: &str, version: u32, value: &str, target: &str) -> Result<()> {
        self.open()?.execute(
            "UPDATE lyrics SET target = ?4 WHERE key = ?1 AND version = ?2 AND target IS NULL AND value = ?3",
            params![key, version, value, target],
        ).context("cannot enroll cached lyrics")?;
        Ok(())
    }

    /// Stores `entries` as `(key, stored_at, json)` in one transaction, then drops all but the
    /// `keep` most recently stored. An entry never replaces one stored after it, so an old
    /// answer moved in late cannot overwrite a newer one. A row written here loses any background
    /// scan target it had, since nothing says the new json still matches it.
    pub fn keep_lyrics(
        &self,
        version: u32,
        entries: impl IntoIterator<Item = (String, i64, String)>,
        keep: usize,
    ) -> Result<()> {
        let entries = entries
            .into_iter()
            .map(|(key, stored, value)| (key, stored, value, None));
        self.write_lyrics(version, entries, [], keep).map(drop)
    }

    /// Stores `writes` and `refreshes` as `(key, stamp, json, target)` in one transaction, then
    /// drops all but the `keep` most recently stored, and answers how many rows changed.
    ///
    /// A write behaves as in [`Cache::keep_lyrics`] and keeps `target`, an opaque bounded
    /// description the caller checked against the json, beside it. A refresh only replaces the
    /// value and target of a row that is still there in `version` and was stored strictly before
    /// its stamp. It never brings back a row that was trimmed or cleared and never moves the
    /// row's stored time, so background maintenance cannot keep a sheet alive or overwrite a
    /// sheet a lookup saved after the refresh began.
    pub fn write_lyrics(
        &self,
        version: u32,
        writes: impl IntoIterator<Item = (String, i64, String, Option<String>)>,
        refreshes: impl IntoIterator<Item = (String, i64, String, Option<String>)>,
        keep: usize,
    ) -> Result<usize> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start writing lyrics")?;
        let mut changed = 0;
        {
            let mut insert = transaction
                .prepare(WRITE_LYRICS)
                .context("cannot prepare a lyrics write")?;
            for (key, stored, value, target) in writes {
                changed += insert
                    .execute(params![key, version, stored, value, target])
                    .context("cannot write cached lyrics")?;
            }
            let mut refresh = transaction
                .prepare(REFRESH_LYRICS)
                .context("cannot prepare a lyrics refresh")?;
            for (key, before, value, target) in refreshes {
                changed += refresh
                    .execute(params![key, version, before, value, target])
                    .context("cannot refresh cached lyrics")?;
            }
        }
        transaction
            .execute(TRIM_LYRICS, params![keep as i64])
            .context("cannot trim cached lyrics")?;
        transaction.commit().context("cannot save cached lyrics")?;
        Ok(changed)
    }

    /// The first `(key, target)` past `after` in key order among the sheets of `version` that
    /// carry a target of at most `limit` bytes, or `None` past the last one. It never reads a
    /// sheet's value, so a caller can walk the whole table a row at a time.
    pub fn next_lyrics_target(
        &self,
        version: u32,
        after: &str,
        limit: usize,
    ) -> Result<Option<(String, String)>> {
        let connection = self.open()?;
        connection
            .prepare_cached(NEXT_LYRICS_TARGET)
            .context("cannot scan cached lyrics")?
            .query_row(
                params![after, version, i64::try_from(limit).unwrap_or(i64::MAX)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .context("cannot scan cached lyrics")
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
/// every folder once to pick up existing artist banners, and adds the empty background scan
/// target to sheets an older build stored.
fn migrate(connection: &Connection) -> Result<()> {
    let has_target: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('lyrics') WHERE name = 'target')",
        [],
        |row| row.get(0),
    )?;
    if !has_target {
        connection.execute_batch("ALTER TABLE lyrics ADD COLUMN target TEXT;")?;
    }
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

    fn lyric(cache: &Cache, key: &str) -> Option<(i64, String, Option<String>)> {
        cache
            .open()
            .unwrap()
            .query_row(
                "SELECT stored, value, target FROM lyrics WHERE key = ?",
                params![key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .unwrap()
    }

    fn row(
        key: &str,
        stamp: i64,
        value: &str,
        target: Option<&str>,
    ) -> (String, i64, String, Option<String>) {
        (
            key.to_owned(),
            stamp,
            value.to_owned(),
            target.map(str::to_owned),
        )
    }

    /// A cache written before scan targets existed gains the column with every sheet intact and
    /// out of the scan.
    #[test]
    fn an_older_lyrics_table_gains_an_empty_target() {
        let path = std::env::temp_dir().join(format!(
            "musicat-cache-test-lyrics-migrate-{}.sqlite",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let connection = Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE lyrics (key TEXT PRIMARY KEY, version INTEGER NOT NULL,
                         stored INTEGER NOT NULL, value TEXT NOT NULL);
                     INSERT INTO lyrics VALUES ('a', 7, 5, 'old');",
                )
                .unwrap();
        }
        let cache = Cache::at(path);
        assert_eq!(lyric(&cache, "a"), Some((5, "old".to_owned(), None)));
        assert_eq!(cache.lyrics("a", 7).unwrap().as_deref(), Some("old"));
        assert_eq!(cache.next_lyrics_target(7, "", 64).unwrap(), None);
        cache
            .write_lyrics(7, [row("b", 6, "new", Some("t"))], [], 10)
            .unwrap();
        assert_eq!(
            cache.next_lyrics_target(7, "", 64).unwrap(),
            Some(("b".to_owned(), "t".to_owned()))
        );
        cache.enroll_lyrics("a", 7, "different", "bad").unwrap();
        assert_eq!(
            cache.lyrics_entry("a", 7).unwrap(),
            Some(("old".into(), true))
        );
        cache.enroll_lyrics("a", 7, "old", "first").unwrap();
        cache.enroll_lyrics("a", 7, "old", "second").unwrap();
        assert_eq!(
            lyric(&cache, "a"),
            Some((5, "old".into(), Some("first".into())))
        );
    }

    /// A refresh never brings back a sheet that was trimmed or cleared, never moves its stored
    /// time and never replaces one a lookup saved after it began, while a plain write still
    /// refuses to go back in time and drops a target it was not given.
    #[test]
    fn lyrics_refreshes_only_touch_rows_that_are_still_there() {
        let cache = cache("lyrics-refresh");
        cache
            .write_lyrics(
                7,
                [
                    row("a", 10, "a1", Some("ta")),
                    row("b", 20, "b1", Some("tb")),
                ],
                [],
                10,
            )
            .unwrap();
        // refreshes a sheet in place without touching its stored time
        let changed = cache
            .write_lyrics(7, [], [row("a", 15, "a2", Some("ta2"))], 10)
            .unwrap();
        assert_eq!(changed, 1);
        assert_eq!(
            lyric(&cache, "a"),
            Some((10, "a2".to_owned(), Some("ta2".to_owned())))
        );
        // a lookup saved at or after the refresh began wins
        let changed = cache
            .write_lyrics(
                7,
                [],
                [row("b", 20, "b2", None), row("b", 19, "b3", None)],
                10,
            )
            .unwrap();
        assert_eq!(changed, 0);
        assert_eq!(
            lyric(&cache, "b"),
            Some((20, "b1".to_owned(), Some("tb".to_owned())))
        );
        // a trimmed, cleared or other-format sheet stays gone
        cache
            .write_lyrics(7, [row("c", 30, "c1", None)], [], 2)
            .unwrap();
        assert_eq!(lyric(&cache, "a"), None);
        cache
            .write_lyrics(7, [], [row("a", 99, "a3", Some("ta"))], 2)
            .unwrap();
        assert_eq!(lyric(&cache, "a"), None);
        cache.drop_lyrics_except(8).unwrap();
        cache
            .write_lyrics(7, [], [row("b", 99, "b4", None)], 2)
            .unwrap();
        assert_eq!(lyric(&cache, "b"), None);
        cache
            .write_lyrics(8, [row("d", 40, "d1", Some("td"))], [], 2)
            .unwrap();
        cache
            .write_lyrics(7, [], [row("d", 99, "d2", None)], 2)
            .unwrap();
        assert_eq!(cache.lyrics("d", 8).unwrap().as_deref(), Some("d1"));
        // a plain write never goes back in time, and one without a target clears it
        cache
            .write_lyrics(8, [row("d", 39, "late", None)], [], 2)
            .unwrap();
        assert_eq!(
            lyric(&cache, "d"),
            Some((40, "d1".to_owned(), Some("td".to_owned())))
        );
        cache
            .keep_lyrics(8, [("d".to_owned(), 41, "d3".to_owned())], 2)
            .unwrap();
        assert_eq!(lyric(&cache, "d"), Some((41, "d3".to_owned(), None)));
    }

    /// The scan walks targeted sheets of one format in key order, past whatever is too large,
    /// untargeted or of another format, and answers `None` at the end so a caller can wrap.
    #[test]
    fn the_lyrics_scan_walks_targets_in_key_order() {
        let cache = cache("lyrics-scan");
        let long = "x".repeat(65);
        cache
            .write_lyrics(
                7,
                [
                    row("c", 1, "c", Some("tc")),
                    row("a", 2, "a", Some("ta")),
                    row("b", 3, "b", None),
                    row("d", 4, "d", Some(&long)),
                    row("e", 5, "e", Some("te")),
                ],
                [],
                10,
            )
            .unwrap();
        cache
            .write_lyrics(6, [row("bb", 6, "bb", Some("tbb"))], [], 10)
            .unwrap();
        let mut seen = Vec::new();
        let mut after = String::new();
        while let Some((key, target)) = cache.next_lyrics_target(7, &after, 64).unwrap() {
            seen.push(target);
            after = key;
        }
        assert_eq!(seen, ["ta", "tc", "te"]);
        let connection = cache.open().unwrap();
        let plan: String = connection
            .query_row(
                &format!("EXPLAIN QUERY PLAN {NEXT_LYRICS_TARGET}"),
                params!["", 7, 64],
                |row| row.get(3),
            )
            .unwrap();
        assert!(plan.contains("SEARCH"), "{plan}");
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
