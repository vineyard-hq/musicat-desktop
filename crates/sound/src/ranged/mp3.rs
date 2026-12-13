//! MP3 files entered part way.
//!
//! An MPEG frame carries no time of its own, so a decoder entered part way counts from zero and
//! relies on a verified byte-to-time mapping. A VBR file with a Xing or Info seek table maps
//! through that table, and a constant-bitrate file with a verified Info header maps linearly. Any
//! other MP3 — including VBR without a seek table — yields no [`Layout`] so the caller counts
//! decoded samples from the top instead of guessing.
//!
//! A graft lands on the first frame [`sync`] can vouch for, since the decoder would otherwise scan
//! stray bytes for any format's marker.

use std::time::Duration;

use crate::stream::{Body, Spool, Stream};

/// The layer III bitrates in kbit/s by the header's bitrate index, for MPEG-1 and then for
/// MPEG-2 and 2.5.
const BITRATES: [[u16; 15]; 2] = [
    [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ],
    [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
];

/// The version bits of an MPEG-1 header. MPEG-2 is 2, MPEG-2.5 is 0 and 1 is reserved.
const MPEG1: u8 = 3;

/// An ID3v2 tag's own header, and the footer it may end with.
const TAG_HEADER: usize = 10;

/// How many stray bytes may sit between the ID3 tags and the first frame, as the padding some
/// taggers leave without counting it in the tag.
const PADDING: usize = 4096;

/// How far past the ID3 tags the first frame is looked for, which also bounds what one look
/// at the start of the file reads.
const SCAN_WINDOW: usize = 16 * 1024;

/// What one MPEG layer III frame header says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// The two version bits, [`MPEG1`] for MPEG-1.
    version: u8,
    rate: u32,
    bitrate: u32,
    mono: bool,
    /// The whole frame in bytes, header included.
    pub(crate) length: usize,
}

/// Where an MP3 file's frames sit, which is what placing a time in it by its bytes goes on.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    length: Duration,
    size: u64,
    /// Where the ID3 tags end, which a decoder entered part way is given in front of the frames.
    pub head: usize,
    /// Where the first frame of audio starts, past a Xing or Info frame.
    start: u64,
    mapping: Mapping,
}

/// How time maps to bytes for a file whose frame layout has been verified.
#[derive(Clone, Copy, Debug)]
enum Mapping {
    Toc(Toc),
    Linear { end: u64 },
}

/// What a leading Xing or Info header frame declares about the stream.
enum Tag {
    Xing {
        bytes: Option<u64>,
        toc: Option<[u8; 100]>,
    },
    Info {
        frames: Option<u64>,
        bytes: Option<u64>,
        toc: Option<[u8; 100]>,
    },
}

/// A Xing table. Entry `i` is where `i` percent of the track starts, in 256ths of `bytes`
/// counted from the first frame at `first`.
#[derive(Clone, Copy, Debug)]
struct Toc {
    first: u64,
    bytes: u64,
    entries: [u8; 100],
}

impl Header {
    /// The layer III header at the start of `bytes`, when the first four bytes are one. Other
    /// layers, free-format and reserved values are refused, which keeps random bytes from
    /// passing for a header.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let [first, second, third, fourth] = *bytes.first_chunk::<4>()?;
        if first != 0xff
            || second & 0xe0 != 0xe0
            || (second >> 1) & 0x03 != 1
            || fourth & 0x03 == 0x02
        {
            return None;
        }
        let version = (second >> 3) & 0x03;
        let rates = match version {
            MPEG1 => [44100, 48000, 32000],
            2 => [22050, 24000, 16000],
            0 => [11025, 12000, 8000],
            _ => return None,
        };
        let rate = *rates.get(usize::from((third >> 2) & 0x03))?;
        let bitrates = &BITRATES[usize::from(version != MPEG1)];
        let bitrate = match usize::from(third >> 4) {
            0 | 15 => return None,
            index => u32::from(bitrates[index]) * 1000,
        };
        let per_frame = match version {
            MPEG1 => 144,
            _ => 72,
        };
        Some(Self {
            version,
            rate,
            bitrate,
            mono: fourth >> 6 == 0x03,
            length: (per_frame * bitrate / rate) as usize + usize::from((third >> 1) & 0x01),
        })
    }

    /// Whether `other` belongs to the same stream, which a frame and the one after it do.
    fn similar(&self, other: &Self) -> bool {
        self.version == other.version && self.rate == other.rate && self.mono == other.mono
    }

    /// Playback time of one frame at this header's sample rate.
    pub(crate) fn duration(&self) -> Duration {
        Duration::from_secs_f64(f64::from(self.samples_per_frame()) / f64::from(self.rate))
    }

    /// How many PCM samples per channel one frame decodes to.
    fn samples_per_frame(&self) -> u32 {
        match self.version {
            MPEG1 => 1152,
            _ => 576,
        }
    }

    /// How long the frame's side information is, which a Xing tag follows.
    pub(crate) fn side_info(&self) -> usize {
        match (self.version == MPEG1, self.mono) {
            (true, true) => 17,
            (true, false) => 32,
            (false, true) => 9,
            (false, false) => 17,
        }
    }
}

impl Layout {
    /// The layout of an MP3 file that `main` is downloading, once it knows the file's size and
    /// the start of the file has arrived. This waits for the start, bounded by the patience of
    /// a read. `None` for a track of no known length, a file that is not MP3, or an MP3 without a
    /// verified byte-to-time mapping.
    pub fn measure<B: Body>(main: &Stream<B>, length: Duration) -> Option<Self> {
        if length.is_zero() {
            return None;
        }
        let size = main.total()?;
        main.awaiting(|_, spool, complete| scan(spool, length, size, complete))
            .flatten()
    }

    /// The byte `at` is taken to fall on.
    pub fn byte(&self, at: Duration) -> u64 {
        let share = (at.as_secs_f64() / self.length.as_secs_f64()).clamp(0.0, 1.0);
        let byte = match &self.mapping {
            Mapping::Toc(toc) => toc.byte(share),
            Mapping::Linear { end } => {
                self.start + (end.saturating_sub(self.start) as f64 * share) as u64
            }
        };
        byte.clamp(self.start, self.size)
    }

    /// The time byte `from` is taken to fall on, the other way round from [`byte`](Self::byte).
    pub fn time(&self, from: u64) -> Duration {
        let share = match &self.mapping {
            Mapping::Toc(toc) => toc.share(from),
            Mapping::Linear { end } if *end > self.start => {
                from.saturating_sub(self.start) as f64 / (*end - self.start) as f64
            }
            Mapping::Linear { .. } => 0.0,
        };
        self.length.mul_f64(share.clamp(0.0, 1.0))
    }
}

impl Toc {
    /// The byte `share` of the track starts at, between the table's whole percents.
    fn byte(&self, share: f64) -> u64 {
        let percent = share * 100.0;
        let index = (percent as usize).min(99);
        let (low, high) = self.bounds(index);
        let fraction = low + (high - low) * (percent - index as f64);
        self.first + (fraction / 256.0 * self.bytes as f64) as u64
    }

    /// The share of the track byte `from` falls in, the other way round from
    /// [`byte`](Self::byte).
    fn share(&self, from: u64) -> f64 {
        let fraction =
            (from.saturating_sub(self.first) as f64 / self.bytes as f64 * 256.0).clamp(0.0, 256.0);
        let index = self
            .entries
            .iter()
            .rposition(|entry| f64::from(*entry) <= fraction)
            .unwrap_or(0);
        let (low, high) = self.bounds(index);
        let within = match high > low {
            true => ((fraction - low) / (high - low)).clamp(0.0, 1.0),
            false => 0.0,
        };
        (index as f64 + within) / 100.0
    }

    /// Where percent `index` and the one after it start, in 256ths. The end of the stream is
    /// the bound after the last.
    fn bounds(&self, index: usize) -> (f64, f64) {
        let low = f64::from(self.entries[index]);
        let high = self
            .entries
            .get(index + 1)
            .map_or(256.0, |entry| f64::from(*entry));
        (low, high.max(low))
    }
}

/// Where the first frame in `bytes` starts that the next frame follows straight after, which
/// random bytes almost never manage. A frame whose follower is past the end of `bytes` is not
/// vouched for yet.
pub fn sync(bytes: &[u8]) -> Option<usize> {
    (0..bytes.len()).find(|&at| {
        let Some(frame) = Header::parse(&bytes[at..]) else {
            return false;
        };
        bytes
            .get(at + frame.length..)
            .and_then(Header::parse)
            .is_some_and(|next| frame.similar(&next))
    })
}

/// Reads the start of an MP3 file of `size` bytes and `length`: the ID3 tags, the first frame
/// after them, and a verified Xing/Info seek table or verified constant-bitrate Info tag. `None`
/// while too little has arrived to say, and `Some(None)` when no verified mapping is present.
fn scan(spool: &Spool, length: Duration, size: u64, complete: bool) -> Option<Option<Layout>> {
    let head = tags(spool)?;
    let wanted = head + SCAN_WINDOW;
    let full = complete || spool.len() >= wanted;
    let window = spool.view(head..spool.len().min(wanted)).ok()?;
    let Some(skip) = sync(&window).filter(|skip| *skip <= PADDING) else {
        return full.then_some(None);
    };
    let frame = Header::parse(&window[skip..])?;
    let first = (head + skip) as u64;
    let start = (first + frame.length as u64).min(size);
    let Some(found) = tag(&frame, window.get(skip..skip + frame.length)?) else {
        return Some(None);
    };
    let (bytes, entries) = match found {
        Tag::Xing { bytes, toc }
        | Tag::Info {
            bytes,
            toc: toc @ Some(_),
            ..
        } => (bytes, toc),
        Tag::Info {
            frames,
            bytes,
            toc: None,
        } => {
            if !full {
                return None;
            }
            if let (Some(frames), Some(bytes)) = (frames, bytes)
                && first.checked_add(bytes).is_some_and(|end| end <= size)
                && verified_cbr(
                    &window[skip + frame.length..],
                    &frame,
                    frames,
                    bytes,
                    length,
                )
            {
                return Some(Some(Layout {
                    length,
                    size,
                    head,
                    start,
                    mapping: Mapping::Linear { end: first + bytes },
                }));
            }
            return Some(None);
        }
    };
    let Some(entries) = entries else {
        return Some(None);
    };
    let stream_bytes = bytes
        .filter(|&bytes| bytes > 0 && first.checked_add(bytes).is_some_and(|end| end <= size))
        .unwrap_or_else(|| size.saturating_sub(first));
    if stream_bytes == 0 {
        return Some(None);
    }
    Some(Some(Layout {
        length,
        size,
        head,
        start,
        mapping: Mapping::Toc(Toc {
            first,
            bytes: stream_bytes,
            entries,
        }),
    }))
}

/// Verifies that an Info-tagged file's scanned audio frames, frame count, byte count, and
/// declared duration all agree with a single constant bitrate.
fn verified_cbr(audio: &[u8], info: &Header, frames: u64, bytes: u64, length: Duration) -> bool {
    if frames == 0 || bytes <= info.length as u64 {
        return false;
    }
    let Some(first_audio) = Header::parse(audio) else {
        return false;
    };
    if !info.similar(&first_audio) {
        return false;
    }
    let mut offset = first_audio.length;
    while offset + 4 <= audio.len() {
        if audio[offset..].starts_with(b"TAG") && audio.len() - offset == 128 {
            break;
        }
        let Some(next) = Header::parse(&audio[offset..]) else {
            return false;
        };
        if !first_audio.similar(&next) || next.bitrate != first_audio.bitrate {
            return false;
        }
        offset = match offset.checked_add(next.length) {
            Some(end) if end <= audio.len() => end,
            _ => break,
        };
    }
    let samples_per_frame = f64::from(first_audio.samples_per_frame());
    let expected_duration = frames as f64 * samples_per_frame / f64::from(first_audio.rate);
    let duration_slack = (length.as_secs_f64() * 0.02).max(2.0);
    if (expected_duration - length.as_secs_f64()).abs() > duration_slack {
        return false;
    }
    let expected_bytes = frames as f64 * (samples_per_frame / 8.0) * f64::from(first_audio.bitrate)
        / f64::from(first_audio.rate);
    let audio_bytes = (bytes - info.length as u64) as f64;
    let byte_slack = (expected_bytes * 0.01).max((first_audio.length * 4) as f64);
    (audio_bytes - expected_bytes).abs() <= byte_slack
}

/// Where the ID3v2 tags at the start of the file end, or zero without one. `None` while a tag
/// header has not all arrived.
fn tags(spool: &Spool) -> Option<usize> {
    let mut at = 0usize;
    loop {
        let mut header = [0u8; TAG_HEADER];
        spool.read_at(at, &mut header).ok()?;
        let size = &header[6..];
        if &header[..3] != b"ID3" || size.iter().any(|byte| byte & 0x80 != 0) {
            return Some(at);
        }
        let size = size
            .iter()
            .fold(0usize, |size, byte| (size << 7) | usize::from(*byte));
        let footer = match header[5] & 0x10 {
            0 => 0,
            _ => TAG_HEADER,
        };
        at += TAG_HEADER + size + footer;
    }
}

/// Parses a leading Xing or Info header frame, keeping any frame count, byte count, and monotonic
/// seek table it carries.
fn tag(frame: &Header, body: &[u8]) -> Option<Tag> {
    let at = 4 + frame.side_info();
    let kind = body.get(at..at + 4)?;
    if kind != b"Xing" && kind != b"Info" {
        return None;
    }
    let flags = u32::from_be_bytes(*body.get(at + 4..)?.first_chunk::<4>()?);
    let mut field = at + 8;
    let frames = match flags & 0x01 {
        0 => None,
        _ => {
            let count = u32::from_be_bytes(*body.get(field..)?.first_chunk::<4>()?);
            field += 4;
            Some(u64::from(count))
        }
    };
    let bytes = match flags & 0x02 {
        0 => None,
        _ => {
            let count = u32::from_be_bytes(*body.get(field..)?.first_chunk::<4>()?);
            field += 4;
            Some(u64::from(count))
        }
    };
    let toc = (flags & 0x04 != 0)
        .then(|| body.get(field..)?.first_chunk::<100>().copied())
        .flatten()
        .filter(|toc| toc.windows(2).all(|pair| pair[0] <= pair[1]) && toc[99] > toc[0]);
    Some(match kind {
        b"Xing" => Tag::Xing { bytes, toc },
        _ => Tag::Info { frames, bytes, toc },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ranged::spool;

    /// An MPEG-1 layer III header at 128 kbit/s and 44.1 kHz, stereo, unpadded.
    const FRAME: [u8; 4] = [0xff, 0xfb, 0x90, 0x00];

    /// The length of a [`FRAME`].
    const LENGTH: usize = 417;

    /// MPEG-1 layer III headers at 64 and 192 kbit/s and 44.1 kHz, stereo, unpadded.
    const FRAME_64: [u8; 4] = [0xff, 0xfb, 0x50, 0x00];
    const LENGTH_64: usize = 208;
    const FRAME_192: [u8; 4] = [0xff, 0xfb, 0xb0, 0x00];
    const LENGTH_192: usize = 626;

    /// `count` silent frames with `header` and byte `length`.
    fn frames_of(header: [u8; 4], length: usize, count: usize) -> Vec<u8> {
        let mut frame = header.to_vec();
        frame.resize(length, 0);
        frame.repeat(count)
    }

    /// `count` silent 128 kbit/s frames.
    fn frames(count: usize) -> Vec<u8> {
        frames_of(FRAME, LENGTH, count)
    }

    /// A Xing or Info frame with optional frame count, byte count, and a table where the first
    /// half of the track takes a quarter of the bytes.
    fn tag_frame(kind: &[u8; 4], frame_count: u32, bytes: u32, with_toc: bool) -> Vec<u8> {
        let mut frame = FRAME.to_vec();
        frame.resize(4 + 32, 0);
        frame.extend(kind);
        let flags: u32 = match with_toc {
            true => 0x07,
            false => 0x03,
        };
        frame.extend(flags.to_be_bytes());
        frame.extend(frame_count.to_be_bytes());
        frame.extend(bytes.to_be_bytes());
        if with_toc {
            frame.extend((0..100u32).map(|percent| match percent < 50 {
                true => (percent * 64 / 50) as u8,
                false => (64 + (percent - 50) * 192 / 50) as u8,
            }));
        }
        frame.resize(LENGTH, 0);
        frame
    }

    /// A Xing frame with a table where the first half of the track takes a quarter of the bytes.
    fn xing_frame(bytes: u32) -> Vec<u8> {
        tag_frame(b"Xing", 1000, bytes, true)
    }

    /// An ID3v2 tag holding `size` bytes after its header.
    fn id3(size: u8) -> Vec<u8> {
        let mut tag = b"ID3\x04\x00\x00\x00\x00\x00".to_vec();
        tag.push(size);
        tag.resize(TAG_HEADER + usize::from(size), 0);
        tag
    }

    fn laid_out(file: &[u8], seconds: u64) -> Option<Option<Layout>> {
        scan(
            &spool(file),
            Duration::from_secs(seconds),
            file.len() as u64,
            false,
        )
    }

    #[test]
    fn a_header_gives_its_frame_length() {
        let header = Header::parse(&FRAME).unwrap();
        assert_eq!(header.length, LENGTH);
        assert_eq!(header.rate, 44100);
        assert_eq!(header.bitrate, 128_000);
        let padded = Header::parse(&[0xff, 0xfb, 0x92, 0x00]).unwrap();
        assert_eq!(padded.length, LENGTH + 1);
        let mpeg2 = Header::parse(&[0xff, 0xf3, 0x80, 0xc0]).unwrap();
        assert_eq!(mpeg2.length, 72 * 64000 / 22050);
        assert!(mpeg2.mono);
    }

    #[test]
    fn a_header_refuses_what_no_encoder_writes() {
        for (bytes, why) in [
            (&[0xff, 0xf1, 0x50, 0x80][..], "adts aac"),
            (&[0xff, 0xfd, 0x90, 0x00], "layer ii"),
            (&[0xff, 0xfb, 0x00, 0x00], "free format"),
            (&[0xff, 0xfb, 0xf0, 0x00], "bad bitrate"),
            (&[0xff, 0xfb, 0x9c, 0x00], "bad rate"),
            (&[0xff, 0xeb, 0x90, 0x00], "reserved version"),
            (&FRAME[..3], "too short"),
        ] {
            assert_eq!(Header::parse(bytes), None, "{why}");
        }
    }

    #[test]
    fn a_sync_lands_on_a_frame_its_follower_vouches_for() {
        let mut bytes = vec![1, 2, 3];
        bytes.extend(FRAME);
        bytes.extend([7u8; 20]);
        let real = bytes.len();
        bytes.extend(frames(2));
        assert_eq!(sync(&bytes), Some(real));
        assert_eq!(
            sync(&bytes[..real + LENGTH + 2]),
            None,
            "follower not in yet"
        );
        assert_eq!(sync(&[0u8; 2000]), None);
    }

    #[test]
    fn an_mp3_head_ends_after_the_id3_tags() {
        let head = |file: &[u8]| laid_out(file, 100).map(|layout| layout.map(|it| it.head));
        let mut file = id3(20);
        file.extend(id3(5));
        file.extend([0u8; 3]);
        file.extend(xing_frame(0));
        file.extend(frames(40));
        assert_eq!(head(&file), Some(Some(45)));
        let mut untagged = xing_frame(0);
        untagged.extend(frames(40));
        assert_eq!(head(&untagged), Some(Some(0)), "no tag");
        assert_eq!(head(&file[..20]), None, "tag still arriving");
        assert_eq!(head(&file[..300]), None, "frames still arriving");
        let mut other = b"fLaC".to_vec();
        other.resize(SCAN_WINDOW + 100, 0);
        assert_eq!(head(&other), Some(None));
    }

    #[test]
    fn a_verified_cbr_info_file_places_time_by_its_bytes() {
        let count = 100usize;
        let duration = Duration::from_secs_f64(count as f64 * 1152.0 / 44_100.0);
        let stream_bytes = ((count + 1) * LENGTH) as u32;
        let mut file = id3(90);
        file.extend(tag_frame(b"Info", count as u32, stream_bytes, false));
        file.extend(frames(count));
        let layout = scan(&spool(&file), duration, file.len() as u64, false)
            .flatten()
            .unwrap();
        let start = 100 + LENGTH as u64;
        assert_eq!(layout.start, start);
        assert_eq!(layout.byte(Duration::ZERO), start);
        assert_eq!(layout.byte(duration / 2), start + 50 * LENGTH as u64);
        assert!(
            layout
                .time(start + 25 * LENGTH as u64)
                .abs_diff(duration / 4)
                < Duration::from_millis(2)
        );
        assert_eq!(layout.byte(Duration::from_secs(500)), file.len() as u64);
    }

    #[test]
    fn a_vbr_file_without_seek_table_is_not_assumed_linear() {
        let half_frames = 100usize;
        let duration = Duration::from_secs_f64((half_frames * 2) as f64 * 1152.0 / 44_100.0);
        let mut vbr = frames_of(FRAME_64, LENGTH_64, half_frames);
        let first_half_bytes = vbr.len();
        assert!(first_half_bytes > SCAN_WINDOW);
        vbr.extend(frames_of(FRAME_192, LENGTH_192, half_frames));

        assert!(
            matches!(
                scan(&spool(&vbr), duration, vbr.len() as u64, true),
                Some(None)
            ),
            "raw half-64/half-192 VBR must not assume linear mapping"
        );
        assert!(
            matches!(
                scan(
                    &spool(&vbr[..first_half_bytes]),
                    duration,
                    vbr.len() as u64,
                    false
                ),
                Some(None)
            ),
            "partial raw VBR whose head is uniform 64kbps must not assume linear mapping"
        );

        let mut xing_no_toc = tag_frame(
            b"Xing",
            (half_frames * 2) as u32,
            (LENGTH + vbr.len()) as u32,
            false,
        );
        xing_no_toc.extend(&vbr);
        assert!(
            matches!(
                scan(
                    &spool(&xing_no_toc),
                    duration,
                    xing_no_toc.len() as u64,
                    true
                ),
                Some(None)
            ),
            "Xing without TOC must not assume linear mapping"
        );

        let mut lying_info = tag_frame(
            b"Info",
            (half_frames * 2) as u32,
            (LENGTH + vbr.len()) as u32,
            false,
        );
        lying_info.extend(&vbr);
        assert!(
            matches!(
                scan(&spool(&lying_info), duration, lying_info.len() as u64, true),
                Some(None)
            ),
            "Info tag whose byte total disagrees with CBR bitrate must not assume linear mapping"
        );

        let raw_cbr = frames(100);
        let cbr_duration = Duration::from_secs_f64(100.0 * 1152.0 / 44_100.0);
        assert!(
            matches!(
                scan(&spool(&raw_cbr), cbr_duration, raw_cbr.len() as u64, true),
                Some(None)
            ),
            "untagged MP3 cannot be verified as CBR from its head alone"
        );
    }

    #[test]
    fn an_info_tag_rejects_bitrate_change_in_scan_window_without_toc() {
        let frames_64 = 20usize;
        let frames_192 = 60usize;
        let total_frames = frames_64 + frames_192;
        let duration = Duration::from_secs_f64(total_frames as f64 * 1152.0 / 44_100.0);
        let body_bytes = frames_64 * LENGTH_64 + frames_192 * LENGTH_192;
        let mut file = tag_frame(
            b"Info",
            total_frames as u32,
            (LENGTH + body_bytes) as u32,
            false,
        );
        file.extend(frames_of(FRAME_64, LENGTH_64, frames_64));
        file.extend(frames_of(FRAME_192, LENGTH_192, frames_192));
        assert!(matches!(
            scan(&spool(&file), duration, file.len() as u64, true),
            Some(None)
        ));
    }

    #[test]
    fn an_info_table_wins_even_when_the_scanned_prefix_and_average_look_constant() {
        let count = 1900;
        let duration = Duration::from_secs_f64(count as f64 * 1152.0 / 44_100.0);
        let bytes = (101 * LENGTH + 900 * (LENGTH_64 + LENGTH_192)) as u32;
        let mut file = tag_frame(b"Info", count, bytes, true);
        file.extend(frames(100));
        file.extend(frames_of(FRAME_64, LENGTH_64, 900));
        file.extend(frames_of(FRAME_192, LENGTH_192, 900));
        let layout = scan(&spool(&file), duration, file.len() as u64, true)
            .flatten()
            .unwrap();
        assert_eq!(layout.byte(duration / 2), u64::from(bytes) / 4);
    }

    #[test]
    fn an_info_tag_with_toc_uses_its_table_when_not_cbr() {
        let half_frames = 100usize;
        let duration = Duration::from_secs_f64((half_frames * 2) as f64 * 1152.0 / 44_100.0);
        let body_bytes = half_frames * LENGTH_64 + half_frames * LENGTH_192;
        let stream_bytes = (LENGTH + body_bytes) as u32;
        let mut file = tag_frame(b"Info", (half_frames * 2) as u32, stream_bytes, true);
        file.extend(frames_of(FRAME_64, LENGTH_64, half_frames));
        file.extend(frames_of(FRAME_192, LENGTH_192, half_frames));
        let layout = scan(&spool(&file), duration, file.len() as u64, true)
            .flatten()
            .unwrap();
        assert_eq!(layout.byte(duration / 2), u64::from(stream_bytes) / 4);
    }

    #[test]
    fn a_xing_table_places_time_where_the_bytes_say() {
        let mut file = id3(90);
        file.extend(xing_frame(0));
        file.extend(frames(100));
        let layout = laid_out(&file, 100).flatten().unwrap();
        let first = 100u64;
        let bytes = file.len() as u64 - first;
        assert_eq!(layout.start, first + LENGTH as u64);
        assert_eq!(layout.byte(Duration::from_secs(50)), first + bytes / 4);
        let half = layout.time(first + bytes / 4);
        assert!(half.abs_diff(Duration::from_secs(50)) < Duration::from_millis(10));
        let back = layout.time(layout.byte(Duration::from_secs(80)));
        assert!(back.abs_diff(Duration::from_secs(80)) < Duration::from_millis(10));
        assert_eq!(
            layout.byte(Duration::ZERO),
            layout.start,
            "clamped to the audio"
        );
    }

    #[test]
    fn a_xing_table_measures_against_its_own_stream_length() {
        let mut file = xing_frame(4 * 1000);
        file.extend(frames(100));
        let layout = laid_out(&file, 100).flatten().unwrap();
        assert_eq!(layout.byte(Duration::from_secs(50)), 1000);
        let mut file = xing_frame(u32::MAX);
        file.extend(frames(100));
        let layout = laid_out(&file, 100).flatten().unwrap();
        assert_eq!(
            layout.byte(Duration::from_secs(50)),
            file.len() as u64 / 4,
            "a stream length past the file is ignored"
        );
    }
}
