//! One durable snapshot of *confirmed* shares and byte ranges. A new
//! server starts with no clientids, stateids, leases or delegations.
//! During grace a claim transfers a grant from pending to live state.
//! Snapshots include both, so a second crash cannot lose pending claims
//! or resurrect a successful CLOSE, LOCKU or client reboot.
mod store;

use super::{
    locks::{Range, MAX_RANGES},
    protocol::*,
    state::{Owner, State, MAX_CLIENTS, MAX_STATES},
    FileHandles, Handle,
};
use crate::xdr::{XdrReader, XdrWriter};
use localnfs_vfs::{FileId, Vfs};
use std::{
    collections::{HashMap, HashSet},
    io,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use store::Store;

// ExportFs maps this range to ephemeral xattr/escape handles.
pub(super) const FIRST_INDIRECT: FileId = 0xffff_ffff_0000_0000;
pub(super) type Locks = HashMap<Vec<u8>, Vec<Range>>;
type Snapshot = HashMap<Identity, Grant>;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Identity {
    pub client: Vec<u8>,
    pub verifier: u64,
    owner: Vec<u8>,
    file: FileId,
}

#[derive(Clone)]
pub(super) struct Grant {
    pub shares: u16,
    pub locks: Locks,
}

impl Grant {
    pub fn share(&self) -> u32 {
        (1..16)
            .filter(|i| self.shares & (1 << i) != 0)
            .fold(0, |total, i| total | i)
    }
}

pub(super) struct Recovery {
    store: Arc<Store>,
    binding: Vec<u8>,
    handles: Arc<FileHandles>,
    root: FileId,
    pub pending: Snapshot,
    pub deadline: Option<Instant>,
    failed: bool,
}

impl Recovery {
    pub fn load<F: Vfs>(
        fs: &F,
        owner: u32,
        directory: &Path,
        identity: &[u8],
    ) -> io::Result<(Self, Arc<FileHandles>)> {
        if identity.is_empty() || identity.len() > 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "NFS recovery requires a 1..=1024 byte session identity",
            ));
        }
        let store = Arc::new(Store::open(directory)?);
        let (device, inode) = store.identity()?;
        let caps = fs.capabilities();
        let root = fs.root_id();
        let mut binding = XdrWriter::new();
        binding.write_fixed_opaque(b"NFS4REC1");
        binding.write_opaque(identity);
        binding.write_u64(device);
        binding.write_u64(inode);
        binding.write_u64(caps.fsid);
        binding.write_u64(root);
        binding.write_u32(owner);
        binding.write_bool(caps.read_only);
        let binding = binding.as_slice().to_owned();
        let mut handles = FileHandles::new(caps.fsid);
        let pending = if let Some(bytes) = store.read()? {
            let Some(data) = bytes.strip_prefix(binding.as_slice()) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "NFS recovery snapshot version, volume, session or owner mismatch",
                ));
            };
            let invalid =
                || io::Error::new(io::ErrorKind::InvalidData, "invalid NFS recovery snapshot");
            let size = data.len().checked_sub(4).ok_or_else(invalid)?;
            if data[size..] != crc32c(&bytes[..bytes.len() - 4]).to_be_bytes() {
                return Err(invalid());
            }
            decode(&mut XdrReader::new(&data[..size]), root, &mut handles).map_err(|_| invalid())?
        } else {
            // Bind and verify the directory before accepting any requests.
            store.write(&encode(&binding, &Snapshot::new(), root, &handles))?;
            Snapshot::new()
        };
        let deadline =
            (!pending.is_empty()).then(|| Instant::now() + Duration::from_secs(LEASE_SECS.into()));
        let handles = Arc::new(handles);
        Ok((
            Self {
                store,
                binding,
                handles: handles.clone(),
                root,
                pending,
                deadline,
                failed: false,
            },
            handles,
        ))
    }

    async fn publish(&mut self, snapshot: Snapshot) -> io::Result<()> {
        // Fail closed on cancellation and on either barrier failing. A
        // detached writer keeps the directory lock until it has finished.
        if self.failed {
            return Err(io::Error::other("NFS recovery is offline"));
        }
        self.failed = true;
        let (store, binding, root, handles) = (
            self.store.clone(),
            self.binding.clone(),
            self.root,
            self.handles.clone(),
        );
        tokio::task::spawn_blocking(move || {
            store.write(&encode(&binding, &snapshot, root, &handles))
        })
        .await??;
        self.failed = false;
        Ok(())
    }
}

impl State {
    pub fn check_service(&self) -> Result<()> {
        if self.stopped || self.interrupted || self.recovery.as_ref().is_some_and(|r| r.failed) {
            return Err(Error(NFS4ERR_IO));
        }
        Ok(())
    }

    pub fn in_grace(&self) -> bool {
        self.recovery.as_ref().is_some_and(|r| r.deadline.is_some())
    }

    pub fn identity(&self, owner: &Owner, file: FileId) -> Identity {
        let client = &self.clients[&owner.client];
        Identity {
            client: client.name.clone(),
            verifier: client.verifier,
            owner: owner.name.clone(),
            file,
        }
    }

    pub async fn checkpoint(&mut self) -> Result<()> {
        let Some(recovery) = &self.recovery else {
            return Ok(());
        };
        let mut snapshot = recovery.pending.clone();
        // Group by open stateid in one pass. The pending and held ranges
        // for one owner may interleave after a partial reclaim.
        let mut locks = HashMap::<_, Locks>::new();
        for lock in self.locks.values().filter(|l| !l.ranges.is_empty()) {
            locks
                .entry(lock.open)
                .or_default()
                .insert(lock.owner.name.clone(), lock.ranges.clone());
        }
        for open in self
            .opens
            .values()
            .filter(|o| o.recoverable && self.confirmed.contains(&o.owner))
        {
            let mut ranges = locks.remove(&open.id.key).unwrap_or_default();
            for (owner, pending) in &open.pending {
                let all = ranges.entry(owner.clone()).or_default();
                all.extend_from_slice(pending);
                Range::merge(all);
            }
            snapshot.insert(
                self.identity(&open.owner, open.file),
                Grant {
                    shares: open.shares,
                    locks: ranges,
                },
            );
        }
        let recovery = self.recovery.as_mut().unwrap();
        recovery.publish(snapshot).await.map_err(|e| {
            tracing::error!(%e, "NFS recovery write failed, refusing further operations");
            Error(NFS4ERR_IO)
        })
    }

    pub async fn shutdown<F: Vfs>(&mut self, fs: &F) -> io::Result<()> {
        self.stopped = true;
        // Failed or interrupted closes must never be mistaken for a
        // successful drain, even on a second call to shutdown().
        let mut result = if self.interrupted {
            Err(io::Error::other("NFS state transition was interrupted"))
        } else {
            Ok(())
        };
        self.interrupted = true;
        // Hold the session lock through the last backend close, including
        // removal of retained unlinks. Drain even if storage failed.
        for (_, open) in self.opens.drain() {
            if let Err(e) = fs.close(open.file).await {
                result = Err(io::Error::other(e));
            }
        }
        self.locks.clear();
        result?;
        if let Some(recovery) = &mut self.recovery {
            recovery.publish(Snapshot::new()).await?;
            self.recovery = None;
        }
        self.interrupted = false;
        Ok(())
    }
}

fn encode(binding: &[u8], snapshot: &Snapshot, root: FileId, handles: &FileHandles) -> Vec<u8> {
    let mut w = XdrWriter::new();
    w.write_fixed_opaque(binding);
    w.write_u32(snapshot.len() as u32);
    if !snapshot.is_empty() {
        w.write_fixed_opaque(&handles.encode(root));
    }
    for (key, grant) in snapshot {
        w.write_opaque(&key.client);
        w.write_u64(key.verifier);
        w.write_opaque(&key.owner);
        w.write_fixed_opaque(&handles.encode(key.file));
        w.write_u32(grant.shares.into());
        w.write_u32(grant.locks.len() as u32);
        for (owner, ranges) in &grant.locks {
            w.write_opaque(owner);
            w.write_u32(ranges.len() as u32);
            for r in ranges {
                w.write_u64(r.start);
                w.write_u64(r.end);
                w.write_u32(r.access);
            }
        }
    }
    w.write_u32(crc32c(w.as_slice()));
    w.into_bytes().into()
}

fn remember(r: &mut XdrReader<'_>, handles: &mut FileHandles) -> Result<FileId> {
    let raw: Handle = r.read_fixed_opaque(36)?.try_into().unwrap();
    let id = u64::from_be_bytes(raw[20..28].try_into().unwrap());
    if &raw[..4] != b"NFS4"
        || raw[4..12] != handles.fsid.to_be_bytes()
        || handles
            .previous
            .insert(id, raw)
            .is_some_and(|old| old != raw)
    {
        return Err(Error(NFS4ERR_BADXDR));
    }
    Ok(id)
}

fn decode(r: &mut XdrReader<'_>, root: FileId, handles: &mut FileHandles) -> Result<Snapshot> {
    let bad = Error(NFS4ERR_BADXDR);
    let count = r.read_u32()? as usize;
    let mut states = MAX_STATES.checked_sub(count).ok_or(bad)?;
    let mut remaining = MAX_RANGES;
    if count > 0 && remember(r, handles)? != root {
        return Err(bad);
    }
    let mut out = Snapshot::new();
    for _ in 0..count {
        let key = Identity {
            client: opaque(r, 1024)?.to_vec(),
            verifier: r.read_u64()?,
            owner: opaque(r, 1024)?.to_vec(),
            file: remember(r, handles)?,
        };
        let shares = u16::try_from(r.read_u32()?).map_err(|_| bad)?;
        if key.client.is_empty()
            || key.file == root
            || key.file >= FIRST_INDIRECT
            || shares == 0
            || shares & 0x1111 != 0
        {
            return Err(bad);
        }
        let mut grant = Grant {
            shares,
            locks: Locks::new(),
        };
        let count = r.read_u32()? as usize;
        states = states.checked_sub(count).ok_or(bad)?;
        for _ in 0..count {
            let owner = opaque(r, 1024)?.to_vec();
            let count = r.read_u32()? as usize;
            remaining = remaining.checked_sub(count).ok_or(bad)?;
            let mut ranges = Vec::<Range>::new();
            for _ in 0..count {
                let range = Range {
                    start: r.read_u64()?,
                    end: r.read_u64()?,
                    access: r.read_u32()?,
                };
                if range.start > range.end
                    || !matches!(range.access, READ | WRITE)
                    || grant.share() & range.access == 0
                    || ranges.last().is_some_and(|r| r.end >= range.start)
                {
                    return Err(bad);
                }
                ranges.push(range);
            }
            if ranges.is_empty() || grant.locks.insert(owner, ranges).is_some() {
                return Err(bad);
            }
        }
        if out.insert(key, grant).is_some() {
            return Err(bad);
        }
    }
    if r.remaining() != 0 {
        return Err(bad);
    }
    validate_grants(&out)?;
    Ok(out)
}

// A correct checksum only certifies the bytes. Reject contradictory
// grants at startup, before reclaim order can choose a winner.
fn validate_grants(snapshot: &Snapshot) -> Result<()> {
    let bad = Error(NFS4ERR_BADXDR);
    let mut clients = HashMap::new();
    let mut shares = HashMap::<FileId, u32>::new();
    let mut owners = HashSet::new();
    let mut ranges = Vec::new();
    for (id, grant) in snapshot {
        if clients
            .insert(&id.client, id.verifier)
            .is_some_and(|v| v != id.verifier)
            || clients.len() > MAX_CLIENTS
        {
            return Err(bad);
        }
        let held = shares.entry(id.file).or_default();
        let share = grant.share();
        if (*held >> 2) & share != 0 || (share >> 2) & *held != 0 {
            return Err(bad);
        }
        *held |= share;
        for (owner, locks) in &grant.locks {
            if !owners.insert((id.file, &id.client, owner)) {
                return Err(bad);
            }
            ranges.extend(locks.iter().map(|r| (id.file, r)));
        }
    }
    ranges.sort_unstable_by_key(|(file, r)| (*file, r.start));
    let mut previous: Option<(FileId, &Range)> = None;
    for (file, range) in ranges {
        if let Some((other, prior)) = previous {
            if other == file && prior.end >= range.start {
                if prior.access == WRITE || range.access == WRITE {
                    return Err(bad);
                }
                // Preserve the furthest end across nested read locks.
                if prior.end >= range.end {
                    continue;
                }
            }
        }
        previous = Some((file, range));
    }
    Ok(())
}

// CRC-32C detects torn or corrupted trusted local storage. It is not a
// signature. The owning UID and private directory are the trust boundary.
fn crc32c(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut bit = 0;
            while bit < 8 {
                c = if c & 1 == 0 {
                    c >> 1
                } else {
                    (c >> 1) ^ 0x82f63b78
                };
                bit += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    };
    !bytes
        .iter()
        .fold(!0u32, |c, b| (c >> 8) ^ TABLE[((c as u8) ^ b) as usize])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contradictory_shares_verifiers_and_lock_ranges_are_rejected_before_grace() {
        let handles = FileHandles::new(1);
        let grant = |client: u8, access: u32, start: u64, end: u64| {
            let key = Identity {
                client: vec![client],
                verifier: 1,
                owner: vec![client],
                file: 2,
            };
            let grant = Grant {
                shares: 1 << 3,
                locks: HashMap::from([(vec![9], vec![Range { start, end, access }])]),
            };
            (key, grant)
        };
        let parse = |snapshot: &Snapshot| {
            let bytes = encode(&[], snapshot, 1, &handles);
            decode(
                &mut XdrReader::new(&bytes[..bytes.len() - 4]),
                1,
                &mut FileHandles::new(1),
            )
            .is_ok()
        };
        let a = grant(1, READ, 5, 100);
        let b = grant(2, READ, 10, 20);
        let c = grant(3, WRITE, 101, u64::MAX);
        let valid = HashMap::from([a.clone(), b, c.clone()]);
        assert!(parse(&valid));
        for variant in 0..4 {
            let mut test = valid.clone();
            let mut edit = test.remove(&c.0).unwrap();
            let mut key = c.0.clone();
            match variant {
                // A write overlapping a long read beyond a nested short read.
                0 => edit.locks.values_mut().next().unwrap()[0].start = 100,
                1 => edit.shares = 1 << (3 | (READ << 2)),
                2 => {
                    key.client = a.0.client.clone();
                    key.verifier += 1;
                }
                // Same lock owner under a second open on the same file.
                _ => key.client = a.0.client.clone(),
            }
            test.insert(key, edit);
            assert!(!parse(&test), "variant {variant}");
        }
    }

    #[test]
    fn bounded_snapshot_decoder_checks_counts_shares_and_trailing_data() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
        let invalid = |data: &[u8]| {
            assert!(decode(&mut XdrReader::new(data), 1, &mut FileHandles::new(1)).is_err());
        };
        invalid(&u32::MAX.to_be_bytes());
        invalid(&[0; 8]);
        let handles = FileHandles::new(1);
        let mut w = XdrWriter::new();
        w.write_u32(1);
        w.write_fixed_opaque(&handles.encode(1));
        w.write_opaque(b"client");
        w.write_u64(7);
        w.write_opaque(b"owner");
        w.write_fixed_opaque(&handles.encode(2));
        let base = w.as_slice();
        for (shares, locks) in [(0, 0), (1, 0), (2, u32::MAX), (2, 1)] {
            let mut w = XdrWriter::new();
            w.write_fixed_opaque(base);
            w.write_u32(shares);
            w.write_u32(locks);
            if locks == 1 {
                w.write_opaque(b"owner");
                w.write_u32(u32::MAX);
            }
            invalid(w.as_slice());
        }
    }
}
