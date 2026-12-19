//! A client may remove an entire READDIR page, including its last entry,
//! before asking for the next page. NTFS index offsets are then unusable.
//! macOS can resume from the middle even after the server returned EOF.
//! The saved listing never authorizes a lookup, mutation or access.
use super::{protocol::*, Nfs4State};
use localnfs_vfs::{DirEntry, FileId, RemoveScope, Vfs};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::Arc,
};

type Key = (FileId, u64);
const MAX_DIRS: usize = 4096;
const MAX_PENDING: usize = 128;
// A wide directory must fit while its children are visited. Both bounds
// apply across all retained listings, regardless of the number of clients.
const MAX_ROWS: usize = 262_144;
const MAX_BYTES: usize = 32 << 20;

struct Listing {
    rows: Vec<DirEntry>,
    bytes: usize,
}

// Only one stream is accelerated. A saved listing is eligible only after
// a complete scan on an exclusive backend. Each subsequent revision must
// identify exactly the next row as removed. Never infer this from mtime.
struct Prefix {
    key: Key,
    revision: u64,
    count: usize,
}

#[derive(Default)]
pub(super) struct Continuations {
    prefix: Option<Prefix>,
    captured: Option<(Key, u64)>,
    pending: VecDeque<Key>,
    saved: BTreeMap<Key, Arc<Listing>>,
    order: VecDeque<Key>,
    bytes: usize,
    rows: usize,
}

impl Continuations {
    pub(super) fn remember(&mut self, key: Key, entries: Vec<DirEntry>, complete: bool) {
        if self.saved.contains_key(&key) || self.pending.contains(&key) {
            return;
        }
        if complete {
            let mut cookies = HashSet::new();
            let bytes = entries.capacity() * std::mem::size_of::<DirEntry>()
                + entries.iter().map(|e| e.name.capacity()).sum::<usize>();
            if entries.len() > 1
                && bytes <= MAX_BYTES
                && entries
                    .iter()
                    .all(|e| e.cookie >= 3 && cookies.insert(e.cookie))
            {
                self.save(
                    key,
                    Listing {
                        rows: entries,
                        bytes,
                    },
                );
            }
        } else {
            // A large scan should not read ahead merely in case of unlink.
            if self.pending.len() == MAX_PENDING {
                self.pending.pop_front();
            }
            self.pending.push_back(key);
        }
    }

    fn take_pending(&mut self, key: Key) -> bool {
        let Some(i) = self.pending.iter().position(|&k| k == key) else {
            return false;
        };
        self.pending.remove(i);
        true
    }

    // Depth-first deletion can enumerate thousands of children between
    // reads of their parent. Keep a recently resumed parent ahead of cold
    // child histories without growing the cache or duplicating queue keys.
    fn resume(&mut self, key: Key) -> Option<Arc<Listing>> {
        let listing = self.saved.get(&key)?.clone();
        if self.order.back() != Some(&key) {
            let index = self.order.iter().position(|k| *k == key)?;
            self.order.remove(index);
            self.order.push_back(key);
        }
        Some(listing)
    }

    pub(super) fn removed(&mut self, dir: FileId, scope: RemoveScope, revision: Option<u64>) {
        let previous = self.prefix.take();
        let RemoveScope::Single { id, name } = scope else {
            return;
        };
        // The backend confirms the last link is gone. No valid READDIR
        // can resume on that object now. Retaining thousands of completed
        // children would evict the parent while macOS is still walking it.
        self.retire(id);
        let Some(mut prefix) = previous else {
            return;
        };
        let Some(next) = prefix.revision.checked_add(1) else {
            return;
        };
        if prefix.key.0 != dir || revision != Some(next) {
            return;
        }
        let Some(row) = self
            .saved
            .get(&prefix.key)
            .and_then(|s| s.rows.get(prefix.count))
        else {
            return;
        };
        if row.id == id && row.name == name {
            prefix.count += 1;
            prefix.revision = next;
            self.prefix = Some(prefix);
        }
    }

    fn retire(&mut self, id: FileId) {
        self.pending.retain(|key| key.0 != id);
        let keys = (id, 0)..=(id, u64::MAX);
        if self.saved.range(keys).next().is_none() {
            return;
        }
        self.order.retain(|key| {
            if key.0 != id {
                return true;
            }
            let listing = self.saved.remove(key).unwrap();
            self.rows -= listing.rows.len();
            self.bytes -= listing.bytes;
            false
        });
    }

    fn verified_count(&self, key: Key, revision: Option<u64>) -> Option<usize> {
        let prefix = self.prefix.as_ref()?;
        (prefix.key == key && Some(prefix.revision) == revision && prefix.count > 0)
            .then_some(prefix.count)
    }

    fn save(&mut self, key: Key, listing: Listing) {
        self.rows += listing.rows.len();
        self.bytes += listing.bytes;
        self.order.push_back(key);
        self.saved.insert(key, Arc::new(listing));
        while self.saved.len() > MAX_DIRS || self.bytes > MAX_BYTES || self.rows > MAX_ROWS {
            let victim = self.order.pop_front().unwrap();
            if self.prefix.as_ref().is_some_and(|p| p.key == victim) {
                self.prefix = None;
            }
            let old = self.saved.remove(&victim).unwrap();
            self.bytes -= old.bytes;
            self.rows -= old.rows.len();
        }
    }
}

impl<F: Vfs> Nfs4State<F> {
    // This operation runs under the compound's existing state guard. No
    // continuation mutex is ever held across a backend call.
    async fn listing(&self, dir: FileId) -> Result<Option<Listing>> {
        let mut rows = Vec::new();
        let mut bytes = 0;
        let mut cookie = 0;
        let mut seen = HashSet::new();
        loop {
            let (page, eof) = self.fs.readdir(dir, cookie, 4096).await?;
            if page.len() > 4096 || (!eof && page.is_empty()) {
                return Err(Error(NFS4ERR_SERVERFAULT));
            }
            for entry in page {
                cookie = entry.cookie;
                if cookie < 3 || !seen.insert(cookie) {
                    return Err(Error(NFS4ERR_BAD_COOKIE));
                }
                bytes += std::mem::size_of::<DirEntry>() + entry.name.capacity();
                if rows.len() == MAX_ROWS || bytes > MAX_BYTES {
                    return Ok(None);
                }
                rows.push(entry);
            }
            if eof {
                rows.shrink_to_fit();
                return Ok(Some(Listing { rows, bytes }));
            }
        }
    }

    // A changing NTFS directory cannot be resumed from an old byte
    // offset. Capture a bounded list before yielding the first page.
    // Only an exclusive backend can attest to an unchanged revision.
    pub(super) async fn remember_scan(
        &self,
        key: Key,
        entries: Vec<DirEntry>,
        complete: bool,
    ) -> Result<()> {
        let rev = self.fs.namespace_revision();
        if !complete
            && rev.is_some()
            && !self.continuations.lock().unwrap().saved.contains_key(&key)
        {
            if let Some(list) = self.listing(key.0).await? {
                if rev == self.fs.namespace_revision()
                    && list.rows.len() >= entries.len()
                    && list
                        .rows
                        .iter()
                        .zip(&entries)
                        .all(|(a, b)| a.id == b.id && a.cookie == b.cookie && a.name == b.name)
                {
                    let mut history = self.continuations.lock().unwrap();
                    let mut keys = HashSet::new();
                    if list.rows.iter().all(|e| keys.insert(e.name.as_str())) {
                        history.captured = rev.map(|rev| (key, rev));
                    }
                    history.remember(key, list.rows, true);
                    return Ok(());
                }
            }
        }
        self.continuations
            .lock()
            .unwrap()
            .remember(key, entries, complete);
        Ok(())
    }

    // Only the first REMOVE after a partial enumeration pays for capture.
    // Exceeding the budget keeps strict cookie checks. A real read error
    // stops the request before it makes any namespace changes.
    pub(super) async fn before_remove(&self, key: Key) -> Result<()> {
        let revision = self.fs.namespace_revision();
        if let Some(revision) = revision {
            let mut history = self.continuations.lock().unwrap();
            if history.captured == Some((key, revision)) && history.saved.contains_key(&key) {
                history.prefix = Some(Prefix {
                    key,
                    revision,
                    count: 0,
                });
                return Ok(());
            }
        }
        if self.continuations.lock().unwrap().take_pending(key) {
            let revision = self.fs.namespace_revision();
            if let Some(listing) = self.listing(key.0).await? {
                let revision = revision.filter(|_| {
                    let mut names = HashSet::with_capacity(listing.rows.len());
                    listing.rows.iter().all(|e| names.insert(e.name.as_str()))
                });
                let mut history = self.continuations.lock().unwrap();
                history.save(key, listing);
                history.prefix = revision.map(|revision| Prefix {
                    key,
                    revision,
                    count: 0,
                });
            }
        }
        Ok(())
    }

    pub(super) async fn resume_after_remove(
        &self,
        key: Key,
        cookie: u64,
        limit: usize,
    ) -> Result<(Vec<DirEntry>, bool)> {
        let revision = self.fs.namespace_revision();
        let (old, removed) = {
            let mut history = self.continuations.lock().unwrap();
            let old = history.resume(key).ok_or(Error(NFS4ERR_NOT_SAME))?;
            (old, history.verified_count(key, revision))
        };
        // The next cookie is usually the last removed row or just beyond
        // it. Keep the earlier range searchable for replay and reject
        // unknown cookies even when the entire prefix has vanished.
        let pivot = removed.unwrap_or(0).saturating_sub(1);
        let start = old.rows[pivot..]
            .iter()
            .position(|e| e.cookie == cookie)
            .map(|n| pivot + n)
            .or_else(|| old.rows[..pivot].iter().position(|e| e.cookie == cookie))
            .ok_or(Error(NFS4ERR_BAD_COOKIE))?
            + 1;
        if let Some(removed) = removed {
            // Kernel read-ahead may be ahead of the last confirmed unlink.
            // A retried earlier cookie must also skip the deleted prefix.
            let first = start.max(removed);
            let end = first.saturating_add(limit).min(old.rows.len());
            tracing::trace!(target: "localnfs_perf", first, "verified prefix");
            return Ok((old.rows[first..end].to_vec(), end == old.rows.len()));
        }
        // Compare every current spelling and sequenced ID. A rename, new
        // entry, replacement or ambiguous listing invalidates continuation.
        // Do not use case-insensitive lookup to infer identity.
        let now = self.listing(key.0).await?.ok_or(Error(NFS4ERR_NOT_SAME))?;
        let mut live = HashMap::with_capacity(now.rows.len());
        for entry in &now.rows {
            if live.insert(entry.name.as_str(), entry.id).is_some() {
                return Err(Error(NFS4ERR_NOT_SAME));
            }
        }
        let mut page = Vec::new();
        let mut eof = true;
        for (i, entry) in old.rows.iter().enumerate() {
            if let Some(id) = live.remove(entry.name.as_str()) {
                if id != entry.id {
                    return Err(Error(NFS4ERR_NOT_SAME));
                }
                if i >= start {
                    if page.len() < limit {
                        page.push(entry.clone());
                    } else {
                        eof = false;
                    }
                }
            }
        }
        // Snapshot semantics for concurrent insertions only. New
        // spellings are visible on the next walk. Never authorize a
        // replacement, a moved old ID or a changed backend revision.
        if !live.is_empty()
            && (revision.is_none() || revision != self.fs.namespace_revision() || {
                let added: HashSet<_> = live.values().copied().collect();
                old.rows.iter().any(|e| added.contains(&e.id))
            })
        {
            return Err(Error(NFS4ERR_NOT_SAME));
        }
        Ok((page, eof))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Vec<DirEntry> {
        ["a", "b"]
            .into_iter()
            .enumerate()
            .map(|(index, name)| DirEntry {
                id: 10 + index as u64,
                cookie: 3 + index as u64,
                name: name.into(),
            })
            .collect()
    }

    #[test]
    fn prefix_requires_one_exact_unlink_per_revision() {
        let mut c = Continuations::default();
        let key = (7, 80);
        c.remember(key, rows(), true);
        let single = |id, name: &str| RemoveScope::Single {
            id,
            name: name.into(),
        };
        for (dir, change, revision) in [
            (7, single(11, "b"), Some(6)), // out of order
            (7, single(10, "A"), Some(6)), // other spelling
            (7, single(20, "a"), Some(6)), // replacement
            (8, single(10, "a"), Some(6)), // other parent
            (7, single(10, "a"), None),
            (7, single(10, "a"), Some(7)), // intervening change
            (7, RemoveScope::MayTouchRoot, Some(6)),
        ] {
            c.prefix = Some(Prefix {
                key,
                revision: 5,
                count: 0,
            });
            c.removed(dir, change, revision);
            assert!(c.prefix.is_none());
        }
        c.prefix = Some(Prefix {
            key,
            revision: 5,
            count: 0,
        });
        c.removed(7, single(10, "a"), Some(6));
        assert_eq!(c.verified_count(key, Some(6)), Some(1));
        assert_eq!(c.verified_count(key, Some(7)), None);
        assert_eq!(c.verified_count((7, 81), Some(6)), None);
        assert_eq!(c.verified_count(key, None), None);
        c.removed(7, single(11, "b"), Some(7));
        assert_eq!(c.verified_count(key, Some(7)), Some(2));
    }

    #[test]
    fn completed_subtrees_do_not_evict_a_live_parent() {
        let mut c = Continuations::default();
        c.remember((1, 42), rows(), true);
        let bytes = c.bytes;
        for id in 10..10 + MAX_DIRS as u64 + 1 {
            c.remember((id, 0), rows(), true);
            c.remember((id, u64::MAX), rows(), true);
            c.remember((id, 9), vec![], false);
            c.removed(
                1,
                RemoveScope::Single {
                    id,
                    name: "child".into(),
                },
                None,
            );
        }
        assert!(c.resume((1, 42)).is_some());
        assert_eq!(
            (c.order.len(), c.saved.len(), c.rows, c.bytes),
            (1, 1, 2, bytes)
        );
        assert!(c.pending.is_empty());
        c.removed(3, RemoveScope::MayTouchRoot, None);
        assert!(c.resume((1, 42)).is_some());
    }

    #[test]
    fn history_is_bounded_and_invalid_cookies_are_never_saved() {
        let mut c = Continuations::default();
        let mut invalid = rows();
        invalid[0].cookie = invalid[1].cookie;
        c.remember((1, 1), invalid, true);
        assert!(c.saved.is_empty());
        for n in 0..=MAX_DIRS as u64 {
            c.remember((n, 1), rows(), true);
            c.remember((n, 2), Vec::new(), false);
        }
        assert!(!c.saved.contains_key(&(0, 1)));
        assert_eq!(c.saved.len(), MAX_DIRS);
        assert_eq!(c.pending.len(), MAX_PENDING);
        assert_eq!(c.rows, 2 * MAX_DIRS);
        assert!(c.bytes <= MAX_BYTES);
        assert!(c.resume((1, 1)).is_some());
        c.remember((99999, 1), rows(), true);
        assert!(c.saved.contains_key(&(1, 1)));
        assert!(!c.saved.contains_key(&(2, 1)));
        assert_eq!(c.order.len(), MAX_DIRS);
        assert!(!c.take_pending((0, 2)));
        assert!(c.take_pending((MAX_DIRS as u64, 2)));
        assert!(!c.take_pending((MAX_DIRS as u64, 2)));
    }
}
