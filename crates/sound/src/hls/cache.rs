//! Bounded in-memory LRU cache for prepared HLS media segments.

use std::collections::{HashMap, VecDeque};

use bytes::Bytes;

/// Default maximum number of media segments retained in memory per stream.
pub(crate) const CACHE_MAX_SEGMENTS: usize = 16;
/// Default maximum total media segment bytes retained in memory per stream.
pub(crate) const CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// In-memory LRU segment cache bounded by both segment count and byte footprint.
pub(crate) struct SegmentCache {
    max_segments: usize,
    max_bytes: usize,
    total_bytes: usize,
    order: VecDeque<usize>,
    entries: HashMap<usize, Bytes>,
}

impl SegmentCache {
    /// Creates a cache bounded to at most `max_segments` entries and `max_bytes` total bytes.
    pub(crate) fn with_limits(max_segments: usize, max_bytes: usize) -> Self {
        Self {
            max_segments,
            max_bytes,
            total_bytes: 0,
            order: VecDeque::with_capacity(max_segments.min(64)),
            entries: HashMap::with_capacity(max_segments.min(64)),
        }
    }

    /// Returns cached segment `index` and marks it most recently used.
    pub(crate) fn get(&mut self, index: usize) -> Option<Bytes> {
        let bytes = self.entries.get(&index).cloned()?;
        self.touch(index);
        Some(bytes)
    }

    /// Inserts segment `index`, evicting least-recently-used entries to stay within both caps.
    ///
    /// A single segment larger than `max_bytes` (or when `max_segments == 0`) is not stored so
    /// the cache never exceeds its memory ceiling.
    pub(crate) fn insert(&mut self, index: usize, bytes: Bytes) {
        if self.max_segments == 0 || bytes.len() > self.max_bytes {
            return;
        }
        if let Some(previous) = self.entries.insert(index, bytes) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.len());
            self.order.retain(|&existing| existing != index);
        }
        if let Some(inserted) = self.entries.get(&index) {
            self.total_bytes += inserted.len();
        }
        self.order.push_back(index);
        self.evict();
    }

    /// Number of segments currently cached.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Total payload bytes currently held in the cache.
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.total_bytes
    }

    fn touch(&mut self, index: usize) {
        self.order.retain(|&existing| existing != index);
        self.order.push_back(index);
    }

    fn evict(&mut self) {
        while self.entries.len() > self.max_segments || self.total_bytes > self.max_bytes {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.len());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_segment_count_and_lru_order() {
        let mut cache = SegmentCache::with_limits(3, 1024);
        cache.insert(0, Bytes::from_static(b"aaaa"));
        cache.insert(1, Bytes::from_static(b"bbbb"));
        cache.insert(2, Bytes::from_static(b"cccc"));
        assert_eq!(cache.get(0), Some(Bytes::from_static(b"aaaa")));

        cache.insert(3, Bytes::from_static(b"dddd"));
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.bytes(), 12);
        assert!(cache.get(1).is_none(), "least recently used evicted");
        assert!(cache.get(0).is_some());
        assert!(cache.get(2).is_some());
        assert!(cache.get(3).is_some());
    }

    #[test]
    fn enforces_byte_cap_and_skips_oversized_entries() {
        let mut cache = SegmentCache::with_limits(10, 10);
        cache.insert(0, Bytes::from(vec![1u8; 4]));
        cache.insert(1, Bytes::from(vec![2u8; 4]));
        cache.insert(2, Bytes::from(vec![3u8; 4]));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.bytes(), 8);
        assert!(cache.get(0).is_none());

        cache.insert(3, Bytes::from(vec![4u8; 11]));
        assert!(cache.get(3).is_none(), "oversized segment is not retained");
        assert_eq!(cache.bytes(), 8);
    }
}
