//! One lease covers every open and byte-range lock for a client.
//! Sequence numbers belong to owners, stateid versions belong to files.
use super::{
    locks::{Lock, LockArgs},
    open::{Open, OpenArgs},
    protocol::*,
    recovery::Recovery,
};
use crate::xdr::{XdrReader, XdrWriter};
use localnfs_vfs::{FileAttr, FileId, Vfs};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

pub(super) const MAX_CLIENTS: usize = 1024;
const MAX_OWNERS: usize = 8192;
pub(super) const MAX_STATES: usize = 8192;
const LEASE: Duration = Duration::from_secs(LEASE_SECS as u64);
const INACTIVE_CLIENT: Duration = Duration::from_secs(15 * 60);

pub(super) fn random<const N: usize>() -> [u8; N] {
    let mut buf = [0; N];
    getrandom::fill(&mut buf).expect("NFS requires system randomness");
    buf
}
fn next(seq: u32) -> u32 {
    seq.wrapping_add(1).max(1)
}

#[derive(Debug, PartialEq, Eq, Hash, Clone)]
pub(super) struct Owner {
    pub client: u64,
    pub name: Vec<u8>,
}
impl Owner {
    pub fn read(r: &mut XdrReader<'_>) -> Result<Self> {
        Ok(Self {
            client: r.read_u64()?,
            name: opaque(r, 1024)?.to_vec(),
        })
    }
}

pub(super) type Key = [u8; 12];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StateId {
    pub seq: u32,
    pub key: Key,
}
impl StateId {
    pub fn read(r: &mut XdrReader<'_>) -> Result<Self> {
        let seq = r.read_u32()?;
        let mut key = [0; 12];
        key.copy_from_slice(r.read_fixed_opaque(12)?);
        Ok(Self { seq, key })
    }
    pub fn write(self, w: &mut XdrWriter) {
        w.write_u32(self.seq);
        w.write_fixed_opaque(&self.key);
    }
    pub fn advance(&mut self) {
        self.seq = next(self.seq);
    }
    pub fn validate(self, current: Self) -> Result<()> {
        if self.key != current.key {
            return Err(Error(NFS4ERR_BAD_STATEID));
        }
        if self.seq == current.seq {
            return Ok(());
        }
        if (self.seq.wrapping_sub(current.seq) as i32) < 0 {
            return Err(Error(NFS4ERR_OLD_STATEID));
        }
        Err(Error(NFS4ERR_BAD_STATEID))
    }
}

#[derive(PartialEq, Eq)]
pub(super) enum Operation {
    Open(OpenArgs),
    Confirm(StateId, u32),
    Downgrade(StateId, u32, u32, u32),
    Close(u32, StateId),
    Lock(LockArgs),
    Unlock(u32, u32, StateId, u64, u64),
}
impl Operation {
    pub fn read(op: u32, r: &mut XdrReader<'_>) -> Result<Self> {
        Ok(match op {
            OP_OPEN => Self::Open(OpenArgs::read(r)?),
            OP_OPEN_CONFIRM => Self::Confirm(StateId::read(r)?, r.read_u32()?),
            OP_OPEN_DOWNGRADE => Self::Downgrade(
                StateId::read(r)?,
                r.read_u32()?,
                r.read_u32()?,
                r.read_u32()?,
            ),
            OP_CLOSE => Self::Close(r.read_u32()?, StateId::read(r)?),
            OP_LOCK => Self::Lock(LockArgs::read(r)?),
            OP_LOCKU => Self::Unlock(
                r.read_u32()?,
                r.read_u32()?,
                StateId::read(r)?,
                r.read_u64()?,
                r.read_u64()?,
            ),
            _ => return Err(Error(NFS4ERR_OP_ILLEGAL)),
        })
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
pub(super) enum Principal {
    Open(Owner),
    Lock(Owner),
}
impl Principal {
    fn client(&self) -> u64 {
        match self {
            Self::Open(o) | Self::Lock(o) => o.client,
        }
    }
}
struct Replay {
    file: FileId,
    op: Operation,
    body: Vec<u8>,
    result: Result<FileId>,
    when: Instant,
}
pub(super) struct Client {
    pub name: Vec<u8>,
    pub verifier: u64,
    confirm: u64,
    seen: Instant,
}

#[derive(Default)]
pub(super) struct State {
    epoch: [u8; 3],
    serial: u32,
    pending: HashMap<u64, Client>,
    pub clients: HashMap<u64, Client>,
    pub recovery: Option<Recovery>,
    pub stopped: bool,
    pub interrupted: bool,
    expired_clients: HashSet<u64>,
    expired_keys: HashSet<Key>,
    history: HashMap<Principal, (u32, Arc<Replay>)>,
    pub opens: HashMap<Key, Open>,
    pub locks: HashMap<Key, Lock>,
    pub confirmed: HashSet<Owner>,
    last_gc: Option<Instant>,
    next_lease_check: Option<Instant>,
}

impl State {
    pub fn new() -> Self {
        Self {
            epoch: random(),
            ..Self::default()
        }
    }

    pub fn setclientid(&mut self, r: &mut XdrReader<'_>, w: &mut XdrWriter) -> Result<()> {
        let verifier = r.read_u64()?;
        let name = opaque(r, 1024)?;
        // Callbacks are never invoked. We issue no delegations.
        r.read_u32()?;
        opaque(r, 1024)?;
        opaque(r, 1024)?;
        r.read_u32()?;
        if name.is_empty() {
            return Err(Error(NFS4ERR_INVAL));
        }
        if let Some((id, prior)) = self
            .pending
            .iter()
            .find(|(_, c)| c.name == name && c.verifier == verifier)
        {
            w.write_u64(*id);
            w.write_u64(prior.confirm);
            return Ok(());
        }
        self.pending.retain(|_, c| c.name != name);
        if self.pending.len() + self.clients.len() >= MAX_CLIENTS {
            return Err(Error(NFS4ERR_RESOURCE));
        }
        let cid = self
            .clients
            .iter()
            .find(|(_, c)| c.name == name && c.verifier == verifier)
            .map(|(id, _)| *id)
            .unwrap_or_else(|| loop {
                let id = u64::from_be_bytes(random());
                if id != 0
                    && !self.clients.contains_key(&id)
                    && !self.pending.contains_key(&id)
                    && !self.expired_clients.contains(&id)
                {
                    break id;
                }
            });
        let confirm = u64::from_be_bytes(random());
        self.pending.insert(
            cid,
            Client {
                name: name.to_vec(),
                verifier,
                confirm,
                seen: Instant::now(),
            },
        );
        w.write_u64(cid);
        w.write_u64(confirm);
        Ok(())
    }

    pub async fn confirm_client<F: Vfs>(&mut self, fs: &F, id: u64, confirm: u64) -> Result<()> {
        if self.clients.get(&id).is_some_and(|c| c.confirm == confirm) {
            return Ok(());
        }
        if !self.pending.get(&id).is_some_and(|c| c.confirm == confirm) {
            return Err(Error(NFS4ERR_STALE_CLIENTID));
        }
        let mut new = self
            .pending
            .remove(&id)
            .ok_or(Error(NFS4ERR_STALE_CLIENTID))?;
        let mut changed = false;
        if let Some(recovery) = &mut self.recovery {
            // Once a new client incarnation is confirmed, never let an
            // earlier verifier come back to collect the revoked grants.
            let n = recovery.pending.len();
            recovery
                .pending
                .retain(|k, _| k.client != new.name || k.verifier == new.verifier);
            changed = recovery.pending.len() != n;
        }
        if let Some(old) = self.clients.get(&id) {
            // A callback update neither releases state nor renews the lease.
            new.seen = old.seen;
        } else {
            let old = self
                .clients
                .iter()
                .find(|(_, c)| c.name == new.name)
                .map(|(&id, _)| id);
            if let Some(old) = old {
                self.revoke(fs, old, false).await?;
                changed = true;
            }
            new.seen = Instant::now();
        }
        self.clients.insert(id, new);
        if changed {
            self.checkpoint().await?;
        }
        Ok(())
    }

    pub fn renew(&mut self, id: u64) -> Result<()> {
        if self.expired_clients.contains(&id) {
            return Err(Error(NFS4ERR_EXPIRED));
        }
        let client = self
            .clients
            .get_mut(&id)
            .ok_or(Error(NFS4ERR_STALE_CLIENTID))?;
        client.seen = Instant::now();
        Ok(())
    }

    async fn revoke<F: Vfs>(&mut self, fs: &F, client: u64, expired: bool) -> Result<()> {
        self.pending.remove(&client);
        self.clients.remove(&client);
        self.history.retain(|p, _| p.client() != client);
        self.confirmed.retain(|o| o.client != client);
        if expired {
            if self.expired_clients.len() >= MAX_CLIENTS {
                self.expired_clients.clear();
            }
            self.expired_clients.insert(client);
            if self.expired_keys.len() >= MAX_STATES * 2 {
                self.expired_keys.clear();
            }
        }
        self.locks.retain(|key, l| {
            if l.owner.client != client {
                return true;
            }
            if expired {
                self.expired_keys.insert(*key);
            }
            false
        });
        let mut close = Vec::new();
        self.opens.retain(|key, o| {
            if o.owner.client != client {
                return true;
            }
            if expired {
                self.expired_keys.insert(*key);
            }
            close.push(o.file);
            false
        });
        // If a close is cancelled or fails after detaching the lease, do
        // not grant a conflicting share or retire the last durable snapshot.
        self.interrupted = true;
        let mut result = Ok(());
        for file in close {
            if let Err(e) = fs.close(file).await {
                tracing::warn!(file,%e,"close after lease revocation");
                result = Err(Error(NFS4ERR_IO));
            }
        }
        result?;
        self.interrupted = false;
        Ok(())
    }

    pub async fn expire<F: Vfs>(&mut self, fs: &F) {
        self.expire_at(fs, Instant::now()).await;
    }

    async fn expire_at<F: Vfs>(&mut self, fs: &F, now: Instant) {
        if self.check_service().is_err() {
            return;
        }
        let mut changed = false;
        if let Some(recovery) = &mut self.recovery {
            if recovery.deadline.is_some_and(|until| now >= until) {
                recovery.deadline = None;
                recovery.pending.clear();
                for open in self.opens.values_mut() {
                    open.pending.clear();
                }
                changed = true;
            }
        }
        if self.next_lease_check.is_none_or(|next| now >= next) {
            // New leases start at or after now. A renewal can only push
            // the next deadline out. An idle client must renew to acquire
            // any new state, so it is safe to skip it until inactivity GC.
            let mut next = now + LEASE;
            self.pending.retain(|_, c| {
                let live = c.seen + LEASE > now;
                if live {
                    next = next.min(c.seen + LEASE);
                }
                live
            });
            let mut active = None;
            let mut expired = Vec::new();
            for (&id, c) in &self.clients {
                if c.seen + LEASE > now {
                    next = next.min(c.seen + LEASE);
                    continue;
                }
                let held = active
                    .get_or_insert_with(|| {
                        self.opens
                            .values()
                            .map(|o| o.owner.client)
                            .collect::<HashSet<_>>()
                    })
                    .contains(&id);
                if held || now >= c.seen + INACTIVE_CLIENT {
                    expired.push((id, held));
                } else {
                    next = next.min(c.seen + INACTIVE_CLIENT);
                }
            }
            for (id, held) in expired {
                if self.revoke(fs, id, held).await.is_err() {
                    return;
                }
                changed |= held;
            }
            self.next_lease_check = Some(next);
        }
        // checkpoint marks the service offline on failure, including
        // when revocation was initiated by the background reaper.
        if changed && self.checkpoint().await.is_err() {
            return;
        }
        if self
            .last_gc
            .is_some_and(|t| now.duration_since(t) < Duration::from_secs(1))
        {
            return;
        }
        self.last_gc = Some(now);
        // An unrelated RENEW cannot extend the confirmation window
        // indefinitely (§16.18.5). Release the provisional share too.
        let abandoned: Vec<_> = self
            .opens
            .values()
            .filter(|o| {
                !self.confirmed.contains(&o.owner) && now.duration_since(o.created) >= LEASE
            })
            .map(|o| (o.id.key, o.file, o.owner.clone()))
            .collect();
        for (key, file, owner) in abandoned {
            self.opens.remove(&key);
            self.history.remove(&Principal::Open(owner));
            self.interrupted = true;
            if let Err(e) = fs.close(file).await {
                tracing::warn!(file,%e,"closing unconfirmed OPEN");
                return;
            }
            self.interrupted = false;
        }
        let active: HashSet<_> = self
            .opens
            .values()
            .map(|o| Principal::Open(o.owner.clone()))
            .chain(
                self.locks
                    .values()
                    .map(|l| Principal::Lock(l.owner.clone())),
            )
            .collect();
        self.history
            .retain(|p, (_, last)| active.contains(p) || now.duration_since(last.when) < LEASE);
        self.confirmed
            .retain(|o| self.history.contains_key(&Principal::Open(o.clone())));
    }

    pub async fn release_owner(&mut self, owner: Owner) -> Result<()> {
        self.renew(owner.client)?;
        if self
            .locks
            .values()
            .any(|l| l.owner == owner && !l.ranges.is_empty())
        {
            return Err(Error(NFS4ERR_LOCKS_HELD));
        }
        self.locks.retain(|_, l| l.owner != owner);
        if self.in_grace() {
            let client = &self.clients[&owner.client];
            for (id, grant) in &mut self.recovery.as_mut().unwrap().pending {
                if id.client == client.name && id.verifier == client.verifier {
                    grant.locks.remove(&owner.name);
                }
            }
            for open in self
                .opens
                .values_mut()
                .filter(|o| o.owner.client == owner.client)
            {
                open.pending.remove(&owner.name);
            }
            self.checkpoint().await?;
        }
        self.history.remove(&Principal::Lock(owner));
        Ok(())
    }

    pub fn new_id(&mut self) -> Result<StateId> {
        if self.opens.len() + self.locks.len() >= MAX_STATES {
            return Err(Error(NFS4ERR_RESOURCE));
        }
        // A non-recycled serial makes uniqueness independent of random
        // collisions after CLOSE. Leave a nonce in the final four bytes.
        let serial = self.serial.checked_add(1).ok_or(Error(NFS4ERR_RESOURCE))?;
        self.serial = serial;
        let mut key: Key = random();
        key[0] = 0x4e;
        key[1..4].copy_from_slice(&self.epoch);
        key[4..8].copy_from_slice(&serial.to_be_bytes());
        Ok(StateId { seq: 1, key })
    }

    fn missing(&self, key: &Key) -> Error {
        Error(if self.expired_keys.contains(key) {
            NFS4ERR_EXPIRED
        } else if key[0] == 0x4e && (key[1..4] != self.epoch || self.serial == 0) {
            NFS4ERR_STALE_STATEID
        } else {
            NFS4ERR_BAD_STATEID
        })
    }

    pub fn open_for(&self, key: &Key, file: FileId) -> Result<&Open> {
        self.opens
            .get(key)
            .filter(|o| o.file == file)
            .ok_or_else(|| self.missing(key))
    }
    pub fn lock_for(&self, key: &Key, file: FileId) -> Result<&Lock> {
        self.locks
            .get(key)
            .filter(|l| l.file == file)
            .ok_or_else(|| self.missing(key))
    }

    /// POSIX byte locks are advisory. Share reservations are mandatory,
    /// including for anonymous access. READ bypass does not bypass mode bits.
    pub fn io(&mut self, attr: &FileAttr, id: StateId, access: u32) -> Result<()> {
        let bypass = id.key == [255; 12] && id.seq == u32::MAX;
        if bypass || (id.key == [0; 12] && id.seq == 0) {
            if !(bypass && access == READ)
                && self
                    .opens
                    .values()
                    .any(|o| o.file == attr.id && o.deny & access != 0)
            {
                return Err(Error(NFS4ERR_LOCKED));
            }
            return permission(
                attr,
                match access {
                    READ => 0o400,
                    WRITE => 0o200,
                    _ => 0,
                },
            );
        }
        let open = if let Some(lock) = self.locks.get(&id.key) {
            if lock.file != attr.id {
                return Err(Error(NFS4ERR_BAD_STATEID));
            }
            id.validate(lock.id)?;
            self.open_for(&lock.open, attr.id)?
        } else {
            let open = self.open_for(&id.key, attr.id)?;
            id.validate(open.id)?;
            open
        };
        if !self.confirmed.contains(&open.owner) {
            return Err(Error(NFS4ERR_BAD_STATEID));
        }
        let allowed = open.access;
        self.renew(open.owner.client)?;
        if allowed & access != access {
            return Err(Error(NFS4ERR_OPENMODE));
        }
        Ok(())
    }

    fn owners(&self, file: FileId, op: &Operation) -> Result<Vec<(Principal, u32)>> {
        let mut owners = Vec::with_capacity(2);
        match op {
            Operation::Open(o) => owners.push((Principal::Open(o.owner.clone()), o.seq)),
            Operation::Confirm(id, seq)
            | Operation::Close(seq, id)
            | Operation::Downgrade(id, seq, _, _) => {
                let owner = match self.open_for(&id.key, file) {
                    Ok(o) => o.owner.clone(),
                    Err(e) if matches!(op, Operation::Close(..)) => {
                        // Keep the most recent CLOSE replayable after releasing its stateid.
                        let found = self.history.iter().find_map(|(p, (_, last))| match p {
                            Principal::Open(o) if last.file == file && last.op == *op => Some(o),
                            _ => None,
                        });
                        found.ok_or(e)?.clone()
                    }
                    Err(e) => return Err(e),
                };
                owners.push((Principal::Open(owner), *seq));
            }
            Operation::Lock(args) => return args.owners(self, file),
            Operation::Unlock(_, seq, id, _, _) => {
                owners.push((
                    Principal::Lock(self.lock_for(&id.key, file)?.owner.clone()),
                    *seq,
                ));
            }
        }
        Ok(owners)
    }

    pub async fn sequenced<F: Vfs>(
        &mut self,
        fs: &F,
        file: FileId,
        op: Operation,
        w: &mut XdrWriter,
    ) -> Result<FileId> {
        let owners = self.owners(file, &op)?;
        let mut replay = None;
        let mut new_count = 0;
        for (p, seq) in &owners {
            self.renew(p.client())?;
            let Some((last_seq, last)) = self.history.get(p) else {
                new_count += 1;
                continue;
            };
            if *last_seq == *seq && last.file == file && last.op == op {
                replay = Some(Arc::clone(last));
            } else if next(*last_seq) != *seq {
                if let Principal::Open(owner) = p {
                    if !self.confirmed.contains(owner)
                        && self.opens.values().any(|o| &o.owner == owner)
                        && matches!(op, Operation::Open(_) | Operation::Confirm(..))
                    {
                        self.discard_unconfirmed(fs, owner).await?;
                        self.history.remove(p);
                        if matches!(op, Operation::Open(_)) {
                            continue;
                        }
                    }
                }
                return Err(Error(NFS4ERR_BAD_SEQID));
            }
        }
        if let Some(last) = replay {
            // A new LOCK updates both owners. A stale replay surviving
            // on only the open owner cannot recreate a released lock.
            if !owners.iter().all(|(p, seq)| {
                self.history
                    .get(p)
                    .is_some_and(|(n, other)| n == seq && Arc::ptr_eq(other, &last))
            }) {
                return Err(Error(NFS4ERR_BAD_SEQID));
            }
            w.write_fixed_opaque(&last.body);
            return last.result;
        }
        if self.history.len() + new_count > MAX_OWNERS {
            return Err(Error(NFS4ERR_RESOURCE));
        }
        let start = w.as_slice().len();
        let result = match &op {
            Operation::Open(args) => self.open(fs, file, args, w).await,
            Operation::Close(_, id) => self.close(fs, file, *id, w).await.map(|_| file),
            Operation::Confirm(id, _) => self.confirm_open(file, *id, w).map(|_| file),
            Operation::Downgrade(id, _, access, deny) => {
                self.downgrade(file, *id, *access, *deny, w).map(|_| file)
            }
            Operation::Lock(args) => self.lock(file, args, w).map(|_| file),
            Operation::Unlock(kind, _, id, start, len) => {
                self.unlock(file, *id, *kind, *start, *len, w).map(|_| file)
            }
        };
        // A provisional OPEN holds no durable grant until OPEN_CONFIRM.
        let provisional =
            matches!(&op, Operation::Open(args) if !self.confirmed.contains(&args.owner));
        if result.is_ok() && self.recovery.is_some() && !provisional {
            self.checkpoint().await?;
        }
        // RFC 7530 §9.1.7. Most errors *consume* the owner's seqid.
        if !matches!(
            result,
            Err(Error(
                NFS4ERR_STALE_CLIENTID
                    | NFS4ERR_STALE_STATEID
                    | NFS4ERR_BAD_STATEID
                    | NFS4ERR_BAD_SEQID
                    | NFS4ERR_BADXDR
                    | NFS4ERR_RESOURCE
                    | NFS4ERR_NOFILEHANDLE
            ))
        ) {
            let last = Arc::new(Replay {
                file,
                op,
                result,
                body: w.as_slice()[start..].to_vec(),
                when: Instant::now(),
            });
            for (owner, seq) in owners {
                self.history.insert(owner, (seq, Arc::clone(&last)));
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use localnfs_vfs::MemFs;

    async fn leased_open(state: &mut State, fs: &MemFs) -> (FileId, StateId) {
        state.clients.insert(
            1,
            Client {
                name: b"client".to_vec(),
                verifier: 2,
                confirm: 3,
                seen: Instant::now(),
            },
        );
        let mut args = XdrWriter::new();
        args.write_u32(1);
        args.write_u32(READ | WRITE);
        args.write_u32(WRITE);
        args.write_u64(1);
        args.write_string("owner");
        args.write_u32(0);
        args.write_u32(0);
        args.write_string("README.txt");
        let op = Operation::read(OP_OPEN, &mut XdrReader::new(args.as_slice())).unwrap();
        let mut out = XdrWriter::new();
        let file = state
            .sequenced(fs, fs.root_id(), op, &mut out)
            .await
            .unwrap();
        let id = StateId::read(&mut XdrReader::new(out.as_slice())).unwrap();
        (file, id)
    }

    #[tokio::test]
    async fn lease_expiry_releases_open_locks_and_retained_unlinks() {
        let mut state = State::new();
        let fs = MemFs::new();
        let (file, id) = leased_open(&mut state, &fs).await;
        let mut reply = XdrWriter::new();
        state
            .sequenced(&fs, file, Operation::Confirm(id, 2), &mut reply)
            .await
            .unwrap();
        let id = StateId::read(&mut XdrReader::new(reply.as_slice())).unwrap();
        let mut args = XdrWriter::new();
        args.write_u32(WRITE);
        args.write_bool(false);
        args.write_u64(0);
        args.write_u64(u64::MAX);
        args.write_bool(true);
        args.write_u32(3);
        id.write(&mut args);
        args.write_u32(0);
        args.write_u64(1);
        args.write_string("lock");
        let op = Operation::read(OP_LOCK, &mut XdrReader::new(args.as_slice())).unwrap();
        state
            .sequenced(&fs, file, op, &mut XdrWriter::new())
            .await
            .unwrap();
        let attr = fs.getattr(file).await.unwrap();
        let anon = StateId {
            seq: 0,
            key: [0; 12],
        };
        assert_eq!(state.io(&attr, anon, WRITE), Err(Error(NFS4ERR_LOCKED)));
        fs.remove(fs.root_id(), "README.txt").await.unwrap();
        assert!(fs.getattr(file).await.is_ok());
        state.expire_at(&fs, Instant::now() + LEASE).await;
        assert!(state.opens.is_empty() && state.locks.is_empty() && state.history.is_empty());
        assert_eq!(state.renew(1), Err(Error(NFS4ERR_EXPIRED)));
        assert_eq!(state.io(&attr, id, WRITE), Err(Error(NFS4ERR_EXPIRED)));
        assert_eq!(state.io(&attr, anon, WRITE), Ok(()));
        assert!(fs.getattr(file).await.is_err());
        assert_eq!(
            State::new().io(&attr, id, WRITE),
            Err(Error(NFS4ERR_STALE_STATEID))
        );
    }

    #[tokio::test]
    async fn renewing_a_client_does_not_keep_abandoned_provisional_opens() {
        let mut state = State::new();
        let fs = MemFs::new();
        leased_open(&mut state, &fs).await;
        let now = Instant::now() + LEASE;
        state.clients.get_mut(&1).unwrap().seen = now - Duration::from_secs(1);
        state.expire_at(&fs, now).await;
        assert!(state.opens.is_empty() && state.history.is_empty());
        assert!(state.renew(1).is_ok());
    }

    #[tokio::test]
    async fn full_range_budget_rejects_splits_without_consuming_seqid_or_memory() {
        use super::super::locks::{Range, MAX_RANGES};
        let mut state = State::new();
        let fs = MemFs::new();
        let (file, id) = leased_open(&mut state, &fs).await;
        state
            .sequenced(&fs, file, Operation::Confirm(id, 2), &mut XdrWriter::new())
            .await
            .unwrap();
        let open = state.opens[&id.key].id;
        let mut args = XdrWriter::new();
        args.write_u32(WRITE);
        args.write_bool(false);
        args.write_u64(0);
        args.write_u64(3);
        args.write_bool(true);
        args.write_u32(3);
        open.write(&mut args);
        args.write_u32(0);
        args.write_u64(1);
        args.write_string("locks");
        let op = Operation::read(OP_LOCK, &mut XdrReader::new(args.as_slice())).unwrap();
        state
            .sequenced(&fs, file, op, &mut XdrWriter::new())
            .await
            .unwrap();
        let lock = state.locks.values_mut().next().unwrap();
        let id = lock.id;
        // Manufacture only the interior of a full table. The boundary
        // operations run the real sequence, stateid and accounting checks.
        lock.ranges.extend((1..MAX_RANGES as u64).map(|n| Range {
            start: n * 4,
            end: n * 4 + 2,
            access: WRITE,
        }));
        let split = Operation::Unlock(WRITE, 1, id, 1, 1);
        assert_eq!(
            state
                .sequenced(&fs, file, split, &mut XdrWriter::new())
                .await,
            Err(Error(NFS4ERR_RESOURCE))
        );
        let held = &state.locks[&id.key];
        assert_eq!(held.id, id);
        assert_eq!(held.ranges.len(), MAX_RANGES);
        assert_eq!(held.ranges[0].end, 2);
        let all = Operation::Unlock(WRITE, 1, id, 0, u64::MAX);
        state
            .sequenced(&fs, file, all, &mut XdrWriter::new())
            .await
            .unwrap();
        let released = &state.locks[&id.key];
        assert!(released.ranges.is_empty());
        assert!(released.ranges.capacity() <= 3);
        assert_ne!(released.id, id);
    }

    #[tokio::test]
    async fn client_state_and_owner_exhaustion_leave_existing_grants_operable() {
        let mut state = State::new();
        let fs = MemFs::new();
        let (file, id) = leased_open(&mut state, &fs).await;
        let register = |state: &mut State, n: usize| {
            let mut args = XdrWriter::new();
            args.write_u64(1);
            args.write_opaque(&n.to_be_bytes());
            for _ in 0..4 {
                args.write_u32(0);
            }
            state.setclientid(&mut XdrReader::new(args.as_slice()), &mut XdrWriter::new())
        };
        for i in 1..MAX_CLIENTS {
            register(&mut state, i).unwrap();
        }
        register(&mut state, 1).unwrap();
        assert_eq!(
            register(&mut state, MAX_CLIENTS),
            Err(Error(NFS4ERR_RESOURCE))
        );
        let (seq, last) = state.history.values().next().unwrap().clone();
        for n in 1..MAX_OWNERS {
            let owner = Owner {
                client: 1,
                name: n.to_be_bytes().to_vec(),
            };
            state
                .history
                .insert(Principal::Lock(owner), (seq, last.clone()));
        }
        let mut args = XdrWriter::new();
        for word in [0, READ, 0] {
            args.write_u32(word);
        }
        args.write_u64(1);
        args.write_string("extra");
        args.write_u32(0);
        args.write_u32(0);
        args.write_string("README.txt");
        let op = Operation::read(OP_OPEN, &mut XdrReader::new(args.as_slice())).unwrap();
        assert_eq!(
            state
                .sequenced(&fs, fs.root_id(), op, &mut XdrWriter::new())
                .await,
            Err(Error(NFS4ERR_RESOURCE))
        );
        state
            .sequenced(&fs, file, Operation::Confirm(id, 2), &mut XdrWriter::new())
            .await
            .unwrap();
        let owner = state.opens[&id.key].owner.clone();
        for _ in 1..MAX_STATES {
            let lock = state.new_id().unwrap();
            state.locks.insert(
                lock.key,
                Lock {
                    id: lock,
                    open: id.key,
                    file,
                    owner: owner.clone(),
                    ranges: vec![],
                },
            );
        }
        assert_eq!(state.new_id(), Err(Error(NFS4ERR_RESOURCE)));
        let confirmed = state.opens[&id.key].id;
        state
            .sequenced(
                &fs,
                file,
                Operation::Close(3, confirmed),
                &mut XdrWriter::new(),
            )
            .await
            .unwrap();
        assert!(state.new_id().is_ok());
        state.expire_at(&fs, Instant::now() + INACTIVE_CLIENT).await;
        assert!(state.history.is_empty() && state.pending.is_empty() && state.clients.is_empty());
        register(&mut state, MAX_CLIENTS).unwrap();
    }

    #[tokio::test]
    async fn expired_and_unclaimed_shares_are_retired_durably() {
        use std::os::unix::fs::DirBuilderExt;
        let path =
            std::env::temp_dir().join(format!("nfs4-lease-{:016x}", getrandom::u64().unwrap()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        let fs = MemFs::new();
        let restart = || {
            let (recovery, _) = Recovery::load(&fs, 501, &path, b"lease").unwrap();
            let mut state = State::new();
            state.recovery = Some(recovery);
            state
        };
        let mut state = restart();
        for expire_live in [true, false] {
            let (file, id) = leased_open(&mut state, &fs).await;
            state
                .sequenced(&fs, file, Operation::Confirm(id, 2), &mut XdrWriter::new())
                .await
                .unwrap();
            if !expire_live {
                drop(state);
                state = restart();
                let until = state.recovery.as_ref().unwrap().deadline.unwrap();
                state.expire_at(&fs, until - Duration::from_millis(1)).await;
                assert!(state.in_grace());
                state.expire_at(&fs, until).await;
                assert!(!state.in_grace());
            } else {
                state.expire_at(&fs, Instant::now() + LEASE).await;
                assert!(state.opens.is_empty());
            }
            drop(state);
            state = restart();
            assert!(!state.in_grace());
        }
        drop(state);
        std::fs::remove_dir_all(path).unwrap();
    }
}
