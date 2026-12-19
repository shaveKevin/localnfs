//! Kernel mount management. Never use stat(2) on a path backed by a
//! possibly wedged NFS server just to check whether it is still mounted.
use super::{Failure, Options, Result, Source};
use localnfs_server::Listener;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, UnixListener};
use tokio::process::Child;
use tokio::time::{sleep, timeout};
use tracing::warn;
use unicode_normalization::UnicodeNormalization;

fn string(chars: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = chars
        .iter()
        .copied()
        .take_while(|x| *x != 0)
        .map(|x| x as u8)
        .collect();
    String::from_utf8_lossy(&bytes).nfc().collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mounted {
    pub path: PathBuf,
    pub source: String,
    fsid: [i32; 2],
    nfs: bool,
}
impl Mounted {
    pub fn belongs_to(&self, endpoint: &Endpoint) -> bool {
        self.nfs && self.source == endpoint.source
    }
}

pub fn mounts() -> io::Result<Vec<Mounted>> {
    // SAFETY: the first query passes no buffer, the second passes the exact
    // capacity (in bytes). Grow on concurrent insertions rather than silently
    // treating a truncated table as evidence of a successful unmount.
    let mut count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    loop {
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        let slots = count as usize + 8;
        let bytes = (slots * std::mem::size_of::<libc::statfs>())
            .try_into()
            .map_err(|_| io::Error::other("mount table too large"))?;
        let mut stats: Vec<libc::statfs> = Vec::with_capacity(slots);
        // SAFETY: only initialized records are exposed to Rust below.
        count = unsafe { libc::getfsstat(stats.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        if count as usize >= slots {
            continue;
        }
        if count == 0 {
            return Err(io::Error::other("empty kernel mount table"));
        }
        unsafe {
            stats.set_len(count as usize);
        }
        return Ok(stats
            .into_iter()
            .map(|s| Mounted {
                path: PathBuf::from(string(&s.f_mntonname)),
                source: string(&s.f_mntfromname),
                // Darwin fsid_t is exactly two int32 values, with private fields.
                fsid: unsafe { std::mem::transmute::<libc::fsid_t, [i32; 2]>(s.f_fsid) },
                nfs: string(&s.f_fstypename) == "nfs",
            })
            .collect());
    }
}

fn partition(path: &Path) -> bool {
    let Some((disk, slice)) = path
        .to_str()
        .and_then(|p| p.strip_prefix("/dev/disk"))
        .and_then(|s| s.split_once('s'))
    else {
        return false;
    };
    [disk, slice]
        .iter()
        .all(|s| !s.is_empty() && s.len() <= 8 && s.bytes().all(|b| b.is_ascii_digit()))
}

pub(super) fn info_field(plist: &[u8], name: &str) -> Result<String> {
    let mut proc = Command::new("/usr/bin/plutil")
        .args(["-extract", name, "raw", "-o", "-", "-"])
        .stderr(Stdio::null())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    proc.stdin.take().unwrap().write_all(plist)?;
    let out = proc.wait_with_output()?;
    if !out.status.success() {
        return Err(Failure::new(
            "INVALID",
            format!("missing device property {name}"),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOBSDNameMatching(port: u32, options: u32, name: *const libc::c_char) -> *mut libc::c_void;
    fn IOServiceGetMatchingService(port: u32, matching: *mut libc::c_void) -> u32;
    fn IORegistryEntryGetRegistryEntryID(entry: u32, id: *mut u64) -> i32;
    fn IOObjectRelease(entry: u32) -> i32;
}

fn media_id(path: &Path) -> Result<u64> {
    let gone = || Failure::new("DISCONNECTED", "device was disconnected or replaced");
    let name = std::ffi::CString::new(path.file_name().ok_or_else(gone)?.as_encoded_bytes())
        .map_err(|_| gone())?;
    // SAFETY: IOKit consumes the matching dictionary. Release the returned
    // service exactly once, including when the registry ID query fails.
    unsafe {
        let matching = IOBSDNameMatching(0, 0, name.as_ptr());
        if matching.is_null() {
            return Err(gone());
        }
        let entry = IOServiceGetMatchingService(0, matching);
        if entry == 0 {
            return Err(gone());
        }
        let mut id = 0;
        let status = IORegistryEntryGetRegistryEntryID(entry, &mut id);
        IOObjectRelease(entry);
        if status != 0 || id == 0 {
            return Err(gone());
        }
        Ok(id)
    }
}

/// Check both sides of open(2) and hand this exact descriptor to libntfs.
/// A reused BSD name must not redirect an in-flight Helper request.
pub fn open_source(source: &Source, read_only: bool, expected: Option<u64>) -> Result<File> {
    let open = |path: &Path| {
        File::options()
            .read(true)
            .write(!read_only)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(path)
    };

    match source {
        Source::Memory => Err(Failure::new("INVALID", "no backing file")),
        Source::Image(path) => {
            let before = path.symlink_metadata()?;
            if !before.is_file() {
                return Err(Failure::new(
                    "INVALID",
                    "expected an ordinary NTFS image file",
                ));
            }
            let file = open(path)?;
            let opened = file.metadata()?;
            if !opened.is_file() || (before.dev(), before.ino()) != (opened.dev(), opened.ino()) {
                return Err(Failure::new(
                    "INVALID",
                    "--image requires a regular file, not a device or symlink",
                ));
            }
            Ok(file)
        }
        Source::Device(path) => {
            if !partition(path) {
                return Err(Failure::new("INVALID", "expected a /dev/diskNsM partition"));
            }
            let before = path.symlink_metadata()?;
            if !before.file_type().is_block_device() {
                return Err(Failure::new("INVALID", "expected a /dev/diskNsM partition"));
            }
            let initial = media_id(path)?;
            if expected.is_some_and(|id| id != initial) {
                return Err(Failure::new("DISCONNECTED", "IOMedia identity mismatch"));
            }
            let out = Command::new("/usr/sbin/diskutil")
                .args(["info", "-plist"])
                .arg(path)
                .output()?;
            if !out.status.success() {
                return Err(Failure::new("IO", "cannot query device identity"));
            }
            if info_field(&out.stdout, "Internal")? != "false"
                || info_field(&out.stdout, "WholeDisk")? != "false"
                || Path::new(&info_field(&out.stdout, "DeviceNode")?) != path
            {
                return Err(Failure::new(
                    "PERMISSION",
                    "only external NTFS partitions are supported",
                ));
            }
            if mounts()?.iter().any(|m| Path::new(&m.source) == path) {
                return Err(Failure::new("BUSY", "the partition is still mounted"));
            }
            let file = open(path)?;
            let opened = file.metadata()?;
            if !opened.file_type().is_block_device()
                || (before.dev(), before.ino(), before.rdev())
                    != (opened.dev(), opened.ino(), opened.rdev())
                || media_id(path)? != initial
            {
                return Err(Failure::new("DISCONNECTED", "device changed while opening"));
            }
            if mounts()?.iter().any(|m| Path::new(&m.source) == path) {
                return Err(Failure::new("BUSY", "partition was remounted"));
            }
            Ok(file)
        }
    }
}

fn token() -> io::Result<String> {
    let mut bytes = [0u8; 12];
    getrandom::fill(&mut bytes).map_err(|_| io::Error::other("secure randomness unavailable"))?;
    Ok(bytes.iter().map(|x| format!("{x:02x}")).collect())
}

pub struct MountPoint {
    pub path: PathBuf,
    created: bool,
    lock: File,
}
impl MountPoint {
    pub fn prepare(o: &Options) -> Result<Self> {
        let raw = o.mount.clone().unwrap_or_else(|| match &o.volname {
            Some(name) => Path::new("/Volumes").join(name),
            None => std::env::temp_dir().join(format!("rust-nfs4-{}", std::process::id())),
        });
        let absolute = std::path::absolute(&raw)?;
        let name = absolute
            .file_name()
            .ok_or_else(|| Failure::new("INVALID", "invalid mount directory"))?;
        let parent = absolute.parent().unwrap().canonicalize()?;
        if matches!(o.source, Source::Device(_)) && parent != Path::new("/Volumes") {
            return Err(Failure::new(
                "INVALID",
                "external devices require a mount point under /Volumes",
            ));
        }
        let path = parent.join(name);
        if mounted_at(&path)?.is_some() {
            return Err(Failure::new("BUSY", "mount point is already mounted"));
        }
        let created = match fs::DirBuilder::new().mode(0o755).create(&path) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
            Err(e) => return Err(e.into()),
        };
        let lock = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&path)?;
        let point = Self {
            path,
            created,
            lock,
        };
        let meta = point.lock.metadata()?;
        // For privileged mounts do not let another user control the directory.
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
            return Err(Failure::new(
                "PERMISSION",
                "use a private, non-writable mountpoint owned by the mounting user",
            ));
        }
        point
            .lock
            .try_lock()
            .map_err(|_| Failure::new("BUSY", "mount directory is reserved"))?;
        if fs::read_dir(&point.path)?.next().transpose()?.is_some() {
            return Err(Failure::new(
                "BUSY",
                "refusing to cover a non-empty directory",
            ));
        }
        Ok(point)
    }
    pub fn start(&self, ep: &Endpoint) -> Result<Child> {
        let meta = self.lock.metadata()?;
        if mounted_at(&self.path)?.is_some() {
            return Err(Failure::new("BUSY", "mount point is already mounted"));
        }
        let current = self.path.symlink_metadata()?;
        if meta.ino() != current.ino()
            || meta.dev() != current.dev()
            || fs::read_dir(&self.path)?.next().transpose()?.is_some()
        {
            return Err(Failure::new(
                "BUSY",
                "mount directory changed during preparation",
            ));
        }
        spawn_helper(
            tokio::process::Command::new("/sbin/mount_nfs")
                .arg("-o")
                .arg(&ep.options)
                .arg(&ep.source)
                .arg(&self.path),
        )
    }
}
impl Drop for MountPoint {
    fn drop(&mut self) {
        if !self.created || !matches!(mounted_at(&self.path), Ok(None)) {
            return;
        }
        if let (Ok(a), Ok(b)) = (self.lock.metadata(), self.path.symlink_metadata()) {
            if a.ino() == b.ino() && a.dev() == b.dev() {
                let _ = fs::remove_dir(&self.path);
            }
        }
    }
}

pub fn mounted_at(path: &Path) -> io::Result<Option<Mounted>> {
    let normalized = PathBuf::from(path.to_string_lossy().nfc().collect::<String>());
    Ok(mounts()?.into_iter().find(|m| m.path == normalized))
}

fn spawn_helper(cmd: &mut tokio::process::Command) -> Result<Child> {
    Ok(cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?)
}

/// Dropping a timed-out output() future only schedules a kill. Wait for the
/// child to exit before using even a successful table read as evidence.
async fn wait_helper(
    mut child: Child,
    limit: Duration,
    code: &'static str,
    name: &str,
) -> Result<()> {
    let mut stderr = child.stderr.take().expect("helper stderr is piped");
    let mut bytes = Vec::new();
    let wait = async {
        let failure = match timeout(limit, child.wait()).await {
            Ok(Ok(status)) => return Ok(status),
            Ok(Err(e)) if e.raw_os_error() == Some(libc::ECHILD) => return Err(e.into()),
            Ok(Err(e)) => Failure::from(e),
            Err(_) => Failure::new(code, format!("{name} timed out")),
        };
        let _ = child.start_kill();
        loop {
            match child.wait().await {
                Ok(_) => break,
                Err(e) if e.raw_os_error() == Some(libc::ECHILD) => break,
                Err(e) => {
                    warn!(%e, "waiting for {name} to exit");
                    sleep(Duration::from_secs(1)).await;
                }
            }
        }
        Err(failure)
    };
    let (status, output) = tokio::join!(wait, stderr.read_to_end(&mut bytes));
    if status?.success() {
        return Ok(());
    }
    output?;
    let message = String::from_utf8_lossy(&bytes);
    Err(Failure::new(
        code,
        if message.trim().is_empty() {
            format!("{name} failed")
        } else {
            message.trim().to_owned()
        },
    ))
}

pub async fn wait_mount(child: Child) -> Result<()> {
    wait_helper(child, Duration::from_secs(20), "MOUNT_FAILED", "mount_nfs").await
}

pub(super) trait Kernel {
    const POLL: Duration = Duration::from_secs(1);
    fn mounts(&self) -> io::Result<Vec<Mounted>>;
    async fn unmount(&self, mount: &Mounted) -> Result<()>;
}

pub struct Darwin;
impl Kernel for Darwin {
    fn mounts(&self) -> io::Result<Vec<Mounted>> {
        mounts()
    }
    async fn unmount(&self, mount: &Mounted) -> Result<()> {
        let child = spawn_helper(tokio::process::Command::new("/sbin/umount").arg(&mount.path))?;
        wait_helper(child, Duration::from_secs(12), "BUSY", "umount").await
    }
}

/// Owned by the foreground supervisor until the kernel has released the
/// export. Only a mount confirmed during installation is ours to unmount.
pub(super) struct MountGuard<'a, K> {
    kernel: K,
    ep: &'a Endpoint,
    attachment: Attachment,
}

enum Attachment {
    Manual,
    Installing(PathBuf),
    Owned([i32; 2]),
}

impl<'a, K: Kernel> MountGuard<'a, K> {
    pub fn new(kernel: K, ep: &'a Endpoint) -> Self {
        Self {
            kernel,
            ep,
            attachment: Attachment::Manual,
        }
    }

    async fn table(&mut self) -> Vec<Mounted> {
        let mut warned = false;
        loop {
            match self.kernel.mounts() {
                Ok(table) => {
                    // A late mount may first show up during rollback. Once
                    // pinned, never adopt a second fsid at the same path.
                    if let Attachment::Installing(path) = &self.attachment {
                        let mut matches = table.iter().filter(|m| m.path == *path);
                        if let Some(m) = matches.next().filter(|m| m.belongs_to(self.ep)) {
                            if matches.next().is_none() {
                                self.attachment = Attachment::Owned(m.fsid);
                            }
                        }
                    }
                    return table;
                }
                Err(e) => {
                    if !warned {
                        warn!(%e, "cannot inspect mount table, retaining volume");
                        warned = true;
                    }
                    sleep(K::POLL).await;
                }
            }
        }
    }

    /// A timeout or nonzero exit can still leave an installed mount. Pin its
    /// identity for rollback without announcing a failed installation.
    pub async fn confirm(&mut self, path: &Path, status: Result<()>) -> Result<()> {
        let path = PathBuf::from(path.to_string_lossy().nfc().collect::<String>());
        self.attachment = Attachment::Installing(path);
        self.table().await;
        if matches!(self.attachment, Attachment::Installing(_)) {
            sleep(K::POLL).await;
            self.table().await;
        }
        if matches!(self.attachment, Attachment::Owned(_)) {
            return status;
        }
        status?;
        Err(Failure::new(
            "MOUNT_FAILED",
            "kernel did not confirm this NFS mount",
        ))
    }

    /// Look up the original fsid even if the mount was moved or covered.
    /// A different fsid using the same endpoint is a manual client. It
    /// prevents shutdown but never gives us permission to unmount it.
    fn target<'b>(&self, table: &'b [Mounted]) -> Option<&'b Mounted> {
        let Attachment::Owned(fsid) = self.attachment else {
            return None;
        };
        let mut identity = table.iter().filter(|m| m.fsid == fsid);
        let m = identity.next()?;
        (m.belongs_to(self.ep)
            && identity.next().is_none()
            && table.iter().filter(|other| other.path == m.path).count() == 1)
            .then_some(m)
    }

    fn active(&self, table: &[Mounted]) -> bool {
        table.iter().filter(|m| m.belongs_to(self.ep)).any(|m| {
            // Darwin reports the same "127.0.0.1:/" for every TCP port.
            // For an automatic TCP mount only the requested path, then
            // the pinned fsid, distinguishes us from other local servers.
            match &self.attachment {
                Attachment::Installing(path) if self.ep.port != 0 => m.path == *path,
                Attachment::Owned(fsid) if self.ep.port != 0 => m.fsid == *fsid,
                _ => true,
            }
        })
    }

    async fn clients(&mut self) -> Option<Vec<Mounted>> {
        let mut table = self.table().await;
        if !self.active(&table) {
            // A single NOWAIT snapshot can miss a mount in transition.
            sleep(K::POLL.min(Duration::from_millis(100))).await;
            table = self.table().await;
        }
        self.active(&table).then_some(table)
    }

    /// Return true only after a complete table confirms no clients remain.
    pub async fn released(&mut self, stopping: bool) -> Result<bool> {
        if matches!(self.attachment, Attachment::Manual) && !stopping {
            return Ok(false);
        }
        let Some(table) = self.clients().await else {
            return Ok(true);
        };
        if !stopping {
            return Ok(false);
        }
        let manual = || Failure::new("BUSY", "unmount manually attached clients first");
        let m = self.target(&table).ok_or_else(manual)?;
        // Recheck the exact path, source and fsid immediately before spawning
        // umount. Never follow a replacement observed between snapshots.
        let current = self.table().await;
        if self.target(&current) != Some(m) {
            sleep(K::POLL).await;
            return Ok(false);
        }
        let result = self.kernel.unmount(m).await;
        if self.clients().await.is_none() {
            return Ok(true);
        }
        result?;
        Err(Failure::new("BUSY", "volume is still mounted"))
    }

    /// A client could finish attaching between the last inspection and
    /// closing the listener. Even a failed join must pass this final check.
    pub async fn after_drain(&mut self) -> Result<()> {
        let table = self.table().await;
        if !self.active(&table) {
            return Ok(());
        }
        warn!("NFS mount appeared during shutdown, retaining volume");
        while !matches!(self.released(true).await, Ok(true)) {
            sleep(K::POLL).await;
        }
        Err(Failure::new("IO", "NFS mount appeared during shutdown"))
    }
}

pub struct Endpoint {
    pub source: String,
    pub options: String,
    pub port: u16,
    socket: Option<(PathBuf, u64, u64, bool)>,
}

impl Endpoint {
    pub async fn bind(
        o: &Options,
        named: bool,
        recovery: Option<&super::recovery::Session>,
    ) -> Result<(Self, Listener)> {
        // This service is the only writer of the volume and the kernel is its
        // only client, which refreshes its own cache from every reply and at
        // open. Short client caching avoids a GETATTR per stat without the
        // minute-long windows FUSE-T uses (acregmax=60). Directory listings
        // stay shorter: converting a legacy ._ companion changes a directory
        // as a side effect. Keep kernel NFC conversion off: it rejects
        // non-ASCII symlink targets with '/' before sending CREATE. NTFS
        // folds component aliases itself. A link target is opaque text.
        let mut opts=format!("vers=4.0,sec=sys,hard,intr,retrycnt=0,nocallback,nosuid,nodev,rsize={},wsize={},acregmin=1,acregmax=10,acdirmin=1,acdirmax=3",o.rsize,o.wsize);
        if o.read_only {
            opts.push_str(",ro");
        }
        if o.nobrowse {
            opts.push_str(",nobrowse");
        }
        if named {
            opts.push_str(",namedattr");
        }
        if let Some(port) = o.port {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;
            let port = listener.local_addr()?.port();
            let reserved = !matches!(o.source, Source::Memory);
            opts.push_str(&format!(",tcp,port={port}"));
            if reserved {
                opts.push_str(",resvport");
            }
            return Ok((
                Self {
                    source: "127.0.0.1:/".into(),
                    options: opts,
                    port,
                    socket: None,
                },
                Listener::Loopback { listener, reserved },
            ));
        }
        // The server has acquired its durable session lock before we
        // consider replacing a stale socket. Never remove other file types.
        let socket = if let Some(r) = recovery {
            let path = r.dir.join("localnfs.rpc");
            match path.symlink_metadata() {
                Ok(old) => {
                    if !old.file_type().is_socket()
                        || old.uid() != unsafe { libc::geteuid() }
                        || old.nlink() != 1
                    {
                        return Err(Failure::new("BUSY", "unexpected entry at restart socket"));
                    }
                    match tokio::time::timeout(
                        std::time::Duration::from_secs(1),
                        tokio::net::UnixStream::connect(&path),
                    )
                    .await
                    {
                        Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused => (),
                        _ => {
                            return Err(Failure::new(
                                "BUSY",
                                "another listener owns the restart socket",
                            ))
                        }
                    }
                    let now = path.symlink_metadata()?;
                    if now.ino() != old.ino() || now.dev() != old.dev() {
                        return Err(Failure::new("BUSY", "restart socket was replaced"));
                    }
                    fs::remove_file(&path)?;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
            path
        } else {
            let dir = PathBuf::from(format!("/private/tmp/localnfs-{}", token()?));
            fs::DirBuilder::new().mode(0o700).create(&dir)?;
            dir.join("rpc")
        };
        let source = format!("<{}>:/", socket.display());
        opts.push_str(&format!(",proto=ticotsord,port={}", socket.display()));
        let listener = UnixListener::bind(&socket).inspect_err(|_| {
            if recovery.is_none() {
                let _ = fs::remove_dir(socket.parent().unwrap());
            }
        })?;
        let meta = socket.symlink_metadata()?;
        let ep = Self {
            source,
            options: opts,
            port: 0,
            socket: Some((socket, meta.dev(), meta.ino(), recovery.is_none())),
        };
        Ok((ep, Listener::Local(listener)))
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if let Some((socket, dev, ino, temporary)) = &self.socket {
            if socket
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_socket() && m.dev() == *dev && m.ino() == *ino)
            {
                let _ = fs::remove_file(socket);
            }
            if *temporary {
                let _ = fs::remove_dir(socket.parent().unwrap());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_only_partition_device_nodes() {
        assert!(partition(Path::new("/dev/disk13s5")));
        for p in [
            "/dev/disk2",
            "/dev/disk3s",
            "/dev/disk2s1/../disk2s2",
            "/dev/rdisk2s1",
            "/tmp/test",
            "/dev/disk0s1s2",
        ] {
            assert!(!partition(Path::new(p)));
        }
    }
    #[test]
    fn table_can_be_read_without_triggering_mount_io() {
        assert!(!mounts().unwrap().is_empty());
    }
}

#[cfg(test)]
mod lifecycle;
