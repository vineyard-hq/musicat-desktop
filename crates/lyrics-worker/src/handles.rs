//! Opaque handles that let a guest ask again for one exact lookup without sending its metadata.
//! The table lives only in this process: a restart, or eviction of an old handle, makes the
//! handle unknown, and the client recovers by posting the lookup again.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, PoisonError};

use crate::store::Key;

/// Bound the resolver independently of the lifetime of any one publication.
const CAPACITY: usize = 4096;

/// The raw bytes of a handle, written as 32 lowercase hexadecimal digits on the wire.
type Raw = u128;

/// What a handle names: the cache key of the exact lookup and the fingerprint of its bounded
/// request. No title, artist, album or video id is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub key: Key,
    pub recording: [u8; 32],
}

/// The bounded handle table. A key keeps its handle while it stays in the table, so every guest
/// asking for the same lookup shares one handle.
pub struct Handles {
    capacity: usize,
    table: Mutex<Table>,
}

#[derive(Default)]
struct Table {
    targets: HashMap<Raw, (Target, u64)>,
    issued: HashMap<Key, Raw>,
    /// Handles from least to most recently issued or reused, each with the use it records.
    /// A stale pair whose use no longer matches is skipped when it reaches the front.
    order: VecDeque<(Raw, u64)>,
    uses: u64,
}

impl Default for Handles {
    fn default() -> Self {
        Self::with_capacity(CAPACITY)
    }
}

impl Handles {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            table: Mutex::default(),
        }
    }

    /// The handle of the lookup `target` names, issuing a fresh random one when it has none.
    /// `None` only when the system cannot supply randomness, in which case no handle is sent.
    pub fn issue(&self, target: Target) -> Option<String> {
        let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        let raw = match table.issued.get(&target.key).copied() {
            Some(raw) if table.targets.get(&raw).map(|(kept, _)| *kept) == Some(target) => raw,
            _ => {
                let raw = loop {
                    let raw = random()?;
                    if !table.targets.contains_key(&raw) {
                        break raw;
                    }
                };
                if let Some(old) = table.issued.insert(target.key, raw) {
                    table.targets.remove(&old);
                }
                raw
            }
        };
        table.touch(raw, target, self.capacity);
        Some(format!("{raw:032x}"))
    }

    /// What `handle` names, or `None` for a malformed, forgotten or never issued handle.
    pub fn resolve(&self, handle: &str) -> Option<Target> {
        if !music::lyrics_wire::valid_handle(handle) {
            return None;
        }
        let raw = u128::from_str_radix(handle, 16).ok()?;
        let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        let (target, _) = *table.targets.get(&raw)?;
        table.touch(raw, target, self.capacity);
        Some(target)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.table.lock().unwrap().targets.len()
    }
}

impl Table {
    /// Both discovery and revalidation count as use. Evict the oldest handles past
    /// `capacity` and periodically discard obsolete queue entries left by reuse.
    fn touch(&mut self, raw: Raw, target: Target, capacity: usize) {
        self.uses += 1;
        self.targets.insert(raw, (target, self.uses));
        self.order.push_back((raw, self.uses));
        while self.targets.len() > capacity
            && let Some((raw, used)) = self.order.pop_front()
        {
            if self
                .targets
                .get(&raw)
                .is_some_and(|(_, last)| *last == used)
            {
                let (target, _) = self.targets.remove(&raw).expect("checked above");
                self.issued.remove(&target.key);
            }
        }
        if self.order.len() > capacity * 2 {
            let targets = &self.targets;
            self.order
                .retain(|(raw, used)| targets.get(raw).is_some_and(|(_, last)| last == used));
        }
    }
}

/// Sixteen bytes from the operating system's secure generator, through the TLS provider the
/// worker already links.
fn random() -> Option<Raw> {
    let mut raw = [0; 16];
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut raw)
        .ok()?;
    Some(u128::from_be_bytes(raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(index: u8) -> Target {
        Target {
            key: [index; 32],
            recording: [index.wrapping_add(100); 32],
        }
    }

    #[test]
    fn a_handle_is_random_lowercase_hex_and_reused_for_its_lookup() {
        let handles = Handles::default();
        let first = handles.issue(target(1)).unwrap();
        assert_eq!(first.len(), 32);
        assert!(
            first
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        assert!(music::lyrics_wire::valid_handle(&first));
        assert_eq!(handles.issue(target(1)).unwrap(), first);
        let other = handles.issue(target(2)).unwrap();
        assert_ne!(other, first);
        assert_eq!(handles.resolve(&first), Some(target(1)));
        assert_eq!(handles.resolve(&other), Some(target(2)));
        // A new process remembers nothing, so an old handle is simply unknown there.
        assert_eq!(Handles::default().resolve(&first), None);
    }

    #[test]
    fn the_least_recently_used_handle_is_forgotten_first() {
        let handles = Handles::with_capacity(2);
        let one = handles.issue(target(1)).unwrap();
        let two = handles.issue(target(2)).unwrap();
        // A conditional GET keeps the first hot without issuing another POST.
        assert_eq!(handles.resolve(&one), Some(target(1)));
        let three = handles.issue(target(3)).unwrap();
        assert_eq!(handles.len(), 2);
        assert_eq!(handles.resolve(&two), None);
        assert_eq!(handles.resolve(&one), Some(target(1)));
        assert_eq!(handles.resolve(&three), Some(target(3)));
        // A forgotten lookup gets a new handle, never its old one back.
        let again = handles.issue(target(2)).unwrap();
        assert_ne!(again, two);
        assert_eq!(handles.resolve(&two), None);
    }

    #[test]
    fn reuse_never_grows_the_table_or_its_queue_without_bound() {
        let handles = Handles::with_capacity(4);
        for round in 0..1000u32 {
            handles.issue(target((round % 3) as u8)).unwrap();
            let table = handles.table.lock().unwrap();
            assert!(table.targets.len() <= 4);
            assert_eq!(table.issued.len(), table.targets.len());
            assert!(table.order.len() <= 8 + 1);
        }
    }
}
