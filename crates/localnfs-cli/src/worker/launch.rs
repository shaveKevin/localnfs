// SPDX-License-Identifier: GPL-2.0-or-later
//! Darwin spawn with an allowlist of descriptors. Never inherit the helper
//! receipt, mount directory lock, private logs or any other volume's files.
use std::{
    ffi::{CString, OsStr},
    fs::File,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::ffi::OsStrExt,
    },
    ptr,
};

pub(super) const CONTROL: RawFd = 3;
pub(super) const SOURCE: RawFd = 4;
pub(super) const LISTENER: RawFd = 5;
pub(super) const JOURNAL: RawFd = 6;

fn status(code: i32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code))
    }
}

struct Spawn {
    actions: libc::posix_spawn_file_actions_t,
    attributes: libc::posix_spawnattr_t,
}

impl Drop for Spawn {
    fn drop(&mut self) {
        // SAFETY: only initialized, uniquely owned opaque handles are destroyed.
        unsafe {
            if !self.actions.is_null() {
                libc::posix_spawn_file_actions_destroy(&mut self.actions);
            }
            if !self.attributes.is_null() {
                libc::posix_spawnattr_destroy(&mut self.attributes);
            }
        }
    }
}

/// Every input is borrowed through spawn. Duplicate above the destination
/// range first, including when the caller starts without an open stdio fd.
pub(super) fn start(
    args: &[String],
    channel: RawFd,
    source: &File,
    listener: Option<RawFd>,
    diagnostics: Option<RawFd>,
    journal: Option<&File>,
) -> io::Result<libc::pid_t> {
    let exe = std::env::current_exe()?;
    let strings = std::iter::once(exe.as_os_str())
        .chain(args.iter().map(OsStr::new))
        .map(|s| CString::new(s.as_bytes()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut argv: Vec<_> = strings.iter().map(|s| s.as_ptr().cast_mut()).collect();
    argv.push(ptr::null_mut());
    let env = [c"LC_ALL=en_US.UTF-8".as_ptr().cast_mut(), ptr::null_mut()];
    let null = File::options().read(true).write(true).open("/dev/null")?;
    let mut spawn = Spawn {
        actions: ptr::null_mut(),
        attributes: ptr::null_mut(),
    };
    let mut keep = Vec::with_capacity(6);
    let mut pid = 0;
    // SAFETY: Darwin returns errors by value. Input strings, null-terminated
    // arrays, attributes and every source descriptor outlive posix_spawn.
    unsafe {
        status(libc::posix_spawn_file_actions_init(&mut spawn.actions))?;
        status(libc::posix_spawnattr_init(&mut spawn.attributes))?;
        status(libc::posix_spawnattr_setflags(
            &mut spawn.attributes,
            libc::POSIX_SPAWN_CLOEXEC_DEFAULT as i16,
        ))?;
        status(libc::posix_spawn_file_actions_addchdir_np(
            &mut spawn.actions,
            c"/".as_ptr(),
        ))?;
        let devnull = null.as_raw_fd();
        for (to, from) in [
            (0, devnull),
            (1, devnull),
            (2, diagnostics.unwrap_or(devnull)),
            (CONTROL, channel),
            (SOURCE, source.as_raw_fd()),
            (LISTENER, listener.unwrap_or(devnull)),
        ]
        .into_iter()
        .chain(journal.map(|log| (JOURNAL, log.as_raw_fd())))
        {
            let high = libc::fcntl(from, libc::F_DUPFD_CLOEXEC, JOURNAL + 1);
            if high < 0 {
                return Err(io::Error::last_os_error());
            }
            keep.push(OwnedFd::from_raw_fd(high));
            status(libc::posix_spawn_file_actions_adddup2(
                &mut spawn.actions,
                high,
                to,
            ))?;
        }
        status(libc::posix_spawn(
            &mut pid,
            strings[0].as_ptr(),
            &spawn.actions,
            &spawn.attributes,
            argv.as_ptr(),
            env.as_ptr(),
        ))?;
    }
    Ok(pid)
}

pub(super) fn reap(pid: libc::pid_t) -> io::Result<()> {
    let mut state = 0;
    loop {
        // SAFETY: only the owner of this child waits on its exact pid.
        if unsafe { libc::waitpid(pid, &mut state, 0) } == pid {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    if libc::WIFEXITED(state) && libc::WEXITSTATUS(state) == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "NTFS worker exited abnormally ({state})"
        )))
    }
}

fn socket_role(fd: RawFd, family: i32, listener: bool) -> io::Result<()> {
    // SAFETY: writable, sufficiently sized sockaddr_storage and integer
    // option buffers. Read only initialized family/type fields.
    unsafe {
        let mut addr: libc::sockaddr_storage = std::mem::zeroed();
        let mut size = std::mem::size_of_val(&addr) as libc::socklen_t;
        if libc::getsockname(fd, ptr::from_mut(&mut addr).cast(), &mut size) < 0 {
            return Err(io::Error::last_os_error());
        }
        if addr.ss_family as i32 != family {
            return Err(io::Error::other("worker socket family mismatch"));
        }
        if listener {
            if family == libc::AF_INET {
                let local = &*ptr::from_ref(&addr).cast::<libc::sockaddr_in>();
                if local.sin_port == 0
                    || u32::from_be(local.sin_addr.s_addr) != libc::INADDR_LOOPBACK
                {
                    return Err(io::Error::other("expected a bound loopback listener"));
                }
            } else if size <= 2
                || (*ptr::from_ref(&addr).cast::<libc::sockaddr_un>()).sun_path[0] == 0
            {
                return Err(io::Error::other("expected a named UNIX listener"));
            }
        }
        let mut value = 0i32;
        let mut len = std::mem::size_of_val(&value) as libc::socklen_t;
        if libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            ptr::from_mut(&mut value).cast(),
            &mut len,
        ) < 0
        {
            return Err(io::Error::last_os_error());
        }
        // Darwin UNIX sockets report ENOPROTOOPT for SO_ACCEPTCONN.
        // The control connection is paired. The broker's nonblocking
        // listener is unconnected and must have a local address.
        size = std::mem::size_of_val(&addr) as libc::socklen_t;
        let connected = libc::getpeername(fd, ptr::from_mut(&mut addr).cast(), &mut size) == 0;
        if !connected && io::Error::last_os_error().raw_os_error() != Some(libc::ENOTCONN) {
            return Err(io::Error::last_os_error());
        }
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if value != libc::SOCK_STREAM
            || listener == connected
            || flags < 0
            || listener && flags & libc::O_NONBLOCK == 0
        {
            return Err(io::Error::other("worker socket role mismatch"));
        }
    }
    Ok(())
}

fn check_inheritance(trace: bool, inspect: bool, journal: bool) -> io::Result<()> {
    // Lowering NOFILE does not close existing high descriptors. Check every
    // inherited descriptor in the fresh process before starting any threads.
    // SAFETY: proc_pidinfo writes at most the size of this initialized array.
    let mut fds: [libc::proc_fdinfo; 12] = unsafe { std::mem::zeroed() };
    let count = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            std::mem::size_of_val(&fds) as i32,
        )
    };
    let last = if journal { JOURNAL } else { LISTENER };
    if count != (last + 1) * libc::PROC_PIDLISTFD_SIZE
        || fds[..=last as usize]
            .iter()
            .any(|f| !(0..=last).contains(&f.proc_fd))
    {
        return Err(io::Error::other("unexpected worker descriptor set"));
    }
    use std::os::unix::fs::MetadataExt;
    let null = std::fs::metadata("/dev/null")?;
    for fd in [0, 1, 2, LISTENER] {
        if fd == LISTENER && !inspect {
            continue;
        }
        if fd == 2 && trace {
            socket_role(fd, libc::AF_UNIX, false)?;
            continue;
        }
        // SAFETY: these slots are live. fstat never takes ownership.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut stat) } != 0
            || (stat.st_dev as u64, stat.st_ino) != (null.dev(), null.ino())
        {
            return Err(io::Error::other("unexpected worker stdio descriptor"));
        }
    }
    Ok(())
}

pub(super) fn validate(config: &super::Config) -> io::Result<()> {
    use std::os::unix::fs::FileTypeExt;
    check_inheritance(config.trace, config.kind == "inspect", config.journal)?;
    socket_role(CONTROL, libc::AF_UNIX, false)?;
    if config.kind != "inspect" {
        socket_role(
            LISTENER,
            if config.kind == "local" {
                libc::AF_UNIX
            } else {
                libc::AF_INET
            },
            true,
        )?;
    }
    // SAFETY: F_GETFL established descriptor validity before borrowing it.
    let flags = unsafe { libc::fcntl(SOURCE, libc::F_GETFL) };
    let expected = if config.options.read_only {
        libc::O_RDONLY
    } else {
        libc::O_RDWR
    };
    if flags < 0 || flags & (libc::O_APPEND | libc::O_ACCMODE) != expected {
        return Err(io::Error::other("worker source access mismatch"));
    }
    let file = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(SOURCE) });
    let kind = file.metadata()?.file_type();
    if config.journal != kind.is_block_device() && (!config.options.read_only || config.journal) {
        return Err(io::Error::other("unexpected device log role"));
    }
    if !kind.is_file() && !kind.is_block_device() {
        return Err(io::Error::other("invalid worker source"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::{UnixDatagram, UnixStream};

    #[test]
    fn reject_confused_control_and_listener_descriptors() {
        let (a, _b) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        let fd = a.as_raw_fd();
        socket_role(fd, libc::AF_UNIX, false).unwrap();
        assert!(socket_role(fd, libc::AF_UNIX, true).is_err());
        assert!(socket_role(fd, libc::AF_INET, false).is_err());
        let (d, _peer) = UnixDatagram::pair().unwrap();
        assert!(socket_role(d.as_raw_fd(), libc::AF_UNIX, false).is_err());
        let f = File::open("/dev/null").unwrap();
        assert!(socket_role(f.as_raw_fd(), libc::AF_UNIX, false).is_err());
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        assert!(socket_role(listener.as_raw_fd(), libc::AF_INET, true).is_err());
        listener.set_nonblocking(true).unwrap();
        socket_role(listener.as_raw_fd(), libc::AF_INET, true).unwrap();
        assert!(socket_role(listener.as_raw_fd(), libc::AF_INET, false).is_err());
    }
}
