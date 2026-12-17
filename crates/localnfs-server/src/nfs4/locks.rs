//! Advisory POSIX byte-range locks. A blocking request is retried by
//! client polling (RFC 7530 §9.4), so no waiter holds the state mutex.
use super::{
    protocol::*,
    state::{Key, Owner, Principal, State, StateId},
};
use crate::xdr::{XdrReader, XdrWriter};
use localnfs_vfs::FileId;

pub(super) const MAX_RANGES: usize = 65536;

pub(super) struct Lock {
    pub id: StateId,
    pub open: Key,
    pub file: FileId,
    pub owner: Owner,
    pub ranges: Vec<Range>,
}

#[derive(PartialEq, Eq)]
enum Source {
    New {
        open_seq: u32,
        id: StateId,
        owner: Owner,
    },
    Existing(StateId),
}
#[derive(PartialEq, Eq)]
pub(super) struct LockArgs {
    kind: u32,
    reclaim: bool,
    offset: u64,
    len: u64,
    seq: u32,
    source: Source,
}
impl LockArgs {
    pub fn read(r: &mut XdrReader<'_>) -> Result<Self> {
        let kind = r.read_u32()?;
        let reclaim = boolean(r)?;
        let offset = r.read_u64()?;
        let len = r.read_u64()?;
        let (seq, source) = if boolean(r)? {
            let open_seq = r.read_u32()?;
            let id = StateId::read(r)?;
            (
                r.read_u32()?,
                Source::New {
                    open_seq,
                    id,
                    owner: Owner::read(r)?,
                },
            )
        } else {
            let id = StateId::read(r)?;
            (r.read_u32()?, Source::Existing(id))
        };
        Ok(Self {
            kind,
            reclaim,
            offset,
            len,
            seq,
            source,
        })
    }
    pub fn owners(&self, state: &State, file: FileId) -> Result<Vec<(Principal, u32)>> {
        match &self.source {
            Source::New {
                open_seq,
                id,
                owner,
            } => {
                let open = state.open_for(&id.key, file)?;
                if open.owner.client != owner.client {
                    return Err(Error(NFS4ERR_BAD_STATEID));
                }
                Ok(vec![
                    (Principal::Open(open.owner.clone()), *open_seq),
                    (Principal::Lock(owner.clone()), self.seq),
                ])
            }
            Source::Existing(id) => {
                let lock = state.lock_for(&id.key, file)?;
                Ok(vec![(Principal::Lock(lock.owner.clone()), self.seq)])
            }
        }
    }
}

// Inclusive endpoints let MAX represent a lock extending to EOF.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Range {
    pub start: u64,
    pub end: u64,
    pub access: u32,
}
impl Range {
    fn new(start: u64, len: u64, kind: u32) -> Result<Self> {
        let access = match kind {
            1 | 3 => READ,
            2 | 4 => WRITE,
            _ => return Err(Error(NFS4ERR_INVAL)),
        };
        let end = match len {
            0 => return Err(Error(NFS4ERR_INVAL)),
            u64::MAX => u64::MAX,
            _ => start.checked_add(len).ok_or(Error(NFS4ERR_INVAL))? - 1,
        };
        Ok(Self { start, end, access })
    }
    // Both live and recoverable lists are sorted and disjoint.
    fn overlap(self, held: &[Self]) -> std::ops::Range<usize> {
        let start = held.partition_point(|r| r.end < self.start);
        let end = held.partition_point(|r| r.start <= self.end);
        start..end
    }
    fn denied(self, owner: &Owner, w: &mut XdrWriter) {
        w.write_u64(self.start);
        w.write_u64(if self.end == u64::MAX {
            u64::MAX
        } else {
            self.end - self.start + 1
        });
        w.write_u32(self.access);
        w.write_u64(owner.client);
        w.write_opaque(&owner.name);
    }

    /// Replace overlapping regions atomically, retaining both outside
    /// fragments and coalescing adjacent locks of the same type.
    fn replace(self, held: &[Self], unlock: bool) -> Vec<Self> {
        let overlap = self.overlap(held);
        let replaced = &held[overlap.clone()];
        // Charge only retained ranges. After LOCKU the empty stateid
        // can live until CLOSE, long after its range budget is reused.
        let mut ranges = Vec::with_capacity(held.len() - replaced.len() + 3);
        ranges.extend_from_slice(&held[..overlap.start]);
        if let Some(&old) = replaced.first() {
            if old.start < self.start {
                ranges.push(Self {
                    end: self.start - 1,
                    ..old
                });
            }
        }
        if !unlock {
            ranges.push(self);
        }
        if let Some(&old) = replaced.last() {
            if old.end > self.end {
                ranges.push(Self {
                    start: self.end + 1,
                    ..old
                });
            }
        }
        ranges.extend_from_slice(&held[overlap.end..]);
        if !unlock {
            Self::coalesce(&mut ranges);
        }
        ranges
    }

    pub fn merge(ranges: &mut Vec<Self>) {
        ranges.sort_unstable_by_key(|r| r.start);
        Self::coalesce(ranges);
    }

    fn coalesce(ranges: &mut Vec<Self>) {
        ranges.dedup_by(|b, a| {
            if a.access == b.access && a.end.checked_add(1) == Some(b.start) {
                a.end = b.end;
                true
            } else {
                false
            }
        });
    }
}

impl State {
    fn check_conflict(
        &self,
        file: FileId,
        owner: &Owner,
        range: Range,
        w: &mut XdrWriter,
    ) -> Result<()> {
        for locked in self
            .locks
            .values()
            .filter(|l| l.file == file && &l.owner != owner)
        {
            if let Some(r) = locked.ranges[range.overlap(&locked.ranges)]
                .iter()
                .find(|r| range.access == WRITE || r.access == WRITE)
            {
                r.denied(&locked.owner, w);
                return Err(Error(NFS4ERR_DENIED));
            }
        }
        Ok(())
    }

    pub fn lock_test(
        &mut self,
        file: FileId,
        r: &mut XdrReader<'_>,
        w: &mut XdrWriter,
    ) -> Result<()> {
        let kind = r.read_u32()?;
        let range = Range::new(r.read_u64()?, r.read_u64()?, kind)?;
        let owner = Owner::read(r)?;
        self.renew(owner.client)?;
        self.check_conflict(file, &owner, range, w)
    }

    fn check_limit(&self, old: usize, new: usize) -> Result<()> {
        if new <= old {
            return Ok(());
        }
        let mut count = self.locks.values().map(|l| l.ranges.len()).sum::<usize>();
        if self.in_grace() {
            count += self
                .opens
                .values()
                .flat_map(|o| o.pending.values())
                .map(Vec::len)
                .sum::<usize>();
            count += self
                .recovery
                .as_ref()
                .unwrap()
                .pending
                .values()
                .flat_map(|g| g.locks.values())
                .map(Vec::len)
                .sum::<usize>();
        }
        if count + new - old > MAX_RANGES {
            return Err(Error(NFS4ERR_RESOURCE));
        }
        Ok(())
    }

    pub fn lock(&mut self, file: FileId, args: &LockArgs, w: &mut XdrWriter) -> Result<()> {
        match (self.in_grace(), args.reclaim) {
            (true, false) => return Err(Error(NFS4ERR_GRACE)),
            (false, true) => return Err(Error(NFS4ERR_NO_GRACE)),
            _ => {}
        }
        let requested = Range::new(args.offset, args.len, args.kind)?;
        let (owner, open, old) = match &args.source {
            Source::New { id, owner, .. } => {
                let open = self.confirmed_open(file, *id)?;
                if self
                    .locks
                    .values()
                    .any(|l| l.file == file && l.owner == *owner)
                {
                    return Err(Error(NFS4ERR_BAD_SEQID));
                }
                (owner, open, None)
            }
            Source::Existing(id) => {
                let lock = self.lock_for(&id.key, file)?;
                id.validate(lock.id)?;
                (&lock.owner, self.open_for(&lock.open, file)?, Some(lock))
            }
        };
        if open.access & requested.access == 0 {
            return Err(Error(NFS4ERR_OPENMODE));
        }
        let pending = open.pending.get(&owner.name).map_or(&[][..], Vec::as_slice);
        if args.reclaim
            && !pending.iter().any(|r| {
                r.access == requested.access && r.start <= requested.start && requested.end <= r.end
            })
        {
            return Err(Error(NFS4ERR_RECLAIM_BAD));
        }
        if let Err(e) = self.check_conflict(file, owner, requested, w) {
            return Err(if args.reclaim {
                Error(NFS4ERR_RECLAIM_CONFLICT)
            } else {
                e
            });
        }
        let held = old.map_or(&[][..], |l| l.ranges.as_slice());
        let ranges = requested.replace(held, false);
        let remaining = if pending.is_empty() {
            Vec::new()
        } else {
            requested.replace(pending, true)
        };
        self.check_limit(held.len() + pending.len(), ranges.len() + remaining.len())?;
        let open = open.id.key;
        let owner = owner.clone();
        let id = if let Some(lock) = old {
            let mut id = lock.id;
            id.advance();
            id
        } else {
            self.new_id()?
        };
        if args.reclaim {
            self.consume(open, &owner, remaining);
        }
        self.locks.insert(
            id.key,
            Lock {
                id,
                open,
                file,
                owner,
                ranges,
            },
        );
        id.write(w);
        Ok(())
    }

    pub fn unlock(
        &mut self,
        file: FileId,
        mut id: StateId,
        kind: u32,
        start: u64,
        len: u64,
        w: &mut XdrWriter,
    ) -> Result<()> {
        let lock = self.lock_for(&id.key, file)?;
        id.validate(lock.id)?;
        let requested = Range::new(start, len, kind)?;
        let ranges = requested.replace(&lock.ranges, true);
        let pending = self
            .open_for(&lock.open, file)?
            .pending
            .get(&lock.owner.name);
        if let Some(pending) = pending {
            let remaining = requested.replace(pending, true);
            self.check_limit(
                lock.ranges.len() + pending.len(),
                ranges.len() + remaining.len(),
            )?;
            self.consume(lock.open, &lock.owner.clone(), remaining);
        } else {
            self.check_limit(lock.ranges.len(), ranges.len())?;
        }
        let lock = self
            .locks
            .get_mut(&id.key)
            .ok_or(Error(NFS4ERR_BAD_STATEID))?;
        id.advance();
        lock.id = id;
        lock.ranges = ranges;
        id.write(w);
        Ok(())
    }

    fn consume(&mut self, open: Key, owner: &Owner, remaining: Vec<Range>) {
        let pending = &mut self.opens.get_mut(&open).unwrap().pending;
        if remaining.is_empty() {
            pending.remove(&owner.name);
        } else {
            pending.insert(owner.name.clone(), remaining);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_upgrade_downgrade_and_coalesce_match_a_byte_map() {
        // Exercise arbitrary overlaps repeatedly with a reproducible stream.
        let mut seed = 7530u32;
        let mut random = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed >> 8
        };
        let mut bytes = [0u32; 64];
        let mut held = Vec::new();
        for _ in 0..4096 {
            let start = random() as usize % bytes.len();
            let len = 1 + random() as usize % (bytes.len() - start);
            let kind = 1 + random() % 4;
            let unlock = random() % 3 == 0;
            let request = Range::new(start as u64, len as u64, kind).unwrap();
            held = request.replace(&held, unlock);
            bytes[start..start + len].fill(if unlock { 0 } else { request.access });
            let mut actual = [0u32; 64];
            for range in &held {
                actual[range.start as usize..=range.end as usize].fill(range.access);
            }
            assert_eq!(actual, bytes);
            for pair in held.windows(2) {
                assert!(pair[0].end < pair[1].start);
                assert!(pair[0].end + 1 < pair[1].start || pair[0].access != pair[1].access);
            }
        }
        let full = Range::new(0, u64::MAX, WRITE).unwrap();
        let last = Range::new(u64::MAX, u64::MAX, READ).unwrap();
        let split = last.replace(&[full], false);
        assert_eq!(split[0].end, u64::MAX - 1);
        assert_eq!(split[1], last);
        assert!(full.replace(&split, true).is_empty());
    }
}
