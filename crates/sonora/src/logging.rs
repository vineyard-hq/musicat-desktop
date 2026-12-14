use std::borrow::Cow;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use env_logger::{Env, Logger, Target};
use log::{Log, Metadata, Record};

const CONSOLE: &str = "warn,symphonia=error,lofty=error,discord_rich_presence=error";
const DISK: &str = "warn,symphonia=error,lofty=error,discord_rich_presence=error,sonora=debug,sonora::memory=info,ui=debug,music=debug,sound=debug,engine=debug,youtube=debug,soundcloud=debug,musicat=debug,artwork=debug,identity=debug,state::account=info,local=debug,scrobble=debug,lyrics=debug,lyric_sources=debug,ytmusic=debug,state::ahead=debug,state::potoken=debug,state::lyrics=debug,state::listening=debug,state::playback=debug,state::uploads=info,state::ai_filter=info,logic::lyrics=debug,webview=debug,gpui::window=info,gpui::window::a11y=warn";
const FILTER: &str = "SONORA_LOG";
const PREVIOUS: &str = "sonora.log.1";
const LIMIT: u64 = 16 * 1024 * 1024;
/// How many runs the log keeps, counting the one that is starting.
const SESSIONS: usize = 5;
/// The first line of every run, which is how a later start finds where each run began.
const STARTED: &str = "logging: sonora";
/// How long a panic waits for the log file to open before it gives up on writing the crash.
const PANIC_WAIT: Duration = Duration::from_secs(5);
/// How long a run that ends early, such as a hand-off to the running Musicat, waits for the log
/// to be trimmed and opened before it exits.
const SETTLE_WAIT: Duration = Duration::from_secs(3);

/// The log of this run, for [`settle`] to wait on.
static PREPARED: OnceLock<Arc<(Mutex<Disk>, Condvar)>> = OnceLock::new();

pub fn init() {
    let console = env_logger::Builder::from_env(Env::default().default_filter_or(CONSOLE))
        .format_timestamp(None)
        .format_module_path(false)
        .build();

    let disk = open().map(|file| {
        env_logger::Builder::from_env(Env::new().filter_or(FILTER, DISK))
            .target(Target::Pipe(Box::new(file)))
            .build()
    });

    let (level, logger): (log::LevelFilter, Box<dyn Log>) = match disk {
        None => (console.filter(), Box::new(console)),
        Some(disk) => (
            console.filter().max(disk.filter()),
            Box::new(Fan { console, disk }),
        ),
    };

    if log::set_boxed_logger(Box::new(Redacted(logger))).is_ok() {
        log::set_max_level(level);
    }
    catch_panics();

    log::debug!("{STARTED} {} started", state::version());
}

/// Writes a panic to the log before the default hook prints it. A Musicat started from a
/// desktop entry or a tray has no terminal to lose it to, so this is the only place a crash
/// leaves a trace. `RUST_BACKTRACE` still decides whether there is a backtrace to write.
fn catch_panics() {
    let default = std::panic::take_hook();

    std::panic::set_hook(Box::new(move |panic| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("unnamed");
        let backtrace = std::backtrace::Backtrace::capture();
        match backtrace.status() {
            std::backtrace::BacktraceStatus::Captured => {
                log::error!("panic: {panic} on the {name} thread\n{backtrace}")
            }
            _ => log::error!("panic: {panic} on the {name} thread"),
        }
        log::logger().flush();
        default(panic);
    }));
}

/// The log file under the size limit: a write that would carry it past `LIMIT` rotates it
/// first and lands in a fresh file, so a flood of lines churns through the two files instead
/// of filling the disk. The file opens once [`prepare`] has trimmed it on its own thread, and
/// the lines written before that wait in memory and go first, in order.
struct Capped {
    disk: Arc<(Mutex<Disk>, Condvar)>,
}

/// Where the log stands while a run writes to it.
enum Disk {
    /// The old runs are still being trimmed, and these lines wait for the file.
    Preparing(PathBuf, Vec<u8>),
    Open {
        path: PathBuf,
        file: File,
        written: u64,
    },
    /// The file could not be opened, so lines go nowhere, as with no log folder at all.
    Closed,
}

impl Capped {
    fn disk(&self) -> MutexGuard<'_, Disk> {
        self.disk.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Write for Capped {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut disk = self.disk();
        let Disk::Open {
            path,
            file,
            written,
        } = &mut *disk
        else {
            if let Disk::Preparing(_, held) = &mut *disk {
                held.extend_from_slice(buf);
            }
            return Ok(buf.len());
        };
        let overflowing = *written + buf.len() as u64 > LIMIT;
        if overflowing && *written > 0 {
            rotate(path);
            if let Some(fresh) = append(path) {
                *file = fresh;
                *written = 0;
            }
        }
        let count = file.write(buf)?;
        *written += count as u64;
        Ok(count)
    }

    /// Flushes the file. While the trim still runs, held lines stay held, except in a panic,
    /// which waits a while for the file so the crash reaches it. The wait is bounded, since the
    /// panic may be the trim's own.
    fn flush(&mut self) -> io::Result<()> {
        let mut disk = self.disk();
        if std::thread::panicking() {
            disk = self
                .disk
                .1
                .wait_timeout_while(disk, PANIC_WAIT, |disk| matches!(disk, Disk::Preparing(..)))
                .map_or_else(|poisoned| poisoned.into_inner().0, |(disk, _)| disk);
        }
        match &mut *disk {
            Disk::Open { file, .. } => file.flush(),
            Disk::Preparing(..) | Disk::Closed => Ok(()),
        }
    }
}

/// Passes every record on with [`music::redact`] applied to its message, so neither the terminal
/// nor the file Musicat asks people to attach to a bug report carries a token, an account name or
/// the home folder. This covers the lines other crates write as well as Musicat's own.
struct Redacted(Box<dyn Log>);

impl Log for Redacted {
    fn enabled(&self, metadata: &Metadata) -> bool {
        self.0.enabled(metadata)
    }

    fn log(&self, record: &Record) {
        if !self.0.enabled(record.metadata()) {
            return;
        }
        let text = record.args().to_string();
        match music::redact(&text) {
            Cow::Borrowed(_) => self.0.log(record),
            Cow::Owned(clean) => self.0.log(
                &Record::builder()
                    .args(format_args!("{clean}"))
                    .metadata(record.metadata().clone())
                    .module_path(record.module_path())
                    .file(record.file())
                    .line(record.line())
                    .build(),
            ),
        }
    }

    fn flush(&self) {
        self.0.flush();
    }
}

struct Fan {
    console: Logger,
    disk: Logger,
}

impl Log for Fan {
    fn enabled(&self, metadata: &Metadata) -> bool {
        self.console.enabled(metadata) || self.disk.enabled(metadata)
    }

    fn log(&self, record: &Record) {
        self.console.log(record);
        self.disk.log(record);
    }

    fn flush(&self) {
        self.console.flush();
        self.disk.flush();
    }
}

/// The log of this run. Trimming the old runs reads and may rewrite megabytes, so it runs on
/// its own thread rather than before the first window.
fn open() -> Option<Capped> {
    let path = state::log_file()?;
    let disk = Arc::new((
        Mutex::new(Disk::Preparing(path, Vec::new())),
        Condvar::new(),
    ));
    PREPARED.set(disk.clone()).ok();
    let preparing = disk.clone();
    let spawned = std::thread::Builder::new()
        .name("log trim".to_owned())
        .spawn(move || prepare(&preparing));
    if spawned.is_err() {
        prepare(&disk);
    }
    Some(Capped { disk })
}

/// Waits a few seconds at most for the log to be trimmed and opened, so a run that exits early
/// never leaves the log cut short mid-rewrite and its held lines reach the file. Call it before
/// every return from `main` that follows [`init`].
pub fn settle() {
    let Some(disk) = PREPARED.get() else {
        return;
    };
    let held = disk.0.lock().unwrap_or_else(PoisonError::into_inner);
    let settled = disk.1.wait_timeout_while(held, SETTLE_WAIT, |disk| {
        matches!(disk, Disk::Preparing(..))
    });
    drop(settled);
}

/// Trims and opens the log, then writes the lines held meanwhile ahead of any later one.
fn prepare(disk: &(Mutex<Disk>, Condvar)) {
    let path = match &*disk.0.lock().unwrap_or_else(PoisonError::into_inner) {
        Disk::Preparing(path, _) => path.clone(),
        Disk::Open { .. } | Disk::Closed => return,
    };
    let file = path
        .parent()
        .and_then(|folder| fs::create_dir_all(folder).ok())
        .and_then(|()| {
            trim(&path);
            let outgrown = fs::metadata(&path).is_ok_and(|file| file.len() > LIMIT);
            if outgrown {
                rotate(&path);
            }
            append(&path)
        });

    let mut state = disk.0.lock().unwrap_or_else(PoisonError::into_inner);
    let Disk::Preparing(_, held) = std::mem::replace(&mut *state, Disk::Closed) else {
        return;
    };
    if let Some(mut file) = file {
        let _ = file.write_all(&held);
        let written = file.metadata().map(|file| file.len()).unwrap_or(0);
        *state = Disk::Open {
            path,
            file,
            written,
        };
    }
    drop(state);
    disk.1.notify_all();
}

/// Cuts the log down to its last `SESSIONS - 1` runs, so the run that is starting makes
/// `SESSIONS`. Once the log holds that many, everything in `PREVIOUS` is older, so it goes too.
fn trim(path: &Path) {
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    let marker = format!("] {STARTED} ");
    let starts: Vec<usize> = text
        .match_indices(&marker)
        .map(|(at, _)| text[..at].rfind('\n').map_or(0, |line| line + 1))
        .collect();
    let Some(&keep) = starts
        .len()
        .checked_sub(SESSIONS - 1)
        .and_then(|first| starts.get(first))
    else {
        return;
    };
    if let Some(folder) = path.parent() {
        let _ = fs::remove_file(folder.join(PREVIOUS));
    }
    if keep > 0 {
        // written in place, since a second launch trims before it hands over to the first, which
        // still appends to this very file
        let _ = fs::write(path, &text[keep..]);
    }
}

fn append(path: &Path) -> Option<File> {
    OpenOptions::new().create(true).append(true).open(path).ok()
}

/// Moves the file to `PREVIOUS`, dropping what was there, so however much is written the
/// two files together never exceed twice the limit.
fn rotate(path: &Path) {
    let Some(folder) = path.parent() else { return };
    let _ = fs::rename(path, folder.join(PREVIOUS));
}
