mod cache;

use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result};
use rusqlite::Connection;

pub use cache::{ArtistPageLimits, Cache};

/// How many finished connections one database keeps open for the next caller. A burst of
/// parallel readers opens more, and the ones past this are closed as they come back.
const IDLE: usize = 4;
/// The page cache of each connection, in KiB, which sqlite takes as a negative `cache_size`.
const CACHE_KIB: i64 = 8 * 1024;
/// How large the write-ahead log may stay once a checkpoint emptied it. One large snapshot
/// grows the log for its write, and this hands the space back afterwards.
const LOG_LIMIT: i64 = 16 * 1024 * 1024;

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS app_state (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS plays (
        scope TEXT NOT NULL,
        provider TEXT NOT NULL,
        track_id TEXT NOT NULL,
        played_at INTEGER NOT NULL,
        name TEXT NOT NULL,
        playable INTEGER NOT NULL,
        artists TEXT NOT NULL,
        artist_refs TEXT NOT NULL,
        album TEXT NOT NULL,
        album_id TEXT,
        cover TEXT,
        duration_ms INTEGER NOT NULL,
        explicit INTEGER NOT NULL,
        PRIMARY KEY (scope, provider, track_id, played_at)
    );
    CREATE INDEX IF NOT EXISTS plays_scope_time
        ON plays (scope, played_at DESC);
    CREATE TABLE IF NOT EXISTS history_sync_state (
        scope TEXT PRIMARY KEY,
        supported INTEGER NOT NULL DEFAULT 0,
        generation INTEGER
    );
    CREATE TABLE IF NOT EXISTS history_sync_entries (
        scope TEXT NOT NULL,
        id TEXT NOT NULL,
        played_at INTEGER NOT NULL,
        track TEXT NOT NULL,
        PRIMARY KEY (scope, id)
    );
    CREATE INDEX IF NOT EXISTS history_sync_entries_scope_time
        ON history_sync_entries (scope, played_at DESC, id DESC);
    CREATE TABLE IF NOT EXISTS history_sync_pending (
        seq INTEGER PRIMARY KEY AUTOINCREMENT,
        scope TEXT NOT NULL,
        kind TEXT NOT NULL,
        entry_id TEXT,
        played_at INTEGER,
        track TEXT,
        attempted INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX IF NOT EXISTS history_sync_pending_scope_seq
        ON history_sync_pending (scope, seq);
    CREATE TABLE IF NOT EXISTS flags (
        key TEXT PRIMARY KEY,
        value INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS playlists (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        modified_at INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS playlist_tracks (
        playlist_id TEXT NOT NULL,
        track_id TEXT NOT NULL,
        position INTEGER NOT NULL,
        PRIMARY KEY (playlist_id, track_id)
    );
    CREATE INDEX IF NOT EXISTS playlist_tracks_order
        ON playlist_tracks (playlist_id, position);
    CREATE TABLE IF NOT EXISTS playlist_covers (
        playlist_id TEXT PRIMARY KEY,
        path TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS favorites (
        track_id TEXT PRIMARY KEY,
        added_at INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS favorite_albums (
        album_id TEXT PRIMARY KEY,
        added_at INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS favorite_artists (
        artist_id TEXT PRIMARY KEY,
        added_at INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS downloads (
        provider TEXT NOT NULL,
        track_id TEXT NOT NULL,
        single INTEGER NOT NULL,
        done INTEGER NOT NULL,
        added_at INTEGER NOT NULL,
        track TEXT,
        lyrics TEXT,
        PRIMARY KEY (provider, track_id)
    );
    CREATE INDEX IF NOT EXISTS downloads_provider_added
        ON downloads (provider, added_at);
    CREATE TABLE IF NOT EXISTS pending_download_releases (
        provider TEXT NOT NULL,
        track_id TEXT NOT NULL,
        PRIMARY KEY (provider, track_id)
    );
    CREATE TABLE IF NOT EXISTS downloaded_sets (
        provider TEXT NOT NULL,
        kind TEXT NOT NULL,
        set_id TEXT NOT NULL,
        value TEXT NOT NULL,
        added_at INTEGER NOT NULL,
        PRIMARY KEY (provider, kind, set_id)
    );
    CREATE INDEX IF NOT EXISTS downloaded_sets_provider_added
        ON downloaded_sets (provider, added_at);
    CREATE TABLE IF NOT EXISTS scrobble_backlog (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        service TEXT NOT NULL,
        play TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS scrobble_backlog_service
        ON scrobble_backlog (service, id);
    CREATE TABLE IF NOT EXISTS uploads (
        id TEXT PRIMARY KEY,
        destination TEXT NOT NULL,
        position INTEGER NOT NULL,
        item TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS uploads_destination
        ON uploads (destination, position);
    CREATE TABLE IF NOT EXISTS upload_orphans (
        key TEXT PRIMARY KEY,
        destination TEXT NOT NULL,
        at INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS import_jobs (
        id TEXT PRIMARY KEY,
        scope TEXT NOT NULL,
        source_kind TEXT NOT NULL,
        source_id TEXT NOT NULL,
        list_kind TEXT NOT NULL,
        source TEXT NOT NULL,
        name TEXT NOT NULL,
        artwork TEXT,
        expected INTEGER,
        completeness TEXT NOT NULL,
        part INTEGER NOT NULL DEFAULT 1,
        playlist_id TEXT NOT NULL,
        created INTEGER NOT NULL DEFAULT 0,
        phase TEXT NOT NULL,
        halt TEXT,
        matcher INTEGER NOT NULL DEFAULT 0,
        started_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        batch TEXT,
        refresh INTEGER NOT NULL DEFAULT 0,
        revisit INTEGER NOT NULL DEFAULT 0,
        stop_asked INTEGER NOT NULL DEFAULT 0,
        create_sent INTEGER NOT NULL DEFAULT 1,
        stop_dismissed INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX IF NOT EXISTS import_jobs_scope
        ON import_jobs (scope, started_at);
    CREATE INDEX IF NOT EXISTS import_jobs_source
        ON import_jobs (scope, source_kind, source_id);
    CREATE TABLE IF NOT EXISTS import_entries (
        job TEXT NOT NULL,
        position INTEGER NOT NULL,
        original TEXT NOT NULL,
        outcome TEXT NOT NULL,
        pick TEXT,
        doubts TEXT,
        written INTEGER NOT NULL DEFAULT 0,
        matcher INTEGER,
        looked INTEGER,
        PRIMARY KEY (job, position)
    );
    CREATE TABLE IF NOT EXISTS import_alternatives (
        job TEXT NOT NULL,
        position INTEGER NOT NULL,
        rank INTEGER NOT NULL,
        track TEXT NOT NULL,
        PRIMARY KEY (job, position, rank)
    );
    CREATE TABLE IF NOT EXISTS import_decisions (
        scope TEXT NOT NULL,
        source_key TEXT NOT NULL,
        track_id TEXT NOT NULL,
        verdict INTEGER NOT NULL,
        track TEXT NOT NULL,
        decided_at INTEGER NOT NULL,
        PRIMARY KEY (scope, source_key, track_id)
    );";

#[derive(Clone)]
pub struct Database {
    file: Arc<File>,
}

impl Database {
    pub fn standard() -> Self {
        let data = dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(instance::Instance::current().folder());
        Self::at(data.join("state.sqlite"))
    }

    pub fn at(path: PathBuf) -> Self {
        Self {
            file: Arc::new(File::new(path, SCHEMA, Some(migrate), "app state")),
        }
    }

    /// Pending download clears live beside this database so they survive an unavailable writer.
    pub fn download_purges(&self) -> PathBuf {
        self.file.path.with_added_extension("download-purges")
    }

    /// Opens `state.sqlite` in write-ahead mode with `synchronous=NORMAL`, so a commit appends to
    /// the log without an fsync and readers never wait on a writer. A commit survives the app
    /// crashing, and only a power loss can drop the last few. A file that could not switch to
    /// write-ahead mode keeps full syncs, since its rollback journal is unsafe without them.
    pub fn open(&self) -> Result<Connection> {
        self.file.connect()
    }
}

/// Owns the setup and connection pool for one database file.
/// The first connection creates the directory, attempts to enable WAL and applies the schema.
pub(crate) struct File {
    path: PathBuf,
    schema: &'static str,
    migrate: Option<fn(&Connection) -> Result<()>>,
    /// Names the database in the errors a caller sees.
    what: &'static str,
    /// `None` until a connection prepared the file, then whether it runs in write-ahead mode.
    prepared: Mutex<Option<bool>>,
    /// Connections a [`Pooled`] gave back, ready for the next caller.
    idle: Mutex<Vec<Connection>>,
}

impl File {
    pub(crate) fn new(
        path: PathBuf,
        schema: &'static str,
        migrate: Option<fn(&Connection) -> Result<()>>,
        what: &'static str,
    ) -> Self {
        Self {
            path,
            schema,
            migrate,
            what,
            prepared: Mutex::new(None),
            idle: Mutex::new(Vec::new()),
        }
    }

    /// A new connection of its own, set up for this file. The first one this process opens
    /// prepares the file, and any other caller waits for that to finish.
    pub(crate) fn connect(&self) -> Result<Connection> {
        let mut prepared = self.prepared.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(ahead) = *prepared {
            drop(prepared);
            let connection = self.open()?;
            configure(&connection, ahead, self.what)?;
            return Ok(connection);
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create the {} directory", self.what))?;
        }
        let connection = self.open()?;
        // The journal mode is stored in the file, so switching once per process is enough. A
        // switch that fails leaves the rollback journal in place.
        let ahead = match connection
            .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get::<_, String>(0))
        {
            Ok(mode) if mode.eq_ignore_ascii_case("wal") => true,
            Ok(_) => {
                log::warn!("storage: SQLite kept the existing journal mode instead of WAL");
                false
            }
            Err(error) => {
                // SQLite error messages can include the database path.
                match error.sqlite_error_code() {
                    Some(code) => log::warn!("storage: cannot enable WAL: {code:?}"),
                    None => log::warn!("storage: cannot enable WAL"),
                }
                false
            }
        };
        connection
            .execute_batch(self.schema)
            .with_context(|| format!("cannot prepare {}", self.what))?;
        if let Some(migrate) = self.migrate {
            migrate(&connection).with_context(|| format!("cannot migrate {}", self.what))?;
        }
        configure(&connection, ahead, self.what)?;
        *prepared = Some(ahead);
        Ok(connection)
    }

    /// A connection from the pool, or a new one when every pooled connection is lent out, so
    /// readers on several threads never queue behind one another.
    pub(crate) fn pooled(self: &Arc<Self>) -> Result<Pooled> {
        let idle = self
            .idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop();
        let connection = match idle {
            Some(connection) => connection,
            None => self.connect()?,
        };
        Ok(Pooled {
            connection: Some(connection),
            file: self.clone(),
        })
    }

    fn open(&self) -> Result<Connection> {
        let connection =
            Connection::open(&self.path).with_context(|| format!("cannot open {}", self.what))?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .with_context(|| format!("cannot configure {}", self.what))?;
        Ok(connection)
    }
}

/// A borrowed connection that sheds cached SQLite pages before returning to the pool.
/// A connection left inside a transaction is closed.
pub struct Pooled {
    connection: Option<Connection>,
    file: Arc<File>,
}

impl Deref for Pooled {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.connection.as_ref().expect("a lent connection")
    }
}

impl DerefMut for Pooled {
    fn deref_mut(&mut self) -> &mut Connection {
        self.connection.as_mut().expect("a lent connection")
    }
}

impl Drop for Pooled {
    fn drop(&mut self) {
        let Some(connection) = self.connection.take() else {
            return;
        };
        if !connection.is_autocommit() {
            return;
        }
        if connection.release_memory().is_err() {
            return;
        }
        let mut idle = self
            .file
            .idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if idle.len() < IDLE {
            idle.push(connection);
        }
    }
}

/// Upgrades existing download, history and import rows without losing queued edits.
fn migrate(connection: &Connection) -> Result<()> {
    let has_track: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('downloads') WHERE name = 'track')",
        [],
        |row| row.get(0),
    )?;
    if !has_track {
        connection.execute_batch("ALTER TABLE downloads ADD COLUMN track TEXT;")?;
    }
    // A downloaded song's own lyrics copy lives on its row, so removing the last membership
    // or purging the list removes it with the row.
    let has_lyrics: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('downloads') WHERE name = 'lyrics')",
        [],
        |row| row.get(0),
    )?;
    if !has_lyrics {
        connection.execute_batch("ALTER TABLE downloads ADD COLUMN lyrics TEXT;")?;
    }
    // imports kept by a build from before an import's parts shared a batch
    let has_imports: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'import_jobs')",
        [],
        |row| row.get(0),
    )?;
    for (column, definition) in [
        ("batch", "TEXT"),
        ("refresh", "INTEGER NOT NULL DEFAULT 0"),
        ("revisit", "INTEGER NOT NULL DEFAULT 0"),
        ("stop_asked", "INTEGER NOT NULL DEFAULT 0"),
        // a job kept before this was known may have sent its create
        ("create_sent", "INTEGER NOT NULL DEFAULT 1"),
        // a stopped import kept before its notice could be dismissed still shows it
        ("stop_dismissed", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        let has: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('import_jobs') WHERE name = ?1)",
            [column],
            |row| row.get(0),
        )?;
        if has_imports && !has {
            connection.execute_batch(&format!(
                "ALTER TABLE import_jobs ADD COLUMN {column} {definition};"
            ))?;
        }
    }
    // entries kept by a build from before an entry remembered its second look
    let (has_entries, has_looked): (bool, bool) = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'import_entries'),
                EXISTS(SELECT 1 FROM pragma_table_info('import_entries') WHERE name = 'looked')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if has_entries && !has_looked {
        connection.execute_batch("ALTER TABLE import_entries ADD COLUMN looked INTEGER;")?;
    }
    let has_attempted: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('history_sync_pending') WHERE name = 'attempted')",
        [],
        |row| row.get(0),
    )?;
    if !has_attempted {
        // Old clients did not record delivery. Treat their pending requests as possibly sent.
        let tx = connection.unchecked_transaction()?;
        tx.execute_batch(
            "ALTER TABLE history_sync_pending ADD COLUMN attempted INTEGER NOT NULL DEFAULT 0;
             UPDATE history_sync_pending SET attempted = 1;",
        )?;
        tx.commit()?;
    } else {
        // An older build can send a queued play between runs without recording the
        // attempt, even after the column was added. Only this run's new pushes are known unsent.
        connection.execute(
            "UPDATE history_sync_pending SET attempted = 1 WHERE kind = 'push' AND attempted = 0",
            [],
        )?;
    }
    Ok(())
}

/// Sets the per-connection limits and keeps temporary tables and sorts in memory.
/// WAL uses normal sync and caps the size of the log after a checkpoint.
fn configure(connection: &Connection, ahead: bool, what: &str) -> Result<()> {
    let configured = (|| {
        if ahead {
            connection.pragma_update(None, "synchronous", "NORMAL")?;
            connection.pragma_update(None, "journal_size_limit", LOG_LIMIT)?;
        }
        connection.pragma_update(None, "temp_store", "MEMORY")?;
        connection.pragma_update(None, "cache_size", -CACHE_KIB)
    })();
    configured.with_context(|| format!("cannot configure {what}"))
}

#[cfg(test)]
mod tests {
    use rusqlite::params;

    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "musicat-state-test-{name}-{}.sqlite",
            std::process::id()
        ));
        for suffix in ["", "-wal", "-shm"] {
            let mut file = path.as_os_str().to_os_string();
            file.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(file));
        }
        path
    }

    #[test]
    fn imports_kept_before_parts_shared_a_batch_gain_its_columns() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE downloads (track TEXT);
             CREATE TABLE history_sync_pending (seq INTEGER PRIMARY KEY, kind TEXT,
                 attempted INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE import_jobs (id TEXT PRIMARY KEY);
             INSERT INTO import_jobs (id) VALUES ('kept');
             CREATE TABLE import_entries (job TEXT, position INTEGER);
             INSERT INTO import_entries (job, position) VALUES ('kept', 0);",
        )
        .unwrap();
        migrate(&db).unwrap();
        migrate(&db).unwrap();
        let looked: Option<u32> = db
            .query_row("SELECT looked FROM import_entries", [], |row| row.get(0))
            .unwrap();
        assert_eq!(looked, None);
        let (batch, refresh, revisit, dismissed): (Option<String>, bool, bool, bool) = db
            .query_row(
                "SELECT batch, refresh, revisit, stop_dismissed FROM import_jobs
                 WHERE id = 'kept'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            (batch, refresh, revisit, dismissed),
            (None, false, false, false)
        );
    }

    #[test]
    fn pushes_from_an_older_client_after_upgrade_also_have_unknown_delivery() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE downloads (track TEXT);
             CREATE TABLE history_sync_pending (seq INTEGER PRIMARY KEY, kind TEXT);
             INSERT INTO history_sync_pending (kind) VALUES ('push');",
        )
        .unwrap();
        migrate(&db).unwrap();
        db.execute(
            "INSERT INTO history_sync_pending (kind) VALUES ('delete'), ('push')",
            [],
        )
        .unwrap();
        migrate(&db).unwrap();
        let attempts = db
            .prepare("SELECT attempted FROM history_sync_pending ORDER BY seq")
            .unwrap()
            .query_map([], |row| row.get::<_, bool>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(attempts, [true, false, true]);
    }

    /// An older state database without `downloads.track` upgrades cleanly, keeps its existing
    /// rows intact with `NULL` metadata, and accepts new track metadata writes.
    #[test]
    fn older_downloads_table_upgrades_safely() {
        let path = temp_path("downloads-upgrade");
        {
            let legacy = Connection::open(&path).unwrap();
            legacy
                .execute_batch(
                    "CREATE TABLE downloads (
                        provider TEXT NOT NULL,
                        track_id TEXT NOT NULL,
                        single INTEGER NOT NULL,
                        done INTEGER NOT NULL,
                        added_at INTEGER NOT NULL,
                        PRIMARY KEY (provider, track_id)
                    );
                    INSERT INTO downloads (provider, track_id, single, done, added_at)
                    VALUES ('musicat/acc-1', 'old-track', 1, 1, 100);",
                )
                .unwrap();
        }

        let database = Database::at(path.clone());
        let connection = database.open().unwrap();
        let row: (String, bool, bool, i64, Option<String>) = connection
            .query_row(
                "SELECT track_id, single, done, added_at, track
                 FROM downloads
                 WHERE provider = 'musicat/acc-1'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(row, ("old-track".to_owned(), true, true, 100, None));
        let lyrics: Option<String> = connection
            .query_row("SELECT lyrics FROM downloads", [], |row| row.get(0))
            .unwrap();
        assert_eq!(lyrics, None);

        connection
            .execute(
                "INSERT INTO downloads (provider, track_id, single, done, added_at, track)
                 VALUES (?1, ?2, 1, 1, 200, ?3)",
                params!["musicat/acc-1", "new-track", "{\"name\":\"Song\"}"],
            )
            .unwrap();
        drop(connection);

        // Opening the upgraded database again leaves the migration idempotent.
        let reopened = Database::at(path.clone()).open().unwrap();
        let saved: Option<String> = reopened
            .query_row(
                "SELECT track FROM downloads WHERE provider = ?1 AND track_id = ?2",
                params!["musicat/acc-1", "new-track"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(saved.as_deref(), Some("{\"name\":\"Song\"}"));
        drop(reopened);

        for suffix in ["", "-wal", "-shm"] {
            let mut file = path.as_os_str().to_os_string();
            file.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(file));
        }
    }
    /// A downloads table from before downloaded lyrics gains a nullable column, keeps every
    /// row and its metadata, and a row's lyrics go with the row when it is deleted.
    #[test]
    fn downloads_table_from_before_lyrics_upgrades_safely() {
        let path = temp_path("downloads-lyrics-upgrade");
        {
            let legacy = Connection::open(&path).unwrap();
            legacy
                .execute_batch(
                    "CREATE TABLE downloads (
                        provider TEXT NOT NULL,
                        track_id TEXT NOT NULL,
                        single INTEGER NOT NULL,
                        done INTEGER NOT NULL,
                        added_at INTEGER NOT NULL,
                        track TEXT,
                        PRIMARY KEY (provider, track_id)
                    );
                    INSERT INTO downloads (provider, track_id, single, done, added_at, track)
                    VALUES ('youtube', 'kept', 1, 1, 100, '{}');",
                )
                .unwrap();
        }
        let connection = Database::at(path.clone()).open().unwrap();
        let row: (bool, Option<String>, Option<String>) = connection
            .query_row(
                "SELECT done, track, lyrics FROM downloads WHERE track_id = 'kept'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, (true, Some("{}".to_owned()), None));
        connection
            .execute(
                "UPDATE downloads SET lyrics = 'encoded' WHERE track_id = 'kept'",
                [],
            )
            .unwrap();
        drop(connection);

        // Reopening runs the migration again without touching the saved copy.
        let reopened = Database::at(path.clone()).open().unwrap();
        let lyrics: Option<String> = reopened
            .query_row(
                "SELECT lyrics FROM downloads WHERE track_id = 'kept'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(lyrics.as_deref(), Some("encoded"));
        reopened
            .execute("DELETE FROM downloads WHERE track_id = 'kept'", [])
            .unwrap();
        reopened
            .execute(
                "INSERT INTO downloads (provider, track_id, single, done, added_at)
                 VALUES ('youtube', 'kept', 1, 0, 200)",
                [],
            )
            .unwrap();
        let lyrics: Option<String> = reopened
            .query_row(
                "SELECT lyrics FROM downloads WHERE track_id = 'kept'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(lyrics, None);
        drop(reopened);

        for suffix in ["", "-wal", "-shm"] {
            let mut file = path.as_os_str().to_os_string();
            file.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(file));
        }
    }
}
