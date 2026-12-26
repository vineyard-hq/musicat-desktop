//! The edit list of an MP4, which is how an AAC encode says where the music actually starts.
//!
//! Every AAC encoder writes priming samples before the first real one, and an `elst` box names
//! the part that should be heard. Trimming to it is what makes one track end where the next
//! begins, so both providers whose tracks are MP4 read it: YouTube Music and Apple Music.

use std::time::Duration;

/// What to drop from the front of a decode, and how much of the rest is music.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Trim {
    pub skip: Duration,
    pub take: Option<Duration>,
}

pub fn from_mp4(data: &[u8]) -> Option<Trim> {
    let moov = child(data, b"moov")?;
    let movie = timescale(child(moov, b"mvhd")?)?;
    let trak = child(moov, b"trak")?;
    let media = timescale(child(child(trak, b"mdia")?, b"mdhd")?)?;

    let elst = child(child(trak, b"edts")?, b"elst")?;
    let (segment, at) = edit(elst)?;

    Some(Trim {
        skip: span(at, media)?,
        take: match segment {
            0 => None,
            _ => Some(span(segment, movie)?),
        },
    })
}

/// How long `ticks` last at `scale` of them a second. `None` for more than a `Duration` holds, as
/// a broken header can claim.
fn span(ticks: u64, scale: u64) -> Option<Duration> {
    Duration::try_from_secs_f64(ticks as f64 / scale as f64).ok()
}

fn child<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    let mut at = 0usize;
    while at + 8 <= data.len() {
        let size = u32::from_be_bytes(data[at..at + 4].try_into().ok()?) as u64;
        let name = &data[at + 4..at + 8];
        let (head, size) = match size {
            1 => {
                let large = data.get(at + 8..at + 16)?;
                (16usize, u64::from_be_bytes(large.try_into().ok()?))
            }
            0 => (8usize, (data.len() - at) as u64),
            _ => (8usize, size),
        };
        let size = usize::try_from(size).ok()?;
        if size < head || size > data.len() - at {
            return None;
        }
        if name == kind {
            return Some(&data[at + head..at + size]);
        }
        at += size;
    }
    None
}

fn timescale(header: &[u8]) -> Option<u64> {
    let at = match header.first()? {
        1 => 20,
        _ => 12,
    };
    let field = header.get(at..at + 4)?;
    let scale = u32::from_be_bytes(field.try_into().ok()?);
    (scale > 0).then_some(scale as u64)
}

fn edit(elst: &[u8]) -> Option<(u64, u64)> {
    let version = *elst.first()?;
    let count = u32::from_be_bytes(elst.get(4..8)?.try_into().ok()?);
    let (width, mut at) = match version {
        1 => (20usize, 8usize),
        _ => (12usize, 8usize),
    };

    for _ in 0..count {
        let entry = elst.get(at..at + width)?;
        let (segment, media) = match version {
            1 => (
                u64::from_be_bytes(entry.get(0..8)?.try_into().ok()?),
                i64::from_be_bytes(entry.get(8..16)?.try_into().ok()?),
            ),
            _ => (
                u32::from_be_bytes(entry.get(0..4)?.try_into().ok()?) as u64,
                i32::from_be_bytes(entry.get(4..8)?.try_into().ok()?) as i64,
            ),
        };
        if media >= 0 {
            return Some((segment, media as u64));
        }
        at += width;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let size = (body.len() as u32 + 8).to_be_bytes();
        [&size, kind.as_slice(), body].concat()
    }

    fn words(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_be_bytes()).collect()
    }

    #[test]
    fn a_well_formed_header_gives_skip_and_take() {
        let header = |segment: u32| {
            let elst = atom(b"elst", &words(&[0, 1, segment, 2048, 0x10000]));
            let mdhd = atom(b"mdhd", &words(&[0, 0, 0, 44_100, 0, 0]));
            let trak = [atom(b"edts", &elst), atom(b"mdia", &mdhd)].concat();
            let moov = [
                atom(b"mvhd", &words(&[0, 0, 0, 1000, 0])),
                atom(b"trak", &trak),
            ]
            .concat();
            [atom(b"ftyp", b"isom"), atom(b"moov", &moov)].concat()
        };

        let bounded = from_mp4(&header(64_333)).unwrap();
        assert_eq!(bounded.skip, Duration::from_secs_f64(2048.0 / 44_100.0));
        assert_eq!(
            bounded.take,
            Some(Duration::from_secs_f64(64_333.0 / 1000.0))
        );

        let open = from_mp4(&header(0)).unwrap();
        assert_eq!(open.skip, Duration::from_secs_f64(2048.0 / 44_100.0));
        assert_eq!(open.take, None);
    }

    #[test]
    fn a_length_no_clock_can_hold_cuts_nothing() {
        let elst = [words(&[1 << 24, 1]), vec![0xff; 8], vec![0; 12]].concat();
        let trak = [
            atom(b"edts", &atom(b"elst", &elst)),
            atom(b"mdia", &atom(b"mdhd", &words(&[0, 0, 0, 1, 0, 0]))),
        ]
        .concat();
        let moov = [
            atom(b"mvhd", &words(&[0, 0, 0, 1, 0])),
            atom(b"trak", &trak),
        ]
        .concat();
        assert_eq!(from_mp4(&atom(b"moov", &moov)), None);
    }

    #[test]
    fn a_box_larger_than_any_file_ends_the_search() {
        let endless = [&words(&[1])[..], b"moov", &[0xff; 8]].concat();
        let data = [atom(b"ftyp", b"isom"), endless].concat();
        assert_eq!(from_mp4(&data), None);
    }
}
