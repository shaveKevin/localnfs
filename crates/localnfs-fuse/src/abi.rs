//! Private layout shared with include/fuse.h. Decode the version once, so
//! each function pointer is only ever invoked with its exact C signature.
use libc::{c_char, c_int, c_uint, c_void, mode_t, off_t, stat, statvfs, timespec};
use localnfs_vfs::{SetTime, VfsError, VfsResult, MAX_IO};
use std::{cell::Cell, ffi::CStr, ptr};

mod directory;
pub(crate) use directory::{Directory, Page};

type Path = *const c_char;
type File = *mut FileInfo;
type Simple = extern "C" fn(Path) -> c_int;
type Handle = extern "C" fn(Path, File) -> c_int;
#[cfg(target_os = "macos")]
type GetAttr = extern "C" fn(Path, Path, *mut c_char, usize, u32) -> c_int;
#[cfg(not(target_os = "macos"))]
type GetAttr = extern "C" fn(Path, Path, *mut c_char, usize) -> c_int;
#[cfg(target_os = "macos")]
type SetAttr = extern "C" fn(Path, Path, Path, usize, c_int, u32) -> c_int;
#[cfg(not(target_os = "macos"))]
type SetAttr = extern "C" fn(Path, Path, Path, usize, c_int) -> c_int;
type TwoPaths = extern "C" fn(Path, Path) -> c_int;
type Fill2 = extern "C" fn(*mut c_void, Path, *const stat, off_t) -> c_int;
type Fill3 = extern "C" fn(*mut c_void, Path, *const stat, off_t, c_uint) -> c_int;

#[derive(Default)]
#[repr(C)]
pub(crate) struct FileInfo {
    pub flags: c_int,
    pub direct_io: c_int,
    pub keep_cache: c_int,
    pub nonseekable: c_int,
    pub flush: c_int,
    pub cache_readdir: c_int,
    pub fh: u64,
    pub lock_owner: u64,
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct Context {
    uid: libc::uid_t,
    gid: libc::gid_t,
    pid: libc::pid_t,
    umask: mode_t,
    private_data: *mut c_void,
}

thread_local! {
    static CONTEXT: Cell<Context> = Cell::new(Context {
        // SAFETY: these POSIX identity queries take no pointers.
        uid: unsafe { libc::geteuid() },
        gid: unsafe { libc::getegid() },
        pid: unsafe { libc::getpid() },
        umask: 0,
        private_data: ptr::null_mut(),
    });
}

#[no_mangle]
pub extern "C" fn localnfs_fuse_get_context() -> *mut Context {
    CONTEXT.with(Cell::as_ptr)
}

#[repr(C)]
struct Connection {
    major: c_uint,
    minor: c_uint,
    max_write: c_uint,
    max_readahead: c_uint,
    capable: c_uint,
    want: c_uint,
}

#[repr(C)]
#[derive(Default)]
struct Config {
    kernel_cache: c_int,
    auto_cache: c_int,
    use_ino: c_int,
    nullpath_ok: c_int,
    entry_timeout: f64,
    attr_timeout: f64,
    negative_timeout: f64,
}

#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct Common {
    pub open: Option<Handle>,
    pub create: Option<extern "C" fn(Path, mode_t, File) -> c_int>,
    pub read: Option<extern "C" fn(Path, *mut c_char, usize, off_t, File) -> c_int>,
    pub write: Option<extern "C" fn(Path, *const c_char, usize, off_t, File) -> c_int>,
    pub flush: Option<Handle>,
    pub fsync: Option<extern "C" fn(Path, c_int, File) -> c_int>,
    pub release: Option<Handle>,
    pub mkdir: Option<extern "C" fn(Path, mode_t) -> c_int>,
    pub unlink: Option<Simple>,
    pub rmdir: Option<Simple>,
    pub opendir: Option<Handle>,
    pub releasedir: Option<Handle>,
    pub statfs: Option<extern "C" fn(Path, *mut statvfs) -> c_int>,
    pub readlink: Option<extern "C" fn(Path, *mut c_char, usize) -> c_int>,
    pub symlink: Option<TwoPaths>,
    pub link: Option<TwoPaths>,
    pub mknod: Option<extern "C" fn(Path, mode_t, libc::dev_t) -> c_int>,
    destroy: Option<extern "C" fn(*mut c_void)>,
    pub fsyncdir: Option<extern "C" fn(Path, c_int, File) -> c_int>,
    pub listxattr: Option<extern "C" fn(Path, *mut c_char, usize) -> c_int>,
    pub removexattr: Option<TwoPaths>,
    pub getxattr: Option<GetAttr>,
    pub setxattr: Option<SetAttr>,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct V2 {
    getattr: Option<extern "C" fn(Path, *mut stat) -> c_int>,
    fgetattr: Option<extern "C" fn(Path, *mut stat, File) -> c_int>,
    ftruncate: Option<extern "C" fn(Path, off_t, File) -> c_int>,
    rename: Option<TwoPaths>,
    chmod: Option<extern "C" fn(Path, mode_t) -> c_int>,
    truncate: Option<extern "C" fn(Path, off_t) -> c_int>,
    utimens: Option<extern "C" fn(Path, *const timespec) -> c_int>,
    readdir: Option<extern "C" fn(Path, *mut c_void, Fill2, off_t, File) -> c_int>,
    init: Option<extern "C" fn(*mut Connection) -> *mut c_void>,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct V3 {
    getattr: Option<extern "C" fn(Path, *mut stat, File) -> c_int>,
    rename: Option<extern "C" fn(Path, Path, c_uint) -> c_int>,
    chmod: Option<extern "C" fn(Path, mode_t, File) -> c_int>,
    truncate: Option<extern "C" fn(Path, off_t, File) -> c_int>,
    utimens: Option<extern "C" fn(Path, *const timespec, File) -> c_int>,
    readdir: Option<extern "C" fn(Path, *mut c_void, Fill3, off_t, File, c_uint) -> c_int>,
    init: Option<extern "C" fn(*mut Connection, *mut Config) -> *mut c_void>,
}

#[repr(C)]
struct Table<T> {
    common: Common,
    versioned: T,
}

enum Api {
    Two(V2),
    Three(V3),
}

pub(crate) struct Ops {
    pub common: Common,
    api: Api,
}

/// The host can preflight a compound SETATTR before creating a name or
/// dispatching any callbacks. No function pointers leave the worker.
#[derive(Clone, Copy)]
pub(crate) struct SetattrSupport {
    resize: bool,
    chmod: bool,
    utimens: bool,
}

impl SetattrSupport {
    pub fn validate(self, changes: localnfs_vfs::SetAttr) -> VfsResult<()> {
        if changes.size.is_some_and(|n| off_t::try_from(n).is_err()) {
            return Err(VfsError::FileTooBig);
        }
        if changes.mode.is_some_and(|m| m & !0o7777 != 0)
            || [changes.atime, changes.mtime]
                .iter()
                .any(|t| matches!(t, Some(SetTime::Exact(ts)) if ts.nsecs >= 1_000_000_000))
        {
            return Err(VfsError::InvalidArgument);
        }
        if changes.size.is_some() && !self.resize
            || changes.mode.is_some() && !self.chmod
            || (changes.atime.is_some() || changes.mtime.is_some()) && !self.utimens
        {
            return Err(VfsError::Unsupported);
        }
        Ok(())
    }
}

pub(crate) fn status(rc: c_int) -> VfsResult<()> {
    match rc {
        0 => Ok(()),
        n if n < 0 => Err(errno(n.saturating_neg())),
        _ => Err(VfsError::Io("expected zero or negative errno".into())),
    }
}

fn errno(code: c_int) -> VfsError {
    match code {
        #[cfg(target_os = "macos")]
        libc::ENOATTR => VfsError::NotFound,
        libc::ENOENT | libc::ENODATA => VfsError::NotFound,
        libc::EEXIST => VfsError::AlreadyExists,
        libc::ENOTDIR => VfsError::NotADirectory,
        libc::EISDIR => VfsError::IsADirectory,
        libc::ENOTEMPTY => VfsError::NotEmpty,
        libc::EINVAL => VfsError::InvalidArgument,
        libc::EPERM | libc::EACCES => VfsError::PermissionDenied,
        libc::EROFS => VfsError::ReadOnly,
        libc::EDQUOT | libc::ENOSPC => VfsError::NoSpace,
        libc::EFBIG | libc::EOVERFLOW => VfsError::FileTooBig,
        libc::ENAMETOOLONG => VfsError::NameTooLong,
        libc::ESTALE => VfsError::Stale,
        libc::EBUSY | libc::EAGAIN => VfsError::Busy,
        libc::ENOSYS | libc::EOPNOTSUPP => VfsError::Unsupported,
        n if n == libc::ENOTSUP => VfsError::Unsupported,
        n => VfsError::Io(std::io::Error::from_raw_os_error(n).to_string()),
    }
}

pub(crate) fn count(rc: c_int, capacity: usize) -> VfsResult<usize> {
    if rc < 0 {
        Err(errno(rc.saturating_neg()))
    } else if rc as usize > capacity {
        Err(VfsError::Io("callback exceeded buffer length".into()))
    } else {
        Ok(rc as usize)
    }
}

pub(crate) fn required<T>(callback: Option<T>) -> VfsResult<T> {
    callback.ok_or(VfsError::Unsupported)
}

impl Ops {
    /// SAFETY: caller supplies a fully initialized operations table from our
    /// header, with the matching API version, and keeps callback code loaded.
    pub unsafe fn copy(raw: *const c_void, size: usize, version: c_int) -> VfsResult<Self> {
        if raw.is_null() || !raw.cast::<Common>().is_aligned() {
            return Err(VfsError::InvalidArgument);
        }
        match version {
            29 if size == size_of::<Table<V2>>() => {
                let table = unsafe { &*raw.cast::<Table<V2>>() };
                required(table.versioned.getattr)?;
                Ok(Self {
                    common: table.common,
                    api: Api::Two(table.versioned),
                })
            }
            30..=39 | 300..=399 if size == size_of::<Table<V3>>() => {
                let table = unsafe { &*raw.cast::<Table<V3>>() };
                required(table.versioned.getattr)?;
                Ok(Self {
                    common: table.common,
                    api: Api::Three(table.versioned),
                })
            }
            _ => Err(VfsError::InvalidArgument),
        }
    }

    pub fn init(&self, data: *mut c_void) {
        let set_data = |private_data| {
            CONTEXT.with(|c| {
                c.set(Context {
                    private_data,
                    ..c.get()
                })
            })
        };
        set_data(data);
        // There is no kernel FUSE connection or negotiated capability set.
        let mut conn = Connection {
            major: 0,
            minor: 0,
            max_write: MAX_IO as u32,
            max_readahead: MAX_IO as u32,
            capable: 0,
            want: 0,
        };
        let data = match self.api {
            Api::Two(v) => v.init.map(|f| f(&mut conn)),
            Api::Three(v) => v.init.map(|f| f(&mut conn, &mut Config::default())),
        };
        if let Some(data) = data {
            set_data(data);
        }
    }

    pub fn destroy(&self) {
        if let Some(f) = self.common.destroy {
            f(CONTEXT.with(|c| c.get().private_data));
        }
    }

    pub fn mutates(&self) -> bool {
        let op = &self.common;
        op.write.is_some()
            || op.create.is_some()
            || op.mkdir.is_some()
            || op.unlink.is_some()
            || op.rmdir.is_some()
            || op.symlink.is_some()
            || op.link.is_some()
            || op.mknod.is_some()
            || op.setxattr.is_some()
            || op.removexattr.is_some()
            || match self.api {
                Api::Two(v) => {
                    v.rename.is_some()
                        || v.chmod.is_some()
                        || v.truncate.is_some()
                        || v.ftruncate.is_some()
                        || v.utimens.is_some()
                }
                Api::Three(v) => {
                    v.rename.is_some()
                        || v.chmod.is_some()
                        || v.truncate.is_some()
                        || v.utimens.is_some()
                }
            }
    }

    pub fn stat(&self, path: &CStr) -> VfsResult<stat> {
        // SAFETY: zero initializes the native integer fields of struct stat.
        let mut st = unsafe { std::mem::zeroed() };
        let path = path.as_ptr();
        status(match self.api {
            Api::Two(v) => required(v.getattr)?(path, &mut st),
            Api::Three(v) => required(v.getattr)?(path, &mut st, ptr::null_mut()),
        })?;
        Ok(st)
    }

    // Path checks still run first. A handle can retain a different object
    // after external replacement and must never mask that change.
    pub fn handle_stat(&self, path: &CStr, info: &mut FileInfo) -> VfsResult<Option<stat>> {
        let Some(f) = (match self.api {
            Api::Two(v) => v.fgetattr,
            Api::Three(v) => v.getattr,
        }) else {
            return Ok(None);
        };
        // SAFETY: zero initializes the native integer fields of struct stat.
        let mut st = unsafe { std::mem::zeroed() };
        status(f(path.as_ptr(), &mut st, info))?;
        Ok(Some(st))
    }

    pub fn rename(&self, from: &CStr, to: &CStr) -> VfsResult<()> {
        status(match self.api {
            Api::Two(v) => required(v.rename)?(from.as_ptr(), to.as_ptr()),
            Api::Three(v) => required(v.rename)?(from.as_ptr(), to.as_ptr(), 0),
        })
    }

    pub fn setattr_support(&self) -> SetattrSupport {
        let (truncate, chmod, utimens) = match self.api {
            Api::Two(v) => (
                v.truncate.is_some() || v.ftruncate.is_some(),
                v.chmod.is_some(),
                v.utimens.is_some(),
            ),
            Api::Three(v) => (v.truncate.is_some(), v.chmod.is_some(), v.utimens.is_some()),
        };
        SetattrSupport {
            resize: truncate && self.common.fsync.is_some(),
            chmod,
            utimens,
        }
    }

    pub fn requires_resize_handle(&self) -> bool {
        matches!(self.api, Api::Two(v) if v.truncate.is_none() && v.ftruncate.is_some())
    }

    pub fn setattr(
        &self,
        path: &CStr,
        info: Option<&mut FileInfo>,
        size: Option<off_t>,
        mode: Option<mode_t>,
        times: Option<[timespec; 2]>,
        mut applied: impl FnMut(),
    ) -> VfsResult<()> {
        let path = path.as_ptr();
        let fi = info.map_or(ptr::null_mut(), ptr::from_mut);
        if let Some(size) = size {
            let rc = match self.api {
                Api::Two(v) if !fi.is_null() && v.ftruncate.is_some() => {
                    required(v.ftruncate)?(path, size, fi)
                }
                Api::Two(v) => required(v.truncate)?(path, size),
                Api::Three(v) => required(v.truncate)?(path, size, fi),
            };
            status(rc)?;
            applied();
        }
        macro_rules! apply {
            ($ops:ident $(, $fi:expr)?) => {{
                if let Some(mode) = mode {
                    status(required($ops.chmod)?(path, mode $(, $fi)?))?;
                    applied();
                }
                if let Some(times) = times {
                    status(required($ops.utimens)?(path, times.as_ptr() $(, $fi)?))?;
                    applied();
                }
                Ok(())
            }};
        }
        match self.api {
            Api::Two(v) => apply!(v),
            Api::Three(v) => apply!(v, fi),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_callback_tables_before_starting_a_worker() {
        // SAFETY: every field is a nullable extern function pointer.
        let table: Table<V2> = unsafe { std::mem::zeroed() };
        let raw = ptr::from_ref(&table).cast::<c_void>();
        let size = size_of::<Table<V2>>();
        assert_ne!(size, size_of::<Table<V3>>());
        for (p, n, version) in [
            (ptr::null(), size, 29),
            (raw, size - 1, 29),
            (raw, size + 1, 29),
            (raw, size, 28),
            (raw, size, 31),
            (raw, size, 312),
            (raw, size, 400),
            (raw.wrapping_byte_add(1), size, 29),
        ] {
            // SAFETY: validation rejects these malformed arguments before
            // interpreting the table fields.
            assert!(matches!(
                unsafe { Ops::copy(p, n, version) },
                Err(VfsError::InvalidArgument)
            ));
        }
        // SAFETY: the completely empty table is valid but lacks getattr.
        assert!(matches!(
            unsafe { Ops::copy(raw, size, 29) },
            Err(VfsError::Unsupported)
        ));
    }
}
