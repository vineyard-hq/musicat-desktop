//! MPEG Layer III frame headers, frame sync, and the layout of a constant-bitrate file.
//!
//! An MPEG frame carries no timestamp of its own, and a Xing seek table only guesses a byte to
//! within a percent of the file, so a variable-bitrate MP3 cannot be entered part way and still
//! know where it is. A constant-bitrate file can: every frame is the same length but for the
//! padding byte that keeps the average exact, so frame `k` starts within a byte of where
//! arithmetic puts it. [`Layout`] holds that arithmetic for a file whose Info tag says it is
//! constant and whose frames bear it out. [`Header`] and [`sync`] also serve framing and sync
//! inspection elsewhere, such as packed MP3 HLS segments.

use std::time::Duration;

use crate::stream::Spool;

/// How much of an ID3v2 tag and the frames after it [`Layout::read`] looks at. Cover art can make
/// the tag a few hundred kilobytes.
const LAYOUT_CEILING: usize = 4 * 1024 * 1024;

/// How many audio frames [`Layout::read`] walks past the Info frame. Each one has to sit where
/// the constant-bitrate arithmetic puts it, so a few hundred catch an encoder that pads
/// differently, or not at all, long before a seek relies on it.
const LAYOUT_WALK: u64 = 512;

/// How few frames [`Layout::read`] has to have seen to vouch for a file.
const LAYOUT_MINIMUM: u64 = 16;

/// How far the bytes an Info tag declares may stray from what its frame count and bitrate
/// work out to, for the rounding of the last frame's padding.
const DECLARED_SLACK: u64 = 2;

/// How many bytes before its frame the bit reservoir can reach back: `main_data_begin` has nine
/// bits in MPEG-1 and eight in MPEG-2 and 2.5.
const RESERVOIR: [usize; 2] = [511, 255];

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

/// What one MPEG layer III frame header says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// The two version bits, [`MPEG1`] for MPEG-1.
    version: u8,
    rate: u32,
    /// The bitrate in bit/s.
    bitrate: u32,
    mono: bool,
    /// The whole frame in bytes, header included.
    pub(crate) length: usize,
}

/// Where the frames of a constant-bitrate MP3 sit: after `head` bytes, every frame as long as
/// `frame` but for the padding byte that keeps the average exact. Read once from the start of a
/// file by [`Layout::read`], it places any frame within a byte, so a seek can enter at an exact
/// frame and knows the time it starts on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The bytes before the first audio frame: an ID3v2 tag and the Info frame, which a decoder
    /// opened part way reads first, as it would at the top of the file.
    pub(crate) head: usize,
    /// The first audio frame's header, which every frame repeats but for its padding bit.
    frame: Header,
    /// How many audio frames the Info tag says the file holds, when it says.
    frames: Option<u64>,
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

    /// Whether `other` could be another frame of a constant-bitrate stream this frame is in.
    fn same(&self, other: &Self) -> bool {
        self.similar(other) && self.bitrate == other.bitrate
    }

    /// Bytes per frame times the sample rate, which is exact where the length in bytes is not.
    fn scaled_length(&self) -> u64 {
        let per_frame = match self.version {
            MPEG1 => 144,
            _ => 72,
        };
        per_frame * u64::from(self.bitrate)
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
    /// The layout of the MP3 at the start of `spool`, when it is one a seek can enter at an
    /// exact frame: an optional ID3v2 tag, an Info frame, which is how LAME and ffmpeg mark a
    /// constant-bitrate encode, and then frames of one bitrate, each where the arithmetic puts
    /// it. A Xing frame marks a variable bitrate, and a file with neither tag, or whose frames
    /// or declared size disagree with the arithmetic, gets `None`, as does one too little of
    /// which has arrived to tell.
    pub fn read(spool: &Spool) -> Option<Self> {
        let bytes = spool.view(0..spool.len().min(LAYOUT_CEILING)).ok()?;
        let tag = id3v2(&bytes)?;
        let info = Header::parse(bytes.get(tag..)?)?;
        let (frames, declared) = info_tag(bytes.get(tag..tag + info.length)?, &info)?;
        let head = tag + info.length;
        let frame = Header::parse(bytes.get(head..)?)?;
        if !frame.similar(&info) {
            return None;
        }
        let layout = Self {
            head,
            frame,
            frames,
        };
        if let (Some(frames), Some(declared)) = (frames, declared) {
            // LAME and ffmpeg count the Info frame in the size, and an encoder may count the
            // ID3v2 tag in front of it too.
            let audio = layout.byte(frames) - head as u64;
            let fits = |size: u64| size.abs_diff(audio) <= DECLARED_SLACK;
            let declared = declared.checked_sub(info.length as u64)?;
            if !fits(declared) && !declared.checked_sub(tag as u64).is_some_and(fits) {
                return None;
            }
        }
        let walked = layout.walk(&bytes);
        (walked >= LAYOUT_MINIMUM).then_some(layout)
    }

    /// How many frames from the first audio frame on sit in `bytes` where the arithmetic puts
    /// them, stopping at the first that does not, at the end of `bytes`, or after
    /// [`LAYOUT_WALK`].
    fn walk(&self, bytes: &[u8]) -> u64 {
        let mut at = self.head;
        let mut walked = 0;
        while walked < LAYOUT_WALK {
            let Some(found) = bytes.get(at..).and_then(Header::parse) else {
                break;
            };
            if !found.same(&self.frame) || (at as u64).abs_diff(self.byte(walked)) > 1 {
                return 0;
            }
            walked += 1;
            at += found.length;
        }
        walked
    }

    /// Where frame `frame` starts by the arithmetic, counting audio frames from zero. The real
    /// frame starts on this byte or one either side of it, however the encoder phases its
    /// padding.
    pub(crate) fn byte(&self, frame: u64) -> u64 {
        let scaled = u128::from(frame) * u128::from(self.frame.scaled_length());
        let into = scaled / u128::from(self.frame.rate);
        self.head as u64 + u64::try_from(into).unwrap_or(u64::MAX)
    }

    /// When frame `frame` starts, counted as a decoder from the top of the file counts it.
    pub(crate) fn time(&self, frame: u64) -> Duration {
        let samples = u128::from(frame) * u128::from(self.frame.samples_per_frame());
        let nanos = samples * 1_000_000_000 / u128::from(self.frame.rate);
        Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
    }

    /// The frame a seek to `at` enters on: far enough before the frame that holds `at` that the
    /// bit reservoir has refilled and the synthesis filters have settled by the time the decoder
    /// gets there, so what is heard from `at` on is what a decode from the top gives. `None`
    /// when that is the first frame, which the top of the file reaches as cheaply, or the last,
    /// which no following frame vouches for.
    pub(crate) fn entry(&self, at: Duration) -> Option<u64> {
        let samples = at.as_nanos() * u128::from(self.frame.rate) / 1_000_000_000;
        let holding = samples / u128::from(self.frame.samples_per_frame());
        let entry = u64::try_from(holding).ok()?.checked_sub(self.lead())?;
        let inside = self.frames.is_none_or(|frames| entry + 1 < frames);
        (entry > 0 && inside).then_some(entry)
    }

    /// How many frames a decoder entering part way decodes before the one it is after: enough
    /// for the reservoir to hold whatever that frame reaches back for, and one more for the
    /// overlap of the synthesis filters.
    fn lead(&self) -> u64 {
        let reservoir = RESERVOIR[usize::from(self.frame.version != MPEG1)];
        let main_data = self
            .frame
            .length
            .saturating_sub(4 + self.frame.side_info())
            .max(1);
        reservoir.div_ceil(main_data) as u64 + 1
    }

    /// How many bytes from one before a frame's arithmetic start [`Layout::sync`] needs: the
    /// frame wherever its padding put it, and the header of the one after.
    pub(crate) fn window(&self) -> usize {
        self.frame.length + 8
    }

    /// Where the frame is in `bytes`, which start one byte before where the arithmetic puts it:
    /// at offset 0, 1 or 2, with this layout's header, and followed straight away by another.
    /// `None` when no such frame is there, which means the file is not as constant as its Info
    /// tag said and the seek has to count from the top.
    pub(crate) fn sync(&self, bytes: &[u8]) -> Option<usize> {
        (0..=2).find(|&at| {
            let Some(frame) = bytes.get(at..).and_then(Header::parse) else {
                return false;
            };
            frame.same(&self.frame)
                && bytes
                    .get(at + frame.length..)
                    .and_then(Header::parse)
                    .is_some_and(|next| next.same(&self.frame))
        })
    }
}

/// How long the ID3v2 tag at the start of `bytes` is, footer included, or zero when there is
/// none. `None` when the tag runs past `bytes`, or its size is malformed.
fn id3v2(bytes: &[u8]) -> Option<usize> {
    if !bytes.starts_with(b"ID3") {
        return Some(0);
    }
    let header = bytes.get(..10)?;
    let size = header[6..10].iter().try_fold(0usize, |size, &byte| {
        (byte < 0x80).then_some((size << 7) | usize::from(byte))
    })?;
    let footer = match header[5] & 0x10 {
        0 => 0,
        _ => 10,
    };
    let length = 10 + size + footer;
    (length <= bytes.len()).then_some(length)
}

/// The frame count and byte count of the Info tag in `frame`, each when the tag carries it.
/// `None` when the frame holds no Info tag, a Xing tag included, since that marks a variable
/// bitrate.
fn info_tag(frame: &[u8], header: &Header) -> Option<(Option<u64>, Option<u64>)> {
    let at = 4 + header.side_info();
    if frame.get(at..at + 4)? != b"Info" {
        return None;
    }
    let field = |at: usize| {
        let bytes = frame.get(at..at + 4)?;
        Some(u64::from(u32::from_be_bytes(bytes.try_into().ok()?)))
    };
    let flags = field(at + 4)?;
    let frames = match flags & 0x01 {
        0 => None,
        _ => Some(field(at + 8)?),
    };
    let bytes = match flags & 0x02 {
        0 => None,
        _ => Some(field(at + 8 + 4 * usize::from(frames.is_some()))?),
    };
    Some((frames.filter(|&frames| frames > 0), bytes))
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An MPEG-1 layer III header at 128 kbit/s and 44.1 kHz, stereo, unpadded.
    const FRAME: [u8; 4] = [0xff, 0xfb, 0x90, 0x00];

    /// The length of a [`FRAME`].
    const LENGTH: usize = 417;

    /// `count` silent 128 kbit/s frames.
    fn frames(count: usize) -> Vec<u8> {
        let mut frame = FRAME.to_vec();
        frame.resize(LENGTH, 0);
        frame.repeat(count)
    }

    #[test]
    fn a_header_gives_its_frame_length() {
        let header = Header::parse(&FRAME).unwrap();
        assert_eq!(header.length, LENGTH);
        assert_eq!(header.rate, 44100);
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

    /// A constant 128 kbit/s, 44.1 kHz stereo file of `count` silent frames, padded the way
    /// LAME pads them, behind an ID3v2 tag of `tag` bytes when that is not zero and an Info
    /// frame declaring `declared` more audio bytes than there are. Also where each audio frame
    /// starts.
    pub(crate) fn cbr(count: usize, tag: usize, declared: i64) -> (Vec<u8>, Vec<usize>) {
        let mut audio = Vec::new();
        let mut starts = Vec::new();
        let (rate, frac) = (44_100i64, (144 * 128_000) % 44_100);
        let mut lag = frac;
        for _ in 0..count {
            lag -= frac;
            let pad = lag < 0;
            if pad {
                lag += rate;
            }
            starts.push(audio.len());
            let mut frame = vec![0xff, 0xfb, 0x90 | (u8::from(pad) << 1), 0x00];
            frame.resize(LENGTH + usize::from(pad), 0);
            audio.extend(frame);
        }
        let mut file = Vec::new();
        if tag > 0 {
            let size = tag - 10;
            file.extend(b"ID3\x04\0\0");
            file.extend(
                (0..4)
                    .rev()
                    .map(|shift| ((size >> (7 * shift)) & 0x7f) as u8),
            );
            file.resize(tag, 0);
        }
        let mut info = FRAME.to_vec();
        info.resize(4 + 32, 0);
        info.extend(b"Info");
        info.extend(0x03u32.to_be_bytes());
        info.extend((count as u32).to_be_bytes());
        info.extend((((LENGTH + audio.len()) as i64 + declared) as u32).to_be_bytes());
        info.resize(LENGTH, 0);
        file.extend(info);
        let head = file.len();
        file.extend(audio);
        (file, starts.into_iter().map(|start| head + start).collect())
    }

    /// Writes an ffmpeg-style LAME extension into the Info frame of a [`cbr`] file with an
    /// ID3v2 tag of `tag` bytes, saying the encoder put `delay` samples in front and none after.
    pub(crate) fn lame(file: &mut [u8], tag: usize, delay: u32) {
        let at = tag + 4 + 32 + 16;
        file[at..at + 9].copy_from_slice(b"Lavc61.19");
        file[at + 21..at + 24].copy_from_slice(&(delay << 12).to_be_bytes()[1..]);
    }

    #[test]
    fn a_layout_places_every_frame_of_a_constant_file() {
        let (file, starts) = cbr(600, 1000, 0);
        let layout = Layout::read(&crate::ranged::spool(&file)).unwrap();
        assert_eq!(layout.head, 1000 + LENGTH);
        for (frame, &start) in starts.iter().enumerate().take(599).skip(1) {
            let byte = layout.byte(frame as u64) as usize;
            assert!(byte.abs_diff(start) <= 1, "frame {frame}");
            assert_eq!(
                layout.sync(&file[byte - 1..]),
                Some(start + 1 - byte),
                "frame {frame}"
            );
        }
        assert_eq!(
            layout.time(441),
            Duration::from_secs_f64(441.0 * 1152.0 / 44_100.0)
        );
    }

    #[test]
    fn a_layout_takes_only_a_file_that_shows_a_constant_bitrate() {
        let (file, _) = cbr(600, 0, 0);
        assert!(Layout::read(&crate::ranged::spool(&file)).is_some());

        let mut xing = file.clone();
        xing[4 + 32..4 + 36].copy_from_slice(b"Xing");
        assert_eq!(Layout::read(&crate::ranged::spool(&xing)), None, "xing");

        let (off, _) = cbr(600, 0, 336);
        assert_eq!(
            Layout::read(&crate::ranged::spool(&off)),
            None,
            "declared size"
        );

        let (short, _) = cbr(600, 0, 0);
        let short = &short[..LENGTH + 10 * LENGTH];
        assert_eq!(
            Layout::read(&crate::ranged::spool(short)),
            None,
            "too few frames"
        );

        // The same frames with no padding drift a byte every frame or so, though the size the
        // Info tag declares fits the arithmetic.
        let mut unpadded = file[..LENGTH].to_vec();
        unpadded.extend(frames(600));
        let declared = LENGTH + 600 * 144 * 128_000 / 44_100;
        unpadded[4 + 32 + 12..4 + 32 + 16].copy_from_slice(&(declared as u32).to_be_bytes());
        assert_eq!(
            Layout::read(&crate::ranged::spool(&unpadded)),
            None,
            "unpadded"
        );

        let (mut changed, starts) = cbr(600, 0, 0);
        changed[starts[20] + 2] = 0xb0;
        assert_eq!(
            Layout::read(&crate::ranged::spool(&changed)),
            None,
            "a later frame at another bitrate"
        );
    }

    #[test]
    fn a_sync_refuses_a_frame_of_another_bitrate() {
        let (mut file, starts) = cbr(600, 0, 0);
        let layout = Layout::read(&crate::ranged::spool(&file)).unwrap();
        let byte = layout.byte(500) as usize;
        file[starts[500] + 2] = 0xb2;
        assert_eq!(layout.sync(&file[byte - 1..]), None);
        assert_eq!(layout.sync(&[0u8; 2000]), None);
    }

    #[test]
    fn an_entry_leads_the_frame_that_holds_the_target() {
        let (file, _) = cbr(600, 0, 0);
        let layout = Layout::read(&crate::ranged::spool(&file)).unwrap();
        // A 417-byte frame refills the 511-byte reservoir in two frames, and one more settles
        // the synthesis filters.
        assert_eq!(layout.lead(), 3);
        assert_eq!(
            layout.entry(layout.time(100) + Duration::from_millis(5)),
            Some(97)
        );
        assert_eq!(layout.entry(Duration::ZERO), None);
        assert_eq!(layout.entry(layout.time(3)), None, "the top is as cheap");
        assert_eq!(
            layout.entry(layout.time(599) + Duration::from_millis(1)),
            Some(596)
        );
        assert_eq!(layout.entry(layout.time(603)), None, "past the last frame");
    }
}
