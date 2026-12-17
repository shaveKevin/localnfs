//! Only the owner of the local server is trusted to manage this directory.
//! Pin and lock the directory inode. All child operations are relative to
//! the same fd, including rename and the final durability barrier.
use std::{
    ffi::CStr,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawFd, FromRawFd},
    },
    path::Path,
};

const CURRENT: &CStr = c"nfs4.state";
const NEXT: &CStr = c"nfs4.state.next";
// At most 8192 opens + lock owners with two 1024-byte strings per
// state, 65536 20-byte ranges and bounded XDR overhead per record.
const MAX_BYTES: u64 = 20 * 1024 * 1024;

pub(super) struct Store(File);

impl Store {
    pub fn open(path: &Path) -> io::Result<Self> {
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        let m = dir.metadata()?;
        // SAFETY: geteuid has no arguments and cannot fail.
        if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o777 != 0o700 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "recovery directory must be owned by the server and have mode 0700",
            ));
        }
        dir.try_lock().map_err(io::Error::from)?;
        Ok(Self(dir))
    }

    pub fn identity(&self) -> io::Result<(u64, u64)> {
        let metadata = self.0.metadata()?;
        Ok((metadata.dev(), metadata.ino()))
    }

    fn file(&self, name: &CStr, flags: i32) -> io::Result<File> {
        // SAFETY: the directory fd is live, names are fixed C strings.
        // Pass promoted mode_t to the variadic argument on Darwin.
        let fd = unsafe {
            libc::openat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                0o600 as libc::c_int,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned an unowned fd.
        let file = unsafe { File::from_raw_fd(fd) };
        let m = file.metadata()?;
        if !m.is_file()
            || m.nlink() != 1
            || m.uid() != self.0.metadata()?.uid()
            || m.mode() & 0o777 != 0o600
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe NFS recovery file",
            ));
        }
        Ok(file)
    }

    pub fn read(&self) -> io::Result<Option<Vec<u8>>> {
        let file = match self.file(CURRENT, libc::O_RDONLY) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut data = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut data)?;
        if data.len() as u64 > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversize NFS recovery file",
            ));
        }
        Ok(Some(data))
    }

    pub fn write(&self, data: &[u8]) -> io::Result<()> {
        if data.len() as u64 > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversize NFS recovery snapshot",
            ));
        }
        let dir = self.0.as_raw_fd();
        // A crash before rename can leave one incomplete, uncommitted
        // snapshot. Do not follow or truncate anything at that name.
        // SAFETY: names and descriptor are valid for the call.
        if unsafe { libc::unlinkat(dir, NEXT.as_ptr(), 0) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::NotFound {
                return Err(e);
            }
        }
        let mut file = self.file(NEXT, libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY)?;
        file.write_all(data)?;
        file.sync_all()?;
        // SAFETY: both names are fixed and relative to the same live fd.
        if unsafe { libc::renameat(dir, NEXT.as_ptr(), dir, CURRENT.as_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        self.0.sync_all()
    }
}
