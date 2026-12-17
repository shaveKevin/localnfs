//! A serialized NTFS backend. One bounded queue and one dedicated blocking
//! thread own each mount. No raw inode, volume or borrowed request crosses
//! a thread boundary, even if an async caller is cancelled mid-operation.
//!
//! Interrupted namespace changes can leave a dirty volume, named data streams
//! and recovery links. Inspect a read-only copy with [NtfsVfs::recovery_report]
//! or explicitly resolve proven states on a new image with [NtfsVfs::recover_copy].
//! See the crate README for ordering, ownership and power-loss limits.
#[cfg(test)]
mod crash;
#[cfg(test)]
mod durability_tests;
mod ffi;
mod names;
mod volume;

use async_trait::async_trait;
use localnfs_vfs::*;
use std::{
    error::Error,
    fmt,
    fs::File,
    io,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc as startup, Arc,
    },
    thread::{self, JoinHandle},
};
use tokio::sync::{mpsc, oneshot};
pub use volume::recovery::{RecoveryAction, RecoveryEntry, RecoveryOutcome, RecoveryReport};
use volume::{destination, stream, Volume, MAX_ATTR};

/// How far a client-requested sync (NFS COMMIT, stable WRITE) and the
/// ordering points of namespace changes go before they are acknowledged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Durability {
    /// Hand writes to the device in order (F_BARRIERFSYNC on an image file,
    /// fsync on a block device) and acknowledge. A drive cache flush follows
    /// within [FLUSH_INTERVAL] of the last ordered sync and at every close.
    /// This matches macOS fsync(2) on local volumes. Power loss can drop
    /// the last acknowledged changes that are still in the drive cache.
    #[default]
    Ordered,
    /// Flush the drive cache (F_FULLFSYNC or DKIOCSYNCHRONIZE) at every
    /// sync before acknowledging it.
    Full,
}

impl std::str::FromStr for Durability {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s {
            "ordered" => Ok(Self::Ordered),
            "full" => Ok(Self::Full),
            _ => Err(()),
        }
    }
}

impl fmt::Display for Durability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Ordered => "ordered",
            Self::Full => "full",
        })
    }
}

/// Upper bound between an ordered sync and the drive cache flush covering it
/// while the volume stays mounted.
pub const FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(Clone, Copy, Debug)]
pub struct MountOptions {
    pub uid: u32,
    pub gid: u32,
    pub read_only: bool,
    pub remove_hiberfile: bool,
    pub durability: Durability,
}

impl Default for MountOptions {
    fn default() -> Self {
        Self {
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            read_only: false,
            remove_hiberfile: false,
            durability: Durability::default(),
        }
    }
}

#[derive(Debug)]
pub struct MountError(&'static str, String);

impl MountError {
    pub fn code(&self) -> &'static str {
        self.0
    }
}
impl fmt::Display for MountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.1, self.0)
    }
}
impl Error for MountError {}

impl From<io::Error> for MountError {
    fn from(error: io::Error) -> Self {
        let code = match error.raw_os_error() {
            Some(libc::EBUSY | libc::EAGAIN) => "BUSY",
            Some(libc::EPERM | libc::EACCES) => "PERMISSION",
            Some(libc::EROFS) => "READ_ONLY",
            Some(libc::EINVAL | libc::EISDIR | libc::ELOOP | libc::ENAMETOOLONG) => "INVALID",
            Some(libc::EOPNOTSUPP | libc::ENOTSUP | libc::ENOSYS) => "UNSUPPORTED",
            _ if error.kind() == io::ErrorKind::InvalidInput => "INVALID",
            _ => "IO",
        };
        Self(code, error.to_string())
    }
}

enum Job {
    Run(Box<dyn FnOnce(&mut Volume) + Send>),
    // Complete the drive cache flush that ordered syncs deferred.
    Flush,
    Unmount(oneshot::Sender<VfsResult<()>>),
}

#[derive(Debug)]
pub struct NtfsVfs {
    root: FileId,
    caps: Capabilities,
    tx: Option<mpsc::Sender<Job>>,
    worker: Option<JoinHandle<()>>,
}

impl NtfsVfs {
    /// Resolve interrupted namespace operations on a **new** disposable image.
    ///
    /// This blocking operation takes an exclusive lock on a regular, read-only
    /// source. Keep other writers away and use a trusted output directory.
    /// The output path must not exist. It is published only after a read-only
    /// verification pass. The copy stays dirty and requires independent checks.
    /// No device, journal replay, automatic repair or in-place operation.
    pub fn recover_copy(source: &Path, output: &Path) -> Result<Vec<RecoveryOutcome>, MountError> {
        Self::recover_copy_with_guard(source, output, |_, _| Ok(()))
    }

    /// Like [Self::recover_copy], with a process isolation hook. Invoked once
    /// after copying the bytes, before parsing NTFS. The two paths are the
    /// temporary file and the intended output. The caller must permit checking
    /// and unlinking the former and linking it at the latter. Never move,
    /// replace, reopen for writing, or modify either path from the hook.
    pub fn recover_copy_with_guard(
        source: &Path,
        output: &Path,
        guard: impl FnOnce(&Path, &Path) -> io::Result<()>,
    ) -> Result<Vec<RecoveryOutcome>, MountError> {
        volume::recovery::recover_copy(source, output, guard)
    }

    /// Publish a new, owner-private directory of ordinary small files.
    ///
    /// This native import API is for exclusive use without a mounted export.
    /// Each pair is one UTF-8 component and its bytes. The whole request is
    /// checked before mutation (1..=4096 files, <=64 KiB each, <=16 MiB total).
    /// The serial worker stages and reads back every file, synchronizes the
    /// volume, then performs a logged directory rename before returning.
    /// Cancellation after admission does not interrupt the worker. On error,
    /// inspect the destination and any .localnfs-batch-* staging directory.
    /// Never retries, overwrites a destination or discards an uncertain stage.
    pub async fn publish_directory(
        &self,
        parent: FileId,
        name: &str,
        files: &[(&str, &[u8])],
    ) -> VfsResult<FileId> {
        self.writable()?;
        destination(name)?;
        if name.starts_with("._")
            || name.starts_with('$')
            || name.eq_ignore_ascii_case("System Volume Information")
        {
            return Err(VfsError::PermissionDenied);
        }
        if !(1..=4096).contains(&files.len()) {
            return Err(VfsError::InvalidArgument);
        }
        let mut bytes = 0;
        for &(component, data) in files {
            destination(component)?;
            if component.starts_with("._") {
                return Err(VfsError::PermissionDenied);
            }
            if data.len() > 65536 {
                return Err(VfsError::FileTooBig);
            }
            bytes += data.len();
            if bytes > 16 * 1024 * 1024 {
                return Err(VfsError::FileTooBig);
            }
        }
        let permit = self.reserve().await?;
        let name = name.to_owned();
        let files: Vec<_> = files
            .iter()
            .map(|&(n, b)| (n.to_owned(), b.to_owned()))
            .collect();
        Self::send(permit, move |v| v.publish(parent, &name, &files)).await
    }

    /// Inspect outstanding namespace intents on an explicitly read-only mount.
    /// This is diagnostic evidence from the image, never authorization to
    /// replay operations, delete links or mark the filesystem clean.
    pub async fn recovery_report(&self) -> VfsResult<Vec<RecoveryReport>> {
        if !self.caps.read_only {
            return Err(VfsError::PermissionDenied);
        }
        self.call(|v| v.recovery_report()).await
    }

    pub fn mount(path: &Path, options: MountOptions) -> Result<NtfsVfs, MountError> {
        let file = File::options()
            .read(true)
            .write(!options.read_only)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(path)?;
        Self::mount_file(file, options)
    }

    /// Take ownership of an already verified file without re-opening its path.
    /// The caller must not keep aliases of the descriptor or modify the volume.
    pub fn mount_file(file: File, options: MountOptions) -> Result<Self, MountError> {
        let (started, ready) = startup::sync_channel(1);
        let (tx, mut rx) = mpsc::channel(16);
        let unflushed = Arc::new(AtomicBool::new(false));
        let hint = unflushed.clone();
        let worker = thread::Builder::new()
            .name("ntfs-io".into())
            .spawn(move || {
                let mut volume = match Volume::mount(file, options) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = started.send(Err(e));
                        return;
                    }
                };
                if started.send(Ok((volume.root, volume.caps))).is_err() {
                    return;
                }
                while let Some(job) = rx.blocking_recv() {
                    match job {
                        Job::Run(run) => {
                            run(&mut volume);
                            if !volume.failed && volume.has_unflushed() {
                                hint.store(true, Ordering::Release);
                            }
                        }
                        Job::Flush => {
                            // A failure marks the drive failed in the bridge;
                            // later requests then report it.
                            if !volume.failed && volume.flush_unflushed().is_err() {
                                volume.failed = true;
                            }
                        }
                        Job::Unmount(reply) => {
                            rx.close();
                            let result = volume.shutdown();
                            drop(volume); // release the descriptor lock before replying
                            let _ = reply.send(result);
                            return;
                        }
                    }
                }
            })?;
        let (root, caps) = ready
            .recv()
            .map_err(|_| MountError("IO", "mount worker exited".into()))??;
        if !caps.read_only && options.durability == Durability::Ordered {
            Self::start_flusher(tx.downgrade(), unflushed);
        }
        Ok(Self {
            root,
            caps,
            tx: Some(tx),
            worker: Some(worker),
        })
    }

    // Bound the window in which an acknowledged ordered sync can still sit
    // in a drive cache. Holds only a weak sender: dropping or unmounting
    // the volume ends it within one interval.
    fn start_flusher(weak: mpsc::WeakSender<Job>, unflushed: Arc<AtomicBool>) {
        let _ = thread::Builder::new()
            .name("ntfs-flush".into())
            .spawn(move || loop {
                thread::sleep(FLUSH_INTERVAL);
                let Some(tx) = weak.upgrade() else {
                    return;
                };
                if unflushed.swap(false, Ordering::AcqRel) {
                    match tx.try_send(Job::Flush) {
                        Ok(()) => {}
                        // Busy queue: retry on the next tick.
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            unflushed.store(true, Ordering::Release)
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => return,
                    }
                } else if tx.is_closed() {
                    return;
                }
            });
    }

    fn writable(&self) -> VfsResult<()> {
        if self.caps.read_only {
            Err(VfsError::ReadOnly)
        } else {
            Ok(())
        }
    }

    async fn reserve(&self) -> VfsResult<mpsc::Permit<'_, Job>> {
        self.tx
            .as_ref()
            .ok_or(VfsError::Stale)?
            .reserve()
            .await
            .map_err(|_| VfsError::Stale)
    }

    async fn send<T: Send + 'static>(
        permit: mpsc::Permit<'_, Job>,
        operation: impl FnOnce(&mut Volume) -> VfsResult<T> + Send + 'static,
    ) -> VfsResult<T> {
        let (reply, result) = oneshot::channel();
        let queued = tracing::enabled!(target: "localnfs_perf", tracing::Level::TRACE)
            .then(std::time::Instant::now);
        permit.send(Job::Run(Box::new(move |v| {
            if v.failed && !v.caps.read_only {
                let _ = reply.send(Err(VfsError::Io(
                    "previous volume failure, close and inspect read-only".into(),
                )));
                return;
            }
            let sample = queued.map(|at| (at.elapsed(), v.stats(), std::time::Instant::now()));
            let result = operation(v);
            if let Some((wait, before, began)) = sample {
                let after = v.stats();
                tracing::trace!(target: "localnfs_perf",
                    queue_us = wait.as_micros() as u64,
                    worker_us = began.elapsed().as_micros() as u64,
                    read_bytes = after.read_bytes.wrapping_sub(before.read_bytes),
                    write_bytes = after.write_bytes.wrapping_sub(before.write_bytes),
                    barriers = after.barriers.wrapping_sub(before.barriers),
                    barrier_us = after.barrier_ns.wrapping_sub(before.barrier_ns) / 1000,
                    "worker");
            }
            if matches!(&result, Err(VfsError::Io(_))) {
                v.failed = true;
            }
            let _ = reply.send(result);
        })));
        result.await.map_err(|_| VfsError::Stale)?
    }

    async fn call<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Volume) -> VfsResult<T> + Send + 'static,
    ) -> VfsResult<T> {
        Self::send(self.reserve().await?, operation).await
    }

    async fn create(
        &self,
        parent: u64,
        name: &str,
        dir: bool,
        mode: u32,
        target: &str,
    ) -> VfsResult<u64> {
        self.writable()?;
        volume::validate_mode(mode)?;
        destination(name)?;
        let name = name.to_owned();
        let target = target.to_owned();
        self.call(move |v| v.create(parent, &name, dir, mode, &target))
            .await
    }
}

impl Drop for NtfsVfs {
    fn drop(&mut self) {
        // Drain accepted work and unmount before the caller can reuse the path.
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[async_trait]
impl Vfs for NtfsVfs {
    fn root_id(&self) -> FileId {
        self.root
    }
    fn reads_update_atime(&self) -> bool {
        false
    }
    fn validate_setattr(&self, changes: SetAttr) -> VfsResult<()> {
        volume::validate_setattr(changes)
    }
    fn capabilities(&self) -> Capabilities {
        self.caps
    }
    async fn statfs(&self) -> VfsResult<StatFs> {
        self.call(|v| v.space()).await
    }
    async fn getattr(&self, id: FileId) -> VfsResult<FileAttr> {
        self.call(move |v| v.stat(id)).await
    }
    async fn getattr_with_birthtime(&self, id: FileId) -> VfsResult<(FileAttr, Option<Timestamp>)> {
        self.call(move |v| {
            let row = v.metadata(id, false, false)?;
            Ok((row.attr, row.birthtime))
        })
        .await
    }
    fn validate_birthtime(&self, time: Timestamp) -> VfsResult<()> {
        volume::validate_birthtime(time)
    }
    async fn setattr_with_birthtime(
        &self,
        id: FileId,
        changes: SetAttr,
        time: Timestamp,
    ) -> VfsResult<FileAttr> {
        self.writable()?;
        self.call(move |v| v.setattr(id, changes, Some(time))).await
    }
    async fn readdir_attrs(
        &self,
        ids: &[FileId],
        want_named: bool,
    ) -> VfsResult<Option<Vec<VfsResult<DirAttr>>>> {
        if ids.len() > MAX_DIR_BATCH {
            return Err(VfsError::InvalidArgument);
        }
        let ids = ids.to_vec();
        self.call(move |v| {
            let mut rows = Vec::with_capacity(ids.len());
            for id in ids {
                let row = v.metadata(id, true, want_named);
                if matches!(row, Err(VfsError::Io(_))) {
                    v.failed = true;
                }
                rows.push(row);
            }
            Ok(Some(rows))
        })
        .await
    }
    async fn lookup(&self, parent: FileId, name: &str) -> VfsResult<FileId> {
        validate_name(name)?;
        let name = name.to_owned();
        self.call(move |v| v.resolve(parent, &name).map(|pair| pair.0))
            .await
    }
    async fn parent_of(&self, id: FileId) -> VfsResult<FileId> {
        self.call(move |v| v.parent(id)).await
    }
    async fn readdir(
        &self,
        id: FileId,
        cookie: u64,
        limit: usize,
    ) -> VfsResult<(Vec<DirEntry>, bool)> {
        self.call(move |v| v.entries(id, cookie, limit)).await
    }
    async fn read(&self, id: FileId, offset: u64, count: u32) -> VfsResult<(Vec<u8>, bool)> {
        self.call(move |v| v.read(id, offset, count)).await
    }
    async fn write(&self, id: FileId, offset: u64, data: &[u8]) -> VfsResult<u32> {
        self.writable()?;
        if data.len() > MAX_IO {
            return Err(VfsError::InvalidArgument);
        }
        let permit = self.reserve().await?;
        let data = data.to_owned();
        Self::send(permit, move |v| v.write(id, offset, &data)).await
    }
    async fn create_file(&self, parent: FileId, name: &str, mode: u32) -> VfsResult<FileId> {
        self.create(parent, name, false, mode, "").await
    }
    async fn create_dir(&self, parent: FileId, name: &str, mode: u32) -> VfsResult<FileId> {
        self.create(parent, name, true, mode, "").await
    }
    async fn remove(&self, parent: FileId, name: &str) -> VfsResult<()> {
        self.writable()?;
        validate_name(name)?;
        let name = name.to_owned();
        self.call(move |v| v.remove(parent, &name)).await
    }
    async fn rename(&self, from: FileId, old: &str, to: FileId, new: &str) -> VfsResult<()> {
        self.writable()?;
        validate_name(old)?;
        destination(new)?;
        let (old, new) = (old.to_owned(), new.to_owned());
        self.call(move |v| v.rename(from, &old, to, &new)).await
    }
    async fn setattr(&self, id: FileId, changes: SetAttr) -> VfsResult<FileAttr> {
        self.writable()?;
        self.call(move |v| v.setattr(id, changes, None)).await
    }
    async fn open(&self, id: FileId, write: bool) -> VfsResult<()> {
        if write {
            self.writable()?;
        }
        self.call(move |v| v.open(id, write)).await
    }
    async fn close(&self, id: FileId) -> VfsResult<()> {
        self.call(move |v| v.close(id)).await
    }
    async fn fsync(&self, id: FileId, _data_only: bool) -> VfsResult<()> {
        self.call(move |v| v.sync_ordered(Some(id))).await
    }
    async fn sync_volume(&self) -> VfsResult<()> {
        self.call(move |v| v.sync_ordered(None)).await
    }
    async fn unmount(&self) -> VfsResult<()> {
        let (reply, result) = oneshot::channel();
        self.reserve().await?.send(Job::Unmount(reply));
        result.await.map_err(|_| VfsError::Stale)?
    }
    async fn readlink(&self, id: FileId) -> VfsResult<String> {
        self.call(move |v| v.readlink(id)).await
    }
    async fn symlink(&self, parent: FileId, name: &str, target: &str) -> VfsResult<FileId> {
        if target.is_empty() || target.contains('\0') {
            return Err(VfsError::InvalidArgument);
        }
        if target.len() > 4096 {
            return Err(VfsError::NameTooLong);
        }
        self.create(parent, name, false, 0o777, target).await
    }
    async fn link(&self, id: FileId, parent: FileId, name: &str) -> VfsResult<()> {
        self.writable()?;
        destination(name)?;
        let name = name.to_owned();
        self.call(move |v| v.link(id, parent, &name)).await
    }
    async fn listxattr(&self, id: FileId) -> VfsResult<Vec<String>> {
        self.call(move |v| v.list(id)).await
    }
    async fn has_named_streams(&self, id: FileId) -> VfsResult<bool> {
        self.call(move |v| v.has_named_streams(id)).await
    }
    async fn has_xattrs(&self, id: FileId) -> VfsResult<bool> {
        self.call(move |v| v.has_xattrs(id)).await
    }
    async fn getxattr(&self, id: FileId, name: &str) -> VfsResult<Vec<u8>> {
        let name = stream(name)?;
        self.call(move |v| v.get(id, name)).await
    }
    async fn xattr_size(&self, id: FileId, name: &str) -> VfsResult<u64> {
        let name = stream(name)?;
        self.call(move |v| v.read_stream(id, name, 0, 0).map(|(_, size)| size))
            .await
    }
    async fn readxattr(
        &self,
        id: FileId,
        name: &str,
        offset: u64,
        count: u32,
    ) -> VfsResult<(Vec<u8>, bool)> {
        let name = stream(name)?;
        self.call(move |v| {
            let (data, size) = v.read_stream(id, name, offset, count)?;
            let eof = size.saturating_sub(offset) == data.len() as u64;
            Ok((data, eof))
        })
        .await
    }
    async fn writexattr(&self, id: FileId, name: &str, offset: u64, data: &[u8]) -> VfsResult<()> {
        self.writable()?;
        if data.len() > MAX_IO {
            return Err(VfsError::InvalidArgument);
        }
        let name = stream(name)?;
        let permit = self.reserve().await?;
        let data = data.to_owned();
        Self::send(permit, move |v| {
            v.patch_stream(id, name, offset, Some(&data))
        })
        .await
    }
    async fn truncatexattr(&self, id: FileId, name: &str, size: u64) -> VfsResult<()> {
        self.writable()?;
        if size > MAX_XATTR_SIZE {
            return Err(VfsError::FileTooBig);
        }
        let name = stream(name)?;
        self.call(move |v| v.patch_stream(id, name, size, None))
            .await
    }
    async fn setxattr(&self, id: FileId, name: &str, value: &[u8]) -> VfsResult<()> {
        self.writable()?;
        if value.len() > MAX_ATTR {
            return Err(VfsError::FileTooBig);
        }
        let name = stream(name)?;
        let permit = self.reserve().await?;
        let value = value.to_owned();
        Self::send(permit, move |v| v.set(id, name, Some(&value))).await
    }
    async fn removexattr(&self, id: FileId, name: &str) -> VfsResult<()> {
        self.writable()?;
        let name = stream(name)?;
        self.call(move |v| v.set(id, name, None)).await
    }
}
