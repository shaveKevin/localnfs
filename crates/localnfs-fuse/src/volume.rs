use crate::abi::{count, required, status, FileInfo, Ops};
use localnfs_vfs::*;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ffi::{CStr, CString},
    hash::{DefaultHasher, Hash, Hasher},
};

mod directory;
mod xattr;
pub(crate) const MAX_XATTR: usize = MAX_XATTR_SIZE as usize;
pub(crate) const ROOT: FileId = 1;

fn cstr(path: &str) -> VfsResult<CString> {
    CString::new(path).map_err(|_| VfsError::InvalidArgument)
}

fn child(parent: &str, name: &str) -> VfsResult<String> {
    validate_name(name)?;
    Ok(format!("{}/{name}", parent.trim_end_matches('/')))
}

fn within(path: &str, base: &str) -> bool {
    base == "/"
        || path == base
        || path
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn offset(n: u64) -> VfsResult<libc::off_t> {
    n.try_into().map_err(|_| VfsError::FileTooBig)
}

fn timespec(t: SetTime) -> VfsResult<libc::timespec> {
    let ts = match t {
        SetTime::Now => Timestamp::now(),
        SetTime::Exact(t) => t,
    };
    if ts.nsecs >= 1_000_000_000 {
        return Err(VfsError::InvalidArgument);
    }
    Ok(libc::timespec {
        tv_sec: ts.secs,
        tv_nsec: ts.nsecs.into(),
    })
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct Identity {
    device: libc::dev_t,
    ino: libc::ino_t,
    kind: libc::mode_t,
    #[cfg(target_os = "macos")]
    generation: u32,
}

impl Identity {
    fn linkable(self) -> bool {
        self.ino != 0 && matches!(self.kind, libc::S_IFREG | libc::S_IFLNK)
    }
}
impl From<&libc::stat> for Identity {
    fn from(st: &libc::stat) -> Self {
        Self {
            device: st.st_dev,
            ino: st.st_ino,
            kind: st.st_mode & libc::S_IFMT,
            #[cfg(target_os = "macos")]
            generation: st.st_gen,
        }
    }
}

struct Node {
    // Directory entries map to a single object, open handle and dirty bit.
    // Use a deterministic live name for ID-based callbacks and parent_of.
    paths: BTreeSet<String>,
    identity: Identity,
    revision: u64,
}

struct Open {
    refs: usize,
    info: FileInfo,
}

impl Open {
    fn writable(&self) -> bool {
        self.info.flags & libc::O_ACCMODE == libc::O_RDWR
    }
}

fn commit_temporary(ops: &Ops, path: &CStr, fi: &mut FileInfo) -> VfsResult<()> {
    // Some callbacks buffer data on fh. Commit it before release, even if
    // a later COMMIT reopens this file.
    let mut flushed = Ok(());
    if let Some(flush) = ops.common.flush {
        fi.flush = 1;
        flushed = status(flush(path.as_ptr(), fi));
        fi.flush = 0;
    }
    status(required(ops.common.fsync)?(path.as_ptr(), 0, fi))?;
    flushed
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pending {
    Data,
    Metadata,
}

pub(crate) struct Volume {
    ops: Ops,
    // IDs are mount-local and never recycled, even if the callback has no
    // inode numbers or recycles st_ino immediately after unlink.
    ids: HashMap<String, FileId>,
    nodes: HashMap<FileId, Node>,
    linked: HashMap<Identity, FileId>,
    next: FileId,
    open: HashMap<FileId, Open>,
    dirty: HashMap<FileId, Pending>,
    cleanup_error: Option<VfsError>,
    cursor: Option<directory::Cursor>,
}

impl Volume {
    pub fn new(ops: Ops) -> Self {
        Self {
            ops,
            ids: HashMap::new(),
            nodes: HashMap::new(),
            linked: HashMap::new(),
            next: ROOT,
            open: HashMap::new(),
            dirty: HashMap::new(),
            cleanup_error: None,
            cursor: None,
        }
    }

    pub fn start(&mut self, data: *mut libc::c_void) -> VfsResult<()> {
        self.ops.init(data);
        let root = self.intern("/".into())?;
        self.dir(root)?;
        Ok(())
    }

    pub fn statfs(&self) -> VfsResult<StatFs> {
        let Some(f) = self.ops.common.statfs else {
            return Ok(StatFs::default());
        };
        // SAFETY: integer-only statvfs is valid when zeroed.
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        status(f(c"/".as_ptr(), &mut st))?;
        let unit = if st.f_frsize > 0 {
            st.f_frsize
        } else {
            st.f_bsize
        };
        Ok(StatFs {
            total: u64::from(st.f_blocks).saturating_mul(unit),
            free: u64::from(st.f_bfree).saturating_mul(unit),
            available: u64::from(st.f_bavail).saturating_mul(unit),
            files: u64::from(st.f_files),
            files_free: u64::from(st.f_ffree),
            files_available: u64::from(st.f_favail),
        })
    }

    fn path(&self, id: FileId) -> VfsResult<&str> {
        self.nodes
            .get(&id)
            .and_then(|n| n.paths.first().map(String::as_str))
            .ok_or(VfsError::Stale)
    }

    fn changed(&mut self, id: FileId) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.revision = node.revision.wrapping_add(1);
        }
    }

    fn metadata_changed(&mut self, id: FileId) {
        self.changed(id);
        // Namespace and metadata-only callbacks may provide their own
        // durability. Use a synchronization hook whenever one is supplied.
        let ops = &self.ops.common;
        let can_sync = match self.nodes[&id].identity.kind {
            libc::S_IFREG => ops.fsync.is_some(),
            libc::S_IFDIR => ops.fsyncdir.is_some(),
            _ => false,
        };
        if can_sync {
            self.dirty.insert(id, Pending::Metadata);
        }
    }

    fn check_removal(&mut self, id: FileId, path: &str) -> VfsResult<()> {
        if self.ids.get(path) != Some(&id) {
            return Err(VfsError::Stale);
        }
        if self.nodes[&id].identity.kind == libc::S_IFDIR
            && self
                .open
                .keys()
                .any(|file| self.nodes[file].paths.iter().any(|p| within(p, path)))
        {
            return Err(VfsError::Busy);
        }
        if !self.open.contains_key(&id) {
            return Ok(());
        }
        // A cached alternate name is insufficient. If it disappeared
        // externally, removing this one would strand a live file handle.
        while let Some(other) = self.nodes[&id].paths.iter().find(|p| *p != path).cloned() {
            match self.inspect(&other) {
                Ok(_) if self.ids.get(&other) == Some(&id) => return Ok(()),
                Ok(_) | Err(VfsError::NotFound | VfsError::Stale | VfsError::NotADirectory) => (),
                Err(e) => return Err(e),
            }
        }
        Err(VfsError::Busy)
    }

    fn retire(&mut self, path: &str) {
        if !self.ids.contains_key(path) {
            return;
        }
        self.retire_directory(path);
        let removed: Vec<_> = self
            .ids
            .keys()
            .filter(|p| within(p, path))
            .cloned()
            .collect();
        for p in removed {
            let id = self.ids.remove(&p).unwrap();
            let node = self.nodes.get_mut(&id).unwrap();
            node.paths.remove(&p);
            if !node.paths.is_empty() {
                self.changed(id);
                continue;
            }
            if self.linked.get(&node.identity) == Some(&id) {
                self.linked.remove(&node.identity);
            }
            self.nodes.remove(&id);
            self.dirty.remove(&id);
            // An external change invalidated an open object. Only release
            // its handle. Do not issue path-based I/O against a replacement.
            if let Some(mut opened) = self.open.remove(&id) {
                if let (Some(f), Ok(path)) = (self.ops.common.release, cstr(&p)) {
                    f(path.as_ptr(), &mut opened.info);
                }
            }
        }
    }

    fn inspect(&mut self, path: &str) -> VfsResult<libc::stat> {
        match self.ops.stat(&cstr(path)?) {
            Ok(st) => {
                if let Some(id) = self.ids.get(path) {
                    if self.nodes[id].identity != Identity::from(&st) {
                        self.retire(path);
                    }
                }
                Ok(st)
            }
            Err(e @ (VfsError::NotFound | VfsError::Stale | VfsError::NotADirectory)) => {
                self.retire(path);
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    fn current_stat(&mut self, id: FileId) -> VfsResult<libc::stat> {
        loop {
            let path = self.path(id)?.to_owned();
            let stat = self.inspect(&path);
            // A missing or replaced alias was retired by inspect. Recheck
            // another name before using attributes or issuing path I/O.
            if self.path(id)? == path {
                return stat;
            }
        }
    }

    fn attach(&mut self, path: String, id: FileId) {
        self.nodes.get_mut(&id).unwrap().paths.insert(path.clone());
        self.ids.insert(path, id);
    }

    fn intern(&mut self, path: String) -> VfsResult<FileId> {
        let st = self.inspect(&path)?;
        if let Some(&id) = self.ids.get(&path) {
            return Ok(id);
        }
        let identity = Identity::from(&st);
        let linked = identity.linkable() && st.st_nlink > 1;
        if linked {
            if let Some(&id) = self.linked.get(&identity) {
                // Never reuse an ID on the strength of a cached inode
                // alone. The last name may have disappeared externally.
                match self.current_stat(id) {
                    Ok(other)
                        if other.st_nlink == st.st_nlink
                            && (st.st_nlink as usize) > self.nodes[&id].paths.len() =>
                    {
                        self.attach(path, id);
                        return Ok(id);
                    }
                    Ok(_) => return Err(VfsError::Io("inconsistent hard link identity".into())),
                    Err(VfsError::Stale) => (),
                    Err(e) => return Err(e),
                }
            }
        }
        let id = self.next;
        self.next = id.checked_add(1).ok_or(VfsError::NoSpace)?;
        if linked {
            self.linked.insert(identity, id);
        }
        self.ids.insert(path.clone(), id);
        self.nodes.insert(
            id,
            Node {
                paths: BTreeSet::from([path]),
                identity,
                revision: 0,
            },
        );
        Ok(id)
    }

    pub fn getattr(&mut self, id: FileId) -> VfsResult<FileAttr> {
        self.metadata(id, false).map(|(attr, _)| attr)
    }

    pub fn metadata(
        &mut self,
        id: FileId,
        report_birthtime: bool,
    ) -> VfsResult<(FileAttr, Option<Timestamp>)> {
        let mut st = self.current_stat(id)?;
        let node = self.nodes.get(&id).ok_or(VfsError::Stale)?;
        if let Some(o) = self.open.get_mut(&id) {
            let path = cstr(node.paths.first().ok_or(VfsError::Stale)?)?;
            if let Some(handle) = self.ops.handle_stat(&path, &mut o.info)? {
                if Identity::from(&handle) != node.identity {
                    return Err(VfsError::Stale);
                }
                st = handle;
            }
        }
        let file_type = match node.identity.kind {
            libc::S_IFREG => FileType::Regular,
            libc::S_IFDIR => FileType::Directory,
            libc::S_IFLNK if self.ops.common.readlink.is_some() => FileType::Symlink,
            _ => return Err(VfsError::Unsupported),
        };
        let mut hash = DefaultHasher::new();
        (
            node.revision,
            st.st_mode,
            st.st_uid,
            st.st_gid,
            st.st_size,
            st.st_nlink,
            st.st_mtime,
            st.st_mtime_nsec,
            st.st_ctime,
            st.st_ctime_nsec,
        )
            .hash(&mut hash);
        let ts = |secs, ns: libc::c_long| Timestamp {
            secs,
            nsecs: ns.clamp(0, 999_999_999) as u32,
        };
        #[cfg(target_os = "macos")]
        let birthtime = ((st.st_birthtime != 0 || st.st_birthtime_nsec != 0)
            && (0..1_000_000_000).contains(&st.st_birthtime_nsec))
        .then(|| ts(st.st_birthtime, st.st_birthtime_nsec));
        #[cfg(not(target_os = "macos"))]
        let birthtime = None;
        let attr = FileAttr {
            id,
            file_type,
            size: st
                .st_size
                .try_into()
                .map_err(|_| VfsError::InvalidArgument)?,
            allocated: (st.st_blocks.max(0) as u64).saturating_mul(512),
            mode: u32::from(st.st_mode) & 0o7777,
            nlink: (st.st_nlink as u64)
                .max(node.paths.len() as u64)
                .min(u32::MAX as u64) as u32,
            uid: st.st_uid,
            gid: st.st_gid,
            change_id: hash.finish(),
            atime: ts(st.st_atime, st.st_atime_nsec),
            mtime: ts(st.st_mtime, st.st_mtime_nsec),
            ctime: ts(st.st_ctime, st.st_ctime_nsec),
        };
        Ok((attr, birthtime.filter(|_| report_birthtime)))
    }

    fn dir(&mut self, id: FileId) -> VfsResult<&str> {
        if self.getattr(id)?.file_type != FileType::Directory {
            return Err(VfsError::NotADirectory);
        }
        self.path(id)
    }

    fn regular(&mut self, id: FileId) -> VfsResult<FileAttr> {
        let attr = self.getattr(id)?;
        match attr.file_type {
            FileType::Regular => Ok(attr),
            FileType::Directory => Err(VfsError::IsADirectory),
            _ => Err(VfsError::InvalidArgument),
        }
    }

    pub fn lookup(&mut self, parent: FileId, name: &str) -> VfsResult<FileId> {
        let path = child(self.dir(parent)?, name)?;
        self.intern(path)
    }

    pub fn parent(&mut self, id: FileId) -> VfsResult<FileId> {
        self.getattr(id)?;
        if id == ROOT {
            return Ok(ROOT);
        }
        let (parent, _) = self.path(id)?.rsplit_once('/').ok_or(VfsError::Stale)?;
        let parent = if parent.is_empty() { "/" } else { parent };
        let parent = self.ids.get(parent).copied().ok_or(VfsError::Stale)?;
        self.dir(parent)?;
        Ok(parent)
    }

    fn vacant(&mut self, parent: FileId, name: &str) -> VfsResult<String> {
        let path = child(self.dir(parent)?, name)?;
        match self.inspect(&path) {
            Ok(_) => Err(VfsError::AlreadyExists),
            Err(VfsError::NotFound) => Ok(path),
            Err(e) => Err(e),
        }
    }

    pub fn create(
        &mut self,
        parent: FileId,
        name: &str,
        mode: u32,
        directory: bool,
    ) -> VfsResult<FileId> {
        let path = self.vacant(parent, name)?;
        self.close_directory()?;
        let p = cstr(&path)?;
        let mode = (mode & 0o7777) as libc::mode_t;
        if directory {
            status(required(self.ops.common.mkdir)?(p.as_ptr(), mode))?;
            self.metadata_changed(parent);
        } else if let Some(create) = self.ops.common.create {
            let mut fi = FileInfo {
                flags: libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                ..Default::default()
            };
            status(create(p.as_ptr(), mode | libc::S_IFREG, &mut fi))?;
            self.metadata_changed(parent);
            // Vfs::create_file creates a name without an open reference.
            // The NFS OPEN operation takes its own reference afterwards.
            self.release(&p, &mut fi)?;
        } else {
            // VFS create has no open reference. The following OPEN, if
            // any, will use the ordinary open callback.
            status(required(self.ops.common.mknod)?(
                p.as_ptr(),
                mode | libc::S_IFREG,
                0,
            ))?;
            self.metadata_changed(parent);
        }
        self.intern(path)
    }

    pub fn link(&mut self, id: FileId, parent: FileId, name: &str) -> VfsResult<()> {
        let link = required(self.ops.common.link)?;
        if self.getattr(id)?.file_type == FileType::Directory {
            return Err(VfsError::PermissionDenied);
        }
        let dest = self.vacant(parent, name)?;
        let src = cstr(self.path(id)?)?;
        let identity = self.nodes[&id].identity;
        self.close_directory()?;
        status(link(src.as_ptr(), cstr(&dest)?.as_ptr()))?;
        self.metadata_changed(parent);
        self.metadata_changed(id);
        // The successful callback establishes this alias even if getattrs
        // temporarily fail. inspect retires just this name on mismatch.
        self.attach(dest.clone(), id);
        if identity.linkable() {
            self.linked.insert(identity, id);
        }
        if Identity::from(&self.inspect(&dest)?) != identity {
            return Err(VfsError::Io(
                "link callback created a different object".into(),
            ));
        }
        Ok(())
    }

    pub fn remove(&mut self, parent: FileId, name: &str) -> VfsResult<()> {
        let path = child(self.dir(parent)?, name)?;
        let id = self.intern(path.clone())?;
        let directory = self.getattr(id)?.file_type == FileType::Directory;
        self.check_removal(id, &path)?;
        let f = if directory {
            self.ops.common.rmdir
        } else {
            self.ops.common.unlink
        };
        self.close_directory()?;
        status(required(f)?(cstr(&path)?.as_ptr()))?;
        self.retire(&path);
        if self.nodes.contains_key(&id) {
            self.metadata_changed(id);
        }
        self.metadata_changed(parent);
        Ok(())
    }

    pub fn rename(&mut self, old: FileId, name: &str, new: FileId, dest: &str) -> VfsResult<()> {
        let from = child(self.dir(old)?, name)?;
        let id = self.intern(from.clone())?;
        let to = child(self.dir(new)?, dest)?;
        if from == to {
            return Ok(());
        }
        if within(&to, &from) || within(&from, &to) {
            return Err(VfsError::InvalidArgument);
        }
        let replaced = match self.intern(to.clone()) {
            Ok(other) if other == id => return Ok(()),
            Ok(other) => Some(other),
            Err(VfsError::NotFound) => None,
            Err(e) => return Err(e),
        };
        if let Some(other) = replaced {
            self.check_removal(other, &to)?;
        }
        self.close_directory()?;
        self.ops.rename(&cstr(&from)?, &cstr(&to)?)?;
        self.retire(&to);
        if let Some(other) = replaced.filter(|other| self.nodes.contains_key(other)) {
            self.metadata_changed(other);
        }
        let moved: Vec<_> = self
            .ids
            .keys()
            .filter(|p| within(p, &from))
            .cloned()
            .collect();
        for mut path in moved {
            let file = self.ids.remove(&path).unwrap();
            self.nodes.get_mut(&file).unwrap().paths.remove(&path);
            path.replace_range(..from.len(), &to);
            self.attach(path, file);
        }
        self.changed(id);
        self.metadata_changed(old);
        if old != new {
            self.metadata_changed(new);
        }
        Ok(())
    }

    pub fn readlink(&mut self, id: FileId) -> VfsResult<String> {
        if self.getattr(id)?.file_type != FileType::Symlink {
            return Err(VfsError::InvalidArgument);
        }
        let path = cstr(self.path(id)?)?;
        // FUSE permits truncation to size - 1. One extra byte distinguishes
        // a valid maximum-length target from a truncated, oversized one.
        let mut buf = vec![0xff_u8; MAX_IO + 2];
        status(required(self.ops.common.readlink)?(
            path.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        ))?;
        let s = CStr::from_bytes_until_nul(&buf).map_err(|_| VfsError::NameTooLong)?;
        if s.to_bytes().len() > MAX_IO {
            return Err(VfsError::NameTooLong);
        }
        if s.is_empty() {
            return Err(VfsError::InvalidArgument);
        }
        s.to_str()
            .map(str::to_owned)
            .map_err(|_| VfsError::InvalidArgument)
    }

    pub fn symlink(&mut self, parent: FileId, name: &str, target: &str) -> VfsResult<FileId> {
        if target.is_empty() || target.len() > MAX_IO {
            return Err(VfsError::InvalidArgument);
        }
        required(self.ops.common.readlink)?;
        let path = self.vacant(parent, name)?;
        self.close_directory()?;
        status(required(self.ops.common.symlink)?(
            cstr(target)?.as_ptr(),
            cstr(&path)?.as_ptr(),
        ))?;
        self.metadata_changed(parent);
        self.intern(path)
    }

    pub fn setattr(&mut self, id: FileId, changes: SetAttr) -> VfsResult<FileAttr> {
        // Direct callers need the same guarantees as a host which ran
        // Vfs::validate_setattr before creating a name.
        self.ops.setattr_support().validate(changes)?;
        let attr = self.getattr(id)?;
        let size = changes.size.map(offset).transpose()?;
        if size.is_some() && attr.file_type != FileType::Regular {
            return Err(VfsError::InvalidArgument);
        }
        let mode = changes.mode.map(|m| m as libc::mode_t);
        let times = if changes.atime.is_some() || changes.mtime.is_some() {
            Some([
                timespec(changes.atime.unwrap_or(SetTime::Exact(attr.atime)))?,
                timespec(changes.mtime.unwrap_or(SetTime::Exact(attr.mtime)))?,
            ])
        } else {
            None
        };
        let path = cstr(self.path(id)?)?;
        let mut applied = false;
        let mut synced = false;
        let result = if size.is_some() && self.ops.requires_resize_handle() {
            self.with_handle(id, true, |ops, p, fi, temporary| {
                let result = ops.setattr(p, Some(fi), size, mode, times, || applied = true);
                if temporary && applied {
                    let commit = commit_temporary(ops, p, fi);
                    synced = commit.is_ok();
                    return result.and(commit);
                }
                result
            })
        } else {
            let info = self
                .open
                .get_mut(&id)
                .filter(|o| size.is_none() || o.writable())
                .map(|o| &mut o.info);
            self.ops
                .setattr(&path, info, size, mode, times, || applied = true)
        };
        // A later runtime failure must not hide an earlier successful
        // truncate or chmod from change tracking or volume synchronization.
        if synced {
            self.changed(id);
        } else if applied {
            self.metadata_changed(id);
        }
        result?;
        self.getattr(id)
    }

    fn acquire(&self, path: &CStr, write: bool) -> VfsResult<FileInfo> {
        let mut fi = FileInfo {
            flags: if write { libc::O_RDWR } else { libc::O_RDONLY },
            ..Default::default()
        };
        if let Some(f) = self.ops.common.open {
            status(f(path.as_ptr(), &mut fi))?;
        }
        Ok(fi)
    }

    fn release(&self, path: &CStr, fi: &mut FileInfo) -> VfsResult<()> {
        if let Some(f) = self.ops.common.release {
            status(f(path.as_ptr(), fi))?;
        }
        Ok(())
    }

    pub fn open(&mut self, id: FileId, write: bool) -> VfsResult<()> {
        self.regular(id)?;
        let mut refs = 1;
        if let Some(o) = self.open.get_mut(&id) {
            refs = o.refs.checked_add(1).ok_or(VfsError::Busy)?;
            if !write || o.writable() {
                o.refs = refs;
                return Ok(());
            }
        }
        let path = cstr(self.path(id)?)?;
        let mut info = self.acquire(&path, write)?;
        info.flags = if write { libc::O_RDWR } else { libc::O_RDONLY };
        if let Some(mut old) = self.open.remove(&id) {
            // The VFS identifies opens by file ID only. Keep the stronger
            // handle through an OPEN upgrade until the last CLOSE.
            if let Err(e) = self.release(&path, &mut old.info) {
                self.open.insert(
                    id,
                    Open {
                        refs: old.refs,
                        info,
                    },
                );
                return Err(e);
            }
        }
        self.open.insert(id, Open { refs, info });
        Ok(())
    }

    fn with_handle<T>(
        &mut self,
        id: FileId,
        write: bool,
        f: impl FnOnce(&Ops, &CStr, &mut FileInfo, bool) -> VfsResult<T>,
    ) -> VfsResult<T> {
        let path = cstr(self.path(id)?)?;
        if let Some(o) = self.open.get_mut(&id) {
            if !write || o.writable() {
                return f(&self.ops, &path, &mut o.info, false);
            }
        }
        // Anonymous NFS I/O and COMMIT can arrive outside OPEN/CLOSE.
        let mut fi = self.acquire(&path, write)?;
        let result = f(&self.ops, &path, &mut fi, true);
        let released = self.release(&path, &mut fi);
        let output = result?;
        released?;
        Ok(output)
    }

    pub fn read(&mut self, id: FileId, pos: u64, len: u32) -> VfsResult<(Vec<u8>, bool)> {
        let size = self.regular(id)?.size;
        if len == 0 {
            return Ok((Vec::new(), pos >= size));
        }
        let f = required(self.ops.common.read)?;
        let off = offset(pos)?;
        let capacity = (len as usize)
            .min(MAX_IO)
            .min((libc::off_t::MAX - off) as usize);
        if capacity == 0 {
            return Ok((Vec::new(), true));
        }
        let mut buf = vec![0_u8; capacity];
        let n = self.with_handle(id, false, |_, p, fi, _| {
            count(
                f(p.as_ptr(), buf.as_mut_ptr().cast(), buf.len(), off, fi),
                buf.len(),
            )
        })?;
        buf.truncate(n);
        Ok((buf, n == 0 || pos.saturating_add(n as u64) >= size))
    }

    pub fn write(&mut self, id: FileId, pos: u64, data: &[u8]) -> VfsResult<u32> {
        self.regular(id)?;
        offset(
            pos.checked_add(data.len() as u64)
                .ok_or(VfsError::FileTooBig)?,
        )?;
        if data.is_empty() {
            return Ok(0);
        }
        let f = required(self.ops.common.write)?;
        // An NFS client may request a stable write or a subsequent COMMIT.
        // Never accept data which this adapter has no way to synchronize.
        required(self.ops.common.fsync)?;
        let mut changed = false;
        let mut synced = false;
        let result = self.with_handle(id, true, |ops, p, fi, temporary| {
            let n = count(
                f(
                    p.as_ptr(),
                    data.as_ptr().cast(),
                    data.len(),
                    offset(pos)?,
                    fi,
                ),
                data.len(),
            )?;
            if n == 0 {
                return Err(VfsError::Io("zero-byte write".into()));
            }
            changed = true;
            if temporary {
                commit_temporary(ops, p, fi)?;
                synced = true;
            }
            Ok(n as u32)
        });
        if changed {
            self.changed(id);
            if !synced {
                self.dirty.entry(id).or_insert(Pending::Data);
            }
        }
        result
    }

    pub fn flush(&mut self, id: FileId) -> VfsResult<()> {
        self.regular(id)?;
        let Some(f) = self.ops.common.flush else {
            return Ok(());
        };
        self.with_handle(id, false, |_, p, fi, _| {
            fi.flush = 1;
            let rc = f(p.as_ptr(), fi);
            fi.flush = 0;
            status(rc)
        })
    }

    pub fn fsync(&mut self, id: FileId, data_only: bool) -> VfsResult<()> {
        match self.getattr(id)?.file_type {
            FileType::Directory => {
                crate::abi::Directory::sync(&self.ops, cstr(self.path(id)?)?, data_only)?;
            }
            FileType::Regular => {
                let f = required(self.ops.common.fsync)?;
                self.with_handle(id, self.dirty.contains_key(&id), |_, p, fi, _| {
                    status(f(p.as_ptr(), data_only.into(), fi))
                })?;
            }
            _ => return Err(VfsError::Unsupported),
        }
        if !data_only || self.dirty.get(&id) == Some(&Pending::Data) {
            self.dirty.remove(&id);
        }
        Ok(())
    }

    pub fn close(&mut self, id: FileId) -> VfsResult<()> {
        if !self.open.contains_key(&id) {
            return Err(VfsError::Stale);
        }
        self.flush(id)?;
        let o = self.open.get_mut(&id).ok_or(VfsError::Stale)?;
        if o.refs > 1 {
            o.refs -= 1;
            return Ok(());
        }
        if self.dirty.contains_key(&id) {
            self.fsync(id, false)?;
        }
        self.release_open(id)
    }

    fn release_open(&mut self, id: FileId) -> VfsResult<()> {
        if let Some(mut o) = self.open.remove(&id) {
            self.release(&cstr(self.path(id)?)?, &mut o.info)?;
        }
        Ok(())
    }

    // A cancelled request has no caller to retry a failed close. Drop its
    // reference unconditionally and report cleanup errors at unmount.
    pub fn cancel_open(&mut self, id: FileId) {
        let Some(o) = self.open.get_mut(&id) else {
            return;
        };
        if o.refs > 1 {
            o.refs -= 1;
            return;
        }
        let flushed = self.flush(id);
        let synced = if self.dirty.contains_key(&id) {
            self.fsync(id, false)
        } else {
            Ok(())
        };
        if let Err(e) = synced.and(flushed).and(self.release_open(id)) {
            self.cleanup_error.get_or_insert(e);
        }
    }

    pub fn sync(&mut self) -> VfsResult<()> {
        let mut result = Ok(());
        for id in self.dirty.keys().copied().collect::<Vec<_>>() {
            result = result.and(self.fsync(id, false));
        }
        result
    }

    pub fn shutdown(&mut self) -> VfsResult<()> {
        let directory = self.close_directory();
        let handles = self.open.keys().copied().collect::<Vec<_>>();
        let mut flushed = Ok(());
        for &id in &handles {
            flushed = flushed.and(self.flush(id));
        }
        // As on last close, flush callback buffers before the durability
        // barrier. Attempt all cleanup, preserving sync errors over flush.
        let mut result = directory.and(self.sync()).and(flushed);
        for id in handles {
            result = result.and(self.release_open(id));
        }
        self.ops.destroy();
        result.and(self.cleanup_error.take().map_or(Ok(()), Err))
    }
}
