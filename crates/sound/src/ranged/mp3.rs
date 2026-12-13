//! MPEG Layer III frame header parsing and frame-sync helpers.
//!
//! An MPEG frame carries no timestamp of its own, and Xing/Info seek tables are quantized byte
//! estimates, so progressive MP3 streams cannot be entered part way accurately. [`Header`] and
//! [`sync`] stay here for framing and sync inspection (such as packed MP3 HLS segments).

use std::time::Duration;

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
    mono: bool,
    /// The whole frame in bytes, header included.
    pub(crate) length: usize,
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
mod tests {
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
}
