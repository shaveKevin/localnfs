//! Directory membership for the exclusive volume worker. A complete scan
//! publishes a directory token. Failed scans and evicted directories leave
//! unreachable hints until the next rotation, never a partial index.
//!
//! The two newest batches keep spelling hints for case/NFC aliases. Older
//! hashes go into a fixed-size Bloom filter. A hit there can only cause a
//! scan. Neither a hash nor a spelling is ever used as an inode number.
use std::{
    collections::HashMap,
    hash::{BuildHasher, RandomState},
};

const MAX_DIRS: usize = 1024;
// Per batch, bound both the hash table and the actual variable-length data.
const MAX_ENTRIES: usize = 786_432;
const MAX_BYTES: usize = 24 << 20;

// Allocated only on first spill. 64 MiB gives ~54 bits/name for 10M
// distinct spilled names. Saturation costs extra scans, never lost names.
const FILTER_WORDS: usize = 1 << 23;

#[derive(Default)]
struct Spill(Vec<u64>);

impl Spill {
    fn bits(hash: u64) -> impl Iterator<Item = (usize, u64)> {
        let step = (hash >> 32) | 1;
        (0..16).map(move |i| {
            let bit = hash.wrapping_add(i * step) as usize;
            ((bit >> 6) & (FILTER_WORDS - 1), 1 << (bit & 63))
        })
    }

    fn insert(&mut self, hash: u64) {
        if self.0.is_empty() {
            self.0.resize(FILTER_WORDS, 0);
        }
        for (word, mask) in Self::bits(hash) {
            self.0[word] |= mask;
        }
    }

    fn contains(&self, hash: u64) -> bool {
        !self.0.is_empty() && Self::bits(hash).all(|(word, mask)| self.0[word] & mask != 0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key {
    token: u64,
    hash: u64,
}

#[derive(Default)]
pub enum Hint {
    // Also suppresses stale Bloom hits after a deletion or a full scan.
    #[default]
    Absent,
    Unique(Box<str>),
    Dos(Box<str>),
    // A case-only rename briefly links both spellings. Keep both until
    // confirmed unlink so the next lookup needn't re-scan the directory.
    Pair(Box<[Box<str>; 2]>),
    // Includes larger collisions and uncertain mutation outcomes.
    Scan,
}

impl Hint {
    fn bytes(&self) -> usize {
        match self {
            Self::Unique(name) | Self::Dos(name) => name.len(),
            Self::Pair(pair) => size_of_val(&**pair) + pair[0].len() + pair[1].len(),
            _ => 0,
        }
    }

    pub fn observe(&mut self, name: &str, dos: bool) {
        *self = match std::mem::take(self) {
            Self::Absent if dos => Self::Dos(name.into()),
            Self::Absent => Self::Unique(name.into()),
            Self::Unique(first) if !dos && &*first != name => {
                Self::Pair(Box::new([first, name.into()]))
            }
            _ => Self::Scan,
        };
    }
}

#[derive(Default)]
struct Batch {
    keys: HashMap<Key, Hint>,
    bytes: usize,
}

impl Batch {
    fn remove(&mut self, key: Key) -> Option<Hint> {
        let hint = self.keys.remove(&key)?;
        self.bytes -= hint.bytes();
        Some(hint)
    }
}

struct Directory {
    token: u64,
    used: u64,
}

#[derive(Default)]
pub struct NameIndex {
    hash: RandomState,
    clock: u64,
    dirs: HashMap<u64, Directory>,
    recent: Batch,
    older: Batch,
    spill: Spill,
}

impl NameIndex {
    pub fn token(&mut self, parent: u64) -> Option<u64> {
        let dir = self.dirs.get_mut(&parent)?;
        self.clock += 1;
        dir.used = self.clock;
        Some(dir.token)
    }

    pub fn begin(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    pub fn publish(&mut self, parent: u64, token: u64) {
        if self.dirs.len() == MAX_DIRS {
            let oldest = *self.dirs.iter().min_by_key(|(_, d)| d.used).unwrap().0;
            self.dirs.remove(&oldest);
        }
        self.dirs.insert(
            parent,
            Directory {
                token,
                used: self.clock,
            },
        );
    }

    pub fn forget(&mut self, parent: u64) {
        self.dirs.remove(&parent);
    }

    pub fn key(&self, token: u64, name: &[u16]) -> Key {
        Key {
            token,
            hash: self.hash.hash_one((token, name)),
        }
    }

    pub fn get(&self, key: Key) -> &Hint {
        match self
            .recent
            .keys
            .get(&key)
            .or_else(|| self.older.keys.get(&key))
        {
            Some(hint) => hint,
            None if self.spill.contains(key.hash) => &Hint::Scan,
            None => &Hint::Absent,
        }
    }

    fn rotate(&mut self) {
        for (key, hint) in self.older.keys.drain() {
            if !matches!(hint, Hint::Absent) {
                self.spill.insert(key.hash);
            }
        }
        self.older.bytes = 0;
        std::mem::swap(&mut self.older, &mut self.recent);
    }

    // Replace the whole hash bucket only after a complete scan or a
    // verified change. There is at most one live record across both batches.
    pub fn put(&mut self, key: Key, hint: Hint) {
        self.recent.remove(key).or_else(|| self.older.remove(key));
        self.store(key, hint);
    }

    fn store(&mut self, key: Key, hint: Hint) {
        if matches!(hint, Hint::Absent) && !self.spill.contains(key.hash) {
            return;
        }
        if self.recent.keys.len() == MAX_ENTRIES || self.recent.bytes + hint.bytes() > MAX_BYTES {
            self.rotate();
        }
        self.recent.bytes += hint.bytes();
        self.recent.keys.insert(key, hint);
    }

    pub fn inserted(&mut self, key: Key, name: &str, dos: bool) {
        let mut hint = self
            .recent
            .remove(key)
            .or_else(|| self.older.remove(key))
            .unwrap_or_else(|| {
                if self.spill.contains(key.hash) {
                    Hint::Scan
                } else {
                    Hint::Absent
                }
            });
        hint.observe(name, dos);
        self.store(key, hint);
    }

    pub fn removed(&mut self, key: Key, name: &str) {
        // Remove only the exact spelling and preserve any colliding name.
        // A paired DOS name may have disappeared too. Its spelling is
        // checked on disk before use.
        let next = match self.get(key) {
            Hint::Unique(s) if &**s == name => Hint::Absent,
            Hint::Pair(pair) if &*pair[0] == name => Hint::Unique(pair[1].clone()),
            Hint::Pair(pair) if &*pair[1] == name => Hint::Unique(pair[0].clone()),
            _ => return,
        };
        self.put(key, next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_scans_and_lru_eviction_do_not_reuse_tokens() {
        let mut names = NameIndex::default();
        let failed = names.begin();
        names.inserted(names.key(failed, &[1]), "partial", false);
        assert_eq!(names.token(0), None);
        for parent in 0..MAX_DIRS as u64 {
            let token = names.begin();
            names.publish(parent, token);
        }
        let first = names.token(0).unwrap();
        assert_ne!(first, failed);
        let next = names.begin();
        names.publish(u64::MAX, next);
        assert_eq!(names.token(1), None);
        assert_eq!(names.token(0), Some(first));
        assert_eq!(names.dirs.len(), MAX_DIRS);
        names.forget(0);
        assert_eq!(names.token(0), None);
    }

    #[test]
    fn collisions_dos_and_unverified_changes_require_evidence() {
        let mut names = NameIndex::default();
        let key = names.key(1, &[42]);
        names.inserted(key, "a", false);
        // Force a hash collision, then delete just one spelling.
        names.inserted(key, "b", false);
        assert!(matches!(names.get(key), Hint::Pair(_)));
        names.removed(key, "a");
        assert!(matches!(names.get(key), Hint::Unique(name) if &**name == "b"));
        names.removed(key, "not-b");
        assert!(matches!(names.get(key), Hint::Unique(_)));
        names.inserted(key, "DOS~1", true);
        names.removed(key, "b");
        assert!(matches!(names.get(key), Hint::Scan));
        names.put(key, Hint::Absent);
        names.inserted(key, "DOS~2", true);
        assert!(matches!(names.get(key), Hint::Dos(_)));
        names.put(key, Hint::Scan);
        names.inserted(key, "c", false);
        names.removed(key, "c");
        assert!(matches!(names.get(key), Hint::Scan));
    }

    #[test]
    fn spilled_names_survive_rotation_and_scanned_misses_can_override_them() {
        let mut names = NameIndex::default();
        let key = names.key(1, &[1]);
        names.inserted(key, "before", false);
        names.rotate();
        names.rotate();
        assert!(matches!(names.get(key), Hint::Scan));
        // A complete scan shows this bucket is now empty. Reuse the name.
        names.put(key, Hint::Absent);
        assert!(matches!(names.get(key), Hint::Absent));
        names.inserted(key, "after", false);
        assert!(matches!(names.get(key), Hint::Unique(_)));
        names.rotate();
        names.removed(key, "after");
        assert!(matches!(names.get(key), Hint::Absent));
        names.rotate();
        names.rotate();
        // Losing a cached miss may cause a scan, never a false negative.
        assert!(matches!(names.get(key), Hint::Scan));
    }

    #[test]
    #[ignore = "exercise multiple index rotations on four million synthetic keys"]
    fn millions_of_memberships() {
        let mut names = NameIndex::default();
        let mut scans = 0;
        const N: u32 = 4_000_000;
        let key = |names: &NameIndex, n: u32| names.key(1, &[n as u16, (n >> 16) as u16]);
        for n in 0..N {
            let k = key(&names, n);
            scans += usize::from(!matches!(names.get(k), Hint::Absent));
            names.inserted(k, &n.to_string(), false);
        }
        for n in 0..N {
            assert!(!matches!(names.get(key(&names, n)), Hint::Absent));
        }
        assert_eq!(names.spill.0.len(), FILTER_WORDS);
        for batch in [&names.recent, &names.older] {
            assert!(batch.keys.len() <= MAX_ENTRIES && batch.bytes <= MAX_BYTES);
        }
        eprintln!("synthetic_names={N} negative_rescans={scans}");
        assert!(scans < 8);
    }
}
