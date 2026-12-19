//! All calls here run on the thread that mounted the drive. Drive is opaque
//! and !Send. Every buffer passed to the bridge outlives its synchronous call.
mod batch;
#[cfg(test)]
mod directory_tests;
pub(crate) mod recovery;
use crate::{
    ffi::*,
    names::{Hint, NameIndex},
    Durability, MountError, MountOptions,
};

// Must match RN_SYNC_FULL, RN_SYNC_ORDERED and RN_SYNC_STEP in bridge.c.
const SYNC_FULL: i32 = 0;
const SYNC_ORDERED: i32 = 1;
const SYNC_STEP: i32 = 2;
const SYNC_WRITEBACK: i32 = 3;
use localnfs_vfs::*;
use recovery::OwnedIntent;
use std::cell::RefCell;
use std::{
    collections::HashMap,
    ffi::c_void,
    fs::File,
    io,
    os::{fd::AsRawFd, unix::fs::FileTypeExt},
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
};
use unicode_normalization::UnicodeNormalization;

pub const MAX_ATTR: usize = MAX_XATTR_SIZE as usize;
const PREFIX: &str = "LocalNFS.xattr.";
const MAX_TARGET: usize = 4096;
const TICKS: i64 = 10_000_000;
const EPOCH: i64 = 11_644_473_600;
// Leave room for the cluster rounding performed by the signed NTFS API.
pub const MAX_FILE: u64 = (1u64 << 63) - (1 << 21);

fn check(code: i32) -> VfsResult<()> {
    Err(match code {
        0 => return Ok(()),
        libc::ENOENT | libc::ENOATTR => VfsError::NotFound,
        libc::EEXIST => VfsError::AlreadyExists,
        libc::ENOTDIR => VfsError::NotADirectory,
        libc::EISDIR => VfsError::IsADirectory,
        libc::ENOTEMPTY => VfsError::NotEmpty,
        libc::EINVAL | libc::EILSEQ => VfsError::InvalidArgument,
        libc::EPERM | libc::EACCES => VfsError::PermissionDenied,
        libc::EROFS => VfsError::ReadOnly,
        libc::ENOSPC | libc::EDQUOT => VfsError::NoSpace,
        libc::EFBIG | libc::EOVERFLOW => VfsError::FileTooBig,
        libc::ENAMETOOLONG => VfsError::NameTooLong,
        libc::ESTALE => VfsError::Stale,
        libc::EOPNOTSUPP | libc::ENOTSUP | libc::ENOSYS | libc::EMLINK => VfsError::Unsupported,
        libc::EBUSY | libc::EAGAIN => VfsError::Busy,
        _ => VfsError::Io(io::Error::from_raw_os_error(code).to_string()),
    })
}

fn timestamp(raw: i64) -> Timestamp {
    Timestamp {
        secs: raw.div_euclid(TICKS) - EPOCH,
        nsecs: raw.rem_euclid(TICKS) as u32 * 100,
    }
}

fn ticks(value: Option<SetTime>, now: Timestamp) -> VfsResult<i64> {
    let t = match value {
        None => return Ok(-1),
        Some(SetTime::Now) => now,
        Some(SetTime::Exact(t)) => t,
    };
    if t.nsecs >= 1_000_000_000 || t.secs < -EPOCH {
        return Err(VfsError::InvalidArgument);
    }
    t.secs
        .checked_add(EPOCH)
        .and_then(|s| s.checked_mul(TICKS))
        .and_then(|x| x.checked_add(i64::from(t.nsecs / 100)))
        .ok_or(VfsError::InvalidArgument)
}

pub fn validate_birthtime(time: Timestamp) -> VfsResult<()> {
    ticks(Some(SetTime::Exact(time)), time).map(|_| ())
}

pub fn validate_mode(mode: u32) -> VfsResult<()> {
    if mode & !0o777 != 0 {
        return Err(VfsError::Unsupported);
    }
    Ok(())
}

pub fn validate_setattr(changes: SetAttr) -> VfsResult<()> {
    if changes.size.is_some_and(|size| size > MAX_FILE) {
        return Err(VfsError::FileTooBig);
    }
    if let Some(mode) = changes.mode {
        validate_mode(mode)?;
    }
    for time in [changes.atime, changes.mtime] {
        if let Some(SetTime::Exact(t)) = time {
            ticks(time, t)?;
        }
    }
    Ok(())
}

pub fn stream(name: &str) -> VfsResult<Name> {
    validate_name(name)?;
    if name.contains([':', '\\']) || name.chars().any(|c| c < ' ') {
        return Err(VfsError::InvalidArgument);
    }
    Name::new(&format!("{PREFIX}{name}"))
}

pub fn destination(name: &str) -> VfsResult<()> {
    validate_name(name)?;
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    let device = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    if device
        || matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
        )
        || name.ends_with(['.', ' '])
        || name.contains(['<', '>', ':', '"', '\\', '|', '?', '*'])
        || name.chars().any(|c| c < ' ')
    {
        Err(VfsError::InvalidArgument)
    } else {
        Ok(())
    }
}

#[derive(Default)]
struct OpenFile {
    count: usize,
    // Private NTFS hard link for a file unlinked while still in use.
    retained: Option<OwnedIntent>,
}

pub struct Volume {
    pub failed: bool,
    names: RefCell<NameIndex>,
    open_files: HashMap<u64, OpenFile>,
    // Only entries actually created in this mount qualify. Retain
    // sequenced IDs, never treat the name alone as evidence of staging.
    copy_stages: std::collections::VecDeque<(u64, u64, String, std::time::Instant)>,
    raw: Drive,
    // Locked descriptor must survive rn_unmount, including on startup errors.
    _journal: Option<crate::delete_log::Handle>,
    _lock: VolumeLock,
    pub root: u64,
    pub caps: Capabilities,
    options: MountOptions,
}

// flock belongs to the open file description. A concurrent process spawn
// can briefly hold a duplicate even with FD_CLOEXEC. Explicitly unlock once
// the library has finished using the file, including on failed mount/close.
struct VolumeLock(File);

impl Drop for VolumeLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // Explicit Vfs::unmount reports errors. Drop is the fallback.
            let _ = self.shutdown();
        }
    }
}

impl Volume {
    pub fn mount(file: File, options: MountOptions) -> Result<Self, MountError> {
        Self::mount_inner(file, options, false)
    }

    // Recovery has no public mount flag or worker queue. Its only caller
    // supplies a newly created, private regular file and runs synchronously.
    fn mount_inner(
        file: File,
        options: MountOptions,
        recovery_copy: bool,
    ) -> Result<Self, MountError> {
        Self::open_inner(file, options, recovery_copy, None)
    }

    pub(super) fn managed(
        file: File,
        options: MountOptions,
        log: Option<File>,
        portable: bool,
    ) -> Result<Self, MountError> {
        let mut v = Self::open_inner(file, options, false, log)?;
        if options.read_only {
            if unsafe { rn_is_dirty(v.raw) } != 0
                && !v._journal.as_ref().is_some_and(|h| h.active())
            {
                if let Some(h) = crate::delete_log::Handle::probe(v.raw, v.root)? {
                    // Reopen the same locked descriptor so all cached NTFS
                    // metadata is loaded through the validated overlay.
                    v.shutdown()
                        .map_err(|_| MountError("IO", "portable preflight failed".into()))?;
                    let mut serial = 0;
                    let mut root = 0;
                    let mut hibernated = 0;
                    let mut raw = ptr::null_mut();
                    let code = unsafe {
                        rn_mount(
                            v._lock.0.as_raw_fd(),
                            1,
                            0,
                            h.context(),
                            &mut raw,
                            &mut root,
                            &mut serial,
                            &mut hibernated,
                        )
                    };
                    if code != 0 {
                        return Err(MountError(
                            "IO",
                            "cannot verify on-volume deletion log".into(),
                        ));
                    }
                    v.raw = raw;
                    v._journal = Some(h);
                    if serial != v.caps.fsid || root != v.root {
                        return Err(MountError(
                            "IO",
                            "portable recovery identity changed".into(),
                        ));
                    }
                }
            }
        } else if portable && options.durability == Durability::Ordered {
            let h = v
                ._journal
                .as_mut()
                .ok_or_else(|| MountError("INVALID", "portable writer needs a host log".into()))?;
            v.failed = true;
            let result = h.enable(v.raw, v.root, &v._lock.0);
            v.failed = false;
            if let Err(e) = result {
                v.failed = !matches!(
                    e.raw_os_error(),
                    Some(libc::EEXIST | libc::ENOSPC | libc::EOPNOTSUPP)
                );
                return Err(MountError(
                    "DELETE_RECOVERY",
                    format!("cannot prepare fresh on-volume log: {e}"),
                ));
            }
        }
        Ok(v)
    }
    pub(super) fn with_log(
        file: File,
        options: MountOptions,
        log: File,
    ) -> Result<Self, MountError> {
        Self::open_inner(file, options, false, Some(log))
    }

    fn open_inner(
        file: File,
        options: MountOptions,
        recovery_copy: bool,
        log: Option<File>,
    ) -> Result<Self, MountError> {
        if options.read_only && options.remove_hiberfile {
            return Err(MountError(
                "INVALID",
                "read-only access cannot remove hiberfil.sys".into(),
            ));
        }
        let kind = file.metadata()?.file_type();
        if recovery_copy && (!kind.is_file() || options.read_only || options.remove_hiberfile) {
            return Err(MountError(
                "INVALID",
                "expected a fresh recovery copy".into(),
            ));
        }
        if !(kind.is_file() || kind.is_block_device() || kind.is_char_device()) {
            return Err(MountError(
                "INVALID",
                "expected a disk image or device".into(),
            ));
        }
        let fd = file.as_raw_fd();
        // Appending or write-only descriptors cannot safely service absolute NTFS offsets.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error().into());
        }
        if flags & libc::O_APPEND != 0 || flags & libc::O_ACCMODE == libc::O_WRONLY {
            return Err(MountError(
                "INVALID",
                "expected a seekable non-appending descriptor".into(),
            ));
        }
        if !options.read_only && flags & libc::O_ACCMODE != libc::O_RDWR {
            return Err(MountError(
                "READ_ONLY",
                "write access requires a writable descriptor".into(),
            ));
        }
        // flock covers other mounts in this process and aliases of the image.
        // Darwin also checks flock against the fcntl locks of ntfs-3g tools.
        if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        let lock = VolumeLock(file);
        let journal = log
            .map(|f| {
                crate::delete_log::Journal::new(f, &lock.0, options.read_only, options.uid)
                    .map(crate::delete_log::Handle::new)
            })
            .transpose()?;
        let ctx = journal.as_ref().map_or(ptr::null_mut(), |j| j.context());
        let mut raw = ptr::null_mut();
        let (mut root, mut fsid, mut hibernated) = (0, 0, 0);
        let code = unsafe {
            if recovery_copy {
                rn_mount_recovery_copy(fd, &mut raw, &mut root, &mut fsid, &mut hibernated)
            } else {
                rn_mount(
                    fd,
                    options.read_only as i32,
                    options.remove_hiberfile as i32,
                    ctx,
                    &mut raw,
                    &mut root,
                    &mut fsid,
                    &mut hibernated,
                )
            }
        };
        match code {
            0 => (),
            -1 => return Err(MountError("NOT_NTFS", "invalid NTFS boot sector".into())),
            -2 if recovery_copy => {
                return Err(MountError(
                    "DIRTY",
                    "recovery requires an inherited dirty flag and a safe NTFS log".into(),
                ))
            }
            -2 => {
                return Err(MountError(
                    "DIRTY",
                    "unclean volume or transaction log".into(),
                ))
            }
            -3 => {
                return Err(MountError(
                    "HIBERNATED",
                    "Windows hibernation or cached metadata".into(),
                ))
            }
            -5 => {
                return Err(MountError(
                    "DELETE_RECOVERY",
                    "pending on-volume deletion log requires managed read-only access".into(),
                ))
            }
            -4 => return Err(MountError("LOCKED", "BitLocker volume is locked".into())),
            e => return Err(io::Error::from_raw_os_error(e).into()),
        }
        let caps = Capabilities {
            read_only: options.read_only,
            case_insensitive: true,
            symlinks: true,
            hardlinks: true,
            xattrs: true,
            max_file_size: MAX_FILE,
            fsid,
        };
        let mut vol = Self {
            failed: false,
            names: RefCell::default(),
            open_files: HashMap::new(),
            copy_stages: Default::default(),
            raw,
            _lock: lock,
            _journal: journal,
            root,
            caps,
            options,
        };
        if !options.read_only
            && !recovery_copy
            && !vol
                .intent_streams()
                .map_err(|e| MountError("IO", format!("cannot inspect NTFS intents ({e})")))?
                .is_empty()
        {
            return Err(MountError(
                "DIRTY",
                "outstanding namespace intent, inspect read-only".into(),
            ));
        }
        if hibernated != 0 && options.remove_hiberfile {
            vol.failed = true;
            vol.remove_hiberfile().map_err(|e| {
                MountError("HIBERNATED", format!("could not remove hiberfil.sys ({e})"))
            })?;
            vol.failed = false;
        }
        Ok(vol)
    }

    fn remove_hiberfile(&self) -> VfsResult<()> {
        let (id, name) = self.resolve(self.root, "hiberfil.sys")?;
        let attr = self.stat(id)?;
        if attr.file_type != FileType::Regular || attr.nlink != 1 {
            return Err(VfsError::PermissionDenied);
        }
        self.unlink(id, self.root, &name)?;
        self.sync(None)
    }

    pub fn shutdown(&mut self) -> VfsResult<()> {
        for (id, file) in std::mem::take(&mut self.open_files) {
            if self.failed || std::thread::panicking() {
                break;
            }
            if let Some(owned) = file.retained {
                if self.release(id, owned).is_err() {
                    self.failed = true;
                }
            }
        }
        let mut clean = !self.failed
            && !std::thread::panicking()
            && (self.caps.read_only || self.intent_streams().is_ok_and(|names| names.is_empty()));
        if clean && self._journal.as_ref().is_some_and(|h| h.mirrored()) {
            // The stream must survive every failed full device flush.
            if self.sync(None).is_err()
                || self
                    ._journal
                    .as_mut()
                    .unwrap()
                    .finish(self.raw, self.root, &self._lock.0)
                    .is_err()
            {
                self.failed = true;
                clean = false;
            }
        }
        let drive = std::mem::replace(&mut self.raw, ptr::null_mut());
        check(unsafe { rn_unmount(drive, clean as i32) })
    }

    /// Write back and flush the drive cache (F_FULLFSYNC or the media
    /// equivalent). Use for publication points and the final close.
    pub fn sync(&self, id: Option<u64>) -> VfsResult<()> {
        self.sync_at(id, SYNC_FULL)
    }

    /// Write back and order all prior writes before later ones. Under
    /// [Durability::Ordered] this skips the drive cache flush; a later
    /// [Self::flush_unflushed] or close completes it. Under
    /// [Durability::Full] it is identical to [Self::sync].
    pub fn sync_ordered(&self, id: Option<u64>) -> VfsResult<()> {
        let level = match self.options.durability {
            Durability::Full => SYNC_FULL,
            Durability::Ordered => SYNC_ORDERED,
        };
        self.sync_at(id, level)
    }

    pub fn has_unflushed(&self) -> bool {
        !self.raw.is_null() && unsafe { rn_unflushed(self.raw) } != 0
    }

    /// Like [Self::sync_ordered], but on a block device also keep the order
    /// in the drive cache (a cache barrier, else a full flush). Recovery
    /// records need each step on media before the next one starts.
    pub fn sync_step(&self, id: Option<u64>) -> VfsResult<()> {
        let level = match self.options.durability {
            Durability::Full => SYNC_FULL,
            Durability::Ordered => SYNC_STEP,
        };
        self.sync_at(id, level)
    }

    /// Write the library's state back to the device descriptor without
    /// ordering it. Only for the last step of an operation whose previous
    /// state is already ordered and recoverable: the next sync, the
    /// background flush or close orders it. [Durability::Full] syncs fully.
    pub fn sync_writeback(&self, id: Option<u64>) -> VfsResult<()> {
        let level = match self.options.durability {
            Durability::Full => SYNC_FULL,
            Durability::Ordered => SYNC_WRITEBACK,
        };
        self.sync_at(id, level)
    }

    /// Complete the drive cache flush deferred by ordered syncs, if any.
    pub fn flush_unflushed(&self) -> VfsResult<()> {
        if !self.has_unflushed() {
            return Ok(());
        }
        self.sync(None)
    }

    fn sync_at(&self, id: Option<u64>, level: i32) -> VfsResult<()> {
        check(unsafe { rn_sync(self.raw, id.unwrap_or_default(), id.is_some() as i32, level) })
    }

    // The guard never leaves this worker or spans an await. The bridge
    // also invalidates the entire window before every positioned write.
    pub(super) fn metadata_reads<T>(&self, ttl_ns: u64, op: impl FnOnce(&Self) -> T) -> T {
        if ttl_ns == 0 || self.failed {
            return op(self);
        }
        struct Reset(Drive);
        impl Drop for Reset {
            fn drop(&mut self) {
                unsafe { rn_metadata_reads(self.0, 0) };
            }
        }
        unsafe { rn_metadata_reads(self.raw, ttl_ns) };
        let _reset = Reset(self.raw);
        op(self)
    }

    pub fn stats(&self) -> IoStats {
        let mut out = IoStats::default();
        // Only the serial worker can inspect its live drive.
        unsafe { rn_stats(self.raw, &mut out) };
        if let Some(h) = &self._journal {
            let (count, ns) = h.fences();
            out.barriers += count;
            out.barrier_ns += ns;
        }
        out
    }

    pub fn space(&self) -> VfsResult<StatFs> {
        let mut s = Space::default();
        unsafe { rn_space(self.raw, &mut s) };
        Ok(StatFs {
            total: s.total,
            free: s.free,
            available: s.free,
            files: s.files,
            files_free: s.files_free,
            files_available: s.files_free,
        })
    }

    pub fn open(&mut self, id: u64, write: bool) -> VfsResult<DirAttr> {
        let row = self.metadata(id, false, false)?;
        let attr = &row.attr;
        if attr.file_type == FileType::Directory {
            return Err(VfsError::IsADirectory);
        }
        if attr.file_type != FileType::Regular {
            return Err(VfsError::InvalidArgument);
        }
        if write && attr.mode & 0o222 == 0 {
            return Err(VfsError::PermissionDenied);
        }
        if self.open_files.len() >= 16_384 && !self.open_files.contains_key(&id) {
            return Err(VfsError::Busy);
        }
        let file = self.open_files.entry(id).or_default();
        file.count = file.count.checked_add(1).ok_or(VfsError::Busy)?;
        Ok(row)
    }

    pub fn close(&mut self, id: u64) -> VfsResult<()> {
        let file = self
            .open_files
            .get_mut(&id)
            .ok_or(VfsError::InvalidArgument)?;
        if file.count > 1 {
            file.count -= 1;
            return Ok(());
        }
        if let Some(owned) = self.open_files.remove(&id).and_then(|file| file.retained) {
            self.release(id, owned)?;
        }
        Ok(())
    }

    /// Ordered mode removes a closed single-name file or an (already
    /// verified) empty directory without an intent record or backup link.
    /// An interrupted native delete can leave an index inconsistency for
    /// chkdsk. A dirty drive is never silently repaired or reopened writable.
    fn direct_delete(&self, attr: &FileAttr) -> bool {
        self.options.durability == Durability::Ordered
            && match attr.file_type {
                FileType::Regular => attr.nlink == 1,
                FileType::Directory => true,
                _ => false,
            }
            && !self.open_files.contains_key(&attr.id)
    }

    /// Ordered mode moves a single-name regular file to a free name by
    /// linking the new name, then unlinking the old one, with one ordered
    /// barrier. An interruption leaves the old name, the new name or both,
    /// with the contents intact. Directories, extra links and replacements
    /// keep the recovery protocol: a directory must never gain a second name
    /// and a replaced destination must stay recoverable.
    fn direct_rename(&self, attr: &FileAttr) -> bool {
        self.options.durability == Durability::Ordered
            && attr.file_type == FileType::Regular
            && attr.nlink == 1
            && self.retained(attr.id).is_none()
    }

    fn needs_retention(&self, id: u64) -> bool {
        self.open_files
            .get(&id)
            .is_some_and(|f| f.retained.is_none())
    }

    fn retained(&self, id: u64) -> Option<&str> {
        self.open_files
            .get(&id)?
            .retained
            .as_ref()?
            .backup
            .as_deref()
    }

    pub fn stat(&self, id: u64) -> VfsResult<FileAttr> {
        self.metadata(id, false, false).map(|entry| entry.attr)
    }

    pub fn metadata(&self, id: u64, listing: bool, want_named: bool) -> VfsResult<DirAttr> {
        self.inspect(id, listing, want_named, false)
    }

    fn inspect(
        &self,
        id: u64,
        listing: bool,
        want_named: bool,
        removing: bool,
    ) -> VfsResult<DirAttr> {
        let mut i = Info::default();
        check(unsafe { rn_stat(self.raw, id, &mut i, listing as i32, removing as i32) })?;
        let file_type = match i.kind {
            4 => FileType::Directory,
            8 => FileType::Regular,
            10 => {
                i.size = self.readlink(id)?.len() as u64;
                FileType::Symlink
            }
            _ => return Err(VfsError::Unsupported),
        };
        let attr = FileAttr {
            id,
            file_type,
            size: i.size,
            allocated: i.allocated,
            nlink: i
                .nlink
                .saturating_sub(u32::from(self.retained(id).is_some())),
            mode: i.mode,
            uid: self.options.uid,
            gid: self.options.gid,
            change_id: i.ctime as u64,
            atime: timestamp(i.atime),
            mtime: timestamp(i.mtime),
            ctime: timestamp(i.ctime),
        };
        let opaque = i.opaque != 0;
        let has_named = want_named && !opaque && self.has_xattrs(id)?;
        Ok(DirAttr {
            attr,
            birthtime: Some(timestamp(i.birthtime)),
            has_named,
            opaque,
        })
    }

    pub fn parent(&self, id: u64) -> VfsResult<u64> {
        if id == self.root {
            return Ok(id);
        }
        let mut parent = 0;
        check(unsafe { rn_parent(self.raw, id, &mut parent) })?;
        Ok(parent)
    }

    pub fn setattr(
        &self,
        id: u64,
        changes: SetAttr,
        birthtime: Option<Timestamp>,
    ) -> VfsResult<FileAttr> {
        validate_setattr(changes)?;
        let size = changes.size.map_or(-1, |s| s as i64);
        let mode = changes.mode.map_or(-1, |m| m as i32);
        let now = Timestamp::now();
        let atime = ticks(changes.atime, now)?;
        let mtime = ticks(changes.mtime, now)?;
        let birthtime = ticks(birthtime.map(SetTime::Exact), now)?;
        if changes != SetAttr::default() || birthtime >= 0 {
            check(unsafe { rn_setattr(self.raw, id, size, mode, atime, mtime, birthtime) })?;
        }
        self.stat(id)
    }

    pub fn readlink(&self, id: u64) -> VfsResult<String> {
        let mut target = [0u16; MAX_TARGET];
        let mut len = 0;
        check(unsafe {
            rn_readlink(
                self.raw,
                id,
                target.as_mut_ptr(),
                MAX_TARGET as u32,
                &mut len,
            )
        })?;
        let units = target
            .get(..len as usize)
            .filter(|s| !s.is_empty() && !s.contains(&0))
            .ok_or_else(|| VfsError::Io("invalid link returned by NTFS".into()))?;
        decode(units)
    }

    pub fn read(&self, id: u64, offset: u64, count: u32) -> VfsResult<(Vec<u8>, bool)> {
        let offset = i64::try_from(offset).map_err(|_| VfsError::FileTooBig)?;
        let mut data = vec![0; (count as usize).min(MAX_IO)];
        let (mut len, mut eof) = (0, 0);
        check(unsafe {
            rn_read(
                self.raw,
                id,
                offset,
                data.as_mut_ptr(),
                data.len() as u32,
                &mut len,
                &mut eof,
            )
        })?;
        if len as usize > data.len() || !matches!(eof, 0 | 1) {
            return Err(VfsError::Io("invalid read result from NTFS".into()));
        }
        data.truncate(len as usize);
        Ok((data, eof != 0))
    }

    pub fn write(&self, id: u64, offset: u64, data: &[u8]) -> VfsResult<u32> {
        if offset > MAX_FILE - data.len() as u64 {
            return Err(VfsError::FileTooBig);
        }
        let mut written = 0;
        check(unsafe {
            rn_write(
                self.raw,
                id,
                offset as i64,
                data.as_ptr(),
                data.len() as u32,
                &mut written,
            )
        })?;
        if written as usize > data.len() || written == 0 && !data.is_empty() {
            return Err(VfsError::Io("invalid write result from NTFS".into()));
        }
        Ok(written)
    }

    // Keep the index case-sensitive to retain spelling. Fall back to canonical
    // NFC plus the volume's own $UpCase collation, never locale conversion.
    fn key(&self, name: &str) -> Vec<u16> {
        let mut key = Vec::with_capacity(name.len());
        if name.is_ascii() {
            key.extend(name.bytes().map(u16::from));
        } else {
            for ch in name.nfc() {
                key.extend_from_slice(ch.encode_utf16(&mut [0; 2]));
            }
        }
        unsafe { rn_upcase(self.raw, key.as_mut_ptr(), key.len() as u32) };
        key
    }

    fn exact(&self, parent: u64, name: &str) -> VfsResult<u64> {
        let name = Name::new(name)?;
        let mut id = 0;
        check(unsafe { rn_lookup(self.raw, parent, &name, &mut id) })?;
        Ok(id)
    }

    // Only for non-mutating client probes. A published directory token
    // covers the full index, including DOS names. Possible hits, evictions,
    // collisions and the protected root still take the live lookup path.
    // Never authorize a create, rename or unlink from a negative hint.
    pub(super) fn lookup(&self, parent: u64, name: &str) -> VfsResult<u64> {
        if parent != self.root {
            let mut names = self.names.borrow_mut();
            if let Some(token) = names.token(parent) {
                let key = names.key(token, &self.key(name));
                if matches!(names.get(key), Hint::Absent) {
                    Name::new(name)?;
                    return Err(VfsError::NotFound);
                }
            }
        }
        self.resolve(parent, name).map(|pair| pair.0)
    }

    pub fn resolve(&self, parent: u64, name: &str) -> VfsResult<(u64, String)> {
        if parent == self.root
            && matches!(
                name.to_ascii_uppercase().as_str(),
                "$MFT"
                    | "$MFTMIRR"
                    | "$LOGFILE"
                    | "$VOLUME"
                    | "$ATTRDEF"
                    | "$BITMAP"
                    | "$BOOT"
                    | "$BADCLUS"
                    | "$SECURE"
                    | "$UPCASE"
                    | "$EXTEND"
            )
        {
            return Err(VfsError::PermissionDenied);
        }
        match self.exact(parent, name) {
            Ok(id) if parent == self.root && self.retained(id) == Some(name) => {
                return Err(VfsError::PermissionDenied)
            }
            Ok(id) => return Ok((id, name.into())),
            Err(VfsError::NotFound) => (),
            Err(e) => return Err(e),
        }
        let key = self.key(name);
        let mut names = self.names.borrow_mut();
        let current = names.token(parent);
        let token = current.unwrap_or_else(|| names.begin());
        let wanted = names.key(token, &key);
        if current.is_some() {
            let hint = names.get(wanted);
            match hint {
                Hint::Absent => return Err(VfsError::NotFound),
                // Compare the actual folded key even on a hash hit. Resolve
                // the exact spelling again for a live, sequenced MFT ref.
                Hint::Unique(entry) | Hint::Dos(entry) if self.key(entry) == key => {
                    match self.exact(parent, entry) {
                        Ok(id) if parent == self.root && self.retained(id) == Some(entry) => {
                            return Err(VfsError::PermissionDenied)
                        }
                        Ok(_) if matches!(hint, Hint::Dos(_)) => {
                            return Err(VfsError::AlreadyExists)
                        }
                        Ok(id) => return Ok((id, entry.to_string())),
                        Err(VfsError::NotFound) => (),
                        Err(e) => return Err(e),
                    }
                }
                _ => (),
            }
        }
        let mut bucket = Hint::Absent;
        let mut found = None;
        self.visit(parent, false, |entry, id, _, dos| {
            let folded = self.key(entry);
            let hash = names.key(token, &folded);
            if hash == wanted {
                // Include *all* colliding names, even if their keys differ.
                bucket.observe(entry, dos);
            } else if current.is_none() {
                names.inserted(hash, entry, dos);
            }
            if folded == key {
                if parent == self.root && self.retained(id) == Some(entry) {
                    return Err(VfsError::PermissionDenied);
                }
                // A POSIX-created directory may already contain two equivalent
                // entries. Never silently choose one for a destructive operation.
                if found.is_some() || dos {
                    return Err(VfsError::AlreadyExists);
                }
                found = Some((id, entry.to_owned()));
            }
            Ok(false)
        })?;
        names.put(wanted, bucket);
        if current.is_none() {
            names.publish(parent, token);
        }
        found.ok_or(VfsError::NotFound)
    }

    fn vacant(&self, parent: u64, name: &str) -> VfsResult<()> {
        match self.resolve(parent, name) {
            Ok(_) => Err(VfsError::AlreadyExists),
            Err(VfsError::NotFound) => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub(super) fn record_stage(&mut self, parent: u64, id: u64, name: &str) {
        if name
            .strip_prefix(".BC.T_")
            .is_some_and(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        {
            if self.copy_stages.len() == 128 {
                self.copy_stages.pop_front();
            }
            self.copy_stages
                .push_back((parent, id, name.to_owned(), std::time::Instant::now()));
        }
    }

    // Darwin copyfile stages names briefly between OPEN and RENAME.
    // Keep exact lookups and all mutation checks live. After the short
    // publication window even an abandoned stage is enumerable.
    fn staging_copy(&self, parent: u64, id: u64, name: &str) -> bool {
        name.starts_with(".BC.T_")
            && self.copy_stages.iter().rev().any(|(p, i, n, t)| {
                (*p, *i, n.as_str()) == (parent, id, name)
                    && t.elapsed() < std::time::Duration::from_millis(750)
            })
    }

    pub fn entries(
        &self,
        parent: u64,
        cookie: u64,
        limit: usize,
    ) -> VfsResult<(Vec<DirEntry>, bool)> {
        let mut entries = Vec::new();
        let mut seen = cookie == 0;
        let mut eof = true;
        if limit == 0 {
            return Err(VfsError::InvalidArgument);
        }
        let pos = match cookie {
            0 => 0,
            5..=0x7fff_ffff_ffff_ffff => cookie - 3,
            _ => return Err(VfsError::BadCookie),
        };
        self.visit_from(parent, false, pos, |name, id, pos, dos| {
            if dos || (parent == self.root && self.retained(id) == Some(name)) {
                return Ok(false);
            }
            if !seen {
                seen = cookie == pos;
                return Ok(false);
            }
            if self.staging_copy(parent, id, name) {
                return Ok(false);
            }
            if entries.len() == limit.min(4096) {
                eof = false;
                return Ok(true);
            }
            entries.push(DirEntry {
                id,
                name: name.into(),
                cookie: pos,
            });
            Ok(false)
        })?;
        if !seen {
            return Err(VfsError::BadCookie);
        }
        Ok((entries, eof))
    }

    pub fn create(
        &self,
        parent: u64,
        name: &str,
        dir: bool,
        mode: u32,
        target: &str,
        birthtime: Option<Timestamp>,
    ) -> VfsResult<u64> {
        let birthtime = match birthtime {
            Some(time) => ticks(Some(SetTime::Exact(time)), time)?,
            None => -1,
        };
        self.vacant(parent, name)?;
        let component = Name::new(name)?;
        let mut id = 0;
        let target: Vec<_> = target.encode_utf16().collect();
        if target.len() > MAX_TARGET {
            return Err(VfsError::NameTooLong);
        }
        let result = check(unsafe {
            rn_create(
                self.raw,
                parent,
                &component,
                dir as i32,
                (mode & 0o777) as i32,
                target.as_ptr(),
                target.len() as i32,
                birthtime,
                &mut id,
            )
        });
        self.inserted(parent, name, result)?;
        Ok(id)
    }

    fn add_link(&self, id: u64, parent: u64, name: &str) -> VfsResult<()> {
        let component = Name::new(name)?;
        let result = check(unsafe { rn_link(self.raw, id, parent, &component) });
        self.inserted(parent, name, result)
    }

    fn inserted(&self, parent: u64, name: &str, result: VfsResult<()>) -> VfsResult<()> {
        let mut names = self.names.borrow_mut();
        if let Some(token) = names.token(parent) {
            let key = names.key(token, &self.key(name));
            if result.is_ok() {
                // ntfs_create and ntfs_link add one POSIX name, no DOS alias.
                names.inserted(key, name, false);
            } else {
                // The native call may have changed the index before failing.
                names.put(key, Hint::Scan);
            }
        }
        result
    }

    pub fn link(&self, id: u64, parent: u64, name: &str) -> VfsResult<()> {
        if self.stat(id)?.file_type == FileType::Directory {
            return Err(VfsError::PermissionDenied);
        }
        self.vacant(parent, name)?;
        self.add_link(id, parent, name)
    }

    fn unlink(&self, id: u64, parent: u64, name: &str) -> VfsResult<()> {
        self.unlink_inner(id, parent, name, false)
    }
    fn unlink_inner(&self, id: u64, parent: u64, name: &str, direct: bool) -> VfsResult<()> {
        let component = Name::new(name)?;
        check(unsafe { rn_unlink(self.raw, id, parent, &component, direct.into()) })?;
        match self.exact(parent, name) {
            Err(VfsError::NotFound) => {
                let mut names = self.names.borrow_mut();
                if let Some(token) = names.token(parent) {
                    let key = names.key(token, &self.key(name));
                    names.removed(key, name);
                }
                Ok(())
            }
            _ => Err(VfsError::Io("could not verify NTFS link removal".into())),
        }
    }

    pub fn remove(&mut self, parent: u64, name: &str) -> VfsResult<RemoveScope> {
        self.remove_inner(parent, name, false)?
            .ok_or(VfsError::Stale)
    }

    // Only the exclusive worker can hold an unacknowledged group. None
    // means no mutation: fence the preceding prefix and retry normally.
    pub(super) fn try_group_remove(
        &mut self,
        parent: u64,
        name: &str,
    ) -> VfsResult<Option<RemoveScope>> {
        self.remove_inner(parent, name, true)
    }

    fn remove_inner(
        &mut self,
        parent: u64,
        name: &str,
        grouped: bool,
    ) -> VfsResult<Option<RemoveScope>> {
        // Never span jobs or await points. The C bridge discards entries
        // before the first write, so even post-unlink verification is cold.
        struct UnlinkReads(Drive);
        impl Drop for UnlinkReads {
            fn drop(&mut self) {
                unsafe { rn_remove_reads(self.0, 0) };
            }
        }
        let reads = (self.options.durability == Durability::Ordered).then(|| {
            unsafe { rn_remove_reads(self.raw, 1) };
            UnlinkReads(self.raw)
        });
        let (id, name) = self.resolve(parent, name)?;
        let attr = self.inspect(id, false, false, true)?.attr;
        if grouped && (attr.file_type != FileType::Regular || !self.direct_delete(&attr)) {
            return Ok(None);
        }
        if attr.file_type == FileType::Directory {
            self.names.borrow_mut().forget(id);
        }
        if attr.nlink + u32::from(self.retained(id).is_some()) >= 1024 {
            return Err(VfsError::Unsupported);
        }
        if self.direct_delete(&attr) {
            // rn_unlink checks the live index, sequenced parent and all
            // FILE_NAME links immediately before the first write. No intent
            // or backup step intervenes here to require a second preflight.
            // The caller asked for this object to disappear and nothing else
            // depends on it, so skip the intent record and backup link.
            let result = self.unlink_inner(id, parent, &name, true).and_then(|()| {
                if grouped {
                    Ok(())
                } else {
                    self.sync_ordered(None)
                }
            });
            if matches!(result, Err(VfsError::Io(_))) {
                // A partial native unlink leaves an unknown index state.
                self.failed = true;
            }
            return result.map(|()| Some(RemoveScope::Single { id, name }));
        }
        drop(reads); // No reuse during intent logging, backup or recovery.
        self.verify_link(id, parent, &name)?;
        let owned = self.begin(id, parent, &name, 0, "", None)?;
        self.backup(id, &owned)?;
        self.unlink(id, parent, &name)?;
        self.barrier("removed")?;
        if self.needs_retention(id) {
            self.retain(id, owned);
        } else {
            self.release(id, owned)?;
        }
        Ok(Some(RemoveScope::MayTouchRoot))
    }

    fn check_move(&self, id: u64, mut parent: u64) -> VfsResult<()> {
        let mut seen = std::collections::HashSet::new();
        while parent != self.root {
            if id == parent || !seen.insert(parent) {
                return Err(VfsError::InvalidArgument);
            }
            parent = self.parent(parent)?;
        }
        Ok(())
    }

    fn backup(&self, id: FileId, owned: &OwnedIntent) -> VfsResult<()> {
        let name = owned.backup.as_deref().ok_or(VfsError::Stale)?;
        self.add_link(id, self.root, name)?;
        self.barrier("backup")?;
        self.verify_link(id, self.root, name)
    }

    fn retain(&mut self, id: FileId, owned: OwnedIntent) {
        self.open_files.get_mut(&id).unwrap().retained = Some(owned);
        self.failed = false;
    }

    fn release(&mut self, id: FileId, owned: OwnedIntent) -> VfsResult<()> {
        self.failed = true;
        self.verify_intent(&owned)?;
        let name = owned.backup.as_deref().ok_or(VfsError::Stale)?;
        self.unlink(id, self.root, name)?;
        self.barrier("released")?;
        self.complete(owned)
    }

    pub fn rename(&mut self, from: u64, old: &str, to: u64, new: &str) -> VfsResult<()> {
        let (src, old) = self.resolve(from, old)?;
        let attr = self.stat(src)?;
        let dir = attr.file_type == FileType::Directory;
        if dir {
            self.check_move(src, to)?;
        }
        let mut saved = None;
        match self.resolve(to, new) {
            Ok((dst, original)) if dst == src => {
                // Different hard links to the same inode are a no-op. A change
                // of spelling alone still needs to update the directory index.
                if from != to || old != original || old == new {
                    return Ok(());
                }
            }
            Ok((dst, original)) => {
                let target = self.stat(dst)?;
                let dst_dir = target.file_type == FileType::Directory;
                if dir && !dst_dir {
                    return Err(VfsError::NotADirectory);
                }
                if !dir && dst_dir {
                    return Err(VfsError::IsADirectory);
                }
                if dst_dir {
                    check(unsafe { rn_check_empty(self.raw, dst) })?;
                    self.names.borrow_mut().forget(dst);
                }
                if target.nlink >= 1024 {
                    return Err(VfsError::Unsupported);
                }
                self.verify_link(dst, to, &original)?;
                saved = Some((dst, original));
            }
            Err(VfsError::NotFound) => (),
            Err(e) => return Err(e),
        }
        if attr.nlink >= 1024 {
            return Err(VfsError::Unsupported);
        }
        self.verify_link(src, from, &old)?;
        if saved.is_none() && self.direct_rename(&attr) {
            let result = self
                .add_link(src, to, new)
                .and_then(|()| self.verify_link(src, to, new))
                .and_then(|()| self.unlink(src, from, &old))
                .and_then(|()| self.verify_link(src, to, new))
                .and_then(|()| self.sync_ordered(None));
            if matches!(result, Err(VfsError::Io(_))) {
                // A partial native link or unlink leaves an unknown index state.
                self.failed = true;
            }
            return result;
        }
        let owned = self.begin(src, from, &old, to, new, saved.as_ref())?;
        if let Some((dst, original)) = &saved {
            self.backup(*dst, &owned)?;
            self.unlink(*dst, to, original)?;
            self.barrier("vacated")?;
        }

        let publish = || {
            #[cfg(test)]
            crate::crash::before_publish()?;
            self.add_link(src, to, new)
        };
        if let Err(e) = publish() {
            // Only roll back a known, pre-commit resource failure. A device
            // or metadata error leaves the intent and all links for inspection.
            if !matches!(e, VfsError::NoSpace | VfsError::Unsupported)
                || self.exact(to, new) != Err(VfsError::NotFound)
            {
                return Err(e);
            }
            self.barrier("failed_link")?;
            self.verify_link(src, from, &old)?;
            if let Some((dst, original)) = saved {
                self.verify_link(
                    dst,
                    self.root,
                    owned.backup.as_deref().ok_or(VfsError::Stale)?,
                )?;
                self.vacant(to, &original)?;
                self.add_link(dst, to, &original)?;
                self.barrier("restored")?;
                self.verify_link(dst, to, &original)?;
                self.release(dst, owned)?;
            } else {
                self.complete(owned)?;
            }
            return Err(e);
        }
        self.barrier("linked")?;
        self.verify_link(src, to, new)?;
        self.unlink(src, from, &old)?;
        self.barrier("removed")?;
        self.verify_link(src, to, new)?;
        if let Some((dst, _)) = saved {
            if self.needs_retention(dst) {
                self.retain(dst, owned);
                Ok(())
            } else {
                self.release(dst, owned)
            }
        } else {
            self.complete(owned)
        }
    }

    pub fn has_xattrs(&self, id: u64) -> VfsResult<bool> {
        let mut has_named = false;
        self.visit(id, true, |name, _, _, _| {
            has_named = name
                .strip_prefix(PREFIX)
                .is_some_and(|key| stream(key).is_ok());
            Ok(has_named)
        })?;
        Ok(has_named)
    }

    // Include foreign ADS when deciding whether a sidecar may be retired.
    pub fn has_named_streams(&self, id: u64) -> VfsResult<bool> {
        let mut found = false;
        let mut mode = false;
        self.visit(id, true, |name, _, _, _| {
            if name == "LocalNFS.mode" && !mode {
                mode = true;
                return Ok(false);
            }
            found = true;
            Ok(true)
        })?;
        if mode && !found {
            // Ignore only our own well-formed mode record. A larger caller
            // stream sharing its spelling must survive a conversion.
            let data = self.get(id, Name::new("LocalNFS.mode")?)?;
            found = data.len() != 2 || u16::from_le_bytes([data[0], data[1]]) > 0o777;
        }
        Ok(found)
    }

    pub fn list(&self, id: u64) -> VfsResult<Vec<String>> {
        let mut names = Vec::new();
        self.visit(id, true, |name, _, _, _| {
            if let Some(key) = name.strip_prefix(PREFIX) {
                if stream(key).is_ok() {
                    names.push(key.to_owned());
                }
            }
            Ok(false)
        })?;
        names.sort_unstable();
        Ok(names)
    }

    pub fn get(&self, id: u64, mut name: Name) -> VfsResult<Vec<u8>> {
        let mut data = vec![0; 4096];
        let mut len = 0;
        loop {
            let code = unsafe {
                rn_get_stream(
                    self.raw,
                    id,
                    &mut name,
                    data.as_mut_ptr(),
                    data.len() as u32,
                    &mut len,
                )
            };
            if code == libc::ERANGE && len as usize > data.len() {
                if len as usize > MAX_ATTR {
                    return Err(VfsError::FileTooBig);
                }
                data.resize(len as usize, 0);
                continue;
            }
            check(code)?;
            if len as usize > data.len() {
                return Err(VfsError::Io("invalid stream size from NTFS".into()));
            }
            data.truncate(len as usize);
            return Ok(data);
        }
    }

    // A zero-byte read is a size probe. Return the length from the same
    // attribute open so an EOF check never requires a second worker job.
    pub fn read_stream(
        &self,
        id: u64,
        mut name: Name,
        offset: u64,
        count: u32,
    ) -> VfsResult<(Vec<u8>, u64)> {
        let remaining = MAX_XATTR_SIZE.saturating_sub(offset) as usize;
        let mut data = vec![0; (count as usize).min(MAX_IO).min(remaining)];
        let mut size = 0;
        check(unsafe {
            rn_read_stream(
                self.raw,
                id,
                &mut name,
                offset,
                data.as_mut_ptr(),
                data.len() as u32,
                MAX_ATTR as u32,
                &mut size,
            )
        })?;
        let size = u64::from(size);
        if size > MAX_XATTR_SIZE {
            return Err(VfsError::Io("invalid stream size from NTFS".into()));
        }
        data.truncate(size.saturating_sub(offset) as usize);
        Ok((data, size))
    }

    // None resizes an existing stream to offset. Some(&[]) only validates it.
    pub fn patch_stream(
        &self,
        id: u64,
        mut name: Name,
        offset: u64,
        value: Option<&[u8]>,
    ) -> VfsResult<()> {
        let (ptr, len) = value.map_or((ptr::null(), 0), |v| (v.as_ptr(), v.len()));
        check(unsafe {
            rn_patch_stream(
                self.raw,
                id,
                &mut name,
                offset,
                ptr,
                len as u32,
                MAX_ATTR as u32,
            )
        })
    }

    pub fn set(&self, id: u64, mut name: Name, value: Option<&[u8]>) -> VfsResult<()> {
        let (ptr, len) = value.map_or((ptr::null(), 0), |v| (v.as_ptr(), v.len()));
        check(unsafe { rn_set_stream(self.raw, id, &mut name, ptr, len as u32, MAX_ATTR as u32) })
    }

    fn visit(
        &self,
        id: u64,
        streams: bool,
        f: impl FnMut(&str, u64, u64, bool) -> VfsResult<bool>,
    ) -> VfsResult<()> {
        #[cfg(test)]
        if !streams {
            directory_tests::SCANS.with(|scans| scans.set(scans.get() + 1));
        }
        self.visit_from(id, streams, 0, f)
    }

    fn visit_from(
        &self,
        id: u64,
        streams: bool,
        pos: u64,
        mut f: impl FnMut(&str, u64, u64, bool) -> VfsResult<bool>,
    ) -> VfsResult<()> {
        let mut visitor = Visit {
            f: &mut f,
            result: Ok(()),
        };
        let ctx = ptr::from_mut(&mut visitor).cast();
        let code = unsafe {
            if streams {
                rn_streams(self.raw, id, dispatch, ctx)
            } else {
                rn_scan(self.raw, id, pos, dispatch, ctx)
            }
        };
        check(code)?;
        visitor.result
    }
}

fn decode(units: &[u16]) -> VfsResult<String> {
    String::from_utf16(units).map_err(|_| VfsError::Io("invalid NTFS UTF-16".into()))
}

type Callback<'a> = dyn FnMut(&str, u64, u64, bool) -> VfsResult<bool> + 'a;
struct Visit<'a> {
    f: &'a mut Callback<'a>,
    result: VfsResult<()>,
}

// SAFETY: bridge.c invokes the callback synchronously with the exact Visit
// pointer and a live, bounded name. No unwinding into libntfs-3g is allowed.
unsafe extern "C" fn dispatch(
    ctx: *mut c_void,
    name: *const u16,
    len: u32,
    id: u64,
    cookie: u64,
    dos: i32,
) -> i32 {
    let ctx = ctx.cast::<Visit<'_>>();
    if ctx.is_null() || !ctx.is_aligned() {
        return 1;
    }
    let visit = unsafe { &mut *ctx };
    if visit.result.is_err() {
        return 1;
    }
    if !(1..=255).contains(&len) || name.is_null() || !name.is_aligned() {
        visit.result = Err(VfsError::Io("invalid NTFS callback span".into()));
        return 1;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let name = decode(unsafe { std::slice::from_raw_parts(name, len as usize) })?;
        if name.contains('\0') {
            return Err(VfsError::Io("embedded NUL in NTFS name".into()));
        }
        (visit.f)(&name, id, cookie, dos != 0)
    }));
    visit.result = match result {
        Ok(Ok(stop)) => return stop as i32,
        Ok(Err(e)) => Err(e),
        Err(_) => Err(VfsError::Io("directory callback panicked".into())),
    };
    1
}

#[cfg(test)]
mod callback_bounds {
    use super::*;

    #[test]
    fn invalid_spans_never_reach_the_visitor() {
        let units = [1u16; 256];
        let nul = [0u16];
        for (name, len) in [
            (ptr::null(), 1),
            (units.as_ptr(), 0),
            (units.as_ptr(), 256),
            (units.as_ptr().wrapping_byte_add(1), 1),
            (units.as_ptr(), u32::MAX),
            (nul.as_ptr(), 1),
        ] {
            let mut visit = Visit {
                f: &mut |_, _, _, _| Ok(false),
                result: Ok(()),
            };
            let ctx = ptr::from_mut(&mut visit).cast();
            // SAFETY: the initialized spans are live and the invalid spans
            // must be rejected before constructing a Rust slice.
            assert_eq!(unsafe { dispatch(ctx, name, len, 1, 1, 0) }, 1);
            assert!(matches!(visit.result, Err(VfsError::Io(_))));
        }
    }
}
