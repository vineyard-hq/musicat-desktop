//! MPEG Layer III frame headers, frame sync, and the layout of a constant-bitrate file.
//!
//! An MPEG frame carries no timestamp of its own, and a Xing seek table only guesses a byte to
//! within a percent of the file, so a variable-bitrate MP3 cannot be entered part way and still
//! know where it is. A constant-bitrate file can: every frame is the same length but for the
//! padding byte that keeps the average exact, so frame `k` starts within a byte of where
//! arithmetic puts it. [`Layout`] holds that arithmetic for a file whose Info tag says it is
//! constant and whose frames bear it out, and [`Index`] the frames a walk from the top has
//! actually found, which is certain where the arithmetic is only expected. [`Header`] and
//! [`sync`] also serve framing and sync inspection elsewhere, such as packed MP3 HLS segments.

use std::time::Duration;

use symphonia::core::checksum::Crc16AnsiLe;
use symphonia::core::io::Monitor as _;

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

/// How many granules a decoder has to have decoded whole before its output is what a decode
/// from the top gives: one to fill the overlap of the hybrid synthesis, one more for the history
/// of the polyphase filterbank.
const SETTLING: u64 = 2;

/// Every how many frames an [`Index`] keeps where a frame starts. Finding any other frame
/// reads the headers from the mark before it on.
const STRIDE: u64 = 64;

/// Where in a frame Symphonia looks for a VBRI tag, and the end of its id.
const VBRI: std::ops::Range<usize> = 36..40;

/// The encoders whose LAME extension Symphonia takes the encoder delay and padding from.
const TRIMMING_ENCODERS: [&[u8; 4]; 3] = [b"LAME", b"Lavf", b"Lavc"];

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
    /// Whether a CRC follows the header.
    protected: bool,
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
    /// How many samples per channel a decoder from the top gives in all, when the LAME extension
    /// has it trim padding off the end. A decoder entered part way does not know where that
    /// padding starts, so it is cut there.
    samples: Option<u64>,
}

/// The frames a walk from the first audio frame has found, one header after another, which
/// places each of them exactly. It grows as the download does, and stops for good at anything
/// that is not a frame of the stream. A frame that is not the layout's, by its bitrate or its
/// framing or where it starts, shows the file is not constant after all: the bit reservoir and
/// the arithmetic both rest on that, so from then on no seek in the file is entered part way.
#[derive(Debug, Default)]
pub struct Index {
    /// Where every [`STRIDE`]th frame starts, from the first.
    marks: Vec<u64>,
    /// The first frame whose header the walk has not read.
    next: u64,
    /// Where frame `next` starts.
    at: u64,
    /// The end of the last header the walk read.
    read: u64,
    /// Whether the walk met something other than a frame of the stream, past which it never
    /// goes.
    stopped: bool,
    /// Whether the walk met a frame that contradicts the layout.
    contradicted: bool,
}

/// Where an [`Index`] puts a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// Found by the walk: `hops` frames on from the frame starting at byte `mark`, with every
    /// header on the way ending by byte `until`, which has arrived and is no further than those
    /// hops can take. Every frame the walk read up to the target was the layout's; the lead
    /// frames past the download are taken to be, as the Info tag says.
    Found { mark: u64, hops: u64, until: u64 },
    /// Past where the download has got to, along a walk that so far starts every frame where the
    /// arithmetic puts it, so the arithmetic is taken for it.
    Expected,
    /// Past where the walk stopped, or anywhere in a file the walk has found not constant.
    Unknown,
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
            protected: second & 0x01 == 0,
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

    /// How long a frame of this stream can be at most: at the top bitrate of its version, padded.
    fn longest(&self) -> u64 {
        let top = u64::from(BITRATES[usize::from(self.version != MPEG1)][14]) * 1000;
        let per_frame = match self.version {
            MPEG1 => 144,
            _ => 72,
        };
        per_frame * top / u64::from(self.rate) + 1
    }

    /// Whether the side information of the frame at the start of `frame` is all zeros, which
    /// Symphonia asks of a frame before it reads a Xing or Info tag in it rather than audio.
    fn blank(&self, frame: &[u8]) -> Option<bool> {
        let start = 4 + 2 * usize::from(self.protected);
        let side = frame.get(start..4 + self.side_info())?;
        Some(side.iter().all(|&byte| byte == 0))
    }

    /// Whether the frame at the start of `frame` carries a Xing, Info or VBRI tag that Symphonia
    /// would take for metadata rather than audio, erring towards yes. `None` when too little of
    /// the frame is in `frame` to tell.
    fn tagged(&self, frame: &[u8]) -> Option<bool> {
        let at = 4 + self.side_info();
        let needed = (at + 4).max(VBRI.end).min(self.length);
        let frame = frame.get(..needed)?;
        let xing = matches!(frame.get(at..at + 4), Some(b"Xing" | b"Info"))
            && self.blank(frame) == Some(true);
        Some(xing || frame.get(VBRI) == Some(b"VBRI"))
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
        let tagged = bytes.get(tag..tag + info.length)?;
        let (frames, declared) = info_tag(tagged, &info)?;
        let head = tag + info.length;
        let frame = Header::parse(bytes.get(head..)?)?;
        if !frame.similar(&info) {
            return None;
        }
        // Without padding a decoder entered part way runs out where one from the top stops.
        let padded = lame_trim(tagged, &info).filter(|&(_, padding)| padding > 0);
        let samples = frames.zip(padded).map(|(frames, (delay, padding))| {
            (frames * u64::from(info.samples_per_frame())).saturating_sub(delay + padding)
        });
        let layout = Self {
            head,
            frame,
            frames,
            samples,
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

    /// When a decoder from the top stops, when the encoder's padding is trimmed off its end.
    /// A decoder entered part way has to be cut there to end the same.
    pub(crate) fn end(&self) -> Option<Duration> {
        let nanos = u128::from(self.samples?) * 1_000_000_000 / u128::from(self.frame.rate);
        Some(Duration::from_nanos(u64::try_from(nanos).ok()?))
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
    /// for the reservoir to hold whatever a frame can reach back for, counting each frame at its
    /// shortest, unpadded and with a CRC, and then [`SETTLING`] granules decoded whole.
    pub(crate) fn lead(&self) -> u64 {
        let mpeg1 = self.frame.version == MPEG1;
        let reservoir = RESERVOIR[usize::from(!mpeg1)];
        let shortest = self.frame.scaled_length() / u64::from(self.frame.rate);
        let main_data = (shortest as usize)
            .saturating_sub(4 + 2 + self.frame.side_info())
            .max(1);
        let granules = match mpeg1 {
            true => 2,
            false => 1,
        };
        reservoir.div_ceil(main_data) as u64 + SETTLING.div_ceil(granules)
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
                && frame.tagged(&bytes[at..]) == Some(false)
                && bytes
                    .get(at + frame.length..)
                    .and_then(Header::parse)
                    .is_some_and(|next| next.same(&self.frame))
        })
    }
}

impl Index {
    /// A walk that has yet to start, at the first audio frame of `layout`.
    pub fn new(layout: &Layout) -> Self {
        Self {
            marks: vec![layout.head as u64],
            next: 0,
            at: layout.head as u64,
            read: layout.head as u64,
            stopped: false,
            contradicted: false,
        }
    }

    /// Where the walk goes on from to find frame `frame`: `None` once it has found it, or has
    /// stopped for good.
    pub(crate) fn resume(&self, frame: u64) -> Option<u64> {
        (!self.stopped && self.next <= frame).then_some(self.at)
    }

    /// Walks on over `bytes`, which hold the file from byte `start`, until the start of frame
    /// `until` is known or `bytes` run out. No header where the last frame ended, or a tag
    /// frame, stops the walk for good, and a frame that is not the layout's contradicts it.
    pub(crate) fn walk(&mut self, layout: &Layout, bytes: &[u8], start: u64, until: u64) {
        while !self.stopped && self.next < until {
            let Some(rest) = self
                .at
                .checked_sub(start)
                .and_then(|into| bytes.get(usize::try_from(into).ok()?..))
                .filter(|rest| rest.len() >= 4)
            else {
                return;
            };
            let Some(found) = Header::parse(rest) else {
                self.stopped = true;
                return;
            };
            if !found.same(&layout.frame) || self.at.abs_diff(layout.byte(self.next)) > 1 {
                self.contradicted = true;
                self.stopped = true;
                return;
            }
            match found.tagged(rest) {
                // Symphonia drops a tag frame part way through a stream without counting it, so
                // past one the walk no longer counts frames as the decoder does.
                None => return,
                Some(true) => self.stopped = true,
                Some(false) => {
                    self.read = self.at + 4;
                    self.at += found.length as u64;
                    self.next += 1;
                    if self.next.is_multiple_of(STRIDE) {
                        self.marks.push(self.at);
                    }
                }
            }
        }
    }

    /// Where frame `frame` is, as far as the walk can tell. The arithmetic of `layout` is taken
    /// past the walk only while every frame the walk found sits within a byte of it; the walk
    /// cannot vouch for what has not arrived, so that rests on the Info tag being honest.
    pub(crate) fn place(&self, layout: &Layout, frame: u64) -> Place {
        if self.contradicted {
            return Place::Unknown;
        }
        if frame < self.next {
            let (mark, hops) = (self.marks[(frame / STRIDE) as usize], frame % STRIDE);
            // The hops read at most this far, however far later seeks have walked the index.
            let reach = mark + hops * layout.frame.longest() + 4;
            return Place::Found {
                mark,
                hops,
                until: self.read.min(reach),
            };
        }
        match self.stopped || self.at.abs_diff(layout.byte(self.next)) > 1 {
            true => Place::Unknown,
            false => Place::Expected,
        }
    }
}

/// Where the frame `hops` frames on from the one at the start of `bytes` starts, reading each
/// header on the way. `None` when one of them is not there.
pub(crate) fn hop(bytes: &[u8], hops: u64) -> Option<usize> {
    let mut at = 0;
    for _ in 0..hops {
        at += Header::parse(bytes.get(at..)?)?.length;
    }
    Some(at)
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
    if frame.get(at..at + 4)? != b"Info" || !header.blank(frame)? {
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

/// How many samples per channel Symphonia trims off the start and the end of a decode of the
/// file whose Info frame is `frame`, read the way Symphonia reads them so a decoder entered part
/// way ends where one from the top does. `None` when Symphonia takes no LAME extension from the
/// frame.
fn lame_trim(frame: &[u8], header: &Header) -> Option<(u64, u64)> {
    let tag = 4 + header.side_info();
    let flags = u32::from_be_bytes(frame.get(tag + 4..tag + 8)?.try_into().ok()?);
    let fields = [(0x01, 4), (0x02, 4), (0x04, 100), (0x08, 4)];
    let at = tag
        + 8
        + fields
            .iter()
            .filter(|(flag, _)| flags & flag != 0)
            .map(|(_, length)| length)
            .sum::<usize>();
    let extension = frame.get(at..at + 24)?;
    let encoder = extension.first_chunk::<4>()?;
    let trim = u32::from_be_bytes([0, extension[21], extension[22], extension[23]]);
    if frame.len() >= at + 36 && (header.protected || encoder == b"LAME") {
        let written = u16::from_be_bytes([frame[at + 34], frame[at + 35]]);
        let mut crc = Crc16AnsiLe::new(0);
        crc.process_buf_bytes(&frame[..at + 34]);
        if written != 0 && written != crc.crc() {
            return None;
        }
    }
    if !TRIMMING_ENCODERS.contains(&encoder) {
        return Some((0, 0));
    }
    let delay = 529 + (trim >> 12);
    let padding = (trim & 0xfff).saturating_sub(529);
    Some((u64::from(delay), u64::from(padding)))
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

    /// Writes a LAME extension by `encoder` into the Info frame of a [`cbr`] file with an
    /// ID3v2 tag of `tag` bytes, saying the encoder put `delay` samples in front and `padding`
    /// after, with no CRC.
    pub(crate) fn lame_by(
        file: &mut [u8],
        tag: usize,
        encoder: &[u8; 9],
        delay: u32,
        padding: u32,
    ) {
        let at = tag + 4 + 32 + 16;
        file[at..at + 9].copy_from_slice(encoder);
        let trim = (delay << 12) | (padding + 529);
        file[at + 21..at + 24].copy_from_slice(&trim.to_be_bytes()[1..]);
    }

    /// [`lame_by`] as ffmpeg writes it.
    pub(crate) fn lame(file: &mut [u8], tag: usize, delay: u32, padding: u32) {
        lame_by(file, tag, b"Lavc61.19", delay, padding);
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

        // Symphonia reads an Info tag only behind zeroed side information, and plays a frame
        // with any other side information as audio.
        let mut playing = file.clone();
        playing[5] |= 0x10;
        assert_eq!(
            Layout::read(&crate::ranged::spool(&playing)),
            None,
            "info frame played as audio"
        );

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

        // A tag frame part way through, which Symphonia drops, is no frame to enter on.
        let (mut joined, starts) = cbr(600, 0, 0);
        let byte = layout.byte(300) as usize;
        assert!(layout.sync(&joined[byte - 1..]).is_some());
        joined[starts[300] + 36..starts[300] + 40].copy_from_slice(b"Info");
        assert_eq!(layout.sync(&joined[byte - 1..]), None);
    }

    #[test]
    fn an_index_stops_at_a_tag_frame_part_way_through() {
        // Two encodes joined, the second keeping its Info frame, which Symphonia drops without
        // counting it as audio.
        let (mut file, starts) = cbr(300, 0, 0);
        let layout = Layout::read(&crate::ranged::spool(&file)).unwrap();
        file[starts[120] + 36..starts[120] + 40].copy_from_slice(b"Info");
        let mut index = Index::new(&layout);
        walk_in_pieces(&mut index, &layout, &file, 1000, 299);
        assert!(matches!(index.place(&layout, 119), Place::Found { .. }));
        assert_eq!(index.place(&layout, 120), Place::Unknown);
        assert_eq!(index.place(&layout, 200), Place::Unknown);

        // Side information that is not zeroed makes it an audio frame, which is counted.
        file[starts[120] + 5] = 0x10;
        let mut index = Index::new(&layout);
        walk_in_pieces(&mut index, &layout, &file, 1000, 299);
        assert!(matches!(index.place(&layout, 200), Place::Found { .. }));
    }

    #[test]
    fn an_entry_leads_the_frame_that_holds_the_target() {
        let (file, _) = cbr(600, 0, 0);
        let layout = Layout::read(&crate::ranged::spool(&file)).unwrap();
        // A 417-byte frame refills the 511-byte reservoir in two frames, and one more settles
        // the synthesis filters.
        assert_eq!(layout.lead(), 3);
        let with = |header: [u8; 4]| Layout {
            head: 0,
            frame: Header::parse(&header).unwrap(),
            frames: None,
            samples: None,
        };
        // 320 kbit/s holds the reservoir in one frame.
        assert_eq!(with([0xff, 0xfb, 0xe0, 0x00]).lead(), 2);
        // An MPEG-2 frame is one granule, so settling takes two of them.
        assert_eq!(with([0xff, 0xf3, 0x80, 0xc0]).lead(), 4);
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

    /// `walk`s `index` over `file` in pieces of `piece` bytes, as a download brings them.
    fn walk_in_pieces(index: &mut Index, layout: &Layout, file: &[u8], piece: usize, until: u64) {
        while let Some(start) = index.resume(until) {
            let end = file.len().min(start as usize + piece);
            index.walk(layout, &file[start as usize..end], start, until + 1);
            if index.resume(until) == Some(start) {
                return;
            }
        }
    }

    #[test]
    fn an_index_finds_every_frame_it_walked_past() {
        let (mut file, starts) = cbr(300, 0, 0);
        let layout = Layout::read(&crate::ranged::spool(&file)).unwrap();
        let mut index = Index::new(&layout);
        walk_in_pieces(&mut index, &layout, &file[..starts[200]], 1000, 299);
        for frame in [0, 1, 63, 64, 65, 150, 198] {
            let Place::Found { mark, hops, until } = index.place(&layout, frame) else {
                panic!("frame {frame} was walked past");
            };
            assert!(until as usize <= starts[200], "only what arrived");
            let found = hop(&file[mark as usize..until as usize], hops).unwrap();
            assert_eq!(
                mark as usize + found,
                starts[frame as usize],
                "frame {frame}"
            );
        }
        assert_eq!(index.place(&layout, 250), Place::Expected);

        // An early frame replays only its own hops, after a later seek has walked further.
        let Place::Found { mark, until, .. } = index.place(&layout, 1) else {
            panic!("frame 1 was walked past");
        };
        assert_eq!(mark as usize, starts[0]);
        assert!((until as usize) < starts[3], "until {until}");

        // Past junk where a frame should start the walk stops, and nothing beyond it is taken
        // on trust.
        file[starts[220]] = 0;
        walk_in_pieces(&mut index, &layout, &file, 1000, 299);
        assert!(matches!(index.place(&layout, 219), Place::Found { .. }));
        assert_eq!(index.place(&layout, 250), Place::Unknown);

        // A frame of another stream shows the file is not constant at all.
        file[starts[220]] = 0xff;
        file[starts[220] + 1] = 0xf3;
        let mut index = Index::new(&layout);
        walk_in_pieces(&mut index, &layout, &file, 1000, 299);
        assert_eq!(index.place(&layout, 219), Place::Unknown);
    }

    #[test]
    fn a_lame_trim_is_taken_as_symphonia_takes_it() {
        let header = Header::parse(&FRAME).unwrap();
        let (mut file, _) = cbr(20, 0, 0);
        assert_eq!(
            lame_trim(&file[..LENGTH], &header),
            Some((0, 0)),
            "no encoder"
        );
        lame(&mut file, 0, 576, 1000);
        assert_eq!(lame_trim(&file[..LENGTH], &header), Some((529 + 576, 1000)));

        // LAME always writes a CRC over the frame up to it, and a wrong one voids the extension.
        lame_by(&mut file, 0, b"LAME3.100", 576, 1000);
        let crc_at = 4 + 32 + 16 + 34;
        assert_eq!(
            lame_trim(&file[..LENGTH], &header),
            Some((529 + 576, 1000)),
            "zero"
        );
        file[crc_at] = 0x12;
        assert_eq!(lame_trim(&file[..LENGTH], &header), None, "wrong");
        let mut crc = Crc16AnsiLe::new(0);
        crc.process_buf_bytes(&file[..crc_at]);
        file[crc_at..crc_at + 2].copy_from_slice(&crc.crc().to_be_bytes());
        assert_eq!(
            lame_trim(&file[..LENGTH], &header),
            Some((529 + 576, 1000)),
            "right"
        );
    }

    #[test]
    fn an_index_refuses_a_file_once_any_frame_breaks_its_bitrate() {
        // At 48 kHz, a frame at 64 kbit/s and one at 192 kbit/s take the bytes of two at 128,
        // so every frame after them is back where the arithmetic puts it.
        let frames = |third: u8, length: usize, count: usize| {
            let mut frame = vec![0xff, 0xfb, third, 0x00];
            frame.resize(length, 0);
            frame.repeat(count)
        };
        let mut file = vec![0xff, 0xfb, 0x94, 0x00];
        file.resize(4 + 32, 0);
        file.extend(b"Info");
        file.extend(0u32.to_be_bytes());
        file.resize(384, 0);
        file.extend(frames(0x94, 384, 600));
        file.extend(frames(0x54, 192, 1));
        file.extend(frames(0xb4, 576, 1));
        file.extend(frames(0x94, 384, 100));
        let layout = Layout::read(&crate::ranged::spool(&file)).unwrap();
        let mut index = Index::new(&layout);
        walk_in_pieces(&mut index, &layout, &file[..384 * 640], 1000, 690);
        assert_eq!(
            index.place(&layout, 690),
            Place::Unknown,
            "past the download"
        );
        assert_eq!(
            index.place(&layout, 10),
            Place::Unknown,
            "before the change"
        );
    }
}
