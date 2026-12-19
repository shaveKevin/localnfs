use super::{protocol::*, Nfs4State};
use crate::xdr::{XdrReader, XdrWriter};
use localnfs_vfs::{
    FileAttr, FileType, SetAttr, SetTime, StatFs, Timestamp, Vfs, VfsError, MAX_IO,
};

// A v4.0 bitmap has defined bits in the first two words only. Ignore
// unknown attributes on GETATTR, but reject them for SETATTR and VERIFY.
pub(super) const SIZE: u64 = 1 << 4;
pub(super) const NAMED_ATTR: u64 = 1 << 7;
pub(super) const RDATTR_ERROR: u64 = 1 << 11;
const MODE: u64 = 1 << 33;
const OWNER: u64 = 1 << 36;
const GROUP: u64 = 1 << 37;
const ATIME_SET: u64 = 1 << 48;
const TIME_CREATE: u64 = 1 << 50;
const MTIME_SET: u64 = 1 << 54;
const SET_TIMES: u64 = ATIME_SET | MTIME_SET;
// EXCLUSIVE4 reports the storage attributes themselves (time_access,
// time_modify). SETATTR uses the separate write-only *_set attributes.
pub(super) const VERIFIER_TIMES: u64 = (1 << 47) | (1 << 53);
const WRITABLE: u64 = SIZE | MODE | OWNER | GROUP | SET_TIMES | TIME_CREATE;
const STATFS: u64 = (7 << 21) | (7 << 42);
const SUPPORTED: u64 = 0xfff
    | (0x1ff << 15)
    | (1 << 27)
    | (7 << 29)
    | (0x1f << 33)
    | (0xf << 42)
    | (1 << 47)
    | SET_TIMES
    | TIME_CREATE
    | (3 << 52)
    | (1 << 55);

pub(super) fn bitmap(w: &mut XdrWriter, mask: u64) {
    w.write_bitmap(&[mask as u32, (mask >> 32) as u32]);
}
fn read_mask(r: &mut XdrReader<'_>, strict: bool) -> Result<u64> {
    let mut words = r.bitmap_words()?;
    let mask = u64::from(words.next().unwrap_or_default())
        | (u64::from(words.next().unwrap_or_default()) << 32);
    if strict && (mask & !SUPPORTED != 0 || words.any(|v| v != 0)) {
        return Err(Error(NFS4ERR_ATTRNOTSUPP));
    }
    Ok(mask & SUPPORTED)
}
pub(super) fn get_mask(r: &mut XdrReader<'_>, verify: bool) -> Result<u64> {
    let mask = read_mask(r, verify)?;
    if mask & SET_TIMES != 0 || (verify && mask & RDATTR_ERROR != 0) {
        return Err(Error(NFS4ERR_INVAL));
    }
    Ok(mask)
}

pub(super) fn available(mask: u64, birthtime: Option<Timestamp>) -> u64 {
    if birthtime.is_some() {
        mask
    } else {
        mask & !TIME_CREATE
    }
}

fn read_timestamp(r: &mut XdrReader<'_>) -> Result<Timestamp> {
    let time = Timestamp {
        secs: r.read_i64()?,
        nsecs: r.read_u32()?,
    };
    if time.nsecs >= 1_000_000_000 {
        return Err(Error(NFS4ERR_INVAL));
    }
    Ok(time)
}

fn read_time(r: &mut XdrReader<'_>) -> Result<SetTime> {
    match r.read_u32()? {
        0 => Ok(SetTime::Now),
        1 => Ok(SetTime::Exact(read_timestamp(r)?)),
        _ => Err(Error(NFS4ERR_BADXDR)),
    }
}

fn write_time(w: &mut XdrWriter, t: Timestamp) {
    w.write_i64(t.secs);
    w.write_u32(t.nsecs);
}

pub(super) fn matches_time(request: Option<SetTime>, actual: Timestamp) -> bool {
    match request {
        // NTFS stores 100ns ticks. Finer client precision is rounded down.
        Some(SetTime::Exact(t)) => t.secs == actual.secs && t.nsecs / 100 == actual.nsecs / 100,
        _ => true,
    }
}

fn numeric_id(r: &mut XdrReader<'_>) -> Result<u32> {
    let raw = r.read_opaque()?;
    if raw.is_empty() || !raw.iter().all(u8::is_ascii_digit) {
        return Err(Error(NFS4ERR_BADOWNER));
    }
    std::str::from_utf8(raw)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or(Error(NFS4ERR_BADOWNER))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(super) struct Attributes {
    pub mask: u64,
    pub changes: SetAttr,
    pub birthtime: Option<Timestamp>,
    uid: Option<u32>,
    gid: Option<u32>,
}
impl Attributes {
    pub fn decode(r: &mut XdrReader<'_>) -> Result<Self> {
        Self::decode_for(r, None)
    }

    pub fn decode_for(r: &mut XdrReader<'_>, existing: Option<FileType>) -> Result<Self> {
        // Consume the full fattr4 even on semantic errors: OPEN still
        // needs its claim and open-owner seqid recorded on those errors.
        let mask = read_mask(r, true);
        let mut values = XdrReader::new(r.read_opaque()?);
        let mask = mask?;
        if mask & !WRITABLE != 0 {
            return Err(Error(NFS4ERR_INVAL));
        }
        let mut out = Self {
            mask,
            ..Self::default()
        };
        if mask & SIZE != 0 {
            out.changes.size = Some(values.read_u64()?);
        }
        if mask & MODE != 0 {
            let mode = values.read_u32()?;
            // Darwin ditto can pass the full st_mode on SETATTR. Accept
            // redundant S_IFMT bits only if the existing object matches.
            // Never let a client change file type or set unrelated bits.
            let kind = mode & !0o7777;
            if kind != 0
                && !matches!(
                    (existing, kind),
                    (Some(FileType::Regular | FileType::NamedAttr), 0o100000)
                        | (
                            Some(FileType::Directory | FileType::AttrDirectory),
                            0o040000
                        )
                        | (Some(FileType::Symlink), 0o120000)
                )
            {
                return Err(Error(NFS4ERR_INVAL));
            }
            out.changes.mode = Some(mode & 0o7777);
        }
        if mask & OWNER != 0 {
            out.uid = Some(numeric_id(&mut values)?);
        }
        if mask & GROUP != 0 {
            out.gid = Some(numeric_id(&mut values)?);
        }
        if mask & ATIME_SET != 0 {
            out.changes.atime = Some(read_time(&mut values)?);
        }
        if mask & TIME_CREATE != 0 {
            out.birthtime = Some(read_timestamp(&mut values)?);
        }
        if mask & MTIME_SET != 0 {
            out.changes.mtime = Some(read_time(&mut values)?);
        }
        if values.remaining() != 0 {
            return Err(Error(NFS4ERR_BADXDR));
        }
        Ok(out)
    }

    pub fn check_owner(self, attr: &FileAttr) -> Result<()> {
        if self.uid.is_some_and(|u| u != attr.uid) || self.gid.is_some_and(|g| g != attr.gid) {
            return Err(Error(NFS4ERR_PERM));
        }
        Ok(())
    }

    pub fn preflight(self, fs: &impl Vfs) -> Result<()> {
        let map = |e| match e {
            VfsError::Unsupported => Error(NFS4ERR_ATTRNOTSUPP),
            _ => Error::from(e),
        };
        if let Some(time) = self.birthtime {
            fs.validate_birthtime(time).map_err(map)?;
        }
        fs.validate_setattr(self.changes).map_err(map)
    }

    // Apply only after checking ownership and access. A create_file or
    // create_dir may already have installed the requested mode.
    pub async fn apply<F: Vfs>(self, fs: &F, attr: &FileAttr, created: bool) -> Result<u64> {
        self.check_owner(attr)?;
        let mut changes = self.changes;
        if created && changes.mode == Some(attr.mode & 0o7777) {
            changes.mode = None;
        }
        if created && changes.size == Some(attr.size) {
            changes.size = None;
        }
        if changes != SetAttr::default() || self.birthtime.is_some() {
            let updated = match self.birthtime {
                Some(time) => fs.setattr_with_birthtime(attr.id, changes, time).await,
                None => fs.setattr(attr.id, changes).await,
            }
            .map_err(|e| match e {
                VfsError::Unsupported => Error(NFS4ERR_ATTRNOTSUPP),
                _ => Error::from(e),
            })?;
            if updated.id != attr.id {
                return Err(Error(NFS4ERR_SERVERFAULT));
            }
            if let Some(time) = self.birthtime {
                let (current, actual) = fs.getattr_with_birthtime(attr.id).await?;
                if current.id != attr.id
                    || !actual.is_some_and(|t| matches_time(Some(SetTime::Exact(time)), t))
                {
                    return Err(Error(NFS4ERR_IO));
                }
            }
            if changes.mode.is_some_and(|m| updated.mode & 0o7777 != m)
                || changes.size.is_some_and(|s| updated.size != s)
                || !matches_time(changes.atime, updated.atime)
                || !matches_time(changes.mtime, updated.mtime)
            {
                return Err(Error(NFS4ERR_ATTRNOTSUPP));
            }
        }
        Ok(self.mask)
    }

    pub fn applied_on_error(
        self,
        before: &FileAttr,
        after: &FileAttr,
        old_birth: Option<Timestamp>,
        new_birth: Option<Timestamp>,
    ) -> u64 {
        let mut mask = 0;
        if let (Some(wanted), Some(actual)) = (self.birthtime, new_birth) {
            if new_birth != old_birth && matches_time(Some(SetTime::Exact(wanted)), actual) {
                mask |= TIME_CREATE;
            }
        }
        if self.changes.size == Some(after.size) && before.size != after.size {
            mask |= SIZE;
        }
        if self.changes.mode == Some(after.mode & 0o7777) && before.mode != after.mode {
            mask |= MODE;
        }
        if self.changes.atime.is_some()
            && matches_time(self.changes.atime, after.atime)
            && before.atime != after.atime
        {
            mask |= ATIME_SET;
        }
        if self.changes.mtime.is_some()
            && matches_time(self.changes.mtime, after.mtime)
            && before.mtime != after.mtime
        {
            mask |= MTIME_SET;
        }
        mask
    }
}

impl<F: Vfs> Nfs4State<F> {
    pub(super) async fn stat_for(&self, mask: u64) -> Result<StatFs> {
        if mask & STATFS != 0 {
            Ok(self.fs.statfs().await?)
        } else {
            Ok(StatFs::default())
        }
    }

    pub(super) async fn values(
        &self,
        attr: &FileAttr,
        mask: u64,
        stat: &StatFs,
        has_named: Option<bool>,
        birthtime: Option<Timestamp>,
    ) -> Result<XdrWriter> {
        let caps = self.fs.capabilities();
        let named_object = matches!(
            attr.file_type,
            FileType::AttrDirectory | FileType::NamedAttr
        );
        let mut w = XdrWriter::new();
        let mut remaining = mask;
        while remaining != 0 {
            let bit = remaining.trailing_zeros();
            remaining &= remaining - 1;
            match bit {
                0 => bitmap(
                    &mut w,
                    available(
                        if named_object {
                            SUPPORTED & !SET_TIMES
                        } else {
                            SUPPORTED
                        },
                        birthtime,
                    ),
                ),
                1 => w.write_u32(match attr.file_type {
                    FileType::Regular => 1,
                    FileType::Directory => 2,
                    FileType::Symlink => 5,
                    FileType::AttrDirectory => 8,
                    FileType::NamedAttr => 9,
                }),
                2 => w.write_u32(2), // FH4_VOLATILE_ANY: handles are scoped to this server instance.
                3 => w.write_u64(attr.change_id),
                4 => w.write_u64(attr.size),
                5 => w.write_bool(caps.hardlinks),
                6 => w.write_bool(caps.symlinks),
                7 => {
                    // RFC 7530 §5.8.1.8 tests the object, not merely mount support.
                    let named = caps.xattrs
                        && !named_object
                        && match has_named {
                            Some(named) => named,
                            None => self.fs.has_xattrs(attr.id).await?,
                        };
                    w.write_bool(named);
                }
                8 => {
                    w.write_u64(caps.fsid);
                    w.write_u64(0);
                }
                9 => w.write_bool(true),
                10 => w.write_u32(LEASE_SECS),
                11 => w.write_u32(NFS4_OK),
                15 => w.write_bool(!caps.read_only && !named_object),
                16 => w.write_bool(caps.case_insensitive),
                17 => w.write_bool(true), // case preserving
                18 => w.write_bool(true), // owner changes restricted
                19 => w.write_opaque(&self.handle(attr.id)),
                20 | 55 => w.write_u64(attr.id),
                21 => w.write_u64(stat.files_available),
                22 => w.write_u64(stat.files_free),
                23 => w.write_u64(stat.files),
                27 => w.write_u64(caps.max_file_size),
                29 => w.write_u32(3 * 255), // MAXNAME is in UTF-8 bytes, not UTF-16 units.
                30 | 31 => w.write_u64(MAX_IO as u64),
                33 => w.write_u32(attr.mode & 0o7777),
                34 => w.write_bool(true),
                35 => w.write_u32(attr.nlink),
                36 => w.write_string(&attr.uid.to_string()),
                37 => w.write_string(&attr.gid.to_string()),
                42 => w.write_u64(stat.available),
                43 => w.write_u64(stat.free),
                44 => w.write_u64(stat.total),
                45 => w.write_u64(attr.allocated),
                47 => write_time(&mut w, attr.atime),
                50 => write_time(&mut w, birthtime.ok_or(Error(NFS4ERR_ATTRNOTSUPP))?),
                52 => write_time(&mut w, attr.ctime),
                53 => write_time(&mut w, attr.mtime),
                _ => return Err(Error(NFS4ERR_SERVERFAULT)),
            }
        }
        Ok(w)
    }
}
