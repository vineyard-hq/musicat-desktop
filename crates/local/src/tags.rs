use std::fs::{File, FileTimes};
use std::io::{ErrorKind, Read as _};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result};
use engine::Loudness;
use lofty::config::{ParseOptions, ParsingMode, WriteOptions};
use lofty::file::{AudioFile, FileType, TaggedFile, TaggedFileExt};
use lofty::id3::v2::{Frame, SyncTextContentType, SynchronizedTextFrame, TimestampFormat};
use lofty::mpeg::MpegFile;
use lofty::prelude::{Accessor, ItemKey};
use lofty::probe::Probe;
use lofty::tag::items::Timestamp;
use lofty::tag::{ItemValue, Tag, TagItem};
use lyrics::{lrc, ttml};
use music::{Encoding, Lyrics, LyricsLine, LyricsWord, TrackTags, Voice};

use super::wire;

const BREAKS: [char; 2] = ['\n', '\r'];
/// How many names a copy tries before giving up, should files already take them.
const DRAFT_TRIES: usize = 8;
/// What every copy's name starts with, so the scan can tell one left by a crash from music.
const DRAFT_PREFIX: &str = ".musicat-draft-";
/// The prefix copies had before the rename, so one a crash left behind is still known for one.
const OLD_DRAFT_PREFIX: &str = ".sonora-draft-";
/// The longest extension a copy keeps. Lofty tells the format by it, and a longer one is no
/// format it knows, so the name stays short whatever the file is called.
const DRAFT_EXTENSION: usize = 8;

/// Numbers the copies this process makes, so two never share a name.
static DRAFTS: AtomicU64 = AtomicU64::new(0);
/// Held across a whole save, and by a delete, so two saves never interleave: a later one never
/// reads a file the earlier one is about to replace, nor moves its copy over what the earlier one
/// just wrote, and a deleted file is never brought back by a save's copy.
/// It is a lock a task waits on without holding a thread, so saves queued behind a slow one
/// leave the blocking pool free.
static SAVING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The tags the editor and the lyrics read. Pictures are left in the file, since a cover of
/// several megabytes is none of theirs.
pub fn read(path: &Path) -> Result<TrackTags> {
    let tagged = Probe::open(path)
        .with_context(|| format!("cannot open {}", path.display()))?
        .options(ParseOptions::new().read_cover_art(false))
        .read()
        .with_context(|| format!("cannot read the tags in {}", path.display()))?;
    let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) else {
        return Ok(TrackTags::default());
    };

    Ok(TrackTags {
        title: text(tag.title()),
        artists: wire::artists(tag),
        album: text(tag.album()),
        album_artists: wire::album_artists(tag),
        track_number: number(tag.track()),
        track_total: number(tag.track_total()),
        disc_number: number(tag.disk()),
        disc_total: number(tag.disk_total()),
        date: tag
            .date()
            .filter(|date| date.year > 0)
            .map(|date| date.to_string())
            .unwrap_or_default(),
        genre: text(tag.genre()),
        composer: held(tag, ItemKey::Composer),
        publisher: held(tag, ItemKey::Publisher),
        isrc: held(tag, ItemKey::Isrc),
        comment: text(tag.comment()),
        lyrics: held(tag, ItemKey::Lyrics),
    })
}

/// A file's tags and properties without its cover art, for `encoding` and `loudness`.
pub fn tagged(path: &Path) -> Option<TaggedFile> {
    Probe::open(path)
        .ok()?
        .options(ParseOptions::new().read_cover_art(false))
        .read()
        .ok()
}

/// How a file is encoded, with the bit depth of a lossless codec or the bit rate of a lossy one.
/// `None` when the file leaves out the figure its codec is shown with.
pub fn encoding(tagged: &TaggedFile) -> Option<Encoding> {
    let properties = tagged.properties();
    let depth = properties.bit_depth();
    let kbps = properties.audio_bitrate();
    Some(match tagged.file_type() {
        FileType::Flac => Encoding::Flac {
            depth: depth?,
            rate: properties.sample_rate()?,
        },
        FileType::Wav | FileType::Aiff => Encoding::Pcm { depth: depth? },
        FileType::Mpeg => Encoding::Mp3 { kbps: kbps? },
        FileType::Aac => Encoding::Aac { kbps: kbps? },
        // An MP4 holds AAC or ALAC, and only ALAC has a bit depth.
        FileType::Mp4 => match depth {
            Some(depth) => Encoding::Alac { depth },
            None => Encoding::Aac { kbps: kbps? },
        },
        FileType::Vorbis => Encoding::Vorbis { kbps: kbps? },
        FileType::Opus => Encoding::Opus { kbps: kbps? },
        _ => Encoding::Other,
    })
}

/// The ReplayGain a file's tags carry, from whichever of its tags has it. The track gain wins,
/// and the album gain stands in when that is all the file was tagged with.
pub fn loudness(tagged: &TaggedFile) -> Option<Loudness> {
    tagged.tags().iter().find_map(|tag| {
        let read = |key| tag.get_string(key).and_then(decibels);
        let (gain, peak) = match read(ItemKey::ReplayGainTrackGain) {
            Some(gain) => (gain, ItemKey::ReplayGainTrackPeak),
            None => (
                read(ItemKey::ReplayGainAlbumGain)?,
                ItemKey::ReplayGainAlbumPeak,
            ),
        };
        let peak = tag
            .get_string(peak)
            .and_then(|peak| peak.trim().parse().ok());
        Some(Loudness::replay_gain(gain, peak))
    })
}

/// A timed `SYLT` frame wins over the lyrics text, which is timed when it parses as TTML or LRC.
pub fn lyrics(path: &Path) -> Result<Option<Lyrics>> {
    if let Some(lines) = synchronized(path) {
        return Ok(Some(Lyrics::Synced {
            lines: lines.into(),
        }));
    }
    let text = read(path)?.lyrics;
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if let Some(lyrics) = ttml_lyrics(path, text) {
        return Ok(Some(lyrics));
    }
    let lines = lrc::parse(text);
    Ok(Some(match lines.is_empty() {
        true => lyrics::plain(text),
        false => Lyrics::Synced {
            lines: lines.into(),
        },
    }))
}

/// Decodes text that looks like a TTML document, as Apple Music downloaders store in the tags and
/// beside the track. A document that does not parse or holds no line is logged and gives `None`.
pub(super) fn ttml_lyrics(origin: &Path, text: &str) -> Option<Lyrics> {
    let text = text.trim_start_matches('\u{feff}').trim_start();
    if !text.starts_with("<tt") && !text.starts_with("<?xml") {
        return None;
    }
    let lyrics = match ttml::parse(text) {
        Ok(sheet) => sheet.lyrics,
        Err(error) => {
            log::warn!(
                "lyrics: cannot decode the TTML of {}: {error:#}",
                origin.display()
            );
            return None;
        }
    };
    let empty = match &lyrics {
        Lyrics::Plain { text, .. } => text.trim().is_empty(),
        Lyrics::Synced { lines } => lines.is_empty(),
    };
    if empty {
        log::warn!("lyrics: the TTML of {} holds no line", origin.display());
        return None;
    }
    Some(lyrics)
}

/// Only millisecond stamps are read: MPEG frame stamps would need the stream's frame length.
fn synchronized(path: &Path) -> Option<Vec<LyricsLine>> {
    let probe = Probe::open(path).ok()?.guess_file_type().ok()?;
    if probe.file_type() != Some(FileType::Mpeg) {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let mpeg = MpegFile::read_from(&mut file, ParseOptions::new().read_cover_art(false)).ok()?;
    let frame = mpeg
        .id3v2()?
        .into_iter()
        .filter_map(|frame| {
            let Frame::Binary(binary) = frame else {
                return None;
            };
            if frame.id().as_str() != "SYLT" {
                return None;
            }
            SynchronizedTextFrame::parse(&binary.data, ParsingMode::BestAttempt, frame.flags()).ok()
        })
        .filter(|synced| synced.timestamp_format == TimestampFormat::MS)
        // Many taggers never set the type, so untyped frames stay; chords and events do not.
        .filter(|synced| {
            matches!(
                synced.content_type,
                SyncTextContentType::Lyrics | SyncTextContentType::Other
            )
        })
        .min_by_key(|synced| synced.content_type != SyncTextContentType::Lyrics)?;
    let mut lines = sylt_lines(frame.content);
    lrc::normalize(&mut lines);
    (!lines.is_empty()).then_some(lines)
}

/// A newline at either end of an entry breaks the line, which is how a frame timed by syllable
/// marks its lines; a frame without any is timed by line.
fn sylt_lines(content: Vec<(u32, String)>) -> Vec<LyricsLine> {
    let worded = content
        .iter()
        .any(|(_, text)| text.starts_with(BREAKS) || text.ends_with(BREAKS));
    if !worded {
        return content
            .into_iter()
            .map(|(start, text)| line(millis(start), text.trim().to_owned(), None))
            .filter(|line| !line.text.is_empty())
            .collect();
    }

    let mut groups: Vec<Vec<LyricsWord>> = Vec::new();
    let mut open = false;
    for (start, text) in content {
        let start = millis(start);
        if let Some(previous) = groups.iter_mut().rev().find_map(|words| words.last_mut()) {
            previous.end = start.max(previous.start);
        }
        if !open || text.starts_with(BREAKS) {
            groups.push(Vec::new());
        }
        open = !text.ends_with(BREAKS);
        let text = text.trim_matches(BREAKS);
        if text.is_empty() {
            continue;
        }
        groups
            .last_mut()
            .expect("a line is always open")
            .push(LyricsWord {
                start,
                end: start,
                text: text.to_owned(),
            });
    }
    groups
        .into_iter()
        .filter_map(|words| {
            let start = words.first()?.start;
            let text: String = words.iter().map(|word| word.text.as_str()).collect();
            Some(line(start, text.trim().to_owned(), Some(words)))
        })
        .collect()
}

fn line(start: Duration, text: String, words: Option<Vec<LyricsWord>>) -> LyricsLine {
    LyricsLine {
        start,
        end: None,
        text,
        romanized: None,
        words,
        secondary: Vec::new(),
        voice: Voice::Lead,
    }
}

fn millis(value: u32) -> Duration {
    Duration::from_millis(u64::from(value))
}

/// A save of the editor's tags, planned against the file as it was before anything here read it.
pub struct Plan {
    /// The access and modification times the file keeps, with `keep_dates`.
    times: Option<FileTimes>,
    /// Whether the editor's date differs from the file's, which is when the date is written.
    pub date_changed: bool,
}

impl Plan {
    /// Plans a save of `tags` to the file at `path`, taking its times before reading its date.
    pub fn of(path: &Path, tags: &TrackTags, keep_dates: bool) -> Result<Self> {
        let times = kept_times(path, keep_dates)?;
        let date_changed = read(path)?.date != tags.date;
        Ok(Self {
            times,
            date_changed,
        })
    }
}

/// Writes the editor's tags. The date is written only when it differs from the one the editor was
/// shown, so a more precise date in a secondary tag survives an edit of another field.
/// With `keep_dates` the file keeps the access and modification times it had before anything here
/// read it. Answers whether the date changed.
#[cfg(test)]
pub fn write(path: &Path, tags: &TrackTags, keep_dates: bool) -> Result<bool> {
    let plan = Plan::of(path, tags, keep_dates)?;
    let date_changed = plan.date_changed;
    write_planned(path, tags, plan)?;
    Ok(date_changed)
}

/// Holds every other save off until the guard drops. A save of several files takes it before it
/// plans the first, so what it read stays true until its last file is written. The guard moves
/// into the blocking job that writes, so it is held until that job ends even if the caller stops
/// waiting.
pub async fn saving() -> tokio::sync::MutexGuard<'static, ()> {
    SAVING.lock().await
}

/// Fails, changing nothing, when the file at `path` cannot be opened for writing, so a save that
/// touches other files first can stop before it does when this one would be refused.
pub fn check_writable(path: &Path) -> Result<()> {
    File::options()
        .write(true)
        .open(path)
        .map(drop)
        .with_context(|| format!("cannot save the tags of {}", path.display()))
}

/// Writes the editor's tags as `plan` says.
pub fn write_planned(path: &Path, tags: &TrackTags, plan: Plan) -> Result<()> {
    let date_changed = plan.date_changed;
    update(path, plan.times, |tag| {
        set(tag, ItemKey::TrackTitle, &tags.title);
        set_artists(tag, &tags.artists);
        set(tag, ItemKey::AlbumTitle, &tags.album);
        set_album_artists(tag, &tags.album_artists);
        set(tag, ItemKey::Genre, &tags.genre);
        set(tag, ItemKey::Composer, &tags.composer);
        set(tag, ItemKey::Publisher, &tags.publisher);
        set(tag, ItemKey::Isrc, &tags.isrc);
        set(tag, ItemKey::Comment, &tags.comment);
        set(tag, ItemKey::Lyrics, &tags.lyrics);

        counted(tag, ItemKey::TrackNumber, &tags.track_number);
        counted(tag, ItemKey::TrackTotal, &tags.track_total);
        counted(tag, ItemKey::DiscNumber, &tags.disc_number);
        counted(tag, ItemKey::DiscTotal, &tags.disc_total);
        if date_changed {
            set_date(tag, &tags.date);
        }
    })
}

/// Whether `value` changes a file's date when written: a date, or nothing to remove it. Anything
/// else leaves the date alone, so it is no date to carry to other files.
pub fn takes_date(value: &str) -> bool {
    value.trim().is_empty() || date(value).is_some()
}

/// Writes `value` as the release date, keeping the file's times with `keep_dates`.
pub fn write_date(path: &Path, value: &str, keep_dates: bool) -> Result<()> {
    update(path, kept_times(path, keep_dates)?, |tag| {
        set_date(tag, value)
    })
}

/// Edits the tags of the file at `path` on a copy beside it and moves the copy over the file, so a
/// decoder playing the file keeps reading the audio it opened rather than bytes the new tag has
/// shifted. Given `times`, the copy takes them before it replaces the file, so its date added in
/// the library stays where it was. A file that cannot be edited this way is left as it was and the
/// error says why, rather than rewritten under a decoder. A file with several hard links is edited
/// where it is instead, since a copy moved over one name would leave the others on the old tags;
/// a decoder playing it may then stumble once.
fn update(path: &Path, times: Option<FileTimes>, change: impl Fn(&mut Tag)) -> Result<()> {
    // a copy could be written where the file itself may not be, so the file has to allow it
    check_writable(path)?;
    crate::watch::own_write(path);
    let draft = match identity(path)?.links > 1 {
        true => None,
        false => Draft::beside(path)?,
    };
    let Some(draft) = draft else {
        // only a failure once writing began may have changed the file
        save(path, edited(path, &change)?).map_err(InPlace)?;
        // the tags are saved by now, so dates that cannot be put back only cost the file its time
        if let Err(error) = keep_times(path, path, times) {
            log::warn!("local: {error:#}");
        }
        return Ok(());
    };
    edit_in_place(&draft.path, &change)?;
    keep_times(&draft.path, path, times)?;
    crate::watch::own_write(path);
    draft.replace().with_context(|| {
        format!(
            "cannot save the tags of {}: the edited copy could not take its place, so it is unchanged",
            path.display()
        )
    })
}

/// The error of a save that edited the file where it is rather than through a copy, so the file
/// may have changed before it failed and the library has to read it again. It reads as the error
/// it wraps.
#[derive(Debug)]
pub(super) struct InPlace(anyhow::Error);

impl std::fmt::Display for InPlace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for InPlace {}

impl InPlace {
    /// Whether `error` comes from a save that edited its file where it is.
    pub(super) fn caused(error: &anyhow::Error) -> bool {
        error.chain().any(|cause| cause.is::<Self>())
    }
}

/// Gives the file at `written` the `times` read from `path` before the write, if any.
fn keep_times(written: &Path, path: &Path, times: Option<FileTimes>) -> Result<()> {
    let Some(times) = times else {
        return Ok(());
    };
    File::options()
        .write(true)
        .open(written)
        .and_then(|file| file.set_times(times))
        .with_context(|| format!("cannot keep the dates of {}", path.display()))
}

/// Which file on disk a path leads to, after any symbolic link, and how many hard links it has.
/// Two paths to one file, through a symbolic or a hard link, have the same `file`.
pub struct Identity {
    pub file: (u64, u64),
    pub links: u64,
}

/// The [`Identity`] of the file at `path`.
pub fn identity(path: &Path) -> Result<Identity> {
    let context = || format!("cannot read the links of {}", path.display());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::metadata(path).with_context(context)?;
        Ok(Identity {
            file: (meta.dev(), meta.ino()),
            links: meta.nlink(),
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle as _;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let file = File::open(path).with_context(context)?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the handle is open for the duration of the call and `info` is a valid out
        // pointer.
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
            .with_context(context)?;
        Ok(Identity {
            file: (
                u64::from(info.dwVolumeSerialNumber),
                u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
            ),
            links: u64::from(info.nNumberOfLinks),
        })
    }
}

/// The times a write keeps with `keep_dates`, read before the write opens the file.
fn kept_times(path: &Path, keep_dates: bool) -> Result<Option<FileTimes>> {
    keep_dates.then(|| times_of(path)).transpose()
}

/// The access and modification times the file at `path` has now.
fn times_of(path: &Path) -> Result<FileTimes> {
    let before = std::fs::metadata(path)
        .with_context(|| format!("cannot read the dates of {}", path.display()))?;
    let mut times = FileTimes::new();
    if let Ok(modified) = before.modified() {
        times = times.set_modified(modified);
    }
    if let Ok(accessed) = before.accessed() {
        times = times.set_accessed(accessed);
    }
    #[cfg(windows)]
    if let Ok(created) = before.created() {
        times = std::os::windows::fs::FileTimesExt::set_created(times, created);
    }
    Ok(times)
}

/// Applies `change` to every tag the file holds, adding its primary tag when it has none, so a
/// player that reads a secondary tag such as ID3v1 sees the edit too. A leading ID3v2.3 tag is
/// saved as ID3v2.3 again, since players that cannot read ID3v2.4 fall back to the stale ID3v1.
fn edit_in_place(path: &Path, change: impl Fn(&mut Tag)) -> Result<()> {
    save(path, edited(path, change)?)
}

/// The tags of the file at `path` with `change` applied, read but not yet saved.
fn edited(path: &Path, change: impl Fn(&mut Tag)) -> Result<TaggedFile> {
    let mut tagged = Probe::open(path)
        .with_context(|| format!("cannot open {}", path.display()))?
        .read()
        .with_context(|| format!("cannot read the tags in {}", path.display()))?;
    if tagged.primary_tag().is_none() {
        let kind = tagged.primary_tag_type();
        tagged.insert_tag(Tag::new(kind));
    }
    let kinds: Vec<_> = tagged.tags().iter().map(Tag::tag_type).collect();
    if kinds.is_empty() {
        anyhow::bail!("{} cannot hold tags", path.display());
    }
    for kind in kinds {
        if let Some(tag) = tagged.tag_mut(kind) {
            change(tag);
        }
    }
    Ok(tagged)
}

/// Writes `tagged` back to the file at `path`, which it was read from.
fn save(path: &Path, tagged: TaggedFile) -> Result<()> {
    let stacked = matches!(tagged.file_type(), FileType::Mpeg | FileType::Aac);
    let options = WriteOptions::default().use_id3v23(stacked && leads_with_id3v23(path));
    tagged
        .save_to_path(path, options)
        .with_context(|| format!("cannot save the tags in {}", path.display()))?;
    if stacked {
        drop_stacked_id3v2(path)?;
    }
    Ok(())
}

/// A copy of a file in its own folder, which takes the edit and then replaces the file. The copy
/// has a short hidden name of its own that keeps only the file's extension, since lofty tells the
/// format by it, so a file whose name fills the folder's limit can still be copied. A copy that
/// never replaced the file is removed when dropped, and one a crash left behind is skipped by the
/// scan.
struct Draft {
    path: PathBuf,
    target: PathBuf,
}

impl Draft {
    /// Copies `path` beside the file it names, following a symbolic link so the link survives the
    /// move. The copy takes a name no file there has yet, so a file left by another program or an
    /// earlier crash is never touched. Its extension is the one `path` was found by, falling back
    /// to the target's, since a link may be the only name that says the format. On Unix it answers
    /// `None`, leaving no copy, when the copy could not keep the file's owner and group, since the
    /// file's mode would then open it to another group.
    fn beside(path: &Path) -> Result<Option<Self>> {
        let target = std::fs::canonicalize(path)
            .with_context(|| format!("cannot find {}", path.display()))?;
        let extension = path
            .extension()
            .or_else(|| target.extension())
            .map(|extension| extension.to_string_lossy())
            .filter(|extension| extension.len() <= DRAFT_EXTENSION)
            .map_or_else(String::new, |extension| format!(".{extension}"));
        let mut options = File::options();
        options.write(true).create_new(true);
        // On Unix only the owner may read the copy until it takes the file's own mode, so no one
        // the file keeps out can open it while the audio is copied in. On Linux it also takes the
        // file's own access ACL, or none, before that mode, so an entry the folder's default ACL
        // handed it never gains the read the mode's group bits would give it. On Windows no one
        // else may open the copy while this handle holds it, and it takes the file's own DACL
        // before any audio reaches it, so the folder's inherited entries never widen who reads
        // it. On macOS and the BSDs an ACL entry the folder hands new files still reaches it.
        // The copy also takes the file's extended attributes, the user ones on Linux and all of
        // them on macOS, so the move keeps what other programs noted on the file. The BSDs and
        // the alternate data streams of a Windows file are not carried.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            use windows::Win32::Storage::FileSystem::{FILE_GENERIC_WRITE, WRITE_DAC};
            options
                .access_mode(FILE_GENERIC_WRITE.0 | WRITE_DAC.0)
                .share_mode(0);
        }
        for _ in 0..DRAFT_TRIES {
            let serial = DRAFTS.fetch_add(1, Ordering::Relaxed);
            let draft = target.with_file_name(format!(
                "{DRAFT_PREFIX}{}-{serial}{extension}",
                std::process::id()
            ));
            let mut copy = match options.open(&draft) {
                Ok(copy) => copy,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("cannot make a copy of {}", path.display()));
                }
            };
            let draft = Self {
                path: draft,
                target,
            };
            let copied = File::open(&draft.target).and_then(|mut original| {
                #[cfg(unix)]
                if !carry_owner(&original, &copy)? {
                    return Ok(false);
                }
                #[cfg(windows)]
                carry_dacl(&original, &copy)?;
                std::io::copy(&mut original, &mut copy)?;
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                carry_attributes(&original, &copy)?;
                #[cfg(target_os = "linux")]
                mirror_acl(&original, &copy)?;
                copy.set_permissions(original.metadata()?.permissions())?;
                Ok(true)
            });
            // The handle closes before a failed copy is dropped, since Windows will not remove a
            // file this handle still holds without sharing.
            drop(copy);
            let kept =
                copied.with_context(|| format!("cannot make a copy of {}", path.display()))?;
            return Ok(kept.then_some(draft));
        }
        anyhow::bail!("cannot find a free name for a copy of {}", path.display())
    }

    /// Moves the edited copy over the file once the copy has reached the disk, so a crash right
    /// after the move cannot leave an empty file in its place. A decoder holding the file open
    /// goes on reading the replaced one until it closes it.
    fn replace(self) -> std::io::Result<()> {
        let copy = File::options().write(true).open(&self.path)?;
        match copy.sync_all() {
            // macOS asks for a full flush, which a network share may refuse while it still takes
            // a plain one
            #[cfg(target_os = "macos")]
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::ENOTTY | libc::EINVAL)
                ) =>
            {
                use std::os::fd::AsRawFd as _;
                // SAFETY: the descriptor is open for the duration of the call.
                if unsafe { libc::fsync(copy.as_raw_fd()) } != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            result => result?,
        }
        drop(copy);
        std::fs::rename(&self.path, &self.target)
    }
}

/// Whether `path` names a copy a tag edit made, which a crash may have left beside the file: the
/// prefix, a process id, a dash, a serial and at most an extension, so music whose own name only
/// starts like one is still scanned.
pub(super) fn is_draft(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let Some(rest) = name
        .strip_prefix(DRAFT_PREFIX)
        .or_else(|| name.strip_prefix(OLD_DRAFT_PREFIX))
    else {
        return false;
    };
    let stem = rest.split_once('.').map_or(rest, |(stem, _)| stem);
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    stem.split_once('-')
        .is_some_and(|(pid, serial)| digits(pid) && digits(serial))
}

impl Drop for Draft {
    fn drop(&mut self) {
        std::fs::remove_file(&self.path).ok();
    }
}

/// Gives `copy` the group of `original`, so the mode it takes next opens it to the same group as
/// the file. Answers false when the copy can keep neither the file's owner nor its group, which a
/// file owned by someone else or in a group this user is not in cannot.
#[cfg(unix)]
fn carry_owner(original: &File, copy: &File) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::MetadataExt as _;
    let (from, to) = (original.metadata()?, copy.metadata()?);
    if from.uid() != to.uid() {
        return Ok(false);
    }
    if from.gid() == to.gid() {
        return Ok(true);
    }
    // SAFETY: the descriptor is open for the duration of the call; an owner of -1 is left as is.
    if unsafe { libc::fchown(copy.as_raw_fd(), libc::uid_t::MAX, from.gid()) } == 0 {
        return Ok(true);
    }
    match std::io::Error::last_os_error() {
        error if error.raw_os_error() == Some(libc::EPERM) => Ok(false),
        error => Err(error),
    }
}

/// Gives `copy` the `user.` extended attributes of `original`, which a file manager or tagger
/// may have kept on it. A file system without them has none to carry; any other failure refuses
/// the copy rather than lose them.
#[cfg(target_os = "linux")]
fn carry_attributes(original: &File, copy: &File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;
    let (from, to) = (original.as_raw_fd(), copy.as_raw_fd());
    let last = std::io::Error::last_os_error;
    // SAFETY: both descriptors are open for the duration of the calls, every name is a C string,
    // and every buffer passed is valid for the length given with it.
    unsafe {
        let size = libc::flistxattr(from, std::ptr::null_mut(), 0);
        if size < 0 {
            let error = last();
            return match error.raw_os_error() {
                Some(libc::EOPNOTSUPP) => Ok(()),
                _ => Err(error),
            };
        }
        let mut names = vec![0_u8; size as usize];
        let size = libc::flistxattr(from, names.as_mut_ptr().cast(), names.len());
        if size < 0 {
            return Err(last());
        }
        names.truncate(size as usize);
        for name in names.split(|&byte| byte == 0) {
            if !name.starts_with(b"user.") {
                continue;
            }
            let name = std::ffi::CString::new(name).map_err(std::io::Error::other)?;
            let size = libc::fgetxattr(from, name.as_ptr(), std::ptr::null_mut(), 0);
            if size < 0 {
                let error = last();
                match error.raw_os_error() {
                    Some(libc::ENODATA) => continue,
                    _ => return Err(error),
                }
            }
            let mut value = vec![0_u8; size as usize];
            let size = libc::fgetxattr(from, name.as_ptr(), value.as_mut_ptr().cast(), value.len());
            if size < 0 {
                return Err(last());
            }
            if libc::fsetxattr(to, name.as_ptr(), value.as_ptr().cast(), size as usize, 0) != 0 {
                return Err(last());
            }
        }
    }
    Ok(())
}

/// Gives `copy` every extended attribute of `original`, Finder tags and comments included.
#[cfg(target_os = "macos")]
fn carry_attributes(original: &File, copy: &File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: both descriptors are open for the duration of the call, and a null state is one
    // `fcopyfile` makes for itself.
    let copied = unsafe {
        libc::fcopyfile(
            original.as_raw_fd(),
            copy.as_raw_fd(),
            std::ptr::null_mut(),
            libc::COPYFILE_XATTR,
        )
    };
    match copied {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// Gives `copy` the POSIX access ACL of `original`, or removes the one it inherited when
/// `original` has none. A file system without ACLs leaves both as they are.
#[cfg(target_os = "linux")]
fn mirror_acl(original: &File, copy: &File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;
    const ACCESS: &std::ffi::CStr = c"system.posix_acl_access";
    let quiet = |error: std::io::Error| match error.raw_os_error() {
        Some(libc::ENODATA | libc::EOPNOTSUPP) => Ok(()),
        _ => Err(error),
    };
    // SAFETY: both descriptors are open for the duration of the calls, the name is a C string,
    // and every buffer passed is valid for the length given with it.
    unsafe {
        let size = libc::fgetxattr(
            original.as_raw_fd(),
            ACCESS.as_ptr(),
            std::ptr::null_mut(),
            0,
        );
        if size < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ENODATA) {
                return quiet(error);
            }
            return match libc::fremovexattr(copy.as_raw_fd(), ACCESS.as_ptr()) {
                0 => Ok(()),
                _ => quiet(std::io::Error::last_os_error()),
            };
        }
        let mut value = vec![0_u8; size as usize];
        let size = libc::fgetxattr(
            original.as_raw_fd(),
            ACCESS.as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
        );
        if size < 0 {
            return Err(std::io::Error::last_os_error());
        }
        match libc::fsetxattr(
            copy.as_raw_fd(),
            ACCESS.as_ptr(),
            value.as_ptr().cast(),
            size as usize,
            0,
        ) {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    }
}

/// Gives `copy` the DACL of `original`, kept apart from the folder's inherited entries when the
/// file's own is. A volume that keeps no ACLs, such as FAT, has none to carry; any other failure
/// refuses the copy rather than leave it with the folder's access.
#[cfg(windows)]
fn carry_dacl(original: &File, copy: &File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle as _;
    use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{
        GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo,
    };
    use windows::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorControl,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
        UNPROTECTED_DACL_SECURITY_INFORMATION,
    };
    use windows::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
    const FILE_PERSISTENT_ACLS: u32 = 0x8;

    let source = HANDLE(original.as_raw_handle());
    let mut flags = 0;
    // SAFETY: both handles are open for the duration of the calls, every out pointer is valid,
    // and the descriptor GetSecurityInfo allocates, which `dacl` points into, is freed once.
    unsafe {
        GetVolumeInformationByHandleW(source, None, None, None, Some(&mut flags), None)?;
        if flags & FILE_PERSISTENT_ACLS == 0 {
            return Ok(());
        }
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        GetSecurityInfo(
            source,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut dacl),
            None,
            Some(&mut descriptor),
        )
        .ok()?;
        let mut control = 0;
        let mut revision = 0;
        let carried = GetSecurityDescriptorControl(descriptor, &mut control, &mut revision)
            .and_then(|()| {
                let inheritance = match control & SE_DACL_PROTECTED.0 != 0 {
                    true => PROTECTED_DACL_SECURITY_INFORMATION,
                    false => UNPROTECTED_DACL_SECURITY_INFORMATION,
                };
                SetSecurityInfo(
                    HANDLE(copy.as_raw_handle()),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | inheritance,
                    None,
                    None,
                    Some(dacl),
                    None,
                )
                .ok()
            });
        LocalFree(Some(HLOCAL(descriptor.0)));
        Ok(carried?)
    }
}

fn leads_with_id3v23(path: &Path) -> bool {
    let mut header = [0; 4];
    File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .is_ok_and(|()| header == *b"ID3\x03")
}

/// Removes every ID3v2 tag that directly follows the first one. Lofty reads stacked tags as one,
/// letting the later ones win, but saves only the first, so a stale tag behind it would undo the
/// edit on the next read. The saved tag already holds every frame merged from the others.
fn drop_stacked_id3v2(path: &Path) -> Result<()> {
    let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let Some(first) = id3v2_len(&bytes) else {
        return Ok(());
    };
    let mut end = first;
    while let Some(len) = bytes.get(end..).and_then(id3v2_len) {
        end += len;
    }
    if end == first {
        return Ok(());
    }
    let mut kept = Vec::with_capacity(bytes.len() - (end - first));
    kept.extend_from_slice(&bytes[..first]);
    kept.extend_from_slice(&bytes[end..]);
    std::fs::write(path, kept)
        .with_context(|| format!("cannot drop the stacked tags in {}", path.display()))
}

/// Writes the date, leaving the file's own spelling alone while it reads as the same date. An empty
/// value removes the date and a value that is not a date leaves it alone, so a typo never clears it.
fn set_date(tag: &mut Tag, value: &str) {
    let wanted = match value.trim().is_empty() {
        true => None,
        false => match date(value) {
            Some(date) => Some(date),
            None => return,
        },
    };
    if wanted == tag.date().filter(|date| date.year > 0) {
        return;
    }
    match wanted {
        Some(date) => tag.set_date(date),
        None => tag.remove_date(),
    }
}

fn text(value: Option<std::borrow::Cow<'_, str>>) -> String {
    value
        .map(|value| value.trim().to_owned())
        .unwrap_or_default()
}

fn held(tag: &Tag, key: ItemKey) -> String {
    tag.get_string(key).map(str::to_owned).unwrap_or_default()
}

/// A ReplayGain value such as `-7.23 dB`, read as its number of decibels.
fn decibels(value: &str) -> Option<f32> {
    value
        .trim()
        .trim_end_matches(|c: char| c.is_ascii_alphabetic())
        .trim()
        .parse()
        .ok()
}

fn number(value: Option<u32>) -> String {
    value
        .filter(|value| *value > 0)
        .map(|value| value.to_string())
        .unwrap_or_default()
}

/// The full length of the ID3v2 tag at the start of `bytes`, header and footer included.
fn id3v2_len(bytes: &[u8]) -> Option<usize> {
    let header = bytes.get(..10)?;
    if &header[..3] != b"ID3" || header[6..].iter().any(|byte| *byte >= 0x80) {
        return None;
    }
    let size = header[6..]
        .iter()
        .fold(0usize, |size, byte| (size << 7) | usize::from(*byte));
    let footer = match header[5] & 0x10 != 0 {
        true => 10,
        false => 0,
    };
    Some(10 + size + footer).filter(|len| *len <= bytes.len())
}

/// A bare year or a full ISO date such as `2004-05-12`, spelled the way the editor shows a date.
/// Anything else is `None`, since lofty would read a typo as a shorter date and drop an
/// out-of-range one when it saves.
fn date(value: &str) -> Option<Timestamp> {
    let value = value.trim();
    let date = value.parse::<Timestamp>().ok()?;
    let fits = |field: Option<u8>, range: RangeInclusive<u8>| {
        field.is_none_or(|field| range.contains(&field))
    };
    (date.year > 0
        && date.to_string() == value
        && fits(date.month, 1..=12)
        && fits(date.day, 1..=31)
        && fits(date.hour, 0..=23)
        && fits(date.minute, 0..=59)
        && fits(date.second, 0..=59))
    .then_some(date)
}

/// Writes one field, leaving it alone when it already reads as `value`, so a key the file holds
/// several values under is not cut down to the first one the editor showed.
fn set(tag: &mut Tag, key: ItemKey, value: &str) {
    let value = value.trim();
    if tag.get_string(key).map(str::trim) == Some(value) {
        return;
    }
    match value.is_empty() {
        true => {
            tag.remove_key(key);
        }
        false => {
            tag.insert_text(key, value.to_owned());
        }
    }
}

/// Writes one value per artist under both track artist keys. An unchanged list leaves the
/// original credit untouched when editing another field.
fn set_artists(tag: &mut Tag, artists: &[String]) {
    if wire::artists(tag) != names(artists) {
        set_names(tag, [ItemKey::TrackArtist, ItemKey::TrackArtists], artists);
    }
}

/// Writes one value per artist under both album artist keys. An unchanged list leaves the
/// original credit untouched when editing another field.
fn set_album_artists(tag: &mut Tag, artists: &[String]) {
    if wire::album_artists(tag) != names(artists) {
        set_names(tag, [ItemKey::AlbumArtist, ItemKey::AlbumArtists], artists);
    }
}

/// Replaces every value under `keys` with one value per nonempty name, in order.
fn set_names(tag: &mut Tag, keys: [ItemKey; 2], artists: &[String]) {
    for key in keys {
        tag.remove_key(key);
    }
    for name in names(artists) {
        for key in keys {
            tag.push(TagItem::new(key, ItemValue::Text(name.clone())));
        }
    }
}

/// The trimmed names, without the empty ones.
fn names(artists: &[String]) -> Vec<String> {
    artists
        .iter()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect()
}

fn counted(tag: &mut Tag, key: ItemKey, value: &str) {
    match value.trim().parse::<u32>().ok().filter(|value| *value > 0) {
        Some(value) => set(tag, key, &value.to_string()),
        None => set(tag, key, ""),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn entries(content: &[(u32, &str)]) -> Vec<(u32, String)> {
        content
            .iter()
            .map(|(start, text)| (*start, (*text).to_owned()))
            .collect()
    }

    #[test]
    fn a_frame_without_newlines_is_timed_by_line() {
        let lines = sylt_lines(entries(&[(1000, "one"), (3000, " two ")]));

        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1].text, "two");
        assert!(lines.iter().all(|line| line.words.is_none()));
    }

    #[test]
    fn a_leading_newline_opens_a_line_of_syllables() {
        let lines = sylt_lines(entries(&[
            (1000, "\nBeau"),
            (1200, "ti"),
            (1400, "ful "),
            (1600, "day"),
            (3000, "\nNext"),
        ]));

        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "Beautiful day");
        assert_eq!(lines[1].start, Duration::from_millis(3000));
        let words = lines[0]
            .words
            .as_ref()
            .expect("the line is timed by syllable");
        assert_eq!(words.len(), 4);
        assert_eq!(words[3].end, Duration::from_millis(3000));
    }

    #[test]
    fn a_trailing_newline_closes_the_line() {
        let lines = sylt_lines(entries(&[(0, "a "), (500, "b\n"), (1000, "c")]));

        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "a b");
        assert_eq!(lines[1].start, Duration::from_millis(1000));
    }

    /// Writes a FLAC file holding no audio and the Vorbis comments given, each as `KEY=value`.
    pub(crate) fn flac(path: &Path, comments: &[&str]) {
        let mut info = vec![0x10, 0x00, 0x10, 0x00, 0, 0, 0, 0, 0, 0];
        let packed: u64 = (44_100 << 44) | (1 << 41) | (15 << 36);
        info.extend_from_slice(&packed.to_be_bytes());
        info.extend_from_slice(&[0; 16]);

        let vendor = b"musicat";
        let mut block = Vec::new();
        block.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        block.extend_from_slice(vendor);
        block.extend_from_slice(&(comments.len() as u32).to_le_bytes());
        for comment in comments {
            block.extend_from_slice(&(comment.len() as u32).to_le_bytes());
            block.extend_from_slice(comment.as_bytes());
        }

        let mut bytes = b"fLaC".to_vec();
        bytes.push(0x00);
        bytes.extend_from_slice(&(info.len() as u32).to_be_bytes()[1..]);
        bytes.extend_from_slice(&info);
        bytes.push(0x84);
        bytes.extend_from_slice(&(block.len() as u32).to_be_bytes()[1..]);
        bytes.extend_from_slice(&block);
        std::fs::write(path, bytes).unwrap();
    }

    fn stored(path: &Path) -> Tag {
        Probe::open(path)
            .unwrap()
            .read()
            .unwrap()
            .primary_tag()
            .cloned()
            .expect("a tag")
    }

    #[test]
    fn saving_a_new_title_keeps_every_genre() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let path = dir.join("song.flac");
        flac(&path, &["TITLE=Song", "GENRE=Rock", "GENRE=Pop"]);

        let mut tags = read(&path).unwrap();
        tags.title = "Renamed".to_owned();
        write(&path, &tags, false).unwrap();

        let tag = stored(&path);
        assert_eq!(tag.title().as_deref(), Some("Renamed"));
        assert_eq!(
            tag.get_strings(ItemKey::Genre).collect::<Vec<_>>(),
            ["Rock", "Pop"]
        );
    }

    #[test]
    fn saving_a_new_title_keeps_the_full_date() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let path = dir.join("song.flac");
        flac(&path, &["TITLE=Song", "DATE=2004-05-12"]);

        let mut tags = read(&path).unwrap();
        tags.title = "Renamed".to_owned();
        write(&path, &tags, false).unwrap();

        assert_eq!(
            stored(&path).get_string(ItemKey::RecordingDate),
            Some("2004-05-12")
        );
    }

    #[test]
    fn saving_a_new_year_replaces_the_date() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let path = dir.join("song.flac");
        flac(&path, &["TITLE=Song", "DATE=2004-05-12"]);

        let mut tags = read(&path).unwrap();
        tags.date = "2010".to_owned();
        write(&path, &tags, false).unwrap();

        assert_eq!(
            stored(&path).get_string(ItemKey::RecordingDate),
            Some("2010")
        );
    }

    /// Regression for #2203: a save that rewrote the file in place shifted the audio under the
    /// decoder playing it, which then skipped or blipped.
    #[test]
    fn saving_leaves_an_open_file_reading_the_old_bytes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("song.flac");
        flac(&path, &["TITLE=Song"]);
        let before = std::fs::read(&path).unwrap();
        let mut playing = File::open(&path).unwrap();

        let mut tags = read(&path).unwrap();
        tags.title = "A much longer title than the one the file had".to_owned();
        write(&path, &tags, false).unwrap();

        let mut seen = Vec::new();
        playing.read_to_end(&mut seen).unwrap();
        assert_eq!(seen, before);
        assert_eq!(stored(&path).title().as_deref(), Some(tags.title.as_str()));
        let left: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["song.flac"]);
    }

    #[test]
    fn saving_leaves_a_file_named_like_the_copy_alone() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("song.flac");
        let other = root.path().join(".musicat-song.flac");
        flac(&path, &["TITLE=Song"]);
        std::fs::write(&other, b"not ours").unwrap();

        let mut tags = read(&path).unwrap();
        tags.title = "Renamed".to_owned();
        write(&path, &tags, false).unwrap();

        assert_eq!(std::fs::read(&other).unwrap(), b"not ours");
        assert_eq!(stored(&path).title().as_deref(), Some("Renamed"));
    }

    /// Regression: the copy that replaces the file left behind the attributes other programs
    /// keep on it.
    #[cfg(target_os = "linux")]
    #[test]
    fn saving_keeps_the_files_user_attributes() {
        use std::os::unix::ffi::OsStrExt as _;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("song.flac");
        flac(&path, &["TITLE=Song"]);
        let file = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let name = c"user.musicat.test";
        // SAFETY: the path and name are C strings and the value is valid for its length.
        let set =
            unsafe { libc::setxattr(file.as_ptr(), name.as_ptr(), b"keep".as_ptr().cast(), 4, 0) };
        if set != 0 {
            // a file system without user attributes has nothing to lose
            return;
        }

        let mut tags = read(&path).unwrap();
        tags.title = "Renamed".to_owned();
        write(&path, &tags, false).unwrap();

        let mut value = [0_u8; 16];
        // SAFETY: as above, with a buffer valid for its length.
        let size = unsafe {
            libc::getxattr(
                file.as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        assert_eq!(size, 4);
        assert_eq!(&value[..4], b"keep");
        assert_eq!(stored(&path).title().as_deref(), Some("Renamed"));
    }

    #[cfg(unix)]
    #[test]
    fn saving_through_a_link_keeps_the_link() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("song.flac");
        let link = root.path().join("link.flac");
        flac(&path, &["TITLE=Song"]);
        std::os::unix::fs::symlink(&path, &link).unwrap();

        let mut tags = read(&link).unwrap();
        tags.title = "Renamed".to_owned();
        write(&link, &tags, false).unwrap();

        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert_eq!(stored(&path).title().as_deref(), Some("Renamed"));
    }

    #[test]
    fn only_a_name_shaped_like_a_copy_is_a_copy() {
        assert!(is_draft(Path::new("/music/.musicat-draft-412-7.flac")));
        assert!(is_draft(Path::new("/music/.sonora-draft-412-7.flac")));
        assert!(is_draft(Path::new("/music/.sonora-draft-412-7")));
        assert!(!is_draft(Path::new("/music/.sonora-draft-notes.flac")));
        assert!(!is_draft(Path::new("/music/.sonora-draft-412.flac")));
        assert!(!is_draft(Path::new("/music/song.flac")));
    }

    #[cfg(windows)]
    #[test]
    fn keeping_dates_keeps_the_created_time() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("song.flac");
        flac(&path, &["TITLE=Song"]);
        let created = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let times = std::os::windows::fs::FileTimesExt::set_created(FileTimes::new(), created);
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(times)
            .unwrap();

        let mut tags = read(&path).unwrap();
        tags.title = "Renamed".to_owned();
        write(&path, &tags, true).unwrap();

        assert_eq!(
            std::fs::metadata(&path).unwrap().created().unwrap(),
            created
        );
    }

    #[test]
    fn saving_a_hard_linked_file_changes_every_name() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("song.flac");
        let link = root.path().join("link.flac");
        flac(&path, &["TITLE=Song"]);
        std::fs::hard_link(&path, &link).unwrap();

        let mut tags = read(&path).unwrap();
        tags.title = "Renamed".to_owned();
        write(&path, &tags, false).unwrap();

        assert_eq!(stored(&path).title().as_deref(), Some("Renamed"));
        assert_eq!(stored(&link).title().as_deref(), Some("Renamed"));
    }

    /// A save that fails while reading a hard-linked file wrote nothing, so the library keeps
    /// what it last read from it, as it does for a save through a copy.
    #[test]
    fn a_save_that_fails_before_writing_does_not_count_as_in_place() {
        let root = tempfile::tempdir().unwrap();
        let alone = root.path().join("alone.flac");
        let linked = root.path().join("linked.flac");
        std::fs::write(&alone, b"not audio").unwrap();
        std::fs::write(&linked, b"not audio").unwrap();
        std::fs::hard_link(&linked, root.path().join("link.flac")).unwrap();

        let copied = write_date(&alone, "2001", false).unwrap_err();
        let linked = write_date(&linked, "2001", false).unwrap_err();

        assert!(!InPlace::caused(&copied));
        assert!(!InPlace::caused(&linked));
    }
}
