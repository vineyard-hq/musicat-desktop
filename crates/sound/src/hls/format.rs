//! Container inspection and segment preparation for VOD HLS streams.
//!
//! Validates fMP4 initialization and media segments (refusing encrypted boxes and MPEG-TS) and
//! strips leading HLS ID3v2 timestamp tags from packed MP3 segments before caching audio.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use bytes::{Buf as _, Bytes};

use crate::hls::playlist::Format;
use crate::ranged::mp3;

/// Size of an ID3v2 header or footer in bytes.
const ID3_HEADER_LEN: usize = 10;
/// Extra frame allowance for MP3 codec delay, padding, and stripped VBR tag frames.
const MP3_PADDING_FRAMES: u32 = 4;
/// Minimum duration shortfall tolerated in packed MP3 segments to preserve real short tails.
const MP3_MIN_DURATION_TOLERANCE: Duration = Duration::from_millis(150);
/// Maximum relative duration shortfall tolerated in long packed MP3 segments.
const MP3_MAX_RELATIVE_TOLERANCE: Duration = Duration::from_millis(500);
/// Bitmask of defined Xing/Info header flags (frames, bytes, TOC, quality).
const XING_FLAGS_MASK: u32 = 0x0f;
/// Xing/Info flag indicating a 4-byte frame count.
const XING_FLAG_FRAMES: u32 = 0x01;
/// Xing/Info flag indicating a 4-byte stream byte count.
const XING_FLAG_BYTES: u32 = 0x02;
/// Xing/Info flag indicating a 100-byte monotonic seek table.
const XING_FLAG_TOC: u32 = 0x04;
/// Xing/Info flag indicating a 4-byte quality value (`0..=100`).
const XING_FLAG_QUALITY: u32 = 0x08;
/// Byte offset of a Fraunhofer VBRI header from the start of its MPEG frame.
const VBRI_OFFSET: usize = 36;
/// Fixed length of a Fraunhofer VBRI header before its TOC table.
const VBRI_HEADER_LEN: usize = 26;
/// Maximum nesting depth inspected inside an fMP4 `moov` box.
const MAX_MP4_DEPTH: usize = 10;
/// Standard MPEG-TS packet length in bytes.
const TS_PACKET_LEN: usize = 188;
/// Timestamped BDAV MPEG-TS packet length in bytes.
const M2TS_PACKET_LEN: usize = 192;
/// `tfhd` flag indicating an explicit 64-bit `base_data_offset`.
const TFHD_BASE_DATA_OFFSET_PRESENT: u32 = 0x00_0001;
/// `tfhd` flag indicating a 32-bit `sample_description_index`.
const TFHD_SAMPLE_DESCRIPTION_INDEX_PRESENT: u32 = 0x00_0002;
/// `tfhd` flag indicating a 32-bit `default_sample_duration`.
const TFHD_DEFAULT_SAMPLE_DURATION_PRESENT: u32 = 0x00_0008;
/// `tfhd` flag indicating a 32-bit `default_sample_size`.
const TFHD_DEFAULT_SAMPLE_SIZE_PRESENT: u32 = 0x00_0010;
/// `tfhd` flag indicating a 32-bit `default_sample_flags`.
const TFHD_DEFAULT_SAMPLE_FLAGS_PRESENT: u32 = 0x00_0020;
/// `tfhd` flag anchoring implicit data offsets to the enclosing `moof` box.
const TFHD_DEFAULT_BASE_IS_MOOF: u32 = 0x02_0000;
/// `trun` flag indicating a signed 32-bit `data_offset`.
const TRUN_DATA_OFFSET_PRESENT: u32 = 0x00_0001;
/// `trun` flag indicating a 32-bit `first_sample_flags`.
const TRUN_FIRST_SAMPLE_FLAGS_PRESENT: u32 = 0x00_0004;
/// `trun` flag indicating per-sample 32-bit durations.
const TRUN_SAMPLE_DURATION_PRESENT: u32 = 0x00_0100;
/// `trun` flag indicating per-sample 32-bit byte sizes.
const TRUN_SAMPLE_SIZE_PRESENT: u32 = 0x00_0200;
/// `trun` flag indicating per-sample 32-bit flags.
const TRUN_SAMPLE_FLAGS_PRESENT: u32 = 0x00_0400;
/// `trun` flag indicating per-sample 32-bit composition time offsets.
const TRUN_SAMPLE_CTS_OFFSET_PRESENT: u32 = 0x00_0800;

/// Classification of an HLS initialization or media segment validation failure.
#[derive(Debug)]
pub(crate) enum SegmentError {
    /// Empty or truncated response body that may succeed on retry or manifest renewal.
    Incomplete(anyhow::Error),
    /// Permanent container, codec, or encryption refusal that will not improve on retry.
    Permanent(anyhow::Error),
}

/// The init segment can supply sample sizes for every fragment of a track.
pub(super) type SampleSizes = HashMap<u32, u32>;

/// Read each track's default once. A zero default requires an explicit size in the fragment.
pub(super) fn sample_sizes(init: &[u8]) -> Result<SampleSizes> {
    fn collect(data: &[u8], path: &[&[u8; 4]], sizes: &mut SampleSizes) -> Result<()> {
        let mut at = 0;
        while at < data.len() {
            let entry = parse_box(data, at).map_err(|_| anyhow!("malformed hls init box"))?;
            at = entry.next;
            if &entry.kind != path[0] {
                continue;
            }
            if path.len() > 1 {
                collect(entry.body, &path[1..], sizes)?;
                continue;
            }
            let mut body = entry.body;
            let _flags = body.try_get_u32()?;
            let track = body.try_get_u32()?;
            let _description = body.try_get_u32()?;
            let _duration = body.try_get_u32()?;
            let size = body.try_get_u32()?;
            if size != 0 {
                sizes.insert(track, size);
            }
        }
        Ok(())
    }
    let mut sizes = SampleSizes::new();
    collect(init, &[b"moov", b"mvex", b"trex"], &mut sizes)?;
    Ok(sizes)
}

/// Validates an `#EXT-X-MAP` fMP4 initialization segment and refuses encrypted or non-MP4 data.
pub(crate) fn validate_fmp4_init(bytes: &[u8]) -> Result<(), SegmentError> {
    validate_mp4(bytes, b"moov", &SampleSizes::new())
}

/// Validates and normalizes one media segment according to the playlist's container `format`.
pub(super) fn prepare_segment(
    format: Format,
    bytes: Bytes,
    expected_duration: Duration,
    sizes: &SampleSizes,
) -> Result<Bytes, SegmentError> {
    match format {
        Format::Fmp4 => {
            validate_mp4(&bytes, b"moof", sizes)?;
            Ok(bytes)
        }
        Format::PackedMp3 => prepare_packed_mp3(bytes, expected_duration),
    }
}

/// The HTTP body can stop at a box boundary, or an `mdat` with size `0` can
/// end early at EOF. A media fragment still needs all declared sample data in
/// its `mdat` before it can safely enter the cache.
fn validate_mp4(bytes: &[u8], required: &[u8; 4], sizes: &SampleSizes) -> Result<(), SegmentError> {
    use SegmentError::{Incomplete, Permanent};
    if looks_like_mpeg_ts(bytes) {
        return Err(Permanent(anyhow!("mpeg-ts hls streams are unsupported")));
    }
    let mut at = 0;
    let mut found = false;
    let mut pending = None;
    while at < bytes.len() {
        let entry = parse_box(bytes, at)?;
        match &entry.kind {
            kind if kind == required => {
                if pending.is_some() {
                    return Err(Incomplete(anyhow!("incomplete hls fmp4 segment")));
                }
                inspect_mp4_children(entry.body, 0).map_err(Permanent)?;
                found = true;
                if kind == b"moof" {
                    pending = Some((entry.body, at as u64));
                }
            }
            b"mdat" if !entry.body.is_empty() => {
                if let Some((moof, start)) = pending.take() {
                    let payload = entry.body_start as u64..entry.next as u64;
                    if !samples_fit(moof, start, payload, sizes).map_err(Permanent)? {
                        return Err(Incomplete(anyhow!("truncated hls fmp4 sample data")));
                    }
                }
            }
            b"moov" | b"moof" => return Err(Permanent(anyhow!("unexpected hls fmp4 container"))),
            _ => {}
        }
        at = entry.next;
    }
    if !found || pending.is_some() {
        return Err(Incomplete(anyhow!("incomplete hls fmp4 segment")));
    }
    Ok(())
}

/// Strips leading ID3v2 timestamp tags and any per-segment Xing/Info metadata frame from a packed
/// MP3 segment, validating MPEG Layer III framing and duration against `expected_duration`.
fn prepare_packed_mp3(bytes: Bytes, expected_duration: Duration) -> Result<Bytes, SegmentError> {
    let original_len = bytes.len();
    let stripped = strip_leading_id3v2(bytes)?;
    if stripped.len() < 4 {
        return Err(SegmentError::Incomplete(anyhow!(
            "incomplete hls mp3 frame"
        )));
    }
    // The first bytes of a frame are definitive. A sync pattern in its
    // payload alone does not establish that it belongs to an M2TS packet.
    let aligned = if mp3::Header::parse(&stripped).is_some() {
        stripped
    } else if looks_like_mpeg_ts(&stripped) {
        return Err(SegmentError::Permanent(anyhow!(
            "mpeg-ts hls segments are unsupported"
        )));
    } else if looks_like_iso_bmff(&stripped) {
        return Err(SegmentError::Permanent(anyhow!(
            "fragmented mp4 hls segments require EXT-X-MAP"
        )));
    } else if let Some(offset) = mp3::sync(&stripped) {
        stripped.slice(offset..)
    } else {
        return Err(SegmentError::Permanent(anyhow!(
            "unsupported hls packed audio segment format"
        )));
    };
    let audio = strip_leading_vbr_tag_frame(aligned);
    validate_mp3_frames(&audio, expected_duration)?;
    // A Bytes slice retains its allocation, including discarded metadata.
    Ok(match audio.len() == original_len {
        true => audio,
        false => Bytes::copy_from_slice(&audio),
    })
}

/// Verifies that `audio` begins with at least one complete MPEG Layer III frame, is not cut off
/// mid-frame, and covers `expected_duration` within codec-padding tolerance.
fn validate_mp3_frames(audio: &[u8], expected_duration: Duration) -> Result<(), SegmentError> {
    let mut pos = 0usize;
    let mut frames = 0usize;
    let mut total_duration = Duration::ZERO;
    let mut max_frame = Duration::ZERO;
    while pos < audio.len() {
        let rest = &audio[pos..];
        if rest.len() < 4 {
            if frames == 0 || rest[0] == 0xff {
                return Err(SegmentError::Incomplete(anyhow!(
                    "incomplete hls mp3 frame"
                )));
            }
            break;
        }
        let Some(header) = mp3::Header::parse(rest) else {
            if frames == 0 {
                return Err(SegmentError::Permanent(anyhow!(
                    "unsupported hls packed audio segment format"
                )));
            }
            break;
        };
        if header.length > rest.len() {
            return Err(SegmentError::Incomplete(anyhow!(
                "incomplete hls mp3 frame"
            )));
        }
        let frame_duration = header.duration();
        total_duration = total_duration.saturating_add(frame_duration);
        max_frame = max_frame.max(frame_duration);
        pos += header.length;
        frames += 1;
    }
    if frames == 0 {
        return Err(SegmentError::Incomplete(anyhow!(
            "hls packed mp3 segment contains no audio data"
        )));
    }
    let tolerance = max_frame
        .saturating_mul(MP3_PADDING_FRAMES)
        .max(MP3_MIN_DURATION_TOLERANCE)
        .max((expected_duration / 20).min(MP3_MAX_RELATIVE_TOLERANCE));
    if expected_duration.saturating_sub(total_duration) > tolerance {
        return Err(SegmentError::Incomplete(anyhow!(
            "truncated hls mp3 segment ({:.2}s of {:.2}s)",
            total_duration.as_secs_f64(),
            expected_duration.as_secs_f64(),
        )));
    }
    Ok(())
}

/// Drop a segment's silent Xing/Info/VBRI metadata frame only when its tag is structurally valid
/// and audio follows.
fn strip_leading_vbr_tag_frame(bytes: Bytes) -> Bytes {
    let Some(header) = mp3::Header::parse(&bytes) else {
        return bytes;
    };
    let frame_len = header.length;
    if frame_len >= bytes.len() {
        return bytes;
    }
    let frame = &bytes[..frame_len];
    match is_xing_or_info_frame(frame, &header) || is_vbri_frame(frame, &header) {
        true => bytes.slice(frame_len..),
        false => bytes,
    }
}

/// Whether `frame` is a silent MPEG Layer III frame carrying a structurally valid Xing/Info tag.
fn is_xing_or_info_frame(frame: &[u8], header: &mp3::Header) -> bool {
    let crc = usize::from(frame[1] & 0x01 == 0) * 2;
    let side_start = 4 + crc;
    let at = side_start + header.side_info();
    let Some(side_info) = frame.get(side_start..at) else {
        return false;
    };
    if side_info.iter().any(|&byte| byte != 0) {
        return false;
    }
    if !matches!(frame.get(at..at + 4), Some(b"Xing" | b"Info")) {
        return false;
    }
    let Some(flags_bytes) = frame.get(at + 4..).and_then(<[u8]>::first_chunk::<4>) else {
        return false;
    };
    let flags = u32::from_be_bytes(*flags_bytes);
    if flags == 0 || flags & !XING_FLAGS_MASK != 0 {
        return false;
    }
    let mut cursor = at + 8;
    if flags & XING_FLAG_FRAMES != 0 {
        if cursor + 4 > frame.len() {
            return false;
        }
        cursor += 4;
    }
    if flags & XING_FLAG_BYTES != 0 {
        if cursor + 4 > frame.len() {
            return false;
        }
        cursor += 4;
    }
    if flags & XING_FLAG_TOC != 0 {
        let Some(toc) = frame.get(cursor..cursor + 100) else {
            return false;
        };
        if !toc.is_sorted() {
            return false;
        }
        cursor += 100;
    }
    if flags & XING_FLAG_QUALITY != 0 {
        let Some(quality_bytes) = frame.get(cursor..).and_then(<[u8]>::first_chunk::<4>) else {
            return false;
        };
        if u32::from_be_bytes(*quality_bytes) > 100 {
            return false;
        }
    }
    true
}

/// Whether `frame` is a silent MPEG Layer III frame carrying a structurally valid VBRI tag.
fn is_vbri_frame(frame: &[u8], header: &mp3::Header) -> bool {
    let crc = usize::from(frame[1] & 0x01 == 0) * 2;
    let side_start = 4 + crc;
    if side_start + header.side_info() > VBRI_OFFSET {
        return false;
    }
    let Some(prefix) = frame.get(side_start..VBRI_OFFSET) else {
        return false;
    };
    if prefix.iter().any(|&byte| byte != 0) {
        return false;
    }
    let Some(vbri) = frame.get(VBRI_OFFSET..VBRI_OFFSET + VBRI_HEADER_LEN) else {
        return false;
    };
    if &vbri[..4] != b"VBRI" {
        return false;
    }
    let version = u16::from_be_bytes([vbri[4], vbri[5]]);
    let stream_bytes = u32::from_be_bytes([vbri[10], vbri[11], vbri[12], vbri[13]]);
    let frames = u32::from_be_bytes([vbri[14], vbri[15], vbri[16], vbri[17]]);
    let toc_entries = u16::from_be_bytes([vbri[18], vbri[19]]);
    let toc_scale = u16::from_be_bytes([vbri[20], vbri[21]]);
    let entry_bytes = u16::from_be_bytes([vbri[22], vbri[23]]);
    let frames_per_entry = u16::from_be_bytes([vbri[24], vbri[25]]);
    if version != 1 || stream_bytes == 0 || frames == 0 || entry_bytes > 4 {
        return false;
    }
    if toc_entries > 0 && (entry_bytes == 0 || toc_scale == 0 || frames_per_entry == 0) {
        return false;
    }
    let toc_len = usize::from(toc_entries) * usize::from(entry_bytes);
    VBRI_OFFSET + VBRI_HEADER_LEN + toc_len <= frame.len()
}

/// Zero-copy removes one or more leading ID3v2 tags (such as HLS packed-audio timestamp tags),
/// reporting [`SegmentError::Incomplete`] when a leading tag header or body is truncated.
fn strip_leading_id3v2(bytes: Bytes) -> Result<Bytes, SegmentError> {
    let mut offset = 0usize;
    while offset < bytes.len() {
        let rest = &bytes[offset..];
        if !rest.starts_with(b"ID3") {
            break;
        }
        let Some(header) = rest.get(..ID3_HEADER_LEN) else {
            return Err(SegmentError::Incomplete(anyhow!(
                "truncated hls id3v2 header"
            )));
        };
        if header[3] == 0xff
            || header[4] == 0xff
            || header[6..10].iter().any(|byte| byte & 0x80 != 0)
        {
            break;
        }
        let body_size = header[6..10]
            .iter()
            .fold(0usize, |acc, byte| (acc << 7) | usize::from(*byte));
        let footer = match header[5] & 0x10 != 0 {
            true => ID3_HEADER_LEN,
            false => 0,
        };
        let Some(next) = offset
            .checked_add(ID3_HEADER_LEN)
            .and_then(|pos| pos.checked_add(body_size))
            .and_then(|pos| pos.checked_add(footer))
        else {
            return Err(SegmentError::Permanent(anyhow!(
                "invalid hls id3v2 tag size"
            )));
        };
        if next > bytes.len() {
            return Err(SegmentError::Incomplete(anyhow!("truncated hls id3v2 tag")));
        }
        offset = next;
    }
    Ok(bytes.slice(offset..))
}

/// One parsed ISO BMFF box header and payload slice.
struct BoxInfo<'a> {
    kind: [u8; 4],
    body: &'a [u8],
    body_start: usize,
    next: usize,
}

/// Defaults parsed from a track fragment header (`tfhd`) box.
#[derive(Default)]
struct TrackFragmentHeader {
    base_data_offset: Option<u64>,
    default_sample_size: Option<u32>,
    default_base_is_moof: bool,
}

/// Parses one ISO BMFF box starting at `at`, distinguishing truncated transfers from
/// permanent container or encryption refusals.
fn parse_box(data: &[u8], at: usize) -> Result<BoxInfo<'_>, SegmentError> {
    let Some(header) = data.get(at..at + 8) else {
        return Err(SegmentError::Incomplete(anyhow!(
            "truncated hls fmp4 box header"
        )));
    };
    let size32 = u32::from_be_bytes(header[..4].try_into().expect("4-byte box size"));
    let kind: [u8; 4] = header[4..8].try_into().expect("4-byte box kind");
    if !kind.iter().all(|byte| (0x20..=0x7e).contains(byte)) {
        return Err(SegmentError::Permanent(anyhow!(
            "hls fmp4 segment contains malformed mp4 boxes"
        )));
    }
    if is_encryption_box(&kind) {
        return Err(SegmentError::Permanent(anyhow!(
            "encrypted hls fmp4 streams are unsupported"
        )));
    }
    let (head, total) = match size32 {
        1 => {
            let Some(ext) = data.get(at + 8..at + 16) else {
                return Err(match at > 0 || is_known_iso_bmff_box(&kind) {
                    true => {
                        SegmentError::Incomplete(anyhow!("truncated hls fmp4 extended box size"))
                    }
                    false => SegmentError::Permanent(anyhow!(
                        "hls fmp4 segment contains malformed mp4 boxes"
                    )),
                });
            };
            let size64 = u64::from_be_bytes(ext.try_into().expect("8-byte box size"));
            let total = usize::try_from(size64).map_err(|_| {
                SegmentError::Permanent(anyhow!("hls fmp4 segment contains malformed mp4 boxes"))
            })?;
            (16usize, total)
        }
        0 => (8usize, data.len() - at),
        size => (8usize, size as usize),
    };
    if total < head {
        return Err(SegmentError::Permanent(anyhow!(
            "hls fmp4 segment contains malformed mp4 boxes"
        )));
    }
    let Some(next) = at.checked_add(total) else {
        return Err(SegmentError::Permanent(anyhow!(
            "hls fmp4 segment contains malformed mp4 boxes"
        )));
    };
    if next > data.len() {
        return Err(match at > 0 || is_known_iso_bmff_box(&kind) {
            true => SegmentError::Incomplete(anyhow!("truncated hls fmp4 box")),
            false => {
                SegmentError::Permanent(anyhow!("hls fmp4 segment contains malformed mp4 boxes"))
            }
        });
    }
    Ok(BoxInfo {
        kind,
        body: &data[at + head..next],
        body_start: at + head,
        next,
    })
}

/// Check each run against the following media payload. An omitted offset
/// continues the preceding run, even across tracks without an explicit base.
fn samples_fit(
    moof: &[u8],
    start: u64,
    payload: std::ops::Range<u64>,
    sizes: &SampleSizes,
) -> Result<bool> {
    let mut end = None;
    let mut has_samples = false;
    let mut at = 0;
    while at < moof.len() {
        let child = parse_box(moof, at).map_err(|_| anyhow!("malformed hls moof"))?;
        at = child.next;
        if &child.kind != b"traf" {
            continue;
        }
        let mut header = TrackFragmentHeader::default();
        let mut cursor = 0;
        let previous = end;
        while cursor < child.body.len() {
            let field = parse_box(child.body, cursor).map_err(|_| anyhow!("malformed hls traf"))?;
            cursor = field.next;
            match &field.kind {
                b"tfhd" => {
                    header = parse_tfhd(field.body, sizes)?;
                    if header.base_data_offset.is_some() || header.default_base_is_moof {
                        end = header.base_data_offset;
                    }
                }
                b"trun" => {
                    let (offset, length) = parse_trun(field.body, header.default_sample_size)?;
                    let base = header
                        .base_data_offset
                        .or_else(|| previous.filter(|_| !header.default_base_is_moof))
                        .unwrap_or(start);
                    let lo = match offset {
                        Some(delta) => base
                            .checked_add_signed(i64::from(delta))
                            .context("invalid hls sample offset")?,
                        None => end.unwrap_or(payload.start),
                    };
                    let hi = lo
                        .checked_add(length)
                        .context("hls sample range overflow")?;
                    if length > 0 && lo < payload.start {
                        bail!("hls sample starts before media payload");
                    }
                    if hi > payload.end {
                        return Ok(false);
                    }
                    if length > 0 {
                        has_samples = true;
                    }
                    end = Some(hi);
                }
                _ => {}
            }
        }
    }
    if !has_samples {
        bail!("hls fmp4 fragment contains no sample runs");
    }
    Ok(true)
}

/// Read optional fields in their specified wire order.
fn parse_tfhd(mut body: &[u8], sizes: &SampleSizes) -> Result<TrackFragmentHeader> {
    let flags = body.try_get_u32()?;
    let track_id = body.try_get_u32()?;
    let base_data_offset = (flags & TFHD_BASE_DATA_OFFSET_PRESENT != 0)
        .then(|| body.try_get_u64())
        .transpose()?;
    for field in [
        TFHD_SAMPLE_DESCRIPTION_INDEX_PRESENT,
        TFHD_DEFAULT_SAMPLE_DURATION_PRESENT,
    ] {
        if flags & field != 0 {
            body.try_get_u32()?;
        }
    }
    let default_sample_size = (flags & TFHD_DEFAULT_SAMPLE_SIZE_PRESENT != 0)
        .then(|| body.try_get_u32())
        .transpose()?;
    if flags & TFHD_DEFAULT_SAMPLE_FLAGS_PRESENT != 0 {
        body.try_get_u32()?;
    }
    Ok(TrackFragmentHeader {
        base_data_offset,
        default_sample_size: default_sample_size.or_else(|| sizes.get(&track_id).copied()),
        default_base_is_moof: flags & TFHD_DEFAULT_BASE_IS_MOOF != 0,
    })
}

/// Return the signed data offset and declared byte count. Validate the
/// entire table before iterating so a forged count cannot drive the loop.
fn parse_trun(mut body: &[u8], default_size: Option<u32>) -> Result<(Option<i32>, u64)> {
    let flags = body.try_get_u32()?;
    let count = body.try_get_u32()?;
    let offset = (flags & TRUN_DATA_OFFSET_PRESENT != 0)
        .then(|| body.try_get_i32())
        .transpose()?;
    if flags & TRUN_FIRST_SAMPLE_FLAGS_PRESENT != 0 {
        body.try_get_u32()?;
    }
    let fields = TRUN_SAMPLE_DURATION_PRESENT
        | TRUN_SAMPLE_SIZE_PRESENT
        | TRUN_SAMPLE_FLAGS_PRESENT
        | TRUN_SAMPLE_CTS_OFFSET_PRESENT;
    let width = (flags & fields).count_ones() as usize * 4;
    let len = width
        .checked_mul(count as usize)
        .context("hls sample table size overflow")?;
    let table = body.get(..len).context("truncated hls sample table")?;
    let length = if flags & TRUN_SAMPLE_SIZE_PRESENT != 0 {
        let size_at = usize::from(flags & TRUN_SAMPLE_DURATION_PRESENT != 0) * 4;
        table
            .chunks_exact(width)
            .map(|row| u64::from((&row[size_at..]).get_u32()))
            .sum()
    } else if count == 0 {
        0
    } else {
        let size = default_size
            .filter(|size| *size > 0)
            .context("missing hls sample size")?;
        u64::from(size) * u64::from(count)
    };
    Ok((offset, length))
}

/// Recursively inspects MP4 container boxes to detect DRM / CENC encryption markers.
fn inspect_mp4_children(data: &[u8], depth: usize) -> Result<()> {
    if depth >= MAX_MP4_DEPTH {
        bail!("excessive hls fmp4 box nesting");
    }
    let mut at = 0usize;
    while at < data.len() {
        let box_info = parse_box(data, at).map_err(|_| anyhow!("malformed hls fmp4 child box"))?;
        match &box_info.kind {
            b"trak" | b"mdia" | b"minf" | b"stbl" | b"traf" => {
                inspect_mp4_children(box_info.body, depth + 1)?;
            }
            // `stsd` is a FullBox (4B version/flags + 4B entry_count) before sample entry boxes.
            b"stsd" => {
                let entries = box_info
                    .body
                    .get(8..)
                    .context("truncated hls fmp4 sample description")?;
                inspect_mp4_children(entries, depth + 1)?;
            }
            // AudioSampleEntry carries 28 bytes of fixed fields before nested boxes (`esds`/`sinf`).
            b"mp4a" | b"Opus" | b"fLaC" | b"alac" => {
                let nested = box_info
                    .body
                    .get(28..)
                    .context("truncated hls fmp4 sample description")?;
                inspect_mp4_children(nested, depth + 1)?;
            }
            _ => {}
        }
        at = box_info.next;
    }
    Ok(())
}

/// Whether `kind` signals Common Encryption / FairPlay protection in ISO BMFF.
fn is_encryption_box(kind: &[u8; 4]) -> bool {
    matches!(
        kind,
        b"pssh" | b"sinf" | b"schm" | b"enca" | b"encv" | b"senc"
    )
}

/// Detects MPEG-TS (188-byte) and M2TS (192-byte) sync-byte framing.
fn looks_like_mpeg_ts(bytes: &[u8]) -> bool {
    has_ts_packet_sync(bytes, 0, TS_PACKET_LEN)
        || (bytes.len() >= M2TS_PACKET_LEN * 2 && has_ts_packet_sync(bytes, 4, M2TS_PACKET_LEN))
}

/// Whether `bytes` carries `0x47` sync bytes at every `packet_len` interval from `offset`,
/// spanning at least two packets.
fn has_ts_packet_sync(bytes: &[u8], offset: usize, packet_len: usize) -> bool {
    let mut packets = 0usize;
    let mut at = offset;
    while let Some(&byte) = bytes.get(at) {
        if byte != 0x47 {
            return false;
        }
        packets += 1;
        at += packet_len;
    }
    packets >= 2
}

/// Whether `kind` is a standard top-level ISO BMFF initialization or media fragment box.
fn is_known_iso_bmff_box(kind: &[u8; 4]) -> bool {
    matches!(
        kind,
        b"ftyp"
            | b"moov"
            | b"styp"
            | b"sidx"
            | b"ssix"
            | b"moof"
            | b"mdat"
            | b"prft"
            | b"emsg"
            | b"mfra"
            | b"free"
            | b"skip"
            | b"wide"
            | b"meta"
            | b"pdin"
            | b"uuid"
    )
}

/// Detects whether `bytes` starts with an ISO BMFF fragment or initialization box.
fn looks_like_iso_bmff(bytes: &[u8]) -> bool {
    let Ok(box_info) = parse_box(bytes, 0) else {
        return false;
    };
    matches!(
        &box_info.kind,
        b"ftyp" | b"moov" | b"styp" | b"sidx" | b"moof" | b"mdat" | b"prft"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepare_segment(format: Format, bytes: Bytes) -> Result<Bytes, SegmentError> {
        super::prepare_segment(format, bytes, Duration::ZERO, &SampleSizes::new())
    }

    fn validate_fmp4_segment(bytes: &[u8]) -> Result<(), SegmentError> {
        validate_mp4(bytes, b"moof", &SampleSizes::new())
    }

    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((8 + body.len()) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    fn mp4_box_eof(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = 0u32.to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    fn mp4_box_ext(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = 1u32.to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(&((16 + body.len()) as u64).to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    fn tfhd_box(
        flags: u32,
        base_data_offset: Option<u64>,
        default_sample_size: Option<u32>,
    ) -> Vec<u8> {
        let mut body = flags.to_be_bytes().to_vec();
        body.extend_from_slice(&1u32.to_be_bytes());
        if let Some(offset) = base_data_offset {
            body.extend_from_slice(&offset.to_be_bytes());
        }
        if let Some(size) = default_sample_size {
            body.extend_from_slice(&size.to_be_bytes());
        }
        mp4_box(b"tfhd", &body)
    }

    fn trun_box(flags: u32, sample_count: u32, data_offset: Option<i32>, sizes: &[u32]) -> Vec<u8> {
        let mut body = flags.to_be_bytes().to_vec();
        body.extend_from_slice(&sample_count.to_be_bytes());
        if let Some(offset) = data_offset {
            body.extend_from_slice(&offset.to_be_bytes());
        }
        let has_duration = flags & TRUN_SAMPLE_DURATION_PRESENT != 0;
        let has_size = flags & TRUN_SAMPLE_SIZE_PRESENT != 0;
        for &size in sizes {
            if has_duration {
                body.extend_from_slice(&1024u32.to_be_bytes());
            }
            if has_size {
                body.extend_from_slice(&size.to_be_bytes());
            }
        }
        mp4_box(b"trun", &body)
    }

    #[test]
    fn rejects_incomplete_child_boxes_and_empty_runs_in_fragments() {
        let child = mp4_box(b"tfhd", &[0; 8]);
        for size in [3, 8, 15] {
            let fragment = mp4_box(b"moof", &mp4_box(b"traf", &child[..size]));
            assert!(matches!(
                validate_fmp4_segment(&fragment),
                Err(SegmentError::Permanent(_))
            ));
        }
        // A `moof/traf/tfhd` + `mdat` with no `trun` (or only empty sample runs) is refused.
        let mut no_trun = mp4_box(b"moof", &mp4_box(b"traf", &child));
        no_trun.extend(mp4_box(b"mdat", &[1; 8]));
        assert!(matches!(
            validate_fmp4_segment(&no_trun),
            Err(SegmentError::Permanent(_))
        ));

        let mut zero_count_traf = tfhd_box(TFHD_DEFAULT_SAMPLE_SIZE_PRESENT, None, Some(8));
        zero_count_traf.extend(trun_box(0, 0, None, &[]));
        let mut zero_count = mp4_box(b"moof", &mp4_box(b"traf", &zero_count_traf));
        zero_count.extend(mp4_box(b"mdat", &[1; 8]));
        assert!(matches!(
            validate_fmp4_segment(&zero_count),
            Err(SegmentError::Permanent(_))
        ));

        let mut zero_size_traf = tfhd_box(TFHD_DEFAULT_BASE_IS_MOOF, None, None);
        zero_size_traf.extend(trun_box(TRUN_SAMPLE_SIZE_PRESENT, 2, None, &[0, 0]));
        let mut zero_size = mp4_box(b"moof", &mp4_box(b"traf", &zero_size_traf));
        zero_size.extend(mp4_box(b"mdat", &[1; 8]));
        assert!(matches!(
            validate_fmp4_segment(&zero_size),
            Err(SegmentError::Permanent(_))
        ));

        // A fragment with a real nonempty sample run is Incomplete until `mdat` arrives, then Ok.
        let mut valid_traf = tfhd_box(TFHD_DEFAULT_SAMPLE_SIZE_PRESENT, None, Some(8));
        valid_traf.extend(trun_box(0, 1, None, &[]));
        let mut fragment = mp4_box(b"moof", &mp4_box(b"traf", &valid_traf));
        assert!(matches!(
            validate_fmp4_segment(&fragment),
            Err(SegmentError::Incomplete(_))
        ));
        fragment.extend(mp4_box(b"mdat", &[1; 8]));
        assert!(validate_fmp4_segment(&fragment).is_ok());
    }

    #[test]
    fn validates_clear_fmp4_and_rejects_encrypted_or_ts() {
        let ftyp = mp4_box(b"ftyp", b"iso5\x00\x00\x00\x01iso5");
        let moov = mp4_box(b"moov", &mp4_box(b"mvhd", &[0u8; 20]));
        let mut clear_init = ftyp.clone();
        clear_init.extend_from_slice(&moov);
        assert!(validate_fmp4_init(&clear_init).is_ok());

        // Encrypted init with `enca` inside `stsd` is refused.
        let mut stsd_body = vec![0u8; 8];
        stsd_body.extend_from_slice(&mp4_box(b"enca", &[0u8; 28]));
        let enc_moov = mp4_box(
            b"moov",
            &mp4_box(
                b"trak",
                &mp4_box(
                    b"mdia",
                    &mp4_box(b"minf", &mp4_box(b"stbl", &mp4_box(b"stsd", &stsd_body))),
                ),
            ),
        );
        let mut enc_init = ftyp.clone();
        enc_init.extend_from_slice(&enc_moov);
        assert!(validate_fmp4_init(&enc_init).is_err());

        // Encrypted init with `pssh` is refused.
        let mut pssh_init = ftyp;
        pssh_init.extend_from_slice(&mp4_box(b"moov", &mp4_box(b"pssh", &[0u8; 16])));
        assert!(validate_fmp4_init(&pssh_init).is_err());

        // MPEG-TS packet payload is refused.
        let mut ts = vec![0u8; TS_PACKET_LEN * 2 + 1];
        ts[0] = 0x47;
        ts[TS_PACKET_LEN] = 0x47;
        ts[TS_PACKET_LEN * 2] = 0x47;
        assert!(validate_fmp4_init(&ts).is_err());
        assert!(prepare_segment(Format::PackedMp3, Bytes::from(ts)).is_err());
    }

    #[test]
    fn strips_id3v2_and_validates_packed_mp3() {
        // MPEG-1 Layer III 128 kbps, 44.1 kHz, stereo, 417 bytes.
        let mut frame = vec![0xff, 0xfb, 0x90, 0x00];
        frame.resize(417, 0);

        assert!(prepare_packed_mp3(Bytes::copy_from_slice(&frame[..4]), Duration::ZERO).is_err());
        assert!(prepare_packed_mp3(Bytes::copy_from_slice(&frame), Duration::ZERO).is_ok());

        let mut payload = b"ID3\x04\x00\x00\x00\x00\x00\x0a".to_vec();
        payload.extend_from_slice(&[0u8; 10]);
        payload.extend_from_slice(&frame);
        payload.extend_from_slice(&frame);

        let prepared = prepare_segment(Format::PackedMp3, Bytes::from(payload)).unwrap();
        assert_eq!(prepared.len(), 834);
        assert_eq!(&prepared[..4], &[0xff, 0xfb, 0x90, 0x00]);

        // Leading LAME Info/Xing header frame is stripped when structurally valid and audio follows.
        let mut xing_frame = vec![0xff, 0xfb, 0x90, 0x00];
        xing_frame.resize(4 + 32, 0);
        xing_frame.extend_from_slice(b"Info");
        xing_frame.extend_from_slice(&(XING_FLAG_FRAMES | XING_FLAG_BYTES).to_be_bytes());
        xing_frame.extend_from_slice(&1u32.to_be_bytes());
        xing_frame.extend_from_slice(&834u32.to_be_bytes());
        xing_frame.resize(417, 0);
        let mut with_xing = xing_frame;
        with_xing.extend_from_slice(&frame);
        let stripped_xing = prepare_segment(Format::PackedMp3, Bytes::from(with_xing)).unwrap();
        assert_eq!(stripped_xing.len(), 417);

        // ADTS AAC without EXT-X-MAP is refused.
        let adts = Bytes::from_static(&[0xff, 0xf1, 0x50, 0x80, 0x02, 0x1f, 0xfc, 0x00]);
        assert!(matches!(
            prepare_segment(Format::PackedMp3, adts),
            Err(SegmentError::Permanent(_))
        ));
    }

    #[test]
    fn verifies_mp3_vbr_tags_before_stripping_first_frame() {
        let mut audio = vec![0xff, 0xfb, 0x90, 0x00];
        audio.resize(417, 0);
        let with_audio = |first: Vec<u8>| {
            let mut out = first;
            out.extend_from_slice(&audio);
            Bytes::from(out)
        };

        // Valid Xing tag with frames, bytes, monotonic TOC, and quality is stripped.
        let mut valid_xing = vec![0xff, 0xfb, 0x90, 0x00];
        valid_xing.resize(4 + 32, 0);
        valid_xing.extend_from_slice(b"Xing");
        valid_xing.extend_from_slice(&XING_FLAGS_MASK.to_be_bytes());
        valid_xing.extend_from_slice(&10u32.to_be_bytes());
        valid_xing.extend_from_slice(&4170u32.to_be_bytes());
        valid_xing.extend((0..100u8).map(|i| i * 2));
        valid_xing.extend_from_slice(&75u32.to_be_bytes());
        valid_xing.resize(417, 0);
        assert_eq!(
            prepare_segment(Format::PackedMp3, with_audio(valid_xing.clone()))
                .unwrap()
                .len(),
            417
        );

        // Non-zero side info, zero/unknown flags, non-monotonic TOC, and quality > 100 are kept.
        let mut nonzero_side = valid_xing.clone();
        nonzero_side[4] = 1;
        assert_eq!(
            prepare_segment(Format::PackedMp3, with_audio(nonzero_side))
                .unwrap()
                .len(),
            834
        );

        let mut bare_info = vec![0xff, 0xfb, 0x90, 0x00];
        bare_info.resize(4 + 32, 0);
        bare_info.extend_from_slice(b"Info");
        bare_info.resize(417, 0);
        assert_eq!(
            prepare_segment(Format::PackedMp3, with_audio(bare_info))
                .unwrap()
                .len(),
            834
        );

        let mut bad_flags = valid_xing.clone();
        bad_flags[40..44].copy_from_slice(&0x13u32.to_be_bytes());
        assert_eq!(
            prepare_segment(Format::PackedMp3, with_audio(bad_flags))
                .unwrap()
                .len(),
            834
        );

        let mut bad_toc = valid_xing.clone();
        bad_toc[52 + 10] = 0;
        assert_eq!(
            prepare_segment(Format::PackedMp3, with_audio(bad_toc))
                .unwrap()
                .len(),
            834
        );

        let mut bad_quality = valid_xing;
        bad_quality[152..156].copy_from_slice(&101u32.to_be_bytes());
        assert_eq!(
            prepare_segment(Format::PackedMp3, with_audio(bad_quality))
                .unwrap()
                .len(),
            834
        );

        // A Xing tag whose flagged TOC overflows its own 96-byte frame (32 kbps @ 48 kHz) is kept.
        let mut short_xing = vec![0xff, 0xfb, 0x14, 0x00];
        short_xing.resize(4 + 32, 0);
        short_xing.extend_from_slice(b"Xing");
        short_xing.extend_from_slice(&XING_FLAG_TOC.to_be_bytes());
        short_xing.resize(96, 0);
        let mut short_xing_pair = short_xing;
        short_xing_pair.extend_from_slice(&[0xff, 0xfb, 0x14, 0x00]);
        short_xing_pair.resize(192, 0);
        assert_eq!(
            prepare_segment(Format::PackedMp3, Bytes::from(short_xing_pair))
                .unwrap()
                .len(),
            192
        );

        // Valid Fraunhofer VBRI frame is stripped; bad version, zero counts, or overflowing TOC stay.
        let mut valid_vbri = vec![0xff, 0xfb, 0x90, 0x00];
        valid_vbri.resize(VBRI_OFFSET, 0);
        valid_vbri.extend_from_slice(b"VBRI");
        valid_vbri.extend_from_slice(&1u16.to_be_bytes()); // version
        valid_vbri.extend_from_slice(&0u16.to_be_bytes()); // delay
        valid_vbri.extend_from_slice(&75u16.to_be_bytes()); // quality
        valid_vbri.extend_from_slice(&4170u32.to_be_bytes()); // bytes
        valid_vbri.extend_from_slice(&10u32.to_be_bytes()); // frames
        valid_vbri.extend_from_slice(&4u16.to_be_bytes()); // toc_entries
        valid_vbri.extend_from_slice(&1u16.to_be_bytes()); // toc_scale
        valid_vbri.extend_from_slice(&2u16.to_be_bytes()); // entry_bytes
        valid_vbri.extend_from_slice(&2u16.to_be_bytes()); // frames_per_entry
        valid_vbri.extend_from_slice(&[0u8; 8]); // toc
        valid_vbri.resize(417, 0);
        assert_eq!(
            prepare_segment(Format::PackedMp3, with_audio(valid_vbri.clone()))
                .unwrap()
                .len(),
            417
        );

        let mut bad_vbri_ver = valid_vbri.clone();
        bad_vbri_ver[VBRI_OFFSET + 4..VBRI_OFFSET + 6].copy_from_slice(&2u16.to_be_bytes());
        assert_eq!(
            prepare_segment(Format::PackedMp3, with_audio(bad_vbri_ver))
                .unwrap()
                .len(),
            834
        );

        let mut overflowing_vbri = valid_vbri;
        overflowing_vbri[VBRI_OFFSET + 18..VBRI_OFFSET + 20].copy_from_slice(&200u16.to_be_bytes());
        assert_eq!(
            prepare_segment(Format::PackedMp3, with_audio(overflowing_vbri))
                .unwrap()
                .len(),
            834
        );

        // A marker at byte 36 that falls inside the second frame (MPEG-2 8 kbps @ 24 kHz = 24B)
        // must never drop the first frame.
        let mut tiny = vec![0xff, 0xf3, 0x14, 0x00];
        tiny.resize(24, 0);
        tiny.extend_from_slice(&[0xff, 0xf3, 0x14, 0x00]);
        tiny.resize(36, 0);
        tiny.extend_from_slice(b"VBRI");
        tiny.resize(48, 0);
        assert_eq!(
            prepare_segment(Format::PackedMp3, Bytes::from(tiny))
                .unwrap()
                .len(),
            48
        );
    }

    #[test]
    fn packed_mp3_checks_frame_duration_against_extinf() {
        let mp3_frames = |count: usize| {
            let mut frame = vec![0xff, 0xfb, 0x90, 0x00];
            frame.resize(417, 0);
            let mut out = Vec::with_capacity(count * 417);
            for _ in 0..count {
                out.extend_from_slice(&frame);
            }
            Bytes::from(out)
        };

        // Matching duration (~3.997s for 4.0s) and codec-padding shortfall (~3.866s) pass.
        assert!(prepare_packed_mp3(mp3_frames(153), Duration::from_secs(4)).is_ok());
        assert!(prepare_packed_mp3(mp3_frames(148), Duration::from_secs(4)).is_ok());

        // Substantial whole-frame truncations (1.04s or 3.50s of 4.0s, 0.26s of 0.52s) retry.
        assert!(matches!(
            prepare_packed_mp3(mp3_frames(40), Duration::from_secs(4)),
            Err(SegmentError::Incomplete(_))
        ));
        assert!(matches!(
            prepare_packed_mp3(mp3_frames(134), Duration::from_secs(4)),
            Err(SegmentError::Incomplete(_))
        ));
        assert!(matches!(
            prepare_packed_mp3(mp3_frames(10), Duration::from_millis(522)),
            Err(SegmentError::Incomplete(_))
        ));

        // Real short tails (1-3 frames for a short final EXTINF) remain valid.
        assert!(prepare_packed_mp3(mp3_frames(1), Duration::from_millis(100)).is_ok());
        assert!(prepare_packed_mp3(mp3_frames(3), Duration::from_millis(150)).is_ok());
    }

    #[test]
    fn preserves_valid_packed_mp3_resembling_m2ts_and_refuses_real_ts() {
        for (rate, size) in [(0x90, 417), (0x50, 208)] {
            let mut frame = vec![0xff, 0xfb, rate, 0x00];
            frame.resize(size, 0);
            for byte in frame[4..].iter_mut().step_by(M2TS_PACKET_LEN) {
                *byte = 0x47;
            }
            assert_eq!(
                prepare_packed_mp3(Bytes::from(frame), Duration::ZERO)
                    .unwrap()
                    .len(),
                size
            );
        }
        for (offset, size) in [(0, TS_PACKET_LEN), (4, M2TS_PACKET_LEN)] {
            let mut ts = vec![0; size * 3];
            for byte in ts[offset..].iter_mut().step_by(size) {
                *byte = 0x47;
            }
            assert!(matches!(
                validate_fmp4_init(&ts),
                Err(SegmentError::Permanent(_))
            ));
            assert!(matches!(
                prepare_packed_mp3(Bytes::from(ts), Duration::ZERO),
                Err(SegmentError::Permanent(_))
            ));
        }
    }

    #[test]
    fn distinguishes_incomplete_bodies_from_permanent_format_refusals() {
        let ftyp = mp4_box(b"ftyp", b"iso5\x00\x00\x00\x01iso5");
        let moov = mp4_box(b"moov", &mp4_box(b"mvhd", &[0u8; 20]));
        let mut init = ftyp.clone();
        init.extend_from_slice(&moov);

        for cut in [0, 4, 12, ftyp.len(), ftyp.len() + 4, init.len() - 4] {
            assert!(
                matches!(
                    validate_fmp4_init(&init[..cut]),
                    Err(SegmentError::Incomplete(_))
                ),
                "expected incomplete init classification at cut {cut}"
            );
        }

        let styp = mp4_box(b"styp", b"msdh\x00\x00\x00\x00msdh");
        let mut traf = tfhd_box(TFHD_DEFAULT_SAMPLE_SIZE_PRESENT, None, Some(16));
        traf.extend_from_slice(&trun_box(0, 4, None, &[]));
        let moof = mp4_box(b"moof", &mp4_box(b"traf", &traf));
        let mdat = mp4_box(b"mdat", &[0x55; 64]);
        let mut media = styp.clone();
        media.extend_from_slice(&moof);
        media.extend_from_slice(&mdat);

        for cut in [
            0,
            4,
            12,
            styp.len(),
            styp.len() + 4,
            styp.len() + moof.len() + 12,
        ] {
            assert!(
                matches!(
                    validate_fmp4_segment(&media[..cut]),
                    Err(SegmentError::Incomplete(_))
                ),
                "expected incomplete fmp4 segment classification at cut {cut}"
            );
        }

        // Permanent format errors stay terminal.
        assert!(matches!(
            validate_fmp4_init(b"<html>not an mp4</html>"),
            Err(SegmentError::Permanent(_))
        ));
        assert!(matches!(
            validate_fmp4_init(b"changed map"),
            Err(SegmentError::Permanent(_))
        ));
        assert!(matches!(
            validate_fmp4_segment(&init),
            Err(SegmentError::Permanent(_))
        ));
        assert!(matches!(
            validate_fmp4_init(&media),
            Err(SegmentError::Permanent(_))
        ));

        // Packed MP3 empty/truncated payloads classify as incomplete.
        let mut frame = vec![0xff, 0xfb, 0x90, 0x00];
        frame.resize(417, 0);
        let mut id3_mp3 = b"ID3\x04\x00\x00\x00\x00\x00\x0a".to_vec();
        id3_mp3.extend_from_slice(&[0u8; 10]);
        id3_mp3.extend_from_slice(&frame);
        id3_mp3.extend_from_slice(&frame);

        for cut in [0, 2, 5, 15, 20, 22, 100, 20 + 417 + 2, 20 + 417 + 100] {
            assert!(
                matches!(
                    prepare_segment(Format::PackedMp3, Bytes::copy_from_slice(&id3_mp3[..cut])),
                    Err(SegmentError::Incomplete(_))
                ),
                "expected incomplete packed mp3 classification at cut {cut}"
            );
        }

        assert!(matches!(
            prepare_segment(Format::PackedMp3, Bytes::from_static(b"<html>error</html>")),
            Err(SegmentError::Permanent(_))
        ));
        assert!(matches!(
            prepare_segment(Format::PackedMp3, Bytes::from(media)),
            Err(SegmentError::Permanent(_))
        ));
    }

    #[test]
    fn checks_declared_fmp4_sample_ranges_including_size_zero_mdat() {
        let styp = mp4_box(b"styp", b"msdh\x00\x00\x00\x00msdh");
        let mfhd = mp4_box(b"mfhd", &[0u8; 8]);
        let build_moof = |data_offset: i32| {
            let mut traf_body = tfhd_box(TFHD_DEFAULT_BASE_IS_MOOF, None, None);
            traf_body.extend_from_slice(&trun_box(
                TRUN_DATA_OFFSET_PRESENT | TRUN_SAMPLE_DURATION_PRESENT | TRUN_SAMPLE_SIZE_PRESENT,
                3,
                Some(data_offset),
                &[12, 20, 8],
            ));
            let mut moof_body = mfhd.clone();
            moof_body.extend_from_slice(&mp4_box(b"traf", &traf_body));
            mp4_box(b"moof", &moof_body)
        };
        let moof_len = build_moof(0).len();
        let moof = build_moof((moof_len + 8) as i32);

        let segment_with = |moof: &[u8], mdat: &[u8]| {
            let mut out = styp.clone();
            out.extend_from_slice(moof);
            out.extend_from_slice(mdat);
            out
        };

        // Complete regular `mdat` and complete size-0 (to EOF) `mdat` pass.
        assert!(
            validate_fmp4_segment(&segment_with(&moof, &mp4_box(b"mdat", &[0xaa; 40]))).is_ok()
        );
        assert!(
            validate_fmp4_segment(&segment_with(&moof, &mp4_box_eof(b"mdat", &[0xaa; 40]))).is_ok()
        );

        // Truncated size-0 `mdat` or undersized explicit `mdat` classifies as Incomplete for retry.
        for short in [
            mp4_box_eof(b"mdat", &[]),
            mp4_box_eof(b"mdat", &[0xaa; 39]),
            mp4_box(b"mdat", &[0xaa; 39]),
        ] {
            assert!(matches!(
                validate_fmp4_segment(&segment_with(&moof, &short)),
                Err(SegmentError::Incomplete(_))
            ));
        }

        // `data_offset` skipping 16 leading bytes inside `mdat` requires 16 + 40 = 56 bytes.
        let shifted_moof = build_moof((moof_len + 8 + 16) as i32);
        assert!(matches!(
            validate_fmp4_segment(&segment_with(
                &shifted_moof,
                &mp4_box_eof(b"mdat", &[0xaa; 55])
            )),
            Err(SegmentError::Incomplete(_))
        ));
        assert!(
            validate_fmp4_segment(&segment_with(
                &shifted_moof,
                &mp4_box_eof(b"mdat", &[0xaa; 56])
            ))
            .is_ok()
        );

        // 64-bit extended `mdat` header (16 bytes) accounts for `mdat`'s payload start.
        let ext_moof = build_moof((moof_len + 16) as i32);
        assert!(
            validate_fmp4_segment(&segment_with(&ext_moof, &mp4_box_ext(b"mdat", &[0xaa; 40])))
                .is_ok()
        );
        assert!(matches!(
            validate_fmp4_segment(&segment_with(&ext_moof, &mp4_box_ext(b"mdat", &[0xaa; 39]))),
            Err(SegmentError::Incomplete(_))
        ));
        assert!(matches!(
            validate_fmp4_segment(&segment_with(&moof, &mp4_box_ext(b"mdat", &[0xaa; 40]))),
            Err(SegmentError::Permanent(_))
        ));
    }

    #[test]
    fn handles_tfhd_defaults_base_offsets_and_continuation_runs() {
        // `tfhd.default_sample_size` applies when `trun` omits per-sample sizes (`entry_len == 0`).
        let build_default_size_moof = |data_offset: i32| {
            let mut traf_body = tfhd_box(
                TFHD_DEFAULT_BASE_IS_MOOF | TFHD_DEFAULT_SAMPLE_SIZE_PRESENT,
                None,
                Some(16),
            );
            traf_body.extend_from_slice(&trun_box(
                TRUN_DATA_OFFSET_PRESENT,
                5,
                Some(data_offset),
                &[],
            ));
            mp4_box(b"moof", &mp4_box(b"traf", &traf_body))
        };
        let default_moof_len = build_default_size_moof(0).len();
        let default_moof = build_default_size_moof((default_moof_len + 8) as i32);
        let mut short = default_moof.clone();
        short.extend_from_slice(&mp4_box_eof(b"mdat", &[0u8; 79]));
        assert!(matches!(
            validate_fmp4_segment(&short),
            Err(SegmentError::Incomplete(_))
        ));
        let mut full = default_moof;
        full.extend_from_slice(&mp4_box_eof(b"mdat", &[0u8; 80]));
        assert!(validate_fmp4_segment(&full).is_ok());

        // Explicit `tfhd.base_data_offset`, both without `trun.data_offset` and with signed delta.
        let build_base_moof = |base: u64, delta: Option<i32>| {
            let mut traf_body = tfhd_box(
                TFHD_BASE_DATA_OFFSET_PRESENT | TFHD_DEFAULT_SAMPLE_SIZE_PRESENT,
                Some(base),
                Some(10),
            );
            let trun_flags = match delta.is_some() {
                true => TRUN_DATA_OFFSET_PRESENT,
                false => 0,
            };
            traf_body.extend_from_slice(&trun_box(trun_flags, 4, delta, &[]));
            mp4_box(b"moof", &mp4_box(b"traf", &traf_body))
        };
        let base_moof_len = build_base_moof(0, None).len();
        let base_moof = build_base_moof((base_moof_len + 8) as u64, None);
        let mut base_short = base_moof.clone();
        base_short.extend_from_slice(&mp4_box_eof(b"mdat", &[0u8; 39]));
        assert!(matches!(
            validate_fmp4_segment(&base_short),
            Err(SegmentError::Incomplete(_))
        ));
        let mut base_full = base_moof;
        base_full.extend_from_slice(&mp4_box_eof(b"mdat", &[0u8; 40]));
        assert!(validate_fmp4_segment(&base_full).is_ok());

        let signed_moof_len = build_base_moof(0, Some(0)).len();
        let signed_moof = build_base_moof((signed_moof_len + 8 + 20) as u64, Some(-20));
        let mut signed_short = signed_moof.clone();
        signed_short.extend_from_slice(&mp4_box_eof(b"mdat", &[0u8; 39]));
        assert!(matches!(
            validate_fmp4_segment(&signed_short),
            Err(SegmentError::Incomplete(_))
        ));
        let mut signed_full = signed_moof;
        signed_full.extend_from_slice(&mp4_box_eof(b"mdat", &[0u8; 40]));
        assert!(validate_fmp4_segment(&signed_full).is_ok());

        // Multi-`trun` and multi-`traf` continuation without repeated offsets (20 + 30 + 30 = 80B).
        let build_multi_moof = |data_offset: i32| {
            let mut traf1 = tfhd_box(TFHD_DEFAULT_SAMPLE_SIZE_PRESENT, None, Some(10));
            traf1.extend_from_slice(&trun_box(
                TRUN_DATA_OFFSET_PRESENT,
                2,
                Some(data_offset),
                &[],
            ));
            traf1.extend_from_slice(&trun_box(0, 3, None, &[]));
            let mut traf2 = tfhd_box(TFHD_DEFAULT_SAMPLE_SIZE_PRESENT, None, Some(15));
            traf2.extend_from_slice(&trun_box(0, 2, None, &[]));
            let mut moof_body = mp4_box(b"traf", &traf1);
            moof_body.extend_from_slice(&mp4_box(b"traf", &traf2));
            mp4_box(b"moof", &moof_body)
        };
        let multi_len = build_multi_moof(0).len();
        let multi_moof = build_multi_moof((multi_len + 8) as i32);
        let mut multi_short = multi_moof.clone();
        multi_short.extend_from_slice(&mp4_box_eof(b"mdat", &[0u8; 79]));
        assert!(matches!(
            validate_fmp4_segment(&multi_short),
            Err(SegmentError::Incomplete(_))
        ));
        let mut multi_full = multi_moof;
        multi_full.extend_from_slice(&mp4_box_eof(b"mdat", &[0u8; 80]));
        assert!(validate_fmp4_segment(&multi_full).is_ok());

        // Un-offset runs (neither `base_data_offset` nor `data_offset`) check `mdat` payload length.
        let mut unoffset_traf = tfhd_box(TFHD_DEFAULT_SAMPLE_SIZE_PRESENT, None, Some(12));
        unoffset_traf.extend_from_slice(&trun_box(0, 4, None, &[]));
        let unoffset_moof = mp4_box(b"moof", &mp4_box(b"traf", &unoffset_traf));
        let mut unoffset_short = unoffset_moof.clone();
        unoffset_short.extend_from_slice(&mp4_box_eof(b"mdat", &[0u8; 47]));
        assert!(matches!(
            validate_fmp4_segment(&unoffset_short),
            Err(SegmentError::Incomplete(_))
        ));
        let mut unoffset_full = unoffset_moof;
        unoffset_full.extend_from_slice(&mp4_box_eof(b"mdat", &[0u8; 48]));
        assert!(validate_fmp4_segment(&unoffset_full).is_ok());
    }

    #[test]
    fn init_defaults_cover_runs_without_fragment_sizes() {
        let trex = [0u32, 1, 1, 1024, 12, 0]
            .into_iter()
            .flat_map(u32::to_be_bytes)
            .collect::<Vec<_>>();
        let init = mp4_box(b"moov", &mp4_box(b"mvex", &mp4_box(b"trex", &trex)));
        let sizes = sample_sizes(&init).unwrap();
        let mut traf = tfhd_box(TFHD_DEFAULT_BASE_IS_MOOF, None, None);
        traf.extend(trun_box(0, 4, None, &[]));
        let mut fragment = mp4_box(b"moof", &mp4_box(b"traf", &traf));
        fragment.extend(mp4_box_eof(b"mdat", &[0; 47]));
        assert!(matches!(
            validate_mp4(&fragment, b"moof", &sizes),
            Err(SegmentError::Incomplete(_))
        ));
        fragment.push(0);
        assert!(validate_mp4(&fragment, b"moof", &sizes).is_ok());
        assert!(matches!(
            validate_fmp4_segment(&fragment),
            Err(SegmentError::Permanent(_))
        ));
    }

    #[test]
    fn rejects_malformed_tfhd_trun_untrusted_counts_and_encrypted_fragments() {
        // Untrusted `sample_count = u32::MAX` with per-sample sizes fails table check immediately.
        let mut huge_table_traf = tfhd_box(TFHD_DEFAULT_BASE_IS_MOOF, None, None);
        huge_table_traf.extend_from_slice(&trun_box(TRUN_SAMPLE_SIZE_PRESENT, u32::MAX, None, &[]));
        let mut huge_table = mp4_box(b"moof", &mp4_box(b"traf", &huge_table_traf));
        huge_table.extend_from_slice(&mp4_box(b"mdat", &[0u8; 16]));
        assert!(matches!(
            validate_fmp4_segment(&huge_table),
            Err(SegmentError::Permanent(_))
        ));

        // Untrusted `sample_count = u32::MAX` with `entry_len == 0` uses O(1) checked arithmetic.
        let mut huge_default_traf = tfhd_box(
            TFHD_BASE_DATA_OFFSET_PRESENT | TFHD_DEFAULT_SAMPLE_SIZE_PRESENT,
            Some(u64::MAX),
            Some(u32::MAX),
        );
        huge_default_traf.extend_from_slice(&trun_box(0, u32::MAX, None, &[]));
        let mut huge_overflow = mp4_box(b"moof", &mp4_box(b"traf", &huge_default_traf));
        huge_overflow.extend_from_slice(&mp4_box(b"mdat", &[0u8; 16]));
        assert!(matches!(
            validate_fmp4_segment(&huge_overflow),
            Err(SegmentError::Permanent(_))
        ));

        // Truncated `tfhd` and `trun` headers inside a complete `moof` are permanent errors.
        let bad_tfhd = mp4_box(b"tfhd", &[0, 0, 0, 1, 0, 0, 0, 1]);
        let mut bad_tfhd_seg = mp4_box(b"moof", &mp4_box(b"traf", &bad_tfhd));
        bad_tfhd_seg.extend_from_slice(&mp4_box(b"mdat", &[0u8; 16]));
        assert!(matches!(
            validate_fmp4_segment(&bad_tfhd_seg),
            Err(SegmentError::Permanent(_))
        ));

        let mut bad_trun_traf = tfhd_box(TFHD_DEFAULT_BASE_IS_MOOF, None, None);
        bad_trun_traf.extend_from_slice(&mp4_box(b"trun", &[0, 0, 0, 1, 0, 0, 0, 1]));
        let mut bad_trun_seg = mp4_box(b"moof", &mp4_box(b"traf", &bad_trun_traf));
        bad_trun_seg.extend_from_slice(&mp4_box(b"mdat", &[0u8; 16]));
        assert!(matches!(
            validate_fmp4_segment(&bad_trun_seg),
            Err(SegmentError::Permanent(_))
        ));

        // Negative `data_offset` underflow or offset pointing before `mdat` payload is permanent.
        for bad_offset in [-4, 4] {
            let mut traf = tfhd_box(
                TFHD_DEFAULT_BASE_IS_MOOF | TFHD_DEFAULT_SAMPLE_SIZE_PRESENT,
                None,
                Some(8),
            );
            traf.extend_from_slice(&trun_box(
                TRUN_DATA_OFFSET_PRESENT,
                1,
                Some(bad_offset),
                &[],
            ));
            let mut seg = mp4_box(b"moof", &mp4_box(b"traf", &traf));
            seg.extend_from_slice(&mp4_box(b"mdat", &[0u8; 16]));
            assert!(matches!(
                validate_fmp4_segment(&seg),
                Err(SegmentError::Permanent(_))
            ));
        }

        // Encrypted fragment (`senc` inside `traf`) stays permanently refused even with short `mdat`.
        let mut enc_traf = tfhd_box(
            TFHD_DEFAULT_BASE_IS_MOOF | TFHD_DEFAULT_SAMPLE_SIZE_PRESENT,
            None,
            Some(16),
        );
        enc_traf.extend_from_slice(&mp4_box(b"senc", &[0u8; 16]));
        enc_traf.extend_from_slice(&trun_box(TRUN_DATA_OFFSET_PRESENT, 2, Some(200), &[]));
        let mut enc_seg = mp4_box(b"moof", &mp4_box(b"traf", &enc_traf));
        enc_seg.extend_from_slice(&mp4_box_eof(b"mdat", &[0u8; 4]));
        assert!(matches!(
            validate_fmp4_segment(&enc_seg),
            Err(SegmentError::Permanent(_))
        ));
    }
}
