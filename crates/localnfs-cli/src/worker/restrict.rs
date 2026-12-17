// SPDX-License-Identifier: GPL-2.0-or-later
//! Runs in a fresh executable before the runtime, threads and NTFS parser.
use std::{
    ffi::{CStr, CString},
    io,
    path::Path,
    ptr,
};

const NOBODY: u32 = (-2i32) as u32;
unsafe extern "C" {
    fn sandbox_init_with_parameters(
        profile: *const libc::c_char,
        flags: u64,
        params: *const *const libc::c_char,
        error: *mut *mut libc::c_char,
    ) -> i32;
    fn sandbox_free_error(error: *mut libc::c_char);
}

fn checked(code: i32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn limit(resource: i32, value: libc::rlim_t) -> io::Result<()> {
    // SAFETY: pass an initialized rlimit. Never raise an inherited limit.
    unsafe {
        let mut r = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        checked(libc::getrlimit(resource, &mut r))?;
        r.rlim_cur = r.rlim_cur.min(value);
        r.rlim_max = r.rlim_cur;
        checked(libc::setrlimit(resource, &r))
    }
}

pub(super) fn drop_privileges() -> io::Result<()> {
    // SAFETY: the worker has not started other threads. Darwin nobody has
    // uid/gid -2. Do not use the user-supplied export owner for OS privileges.
    unsafe {
        libc::umask(0o077);
        if libc::geteuid() == 0 {
            checked(libc::setgroups(1, &NOBODY))?;
            checked(libc::setgid(NOBODY))?;
            checked(libc::setuid(NOBODY))?;
            let mut groups = [0; 16];
            let count = libc::getgroups(groups.len() as i32, groups.as_mut_ptr());
            if libc::getuid() != NOBODY
                || libc::geteuid() != NOBODY
                || libc::getgid() != NOBODY
                || libc::getegid() != NOBODY
                || count < 0
                || groups[..count as usize].iter().any(|g| *g != NOBODY)
                || libc::setuid(0) == 0
            {
                return Err(io::Error::other(
                    "failed irreversible worker credential drop",
                ));
            }
        } else if libc::getuid() != libc::geteuid() || libc::getgid() != libc::getegid() {
            return Err(io::Error::other("mixed worker credentials"));
        }
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGPIPE] {
            // The supervisor owns orderly detach. A process-group signal
            // must never terminate the parser while the kernel still uses it.
            if libc::signal(sig, libc::SIG_IGN) == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
        }
    }
    limit(libc::RLIMIT_CORE, 0)?;
    limit(libc::RLIMIT_NOFILE, 128)
}

pub(super) fn confine() -> io::Result<()> {
    // No pathname supplied by a user or a volume enters the policy. Kernel
    // transfers on the pre-opened backing file and listener use existing fds.
    // Darwin sys/disk.h DKIOCSYNCHRONIZE, DKIOCGETBLOCKSIZE,
    // DKIOCGETBLOCKCOUNT and DKIOCSYNCHRONIZECACHE, in that order.
    let profile = c"(version 1)
        (deny default (with no-log))
        (allow sysctl-read)
        (allow file-read-metadata (prefix \"/private/tmp/localnfs-\"))
        (allow file-ioctl (ioctl-command 2149082134) (ioctl-command 1074029592)
                          (ioctl-command 1074291737) (ioctl-command 536896534))
        (allow network-inbound)";
    apply(profile, &[])
}

// The caller is an unprivileged, one-shot CLI. No user-provided pathname
// is interpreted as profile source. The sandbox covers the entire process.
pub(crate) fn confine_offline() -> io::Result<()> {
    apply(
        c"(version 1)(deny default (with no-log))(allow sysctl-read)",
        &[],
    )
}

pub(crate) fn confine_copy(stage: &Path, output: &Path) -> io::Result<()> {
    let temp = stage.canonicalize()?;
    let dest = temp.with_file_name(
        output
            .file_name()
            .ok_or_else(|| io::Error::other("missing destination"))?,
    );
    apply(
        c"(version 1)
        (deny default (with no-log))
        (allow sysctl-read)
        (allow file-read-metadata file-write* (literal (param \"TEMP\")))
        (allow file-read-metadata file-write-create (literal (param \"DEST\")))",
        &[(c"TEMP", &temp), (c"DEST", &dest)],
    )
}

pub(crate) fn confine_session(dir: &Path) -> io::Result<()> {
    let sock = dir.join("localnfs.rpc");
    let current = dir.join("nfs4.state");
    let next = dir.join("nfs4.state.next");
    apply(c"(version 1)
        (deny default (with no-log))
        (allow sysctl-read network-inbound)
        (allow network-bind (local unix-socket (literal (param \"SOCK\"))))
        (allow network-outbound (remote unix-socket (literal (param \"SOCK\"))))
        (allow file-read* (literal (param \"DIR\")))
        (allow file-read* file-write* (literal (param \"SOCK\")) (literal (param \"CURRENT\")) (literal (param \"NEXT\")))
        (allow file-ioctl (ioctl-command 2149082134) (ioctl-command 1074029592)
                          (ioctl-command 1074291737) (ioctl-command 536896534))",
        &[(c"DIR",dir), (c"SOCK",&sock), (c"CURRENT",&current), (c"NEXT",&next)])
}

fn apply(profile: &CStr, parameters: &[(&CStr, &Path)]) -> io::Result<()> {
    limit(libc::RLIMIT_CORE, 0)?;
    limit(libc::RLIMIT_NOFILE, 128)?;
    let paths = parameters
        .iter()
        .map(|(_, path)| CString::new(path.as_os_str().as_encoded_bytes()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut pairs = Vec::with_capacity(2 * paths.len() + 1);
    for ((key, _), value) in parameters.iter().zip(&paths) {
        pairs.extend([key.as_ptr(), value.as_ptr()]);
    }
    pairs.push(ptr::null());
    let mut err = ptr::null_mut();
    // SAFETY: static profile, NUL-terminated key/value pairs and a final
    // null pointer. All input buffers outlive the synchronous call.
    let code =
        unsafe { sandbox_init_with_parameters(profile.as_ptr(), 0, pairs.as_ptr(), &mut err) };
    if !err.is_null() {
        let detail = unsafe { std::ffi::CStr::from_ptr(err) }
            .to_string_lossy()
            .into_owned();
        unsafe { sandbox_free_error(err) };
        return Err(io::Error::other(detail));
    }
    checked(code)?;
    // Treat a silently ignored profile as a failure before reading sector 0.
    if !matches!(std::fs::File::open("/etc/hosts"), Err(e) if e.kind()==io::ErrorKind::PermissionDenied)
    {
        return Err(io::Error::other("sandbox failed the file access check"));
    }
    Ok(())
}
