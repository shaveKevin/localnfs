//! Foreground macOS mount for the C entry point. Only the private socket
//! directory belongs to us. The caller owns the empty mountpoint throughout.
use super::*;
use localnfs_server::{Listener, Nfs4Server};
use std::{
    ffi::{CStr, OsStr, OsString},
    fs::{self, File},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::UnixListener,
    process::Command,
    signal::unix::{signal, SignalKind},
    sync::watch,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const USAGE: &str = "usage: filesystem [-f] [-s] [-o ro,nobrowse,noappledouble] MOUNTPOINT";

#[derive(Default)]
struct Options {
    mountpoint: PathBuf,
    read_only: bool,
    nobrowse: bool,
    no_appledouble: bool,
}

impl Options {
    fn parse(args: impl Iterator<Item = OsString>) -> Result<Option<Self>> {
        let mut args = args.peekable();
        let mut options = Self::default();
        let mut flags = true;
        while let Some(arg) = args.next() {
            match arg.as_bytes() {
                b"-h" | b"--help" if flags => return Ok(None),
                b"--" if flags => flags = false,
                b"-f" | b"-s" | b"-fs" | b"-sf" if flags => (),
                b"-r" if flags => options.read_only = true,
                raw if flags && raw.starts_with(b"-o") => {
                    let list = if raw.len() == 2 {
                        args.next().ok_or(USAGE)?
                    } else {
                        OsStr::from_bytes(&raw[2..]).to_owned()
                    };
                    for option in list.to_str().ok_or(USAGE)?.split(',') {
                        match option {
                            "ro" => options.read_only = true,
                            "nobrowse" => options.nobrowse = true,
                            "noappledouble" => options.no_appledouble = true,
                            _ => return Err(format!("unsupported option {option:?}").into()),
                        }
                    }
                }
                raw if flags && raw.starts_with(b"-") => return Err(USAGE.into()),
                _ if options.mountpoint.as_os_str().is_empty() => options.mountpoint = arg.into(),
                _ => return Err(USAGE.into()),
            }
        }
        if options.mountpoint.as_os_str().is_empty() {
            return Err(USAGE.into());
        }
        Ok(Some(options))
    }
}

impl FuseVfs {
    pub(super) fn into_mount_export(mut self, no_appledouble: bool) -> ExportFs<Self> {
        self.no_appledouble = no_appledouble;
        // Darwin includes time_create in CREATE when the export advertises
        // it. Our callbacks can read birthtime but cannot set it, so a
        // writable mount would reject mkdir before dispatching the callback.
        let read_only = self.caps.read_only;
        self.report_birthtime = read_only;
        ExportFs::new(Arc::new(self), false, read_only, Duration::ZERO).with_ntfs_root_filter(false)
    }
}

pub(super) unsafe fn run(
    argc: c_int,
    argv: *const *const c_char,
    operations: *const c_void,
    size: usize,
    version: c_int,
    data: *mut c_void,
) -> Result<()> {
    if argc < 1 || argv.is_null() {
        return Err(USAGE.into());
    }
    // SAFETY: fuse_main receives argc readable, NUL-terminated arguments.
    let argv = unsafe { std::slice::from_raw_parts(argv, argc as usize) };
    if argv.contains(&std::ptr::null()) {
        return Err(USAGE.into());
    }
    let Some(opts) = Options::parse(
        argv[1..]
            .iter()
            .map(|&p| OsStr::from_bytes(unsafe { CStr::from_ptr(p) }.to_bytes()).to_owned()),
    )?
    else {
        println!("{USAGE}");
        return Ok(());
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err("fuse_main must run outside a Tokio runtime".into());
    }
    let point = Point::prepare(&opts.mountpoint)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let _guard = runtime.enter();
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut hup = signal(SignalKind::hangup())?;
    // SAFETY: the C entry point owns its inputs until the worker is joined.
    let fs = unsafe { FuseVfs::from_raw(operations, size, version, data, opts.read_only) }?;
    let fs = Arc::new(fs.into_mount_export(opts.no_appledouble));
    runtime.block_on(async {
        let result = async {
            let endpoint = Endpoint::create()?;
            let listener = Listener::Local(UnixListener::bind(&endpoint.socket)?);
            let (stop, rx) = watch::channel(false);
            let server = Nfs4Server::new(fs.clone());
            let mut service = tokio::spawn(server.serve_until(listener, rx));
            let session = async {
                point
                    .mount(&endpoint, fs.capabilities(), opts.nobrowse)
                    .await?;
                let mounted = loop {
                    match endpoint.current() {
                        Ok(Some(entry)) => break entry,
                        Ok(None) => return Err("kernel did not confirm the private mount".into()),
                        Err(e) => {
                            // A transient observation failure must not stop
                            // the server under a successfully mounted client.
                            eprintln!("localnfs-fuse: mount table unavailable: {e}");
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                    }
                };
                eprintln!("localnfs-fuse: mounted {}", point.path.display());
                loop {
                    let detach = tokio::select! {
                        _ = term.recv() => true,
                        _ = interrupt.recv() => true,
                        _ = hup.recv() => true,
                        _ = tokio::time::sleep(Duration::from_millis(500)) => false,
                    };
                    match endpoint.current() {
                        Ok(current) if current.as_ref() != Some(&mounted) => return Ok(()),
                        Err(e) => {
                            eprintln!("localnfs-fuse: mount table unavailable: {e}");
                            continue;
                        }
                        _ if !detach => continue,
                        _ => {}
                    }
                    // Recheck the exact source, mount point and fsid above.
                    // Never force or automatically retry a busy unmount.
                    match Command::new("/sbin/umount")
                        .arg(&mounted.path)
                        .output()
                        .await
                    {
                        Ok(out) if out.status.success() => (),
                        Ok(out) => eprintln!(
                            "localnfs-fuse: {}",
                            String::from_utf8_lossy(&out.stderr).trim()
                        ),
                        Err(e) => eprintln!("localnfs-fuse: umount failed: {e}"),
                    }
                }
            };
            tokio::select! {
                outcome = session => {
                    stop.send_replace(true);
                    service.await??;
                    outcome
                }
                ended = &mut service => {
                    ended??;
                    Err::<(),Box<dyn std::error::Error>>("NFS service stopped unexpectedly".into())
                }
            }
        }
        .await;
        // serve_until drains dispatched operations before releasing handles.
        let shutdown = fs.unmount().await;
        result?;
        shutdown?;
        Ok(())
    })
}

struct Point {
    path: PathBuf,
    directory: File,
}

impl Point {
    fn prepare(raw: &Path) -> Result<Self> {
        let absolute = std::path::absolute(raw)?;
        let path = absolute
            .parent()
            .ok_or(USAGE)?
            .canonicalize()?
            .join(absolute.file_name().ok_or(USAGE)?);
        ensure_unmounted(&path)?;
        let directory = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&path)?;
        let point = Self { path, directory };
        point.verify()?;
        point.directory.try_lock()?;
        Ok(point)
    }

    fn verify(&self) -> Result<()> {
        ensure_unmounted(&self.path)?;
        let a = self.directory.metadata()?;
        let b = self.path.symlink_metadata()?;
        // SAFETY: geteuid takes no pointers.
        if a.uid() != unsafe { libc::geteuid() } || a.mode() & 0o022 != 0 {
            return Err(
                "mountpoint must be owned by the caller and not group/world writable".into(),
            );
        }
        if (a.dev(), a.ino()) != (b.dev(), b.ino())
            || a.dev() != self.path.parent().ok_or(USAGE)?.metadata()?.dev()
            || !b.is_dir()
            || fs::read_dir(&self.path)?.next().transpose()?.is_some()
        {
            return Err("mountpoint must be an unchanged empty directory".into());
        }
        Ok(())
    }

    async fn mount(&self, ep: &Endpoint, caps: Capabilities, nobrowse: bool) -> Result<()> {
        self.verify()?;
        let mut options = format!("vers=4.0,sec=sys,hard,intr,retrycnt=0,nocallback,nosuid,nodev,nfc,acregmin=0,acregmax=1,acdirmin=0,acdirmax=1,proto=ticotsord,port={}", ep.socket.display());
        if caps.xattrs {
            options.push_str(",namedattr");
        }
        if caps.read_only {
            options.push_str(",ro");
        }
        if nobrowse {
            options.push_str(",nobrowse");
        }
        let output = Command::new("/sbin/mount_nfs")
            .arg("-o")
            .arg(options)
            .arg(&ep.source)
            .arg(&self.path)
            .kill_on_drop(true)
            .output()
            .await?;
        if !output.status.success() {
            return Err(format!(
                "mount_nfs failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )
            .into());
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
struct Mounted {
    path: PathBuf,
    id: [i32; 2],
}

struct Endpoint {
    socket: PathBuf,
    source: String,
}

impl Endpoint {
    fn create() -> io::Result<Self> {
        let mut template = *b"/private/tmp/localnfs-fuse-XXXXXX\0";
        // SAFETY: writable NUL-terminated template with six trailing Xs.
        let dir = unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) };
        if dir.is_null() {
            return Err(io::Error::last_os_error());
        }
        let dir = OsStr::from_bytes(&template[..template.len() - 1]);
        let socket = Path::new(dir).join("rpc");
        Ok(Self {
            source: format!("<{}>:/", socket.display()),
            socket,
        })
    }

    fn current(&self) -> io::Result<Option<Mounted>> {
        let table = mounts()?;
        let Some(entry) = table.iter().find(|entry| {
            field(&entry.f_fstypename) == "nfs"
                && field(&entry.f_mntfromname) == self.source.as_str()
        }) else {
            return Ok(None);
        };
        let path = PathBuf::from(field(&entry.f_mntonname));
        if table
            .iter()
            .filter(|m| field(&m.f_mntonname) == path.as_os_str())
            .count()
            != 1
        {
            return Err(io::Error::other("ambiguous overlaid mountpoint"));
        }
        Ok(Some(Mounted {
            path,
            // SAFETY: Darwin fsid_t is a pair of opaque 32-bit words.
            id: unsafe { std::mem::transmute::<libc::fsid_t, [i32; 2]>(entry.f_fsid) },
        }))
    }
}

fn ensure_unmounted(path: &Path) -> Result<()> {
    if mounts()?
        .iter()
        .any(|m| field(&m.f_mntonname) == path.as_os_str())
    {
        return Err("mountpoint is already mounted".into());
    }
    Ok(())
}

fn mounts() -> io::Result<Vec<libc::statfs>> {
    // Query MNT_NOWAIT instead of issuing I/O to an NFS mount which may
    // be disappearing. Never treat a truncated table as an unmount.
    let mut count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    loop {
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        let capacity = count as usize + 8;
        let mut table: Vec<libc::statfs> = Vec::with_capacity(capacity);
        let bytes = (capacity * size_of::<libc::statfs>())
            .try_into()
            .map_err(|_| io::Error::other("mount table too large"))?;
        // SAFETY: the supplied length is the writable allocation in bytes.
        count = unsafe { libc::getfsstat(table.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
        if count < 0 || count as usize >= capacity {
            continue;
        }
        // SAFETY: getfsstat initialized count complete entries.
        unsafe {
            table.set_len(count as usize);
        }
        return Ok(table);
    }
}

fn field(chars: &[c_char]) -> OsString {
    let bytes: Vec<_> = chars
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    OsStr::from_bytes(&bytes).to_owned()
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
        if let Some(dir) = self.socket.parent() {
            let _ = fs::remove_dir(dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_mounted_nonempty_reserved_and_swapped_directories() -> Result<()> {
        use std::os::unix::fs::{symlink, DirBuilderExt};
        assert!(ensure_unmounted(Path::new("/")).is_err());
        let scratch = std::env::current_exe()?
            .parent()
            .unwrap()
            .join(format!("mount-check-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&scratch)?;
        let path = scratch.join("empty");
        let moved = scratch.join("moved");
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        fs::write(path.join("data"), b"untouched")?;
        assert!(Point::prepare(&path).is_err());
        fs::remove_file(path.join("data"))?;
        let point = Point::prepare(&path)?;
        assert!(Point::prepare(&path).is_err());
        fs::rename(&path, &moved)?;
        symlink(&moved, &path)?;
        assert!(point.verify().is_err());
        assert!(Point::prepare(&path).is_err());
        fs::remove_file(&path)?;
        fs::create_dir(&path)?;
        assert!(point.verify().is_err());
        drop(point);
        fs::remove_dir(path)?;
        fs::remove_dir(moved)?;
        fs::remove_dir(scratch)?;
        Ok(())
    }

    #[test]
    fn rejects_unknown_or_ambiguous_mount_options() {
        let parse = |args: &[&str]| Options::parse(args.iter().map(OsString::from));
        let opts = parse(&["-f", "-s", "-o", "ro,nobrowse,noappledouble", "here"])
            .unwrap()
            .unwrap();
        assert!(opts.nobrowse && opts.read_only && opts.no_appledouble);
        assert_eq!(opts.mountpoint, Path::new("here"));
        assert!(parse(&["-oallow_other", "here"]).is_err());
        assert!(parse(&["here", "there"]).is_err());
        assert!(parse(&["-o"]).is_err());
        assert!(parse(&["-h"]).unwrap().is_none());
    }
}
