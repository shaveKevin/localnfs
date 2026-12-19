use super::{
    attrs::{bitmap, Attributes, SIZE, VERIFIER_TIMES},
    protocol::*,
    recovery::{Locks, FIRST_INDIRECT},
    state::{Owner, State, StateId},
};
use crate::xdr::{XdrReader, XdrWriter};
use localnfs_vfs::{FileId, FileType, SetAttr, SetTime, Timestamp, Vfs, VfsError};
use std::time::Instant;

#[derive(PartialEq, Eq)]
enum Create {
    None,
    Unchecked(Result<Attributes>),
    Guarded(Result<Attributes>),
    Exclusive(u64),
}

#[derive(PartialEq, Eq)]
enum Claim {
    Name(Result<Vec<u8>>),
    Previous(u32),
    DelegateCurrent(StateId, Result<Vec<u8>>),
    DelegatePrevious(Result<Vec<u8>>),
}

#[derive(PartialEq, Eq)]
pub(super) struct OpenArgs {
    pub seq: u32,
    access: u32,
    deny: u32,
    pub owner: Owner,
    how: Create,
    claim: Claim,
}
impl OpenArgs {
    pub fn read(r: &mut XdrReader<'_>) -> Result<Self> {
        let seq = r.read_u32()?;
        let access = r.read_u32()?;
        let deny = r.read_u32()?;
        let owner = Owner::read(r)?;
        let how = match r.read_u32()? {
            0 => Create::None,
            1 => match r.read_u32()? {
                0 => Create::Unchecked(Attributes::decode(r)),
                1 => Create::Guarded(Attributes::decode(r)),
                2 => Create::Exclusive(r.read_u64()?),
                _ => return Err(Error(NFS4ERR_BADXDR)),
            },
            _ => return Err(Error(NFS4ERR_BADXDR)),
        };
        if matches!(
            how,
            Create::Guarded(Err(Error(NFS4ERR_BADXDR)))
                | Create::Unchecked(Err(Error(NFS4ERR_BADXDR)))
        ) {
            return Err(Error(NFS4ERR_BADXDR));
        }
        let name = |raw: &[u8]| component(raw).map(|_| raw.to_vec());
        let claim = match r.read_u32()? {
            0 => Claim::Name(name(r.read_opaque()?)),
            1 => {
                let delegation = r.read_u32()?;
                if delegation > 2 {
                    return Err(Error(NFS4ERR_BADXDR));
                }
                Claim::Previous(delegation)
            }
            2 => Claim::DelegateCurrent(StateId::read(r)?, name(r.read_opaque()?)),
            3 => Claim::DelegatePrevious(name(r.read_opaque()?)),
            _ => return Err(Error(NFS4ERR_BADXDR)),
        };
        Ok(Self {
            seq,
            access,
            deny,
            owner,
            how,
            claim,
        })
    }
}

pub(super) struct Open {
    pub created: Instant,
    pub id: StateId,
    pub file: FileId,
    pub owner: Owner,
    pub access: u32,
    pub deny: u32,
    // One bit for each possible (share_access, share_deny) pair,
    // allowing DOWNGRADE to validate the union of a subset of OPENs.
    pub shares: u16,
    pub recoverable: bool,
    pub pending: Locks,
}

fn share(access: u32, deny: u32) -> Result<u32> {
    if !(1..=3).contains(&access) || deny > 3 {
        return Err(Error(NFS4ERR_INVAL));
    }
    Ok(access | (deny << 2))
}

// §16.16.6 permits EXCLUSIVE4 to use atime and mtime as durable storage.
// Keep all 64 bits, even on filesystems with 100ns timestamp resolution.
fn verifier_times(verifier: u64) -> (Timestamp, Timestamp) {
    let encode = |word: u32| Timestamp {
        secs: i64::from(word),
        nsecs: 753_000_000,
    };
    (encode((verifier >> 32) as u32), encode(verifier as u32))
}
async fn store_verifier<F: Vfs>(fs: &F, file: FileId, verifier: u64) -> Result<()> {
    let (atime, mtime) = verifier_times(verifier);
    fs.setattr(
        file,
        SetAttr {
            atime: Some(SetTime::Exact(atime)),
            mtime: Some(SetTime::Exact(mtime)),
            ..Default::default()
        },
    )
    .await?;
    fs.fsync(file, false).await?;
    let attr = fs.getattr(file).await?;
    if (attr.atime, attr.mtime) != (atime, mtime) {
        return Err(Error(NFS4ERR_NOTSUPP));
    }
    Ok(())
}

pub(super) async fn rollback<F: Vfs>(fs: &F, dir: FileId, name: &str, file: FileId) {
    if fs.lookup(dir, name).await == Ok(file) {
        if let Err(e) = fs.remove(dir, name).await {
            tracing::warn!(file,%e,"could not undo failed creation");
        }
    }
}

impl State {
    // CLAIM_PREVIOUS uses the current filehandle directly. It neither
    // looks up a name nor creates, truncates, or grants a delegation.
    async fn reclaim_open<F: Vfs>(
        &mut self,
        fs: &F,
        file: FileId,
        args: &OpenArgs,
        w: &mut XdrWriter,
    ) -> Result<FileId> {
        if !self.in_grace() {
            return Err(Error(NFS4ERR_NO_GRACE));
        }
        if args.how != Create::None {
            return Err(Error(NFS4ERR_INVAL));
        }
        let key = self.identity(&args.owner, file);
        let missing = Error(NFS4ERR_RECLAIM_BAD);
        let grant = self
            .recovery
            .as_ref()
            .and_then(|r| r.pending.get(&key))
            .ok_or(missing)?;
        if args.claim != Claim::Previous(0) || grant.share() != share(args.access, args.deny)? {
            return Err(missing);
        }
        if self
            .opens
            .values()
            .any(|o| o.file == file && (o.access & args.deny != 0 || o.deny & args.access != 0))
        {
            return Err(Error(NFS4ERR_RECLAIM_CONFLICT));
        }
        let write = args.access & WRITE != 0;
        if write && fs.capabilities().read_only {
            return Err(Error(NFS4ERR_ROFS));
        }
        let attr = fs.getattr(file).await?;
        if attr.id != file || attr.file_type != FileType::Regular || attr.nlink == 0 {
            return Err(missing);
        }
        if args.access & READ != 0 {
            permission(&attr, 0o400)?;
        }
        if write {
            permission(&attr, 0o200)?;
        }
        let id = self.new_id()?;
        fs.open(file, write).await?;
        // The exclusive state lock covers lookup, backend open and transfer.
        let grant = self
            .recovery
            .as_mut()
            .unwrap()
            .pending
            .remove(&key)
            .unwrap();
        self.confirmed.insert(args.owner.clone());
        self.opens.insert(
            id.key,
            Open {
                created: Instant::now(),
                id,
                file,
                owner: args.owner.clone(),
                access: args.access,
                deny: args.deny,
                shares: grant.shares,
                recoverable: true,
                pending: grant.locks,
            },
        );
        id.write(w);
        change_info(w, 0, 0);
        w.write_u32(4); // POSIX byte-range locks, no OPEN_CONFIRM.
        bitmap(w, 0);
        w.write_u32(0); // OPEN_DELEGATE_NONE
        Ok(file)
    }

    pub async fn discard_unconfirmed<F: Vfs>(&mut self, fs: &F, owner: &Owner) -> Result<()> {
        if let Some(open) = self.opens.values().find(|o| &o.owner == owner) {
            fs.close(open.file).await?;
            let key = open.id.key;
            self.opens.remove(&key);
        }
        Ok(())
    }

    pub async fn open<F: Vfs>(
        &mut self,
        fs: &F,
        dir: FileId,
        args: &OpenArgs,
        w: &mut XdrWriter,
    ) -> Result<FileId> {
        let pair = share(args.access, args.deny)?;
        let name = match &args.claim {
            Claim::Previous(_) => return self.reclaim_open(fs, dir, args, w).await,
            Claim::DelegateCurrent(..) => return Err(Error(NFS4ERR_BAD_STATEID)),
            Claim::DelegatePrevious(_) => {
                return Err(Error(if self.in_grace() {
                    NFS4ERR_RECLAIM_BAD
                } else {
                    NFS4ERR_NO_GRACE
                }))
            }
            Claim::Name(_) if self.in_grace() => return Err(Error(NFS4ERR_GRACE)),
            Claim::Name(name) => component(name.as_ref().map_err(|e| *e)?)?,
        };
        let write = args.access & WRITE != 0;
        let caps = fs.capabilities();
        if caps.read_only && (write || args.how != Create::None) {
            return Err(Error(NFS4ERR_ROFS));
        }
        let parent = fs.getattr(dir).await?;
        if !is_dir(parent.file_type) {
            return Err(Error(NFS4ERR_NOTDIR));
        }
        permission(&parent, 0o100)?;
        if parent.file_type == FileType::AttrDirectory && matches!(args.how, Create::Exclusive(_)) {
            return Err(Error(NFS4ERR_INVAL));
        }
        let attrs = match args.how {
            Create::Unchecked(result) | Create::Guarded(result) => result?,
            _ => Attributes::default(),
        };
        let needs_confirm = !self.confirmed.contains(&args.owner);
        if needs_confirm {
            self.discard_unconfirmed(fs, &args.owner).await?;
        }
        let existing = match fs.lookup(dir, name).await {
            Ok(id) => Some(id),
            Err(VfsError::NotFound) if args.how != Create::None => None,
            Err(e) => return Err(e.into()),
        };
        let mut truncate = false;
        let mut regular_file = parent.file_type == FileType::Directory;
        if let Some(file) = existing {
            if matches!(args.how, Create::Guarded(_)) {
                return Err(Error(NFS4ERR_EXIST));
            }
            let attr = fs.getattr(file).await?;
            if attr.id != file {
                return Err(Error(NFS4ERR_SERVERFAULT));
            }
            regular_file &= attr.file_type == FileType::Regular;
            if let Create::Exclusive(verifier) = args.how {
                if attr.file_type != FileType::Regular
                    || (attr.atime, attr.mtime) != verifier_times(verifier)
                {
                    return Err(Error(NFS4ERR_EXIST));
                }
            }
            regular(attr.file_type)?;
            // A repeated OPEN by this owner extends its reservation.
            // Conflicts are with reservations belonging to other owners.
            if self.opens.values().any(|o| {
                o.file == file
                    && o.owner != args.owner
                    && (o.access & args.deny != 0 || o.deny & args.access != 0)
            }) {
                return Err(Error(NFS4ERR_SHARE_DENIED));
            }
            truncate = attrs.changes.size == Some(0);
            if truncate && !write {
                return Err(Error(NFS4ERR_INVAL));
            }
            if args.access & READ != 0 {
                permission(&attr, 0o400)?;
            }
            if write {
                permission(&attr, 0o200)?;
            }
        } else {
            permission(&parent, 0o200)?;
            attrs.check_owner(&parent)?;
            if parent.file_type == FileType::AttrDirectory && attrs.birthtime.is_some() {
                return Err(Error(NFS4ERR_ATTRNOTSUPP));
            }
            attrs.preflight(fs)?;
        }
        let prior = self
            .opens
            .values()
            .find(|o| Some(o.file) == existing && o.owner == args.owner);
        let first = prior.is_none();
        let upgrade = prior.is_some_and(|o| write && o.access & WRITE == 0);
        let mut id = match prior {
            Some(o) => o.id,
            None => self.new_id()?,
        };
        let file = match existing {
            Some(id) => id,
            None => {
                fs.create_file_hint(
                    dir,
                    name,
                    attrs
                        .changes
                        .mode
                        .unwrap_or(if matches!(args.how, Create::Exclusive(_)) {
                            0o600
                        } else {
                            0o644
                        }),
                    attrs.birthtime,
                )
                .await?
            }
        };
        let mut opened = false;
        let result = async {
            if first || upgrade {
                fs.open(file, write).await?;
                opened = true;
            }
            let mut applied = 0;
            if let Create::Exclusive(verifier) = args.how {
                if existing.is_none() {
                    store_verifier(fs, file, verifier).await?;
                }
                applied = VERIFIER_TIMES;
            } else if existing.is_none() {
                // Only skip SETATTR after reading back the new inode. Keep
                // the requested bitmap and the ordinary fallback for other
                // backends or an unrepresentable timestamp.
                let mut attrs = attrs;
                let attr = if let Some(time) = attrs.birthtime {
                    let (attr, actual) = fs.getattr_with_birthtime(file).await?;
                    if actual
                        .is_some_and(|t| super::attrs::matches_time(Some(SetTime::Exact(time)), t))
                    {
                        attrs.birthtime = None;
                    }
                    attr
                } else {
                    fs.getattr(file).await?
                };
                if attr.id != file {
                    return Err(Error(NFS4ERR_SERVERFAULT));
                }
                regular_file &= attr.file_type == FileType::Regular;
                applied = attrs.apply(fs, &attr, true).await?;
            } else if truncate {
                // UNCHECKED4 ignores every other attribute on an existing file.
                let actual = fs
                    .setattr(
                        file,
                        SetAttr {
                            size: Some(0),
                            ..Default::default()
                        },
                    )
                    .await?;
                if actual.size != 0 {
                    return Err(Error(NFS4ERR_IO));
                }
                applied = SIZE;
            }
            if existing.is_none() || truncate {
                fs.sync_volume().await?;
            }
            // A plain OPEN on an existing regular file cannot modify
            // the directory while this compound holds its exclusive guard.
            let after = if existing.is_none() || truncate || !regular_file {
                fs.getattr(dir).await?.change_id
            } else {
                parent.change_id
            };
            if upgrade {
                fs.close(file).await?;
            }
            Ok((applied, after))
        }
        .await;
        let (applied, after) = match result {
            Ok(d) => d,
            Err(e) => {
                if opened {
                    if let Err(close) = fs.close(file).await {
                        tracing::warn!(file,%close,"close after failed OPEN");
                    }
                }
                if existing.is_none() {
                    rollback(fs, dir, name, file).await;
                }
                return Err(e);
            }
        };
        if !first {
            id.advance();
        }
        let open = self.opens.entry(id.key).or_insert_with(|| Open {
            created: Instant::now(),
            id,
            file,
            owner: args.owner.clone(),
            access: 0,
            deny: 0,
            shares: 0,
            recoverable: regular_file && file < FIRST_INDIRECT,
            pending: Locks::new(),
        });
        open.id = id;
        open.access |= args.access;
        open.deny |= args.deny;
        open.shares |= 1 << pair;
        id.write(w);
        change_info(w, parent.change_id, after);
        w.write_u32(if needs_confirm { 6 } else { 4 }); // POSIX locks and optional OPEN_CONFIRM
        bitmap(w, applied);
        w.write_u32(0); // OPEN_DELEGATE_NONE
        Ok(file)
    }

    pub fn confirm_open(&mut self, file: FileId, id: StateId, w: &mut XdrWriter) -> Result<()> {
        let open = self
            .opens
            .get_mut(&id.key)
            .ok_or(Error(NFS4ERR_BAD_STATEID))?;
        if open.file != file || id != open.id || !self.confirmed.insert(open.owner.clone()) {
            return Err(Error(NFS4ERR_BAD_STATEID));
        }
        open.id.advance();
        open.id.write(w);
        Ok(())
    }

    pub fn confirmed_open(&self, file: FileId, id: StateId) -> Result<&Open> {
        let open = self.open_for(&id.key, file)?;
        if !self.confirmed.contains(&open.owner) {
            return Err(Error(NFS4ERR_BAD_STATEID));
        }
        id.validate(open.id)?;
        Ok(open)
    }

    pub fn downgrade(
        &mut self,
        file: FileId,
        id: StateId,
        access: u32,
        deny: u32,
        w: &mut XdrWriter,
    ) -> Result<()> {
        let current = self.confirmed_open(file, id)?;
        let wanted = share(access, deny)?;
        let mut shares = 0;
        let mut union = 0;
        for pair in 1..16 {
            if current.shares & (1 << pair) != 0 && pair & !wanted == 0 {
                union |= pair;
                shares |= 1 << pair;
            }
        }
        if union != wanted {
            return Err(Error(NFS4ERR_INVAL));
        }
        if self
            .locks
            .values()
            .any(|l| l.open == id.key && l.ranges.iter().any(|r| r.access & access == 0))
        {
            return Err(Error(NFS4ERR_LOCKS_HELD));
        }
        let open = self
            .opens
            .get_mut(&id.key)
            .ok_or(Error(NFS4ERR_BAD_STATEID))?;
        open.shares = shares;
        open.access = access;
        open.deny = deny;
        open.pending.retain(|_, ranges| {
            ranges.retain(|r| r.access & access != 0);
            !ranges.is_empty()
        });
        open.id.advance();
        open.id.write(w);
        Ok(())
    }

    pub async fn close<F: Vfs>(
        &mut self,
        fs: &F,
        file: FileId,
        mut id: StateId,
        w: &mut XdrWriter,
    ) -> Result<()> {
        self.confirmed_open(file, id)?;
        if self
            .locks
            .values()
            .any(|l| l.open == id.key && !l.ranges.is_empty())
        {
            return Err(Error(NFS4ERR_LOCKS_HELD));
        }
        fs.close(file).await?;
        self.locks.retain(|_, l| l.open != id.key);
        self.opens.remove(&id.key);
        id.advance();
        id.write(w);
        Ok(())
    }
}
