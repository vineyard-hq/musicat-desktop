//! The held lyrics revision inside the v7 cache row, stored as zlib-compressed JSON in base64 so a
//! full lookup costs a fraction of its raw size. The revision is only a validator, so anything
//! too large, damaged or of the wrong shape reads back as `None` rather than failing the row.

use std::io::{self, Read as _};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use music::lyrics_wire::{RESPONSE_LIMIT, Revision};
use serde::{Deserialize, Deserializer, Serializer};

/// The most compressed bytes kept for one revision, before base64.
const PACKED_LIMIT: usize = 512 * 1024;
/// The most base64 text read back for one revision.
const ENCODED_LIMIT: usize = PACKED_LIMIT.div_ceil(3) * 4;
/// The most JSON a stored revision expands to: a full body with every byte escaped twice over,
/// plus the recording, handle and tag around it.
const EXPANDED_LIMIT: usize = 2 * RESPONSE_LIMIT + 4 * 1024;

/// Writes `revision` packed, or `null` when it is too large to keep.
pub(super) fn serialize<S: Serializer>(
    revision: &Option<Revision>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match revision.as_ref().and_then(pack) {
        Some(text) => serializer.serialize_str(&text),
        None => serializer.serialize_none(),
    }
}

/// Reads a packed revision. Anything but a sound packed string within the limits is `None`, so
/// a bad validator never costs the hits stored beside it. Callers still check
/// [`Revision::valid`].
pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Revision>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value.as_str().and_then(unpack))
}

/// A writer that refuses to grow past the cache limit, so packing stops early once too large.
struct Bounded {
    bytes: Vec<u8>,
}

impl io::Write for Bounded {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.bytes.len() + buf.len() > PACKED_LIMIT {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn pack(revision: &Revision) -> Option<String> {
    let sink = Bounded { bytes: Vec::new() };
    let mut encoder = ZlibEncoder::new(sink, Compression::fast());
    serde_json::to_writer(&mut encoder, revision).ok()?;
    let packed = encoder.finish().ok()?.bytes;
    Some(STANDARD.encode(packed))
}

fn unpack(text: &str) -> Option<Revision> {
    if text.len() > ENCODED_LIMIT {
        return None;
    }
    let packed = STANDARD.decode(text).ok()?;
    if packed.len() > PACKED_LIMIT {
        return None;
    }
    let mut json = Vec::new();
    ZlibDecoder::new(packed.as_slice())
        .take(EXPANDED_LIMIT as u64 + 1)
        .read_to_end(&mut json)
        .ok()?;
    if json.len() > EXPANDED_LIMIT {
        return None;
    }
    serde_json::from_slice(&json).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn an_oversized_expansion_is_refused() {
        let revision = super::super::tests::revision(&music::LyricsHit::default());
        let mut json = serde_json::to_vec(&revision).unwrap();
        for size in [EXPANDED_LIMIT, EXPANDED_LIMIT + 1] {
            // Trailing JSON whitespace changes only the expanded size.
            json.resize(size, b' ');
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
            encoder.write_all(&json).unwrap();
            let packed = STANDARD.encode(encoder.finish().unwrap());
            assert!(packed.len() <= ENCODED_LIMIT);
            assert_eq!(
                unpack(&packed).as_ref(),
                (size == EXPANDED_LIMIT).then_some(&revision)
            );
        }
    }
}
