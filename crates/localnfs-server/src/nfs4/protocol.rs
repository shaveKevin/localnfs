//! NFSv4.0 wire types and status values (RFCs 7530 and 7531).
use crate::xdr::{XdrError, XdrReader, XdrWriter};
use localnfs_vfs::{validate_name, FileAttr, FileType, VfsError};

pub const NFS4_OK: u32 = 0;
pub const NFS4ERR_PERM: u32 = 1;
pub const NFS4ERR_NOENT: u32 = 2;
pub const NFS4ERR_IO: u32 = 5;
pub const NFS4ERR_ACCESS: u32 = 13;
pub const NFS4ERR_EXIST: u32 = 17;
pub const NFS4ERR_XDEV: u32 = 18;
pub const NFS4ERR_NOTDIR: u32 = 20;
pub const NFS4ERR_ISDIR: u32 = 21;
pub const NFS4ERR_INVAL: u32 = 22;
pub const NFS4ERR_FBIG: u32 = 27;
pub const NFS4ERR_NOSPC: u32 = 28;
pub const NFS4ERR_ROFS: u32 = 30;
pub const NFS4ERR_NAMETOOLONG: u32 = 63;
pub const NFS4ERR_NOTEMPTY: u32 = 66;
pub const NFS4ERR_STALE: u32 = 70;
pub const NFS4ERR_BADHANDLE: u32 = 10001;
pub const NFS4ERR_BAD_COOKIE: u32 = 10003;
pub const NFS4ERR_NOTSUPP: u32 = 10004;
pub const NFS4ERR_TOOSMALL: u32 = 10005;
pub const NFS4ERR_SERVERFAULT: u32 = 10006;
pub const NFS4ERR_BADTYPE: u32 = 10007;
pub const NFS4ERR_SAME: u32 = 10009;
pub const NFS4ERR_DENIED: u32 = 10010;
pub const NFS4ERR_EXPIRED: u32 = 10011;
pub const NFS4ERR_LOCKED: u32 = 10012;
pub const NFS4ERR_GRACE: u32 = 10013;
pub const NFS4ERR_FHEXPIRED: u32 = 10014;
pub const NFS4ERR_SHARE_DENIED: u32 = 10015;
pub const NFS4ERR_RESOURCE: u32 = 10018;
pub const NFS4ERR_NOFILEHANDLE: u32 = 10020;
pub const NFS4ERR_MINOR_VERS_MISMATCH: u32 = 10021;
pub const NFS4ERR_STALE_CLIENTID: u32 = 10022;
pub const NFS4ERR_STALE_STATEID: u32 = 10023;
pub const NFS4ERR_OLD_STATEID: u32 = 10024;
pub const NFS4ERR_BAD_STATEID: u32 = 10025;
pub const NFS4ERR_BAD_SEQID: u32 = 10026;
pub const NFS4ERR_NOT_SAME: u32 = 10027;
pub const NFS4ERR_SYMLINK: u32 = 10029;
pub const NFS4ERR_RESTOREFH: u32 = 10030;
pub const NFS4ERR_ATTRNOTSUPP: u32 = 10032;
pub const NFS4ERR_NO_GRACE: u32 = 10033;
pub const NFS4ERR_RECLAIM_BAD: u32 = 10034;
pub const NFS4ERR_RECLAIM_CONFLICT: u32 = 10035;
pub const NFS4ERR_BADXDR: u32 = 10036;
pub const NFS4ERR_LOCKS_HELD: u32 = 10037;
pub const NFS4ERR_OPENMODE: u32 = 10038;
pub const NFS4ERR_BADOWNER: u32 = 10039;
pub const NFS4ERR_BADCHAR: u32 = 10040;
pub const NFS4ERR_BADNAME: u32 = 10041;
pub const NFS4ERR_OP_ILLEGAL: u32 = 10044;
pub const NFS4ERR_FILE_OPEN: u32 = 10046;

pub const OP_ACCESS: u32 = 3;
pub const OP_CLOSE: u32 = 4;
pub const OP_COMMIT: u32 = 5;
pub const OP_CREATE: u32 = 6;
pub const OP_DELEGPURGE: u32 = 7;
pub const OP_DELEGRETURN: u32 = 8;
pub const OP_GETATTR: u32 = 9;
pub const OP_GETFH: u32 = 10;
pub const OP_LINK: u32 = 11;
pub const OP_LOCK: u32 = 12;
pub const OP_LOCKT: u32 = 13;
pub const OP_LOCKU: u32 = 14;
pub const OP_LOOKUP: u32 = 15;
pub const OP_LOOKUPP: u32 = 16;
pub const OP_NVERIFY: u32 = 17;
pub const OP_OPEN: u32 = 18;
pub const OP_OPENATTR: u32 = 19;
pub const OP_OPEN_CONFIRM: u32 = 20;
pub const OP_OPEN_DOWNGRADE: u32 = 21;
pub const OP_PUTFH: u32 = 22;
pub const OP_PUTPUBFH: u32 = 23;
pub const OP_PUTROOTFH: u32 = 24;
pub const OP_READ: u32 = 25;
pub const OP_READDIR: u32 = 26;
pub const OP_READLINK: u32 = 27;
pub const OP_REMOVE: u32 = 28;
pub const OP_RENAME: u32 = 29;
pub const OP_RENEW: u32 = 30;
pub const OP_RESTOREFH: u32 = 31;
pub const OP_SAVEFH: u32 = 32;
pub const OP_SECINFO: u32 = 33;
pub const OP_SETATTR: u32 = 34;
pub const OP_SETCLIENTID: u32 = 35;
pub const OP_SETCLIENTID_CONFIRM: u32 = 36;
pub const OP_VERIFY: u32 = 37;
pub const OP_WRITE: u32 = 38;
pub const OP_RELEASE_LOCKOWNER: u32 = 39;
pub const OP_ILLEGAL: u32 = 10044;

pub(super) const LEASE_SECS: u32 = 90;
pub(super) const READ: u32 = 1;
pub(super) const WRITE: u32 = 2;
pub(super) type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Error(pub u32);

impl From<XdrError> for Error {
    fn from(_: XdrError) -> Self {
        Self(NFS4ERR_BADXDR)
    }
}
impl From<VfsError> for Error {
    fn from(e: VfsError) -> Self {
        Self(match e {
            VfsError::NotFound => NFS4ERR_NOENT,
            VfsError::AlreadyExists => NFS4ERR_EXIST,
            VfsError::NotADirectory => NFS4ERR_NOTDIR,
            VfsError::IsADirectory => NFS4ERR_ISDIR,
            VfsError::NotEmpty => NFS4ERR_NOTEMPTY,
            VfsError::InvalidArgument => NFS4ERR_INVAL,
            VfsError::PermissionDenied => NFS4ERR_ACCESS,
            VfsError::Io(_) => NFS4ERR_IO,
            VfsError::ReadOnly => NFS4ERR_ROFS,
            VfsError::NoSpace => NFS4ERR_NOSPC,
            VfsError::FileTooBig => NFS4ERR_FBIG,
            VfsError::NameTooLong => NFS4ERR_NAMETOOLONG,
            VfsError::Stale => NFS4ERR_STALE,
            VfsError::Unsupported => NFS4ERR_NOTSUPP,
            VfsError::Busy => NFS4ERR_FILE_OPEN,
            VfsError::BadCookie => NFS4ERR_BAD_COOKIE,
        })
    }
}

pub(super) fn boolean(r: &mut XdrReader<'_>) -> Result<bool> {
    match r.read_u32()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(Error(NFS4ERR_BADXDR)),
    }
}

pub(super) fn opaque<'a>(r: &mut XdrReader<'a>, max: usize) -> Result<&'a [u8]> {
    let bytes = r.read_opaque()?;
    if bytes.len() > max {
        return Err(Error(NFS4ERR_BADXDR));
    }
    Ok(bytes)
}

pub(super) fn component(raw: &[u8]) -> Result<&str> {
    let name = std::str::from_utf8(raw).map_err(|_| Error(NFS4ERR_INVAL))?;
    if matches!(name, "." | "..") {
        return Err(Error(NFS4ERR_BADNAME));
    }
    if name.contains(['/', '\0']) {
        return Err(Error(NFS4ERR_BADCHAR));
    }
    validate_name(name)?;
    Ok(name)
}

pub(super) fn is_dir(ty: FileType) -> bool {
    matches!(ty, FileType::Directory | FileType::AttrDirectory)
}
pub(super) fn regular(ty: FileType) -> Result<()> {
    match ty {
        FileType::Regular | FileType::NamedAttr => Ok(()),
        FileType::Symlink => Err(Error(NFS4ERR_SYMLINK)),
        _ => Err(Error(NFS4ERR_ISDIR)),
    }
}

// AUTH_SYS is restricted by the RPC layer to the owner of this export.
pub(super) fn permission(attr: &FileAttr, mask: u32) -> Result<()> {
    if attr.mode & mask == mask {
        Ok(())
    } else {
        Err(Error(NFS4ERR_ACCESS))
    }
}

pub(super) fn change_info(w: &mut XdrWriter, before: u64, after: u64) {
    // These are separate VFS queries, not an atomic change token.
    w.write_bool(false);
    w.write_u64(before);
    w.write_u64(after);
}
