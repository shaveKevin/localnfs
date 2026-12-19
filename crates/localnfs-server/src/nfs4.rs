//! Single-export NFSv4.0 (RFC 7530). Metadata-only compounds may share
//! access. Stateful and mutating compounds retain exclusive ordering across
//! share checks, VFS operations, recovery checkpoints and lease expiry.
mod attrs;
mod continuation;
mod directory;
mod locks;
mod open;
mod protocol;
mod recovery;
mod state;

use crate::{
    rpc::MAX_RECORD,
    xdr::{pad4, XdrError, XdrReader, XdrWriter},
};
use attrs::{bitmap, get_mask, Attributes};
use localnfs_vfs::{FileAttr, FileId, FileType, Vfs, VfsError, MAX_IO};
pub use protocol::*;
use state::{random, Operation, Owner, State, StateId};
use std::{
    collections::{hash_map::RandomState, HashMap},
    hash::BuildHasher,
    io,
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::sync::{RwLock, RwLockWriteGuard};

const MAX_OPS: u32 = 128;
const MAX_TAG: usize = 1024;
// Largest fixed reply is LOCK4denied with a 1024-byte owner.
// Reserve room before *executing* a potentially mutating operation.
const FIXED_REPLY: usize = 1100;

pub struct Nfs4State<F: Vfs> {
    pub fs: Arc<F>,
    state: Arc<RwLock<State>>,
    handles: Arc<FileHandles>,
    continuations: std::sync::Mutex<continuation::Continuations>,
}

type Handle = [u8; 36];

struct FileHandles {
    fsid: u64,
    write_verf: [u8; 8],
    key: RandomState,
    previous: HashMap<FileId, Handle>,
}

impl FileHandles {
    fn new(fsid: u64) -> Self {
        Self {
            fsid,
            write_verf: random(),
            key: RandomState::new(),
            previous: HashMap::new(),
        }
    }

    // Preserve only exact handles in the trusted recovery snapshot. Never
    // accept a previous incarnation's tag on an arbitrary file number.
    fn encode(&self, id: FileId) -> Handle {
        if let Some(fh) = self.previous.get(&id) {
            return *fh;
        }
        let mut fh = [0; 36];
        fh[..4].copy_from_slice(b"NFS4");
        fh[4..12].copy_from_slice(&self.fsid.to_be_bytes());
        fh[12..20].copy_from_slice(&self.write_verf);
        fh[20..28].copy_from_slice(&id.to_be_bytes());
        let tag = self.key.hash_one(&fh[..28]);
        fh[28..].copy_from_slice(&tag.to_be_bytes());
        fh
    }
}

#[derive(Default)]
struct Handles {
    current: Option<FileId>,
    saved: Option<FileId>,
    resolved: Option<(FileAttr, Option<localnfs_vfs::Timestamp>)>,
    mutated: bool,
}
impl Handles {
    fn file(&self) -> Result<FileId> {
        self.current.ok_or(Error(NFS4ERR_NOFILEHANDLE))
    }
    fn saved(&self) -> Result<FileId> {
        self.saved.ok_or(Error(NFS4ERR_NOFILEHANDLE))
    }

    async fn attr(&mut self, server: &Nfs4State<impl Vfs>) -> Result<FileAttr> {
        match self.resolved.take() {
            Some((attr, _)) => Ok(attr),
            None => server.attr(self.file()?).await,
        }
    }

    async fn metadata(
        &mut self,
        server: &Nfs4State<impl Vfs>,
    ) -> Result<(FileAttr, Option<localnfs_vfs::Timestamp>)> {
        match self.resolved.take() {
            Some(row) => Ok(row),
            None => server.metadata(self.file()?).await,
        }
    }
}

// Walk only known, side-effect-free XDR layouts. A malformed/unknown
// layout falls back to exclusive processing with normal wire errors.
// The executor independently requires &mut State for all other operations.
fn metadata_only(mut r: XdrReader<'_>, count: u32) -> std::result::Result<bool, XdrError> {
    for _ in 0..count {
        let op = r.read_u32()?;
        match op {
            OP_PUTROOTFH | OP_PUTPUBFH | OP_SAVEFH | OP_RESTOREFH | OP_GETFH | OP_LOOKUPP
            | OP_READLINK => (),
            OP_PUTFH | OP_LOOKUP | OP_SECINFO => {
                r.read_opaque()?;
            }
            OP_ACCESS => {
                r.read_u32()?;
            }
            OP_GETATTR | OP_VERIFY | OP_NVERIFY | OP_READDIR => {
                if op == OP_READDIR {
                    r.read_fixed_opaque(24)?;
                }
                let _ = r.bitmap_words()?;
                if matches!(op, OP_VERIFY | OP_NVERIFY) {
                    r.read_opaque()?;
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

impl<F: Vfs> Nfs4State<F> {
    pub fn new(fs: Arc<F>) -> Self {
        let handles = Arc::new(FileHandles::new(fs.capabilities().fsid));
        Self::start(fs, State::new(), handles)
    }

    /// Use a trusted, existing, private (0700) local directory owned by this
    /// process's effective UID, outside the export. It must be dedicated to
    /// one session and must never be copied, restored or rolled back.
    /// `identity` must uniquely identify that session and its backing storage
    /// across restarts. The backend must provide non-recycled, generation-
    /// checked FileIds. Synthetic export handles and named attributes cannot
    /// be reclaimed. Drop simulates a crash. Call [Self::shutdown] after
    /// draining for an orderly end of the session.
    pub fn with_recovery(
        fs: Arc<F>,
        owner: u32,
        directory: impl AsRef<Path>,
        identity: &[u8],
    ) -> io::Result<Self> {
        let (recovery, handles) =
            recovery::Recovery::load(fs.as_ref(), owner, directory.as_ref(), identity)?;
        let mut state = State::new();
        state.recovery = Some(recovery);
        Ok(Self::start(fs, state, handles))
    }

    pub async fn shutdown(&self) -> io::Result<()> {
        self.state.write().await.shutdown(self.fs.as_ref()).await
    }

    fn start(fs: Arc<F>, initial: State, handles: Arc<FileHandles>) -> Self {
        let state = Arc::new(RwLock::new(initial));
        // Reap orphaned VFS opens even if the only client disappeared.
        // Also check synchronously before requests, including for callers
        // that construct this service outside a Tokio runtime.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let weak_state = Arc::downgrade(&state);
            let weak_fs = Arc::downgrade(&fs);
            runtime.spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    let (Some(state), Some(fs)) = (weak_state.upgrade(), weak_fs.upgrade()) else {
                        break;
                    };
                    state.write().await.expire(fs.as_ref()).await;
                }
            });
        }
        Self {
            fs,
            state,
            handles,
            continuations: Default::default(),
        }
    }

    // Opaque, volume- and incarnation-scoped handles. A keyed tag prevents
    // changing an inode number to bypass a component lookup.
    fn handle(&self, id: FileId) -> Handle {
        self.handles.encode(id)
    }
    async fn resolve(&self, fh: &[u8]) -> Result<(FileAttr, Option<localnfs_vfs::Timestamp>)> {
        if fh.len() != 36
            || &fh[..4] != b"NFS4"
            || fh[4..12] != self.fs.capabilities().fsid.to_be_bytes()
        {
            return Err(Error(NFS4ERR_BADHANDLE));
        }
        let id = u64::from_be_bytes(
            fh[20..28]
                .try_into()
                .map_err(|_| Error(NFS4ERR_BADHANDLE))?,
        );
        if fh != self.handle(id) {
            if fh[12..20] != self.handles.write_verf {
                return Err(Error(NFS4ERR_FHEXPIRED));
            }
            return Err(Error(NFS4ERR_BADHANDLE));
        }
        self.metadata(id).await
    }
    async fn attr(&self, id: FileId) -> Result<FileAttr> {
        match self.fs.getattr(id).await {
            Ok(a) if a.id == id => Ok(a),
            Ok(_) => Err(Error(NFS4ERR_SERVERFAULT)),
            Err(VfsError::NotFound) => Err(Error(NFS4ERR_STALE)),
            Err(e) => Err(e.into()),
        }
    }
    async fn metadata(&self, id: FileId) -> Result<(FileAttr, Option<localnfs_vfs::Timestamp>)> {
        match self.fs.getattr_with_birthtime(id).await {
            Ok((attr, birth)) if attr.id == id => Ok((attr, birth)),
            Ok(_) => Err(Error(NFS4ERR_SERVERFAULT)),
            Err(VfsError::NotFound) => Err(Error(NFS4ERR_STALE)),
            Err(e) => Err(e.into()),
        }
    }
    fn writable(&self) -> Result<()> {
        if self.fs.capabilities().read_only {
            return Err(Error(NFS4ERR_ROFS));
        }
        Ok(())
    }

    pub async fn handle_compound(
        &self,
        r: &mut XdrReader<'_>,
        w: &mut XdrWriter,
    ) -> std::result::Result<(), XdrError> {
        self.compound(r, w).await.map(|_| ())
    }

    pub(crate) async fn online(&self) -> bool {
        self.state.read().await.check_service().is_ok()
    }

    // Tell the transport whether an unsequenced mutation ran. Even an
    // error later in this COMPOUND must not cause a second REMOVE, etc.
    pub(crate) async fn compound(
        &self,
        r: &mut XdrReader<'_>,
        w: &mut XdrWriter,
    ) -> std::result::Result<bool, XdrError> {
        let tag = r.read_opaque()?;
        let minor = r.read_u32()?;
        let count = r.read_u32()?;
        if tag.len() > MAX_TAG {
            return Err(XdrError::LengthTooLarge(tag.len()));
        }
        let header = w.as_slice().len() + 12 + pad4(tag.len());
        if header + 12 > MAX_RECORD {
            return Err(XdrError::LengthTooLarge(header));
        }
        // Reject oversized arrays before an otherwise valid prefix can
        // modify the volume or consume an owner's sequence number.
        if minor != 0 || count > MAX_OPS {
            w.write_u32(if minor != 0 {
                NFS4ERR_MINOR_VERS_MISMATCH
            } else {
                NFS4ERR_RESOURCE
            });
            w.write_opaque(tag);
            w.write_u32(0);
            return Ok(false);
        }
        let profiling = tracing::enabled!(target: "localnfs_perf", tracing::Level::TRACE);
        let started = profiling.then(std::time::Instant::now);
        let mut writer;
        let reader;
        let (mut state, service) = if metadata_only(r.clone(), count).unwrap_or(false) {
            // The first reader can do the normal synchronous lease sweep.
            // Readers joining an in-progress batch need no lease access.
            reader = if let Ok(mut guard) = self.state.try_write() {
                guard.expire(self.fs.as_ref()).await;
                RwLockWriteGuard::downgrade(guard)
            } else {
                self.state.read().await
            };
            (None, reader.check_service())
        } else {
            writer = self.state.write().await;
            writer.expire(self.fs.as_ref()).await;
            let service = writer.check_service();
            (Some(&mut *writer), service)
        };
        let mut fh = Handles::default();
        if let Some(at) = started {
            tracing::trace!(target: "localnfs_perf", lock_us = at.elapsed().as_micros() as u64, "compound");
        }
        // Reserve the status/count fields in the RPC buffer. In particular
        // a 1 MiB READ no longer copies its payload through two more writers.
        let start = w.as_slice().len();
        w.write_u32(0);
        w.write_opaque(tag);
        w.write_u32(0);
        let mut status = NFS4_OK;
        let mut completed = 0;
        for _ in 0..count {
            let raw = r.read_u32();
            let op = match raw {
                Ok(op @ OP_ACCESS..=OP_RELEASE_LOCKOWNER) => op,
                _ => OP_ILLEGAL,
            };
            let available = MAX_RECORD - w.as_slice().len();
            // Include this result's header plus space for a following
            // failed operation, including SETATTR's required bitmap.
            let budget = available.saturating_sub(8 + 12);
            w.write_u32(op);
            w.write_u32(0);
            let body = w.as_slice().len();
            let op_start = profiling.then(std::time::Instant::now);
            let outcome = if raw.is_err() {
                Err(Error(NFS4ERR_BADXDR))
            } else if op == OP_ILLEGAL {
                Err(Error(NFS4ERR_OP_ILLEGAL))
            } else if budget < FIXED_REPLY {
                Err(Error(NFS4ERR_RESOURCE))
            } else if let Err(e) = service {
                Err(e)
            } else {
                self.execute(state.as_deref_mut(), &mut fh, op, r, w, budget)
                    .await
            };
            status = outcome.err().map_or(NFS4_OK, |e| e.0);
            // A nonempty attrsset on an error means that a later retry can
            // corrupt newly written data, even on e.g. ENOSPC after truncate.
            fh.mutated |= op == OP_SETATTR && w.as_slice().len() > body + 4;
            fh.mutated |= matches!(status, NFS4_OK | NFS4ERR_IO)
                && matches!(
                    op,
                    OP_CREATE
                        | OP_REMOVE
                        | OP_LINK
                        | OP_RENAME
                        | OP_SETATTR
                        | OP_WRITE
                        | OP_RELEASE_LOCKOWNER
                );
            w.patch_u32(body - 4, status);
            if status != NFS4_OK {
                if op == OP_SETATTR {
                    if w.as_slice().len() == body {
                        w.write_bitmap(&[]);
                    }
                } else if !(matches!(op, OP_LOCK | OP_LOCKT) && status == NFS4ERR_DENIED) {
                    w.truncate(body);
                }
            }
            tracing::debug!(op, status, "NFSv4.0");
            if let Some(at) = op_start {
                tracing::trace!(target: "localnfs_perf", op, status,
                    op_us = at.elapsed().as_micros() as u64, "operation");
            }
            completed += 1;
            if status != NFS4_OK {
                break;
            }
        }
        w.patch_u32(start, status);
        w.patch_u32(header - 4, completed);
        Ok(fh.mutated)
    }

    async fn execute(
        &self,
        state: Option<&mut State>,
        fh: &mut Handles,
        op: u32,
        r: &mut XdrReader<'_>,
        w: &mut XdrWriter,
        budget: usize,
    ) -> Result<()> {
        let fs = self.fs.as_ref();
        // PUTFH has already checked liveness under this compound's guard.
        // Only an immediately following consumer may use that snapshot.
        if !matches!(
            op,
            OP_GETATTR
                | OP_VERIFY
                | OP_NVERIFY
                | OP_ACCESS
                | OP_READ
                | OP_WRITE
                | OP_COMMIT
                | OP_SETATTR
                | OP_LOCKT
                | OP_READLINK
        ) {
            fh.resolved = None;
        }
        match op {
            OP_PUTROOTFH | OP_PUTPUBFH => fh.current = Some(fs.root_id()),
            OP_PUTFH => {
                let row = self.resolve(r.read_opaque()?).await?;
                fh.current = Some(row.0.id);
                fh.resolved = Some(row);
            }
            OP_GETFH => w.write_opaque(&self.handle(fh.file()?)),
            OP_SAVEFH => fh.saved = Some(fh.file()?),
            OP_RESTOREFH => fh.current = Some(fh.saved.ok_or(Error(NFS4ERR_RESTOREFH))?),
            OP_LOOKUP | OP_SECINFO => {
                let name = component(r.read_opaque()?)?;
                let parent = self.directory(fh.file()?, 0o100).await?;
                let file = fs.lookup(parent.id, name).await?;
                if op == OP_LOOKUP {
                    fh.current = Some(file);
                } else {
                    w.write_u32(1);
                    w.write_u32(1);
                } // AUTH_SYS
            }
            OP_LOOKUPP => {
                let file = fh.file()?;
                if file == fs.root_id() {
                    return Err(Error(NFS4ERR_NOENT));
                }
                self.directory(file, 0o100).await?;
                fh.current = Some(fs.parent_of(file).await?);
            }
            OP_GETATTR | OP_VERIFY | OP_NVERIFY => {
                let request = get_mask(r, op != OP_GETATTR)?;
                let (attr, birth) = fh.metadata(self).await?;
                let mask = attrs::available(request, birth);
                if mask != request && op != OP_GETATTR {
                    return Err(Error(NFS4ERR_ATTRNOTSUPP));
                }
                let stat = self.stat_for(mask).await?;
                let vals = self.values(&attr, mask, &stat, None, birth).await?;
                if op == OP_GETATTR {
                    bitmap(w, mask);
                    w.write_opaque(vals.as_slice());
                } else {
                    let expected = r.read_opaque()?;
                    if expected.len() % 4 != 0 {
                        return Err(Error(NFS4ERR_BADXDR));
                    }
                    let same = expected == vals.as_slice();
                    if !same && op == OP_VERIFY {
                        return Err(Error(NFS4ERR_NOT_SAME));
                    }
                    if same && op == OP_NVERIFY {
                        return Err(Error(NFS4ERR_SAME));
                    }
                }
            }
            OP_ACCESS => {
                let requested = r.read_u32()?;
                if requested & !0x3f != 0 {
                    return Err(Error(NFS4ERR_INVAL));
                }
                let attr = fh.attr(self).await?;
                let dir = is_dir(attr.file_type);
                let supported = requested & if dir { 0x1f } else { 0x2d };
                let mut allowed = 0;
                if attr.mode & 0o400 != 0 {
                    allowed |= 1;
                }
                if attr.mode & 0o100 != 0 {
                    allowed |= if dir { 2 } else { 32 };
                }
                if !fs.capabilities().read_only
                    && attr.mode & 0o200 != 0
                    && (!dir || allowed & 2 != 0)
                {
                    allowed |= 4 | 8 | 16;
                }
                w.write_u32(supported);
                w.write_u32(supported & allowed);
            }
            OP_READDIR => self.readdir(fh.file()?, r, w, budget).await?,
            OP_READLINK => {
                let file = fh.file()?;
                if fh.attr(self).await?.file_type != FileType::Symlink {
                    return Err(Error(NFS4ERR_INVAL));
                }
                let target = fs.readlink(file).await?;
                if target.len() > budget - 4 || target.len() > MAX_IO {
                    return Err(Error(NFS4ERR_RESOURCE));
                }
                w.write_string(&target);
            }
            _ => {
                let state = state.ok_or(Error(NFS4ERR_SERVERFAULT))?;
                return self.execute_exclusive(state, fh, op, r, w, budget).await;
            }
        }
        Ok(())
    }

    async fn execute_exclusive(
        &self,
        state: &mut State,
        fh: &mut Handles,
        op: u32,
        r: &mut XdrReader<'_>,
        w: &mut XdrWriter,
        budget: usize,
    ) -> Result<()> {
        let fs = self.fs.as_ref();
        state.check_service()?;
        if state.in_grace()
            && matches!(
                op,
                OP_READ
                    | OP_WRITE
                    | OP_SETATTR
                    | OP_CREATE
                    | OP_REMOVE
                    | OP_RENAME
                    | OP_LINK
                    | OP_LOCKT
            )
        {
            return Err(Error(NFS4ERR_GRACE));
        }
        match op {
            OP_SETCLIENTID => state.setclientid(r, w)?,
            OP_SETCLIENTID_CONFIRM => {
                state
                    .confirm_client(fs, r.read_u64()?, r.read_u64()?)
                    .await?
            }
            OP_RENEW => state.renew(r.read_u64()?)?,
            OP_RELEASE_LOCKOWNER => state.release_owner(Owner::read(r)?).await?,
            OP_LOCKT => {
                let file = fh.file()?;
                regular(fh.attr(self).await?.file_type)?;
                state.lock_test(file, r, w)?;
            }
            OP_OPEN | OP_OPEN_CONFIRM | OP_OPEN_DOWNGRADE | OP_CLOSE | OP_LOCK | OP_LOCKU => {
                let args = Operation::read(op, r)?;
                fh.current = Some(state.sequenced(fs, fh.file()?, args, w).await?);
            }
            OP_OPENATTR => {
                let create = boolean(r)?;
                if create && state.in_grace() {
                    return Err(Error(NFS4ERR_GRACE));
                }
                let file = fh.file()?;
                if !fs.capabilities().xattrs {
                    return Err(Error(NFS4ERR_NOTSUPP));
                }
                if create && fs.capabilities().read_only {
                    fh.current = Some(match fs.openattr(file, false).await {
                        Err(VfsError::NotFound) => return Err(Error(NFS4ERR_ROFS)),
                        result => result?,
                    });
                } else {
                    fh.current = Some(fs.openattr(file, create).await?);
                    if create {
                        fh.mutated = true;
                        fs.sync_volume().await?;
                    }
                }
            }
            OP_READ => {
                let id = StateId::read(r)?;
                let offset = r.read_u64()?;
                let count = (r.read_u32()? as usize).min(MAX_IO).min(budget - 8);
                let attr = fh.attr(self).await?;
                regular(attr.file_type)?;
                state.io(&attr, id, READ)?;
                // Bound read-ahead allocations to the visible range of
                // small files. The backend still decides EOF and short reads.
                let count = count.min(attr.size.saturating_sub(offset) as usize);
                let (data, eof) = if count == 0 {
                    (Vec::new(), offset >= attr.size)
                } else {
                    fs.read(attr.id, offset, count as u32).await?
                };
                if data.len() > count {
                    return Err(Error(NFS4ERR_SERVERFAULT));
                }
                w.write_bool(eof);
                w.write_opaque(&data);
            }
            OP_WRITE => {
                let id = StateId::read(r)?;
                let offset = r.read_u64()?;
                let stable = r.read_u32()?;
                let data = r.read_opaque()?;
                if stable > 2 || data.len() > MAX_IO {
                    return Err(Error(NFS4ERR_INVAL));
                }
                let attr = fh.attr(self).await?;
                regular(attr.file_type)?;
                state.io(&attr, id, WRITE)?;
                self.writable()?;
                if !data.is_empty()
                    && offset
                        .checked_add(data.len() as u64)
                        .is_none_or(|n| n > fs.capabilities().max_file_size)
                {
                    return Err(Error(NFS4ERR_FBIG));
                }
                let count = if data.is_empty() {
                    0
                } else {
                    let count = fs.write(attr.id, offset, data).await?;
                    // The durability barrier can still fail (e.g. ENOSPC).
                    fh.mutated = true;
                    count
                };
                if count as usize > data.len() || (count == 0 && !data.is_empty()) {
                    return Err(Error(NFS4ERR_IO));
                }
                if stable != 0 {
                    fs.fsync(attr.id, stable == 1).await?;
                }
                w.write_u32(count);
                w.write_u32(stable);
                w.write_fixed_opaque(&self.handles.write_verf);
            }
            OP_COMMIT => {
                let offset = r.read_u64()?;
                let count = r.read_u32()?;
                offset
                    .checked_add(count.into())
                    .ok_or(Error(NFS4ERR_INVAL))?;
                let file = fh.file()?;
                regular(fh.attr(self).await?.file_type)?;
                self.writable()?;
                fs.fsync(file, false).await?;
                w.write_fixed_opaque(&self.handles.write_verf);
            }
            OP_CREATE => fh.current = Some(self.create(fh.file()?, r, w).await?),
            OP_REMOVE | OP_LINK | OP_RENAME => self.mutate_directory(fh, op, r, w).await?,
            OP_SETATTR => {
                let id = StateId::read(r)?;
                let (attr, birth) = fh.metadata(self).await?;
                let attrs = Attributes::decode_for(r, Some(attr.file_type))?;
                if attrs.birthtime.is_some() && birth.is_none() {
                    return Err(Error(NFS4ERR_ATTRNOTSUPP));
                }
                let access = if attrs.changes.size.is_some() {
                    regular(attr.file_type)?;
                    WRITE
                } else {
                    0
                };
                state.io(&attr, id, access)?;
                if attrs.mask != 0 {
                    self.writable()?;
                }
                attrs.check_owner(&attr)?;
                attrs.preflight(fs)?;
                match attrs.apply(fs, &attr, false).await {
                    Ok(mask) => {
                        bitmap(w, mask);
                        if mask != 0 {
                            fs.sync_volume().await?;
                        }
                    }
                    Err(e) => {
                        let (applied, changed) = match self.metadata(attr.id).await {
                            Ok((after, new_birth)) => (
                                attrs.applied_on_error(&attr, &after, birth, new_birth),
                                after != attr || new_birth != birth,
                            ),
                            Err(_) => (0, true),
                        };
                        bitmap(w, applied);
                        // Truncation can succeed before a later metadata write
                        // fails. Fence any partial or unobservable change too.
                        if attrs.mask != 0 && changed {
                            fs.sync_volume().await.map_err(|_| Error(NFS4ERR_IO))?;
                            // Unknown effects need duplicate protection too.
                            if applied == 0 {
                                return Err(Error(NFS4ERR_IO));
                            }
                        }
                        return Err(e);
                    }
                }
            }
            // The export never establishes a callback path or issues
            // delegations. Still validate the mandatory XDR arguments.
            OP_DELEGPURGE => {
                r.read_u64()?;
                return Err(Error(NFS4ERR_NOTSUPP));
            }
            OP_DELEGRETURN => {
                StateId::read(r)?;
                return Err(Error(NFS4ERR_NOTSUPP));
            }
            _ => return Err(Error(NFS4ERR_OP_ILLEGAL)),
        }
        Ok(())
    }
}
