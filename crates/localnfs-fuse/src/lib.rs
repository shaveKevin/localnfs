//! Source adapter for the local high-level C callback header. One bounded
//! queue per volume keeps potentially blocking callbacks off Tokio workers.
//! See the crate README for supported callbacks and identity assumptions.

mod abi;
#[cfg(all(target_os = "macos", feature = "mount"))]
mod mount;
mod volume;

use abi::Ops;
use async_trait::async_trait;
use libc::{c_char, c_int, c_void};
use localnfs_vfs::*;
use std::{sync::mpsc as startup, thread};
use tokio::sync::{mpsc, oneshot};
use volume::{Volume, ROOT};

struct PrivateData(*mut c_void);
// SAFETY: from_raw requires the caller to transfer exclusive callback use
// of the supplied data to a dedicated thread through destroy.
unsafe impl Send for PrivateData {}
impl PrivateData {
    fn start(self, volume: &mut Volume) -> VfsResult<()> {
        volume.start(self.0)
    }
}

enum Job {
    Call(Box<dyn FnOnce(&mut Volume) + Send>),
    Stop(oneshot::Sender<VfsResult<()>>),
}

// Cancellation can race with a completed open whose result is still in the
// oneshot. Reserve room for cleanup before dispatch, so Drop never blocks
// the caller and a full queue cannot leak a reference.
struct PendingOpen<'a> {
    id: FileId,
    pending: Option<(mpsc::Permit<'a, Job>, oneshot::Receiver<VfsResult<()>>)>,
}

impl PendingOpen<'_> {
    async fn finish(mut self) -> VfsResult<()> {
        let (_, result) = self.pending.as_mut().unwrap();
        let status = result.await;
        self.pending = None;
        status.map_err(|_| VfsError::Stale)?
    }
}

impl Drop for PendingOpen<'_> {
    fn drop(&mut self) {
        if let Some((slot, mut result)) = self.pending.take() {
            let id = self.id;
            slot.send(Job::Call(Box::new(move |v| {
                // The single worker has already delivered the result by
                // the time this job runs. Failed opens own no reference.
                if matches!(result.try_recv(), Ok(Ok(()))) {
                    v.cancel_open(id);
                }
            })));
        }
    }
}

/// A serialized mount-local adapter. Drop waits for accepted work and
/// destroy. Call Vfs::unmount first to observe final synchronization errors.
pub struct FuseVfs {
    caps: Capabilities,
    setattr_support: abi::SetattrSupport,
    no_appledouble: bool,
    report_birthtime: bool,
    jobs: Option<mpsc::Sender<Job>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl FuseVfs {
    /// Start the callback worker and verify the root directory synchronously.
    ///
    /// # Safety
    /// `operations` must point to a fully initialized `struct fuse_operations`
    /// from this crate's header, with its exact byte size and FUSE_USE_VERSION.
    /// The table is copied. Code and private data must remain valid until the
    /// worker exits, including on an initialization error. Callbacks may run on
    /// another thread and must respect the documented pointer lifetimes, sizes,
    /// and synchronous filler contract. No exceptions may cross the C ABI.
    pub unsafe fn from_raw(
        operations: *const c_void,
        size: usize,
        version: c_int,
        data: *mut c_void,
        read_only: bool,
    ) -> VfsResult<Self> {
        // SAFETY: the caller supplies the matching header's initialized table.
        let ops = unsafe { Ops::copy(operations, size, version) }?;
        let setattr_support = ops.setattr_support();
        let caps = Capabilities {
            read_only: read_only || !ops.mutates(),
            symlinks: ops.common.readlink.is_some(),
            hardlinks: ops.common.link.is_some(),
            xattrs: ops.common.listxattr.is_some() && ops.common.getxattr.is_some(),
            ..Capabilities::default()
        };
        let data = PrivateData(data);
        let (tx, mut rx) = mpsc::channel::<Job>(16);
        let (send, ready) = startup::sync_channel(1);
        let worker = thread::Builder::new()
            .name("fuse-callbacks".into())
            .spawn(move || {
                let mut volume = Volume::new(ops);
                let start = data.start(&mut volume);
                let running = start.is_ok();
                let mut stop = None;
                if send.send(start).is_ok() && running {
                    while let Some(job) = rx.blocking_recv() {
                        match job {
                            Job::Call(f) => f(&mut volume),
                            Job::Stop(reply) => {
                                rx.close();
                                stop = Some(reply);
                                break;
                            }
                        }
                    }
                }
                let result = volume.shutdown();
                if let Some(reply) = stop {
                    let _ = reply.send(result);
                }
            })
            .map_err(|e| VfsError::Io(e.to_string()))?;
        let fs = Self {
            caps,
            setattr_support,
            no_appledouble: false,
            report_birthtime: true,
            jobs: Some(tx),
            worker: Some(worker),
        };
        ready
            .recv()
            .map_err(|_| VfsError::Io("callback worker exited".into()))??;
        Ok(fs)
    }

    fn check_name(&self, name: &str, mutation: bool) -> VfsResult<()> {
        validate_name(name)?;
        if self.no_appledouble && name.starts_with("._") {
            return Err(if mutation {
                VfsError::PermissionDenied
            } else {
                VfsError::NotFound
            });
        }
        Ok(())
    }

    fn writable(&self) -> VfsResult<()> {
        if self.caps.read_only {
            Err(VfsError::ReadOnly)
        } else {
            Ok(())
        }
    }

    async fn reserve(&self) -> VfsResult<mpsc::Permit<'_, Job>> {
        self.jobs
            .as_ref()
            .ok_or(VfsError::Stale)?
            .reserve()
            .await
            .map_err(|_| VfsError::Stale)
    }

    async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Volume) -> VfsResult<T> + Send + 'static,
    ) -> VfsResult<T> {
        let (reply, result) = oneshot::channel();
        self.reserve()
            .await?
            .send(Job::Call(Box::new(move |volume| {
                let _ = reply.send(f(volume));
            })));
        result.await.map_err(|_| VfsError::Stale)?
    }
}

impl Drop for FuseVfs {
    fn drop(&mut self) {
        self.jobs.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[async_trait]
impl Vfs for FuseVfs {
    fn root_id(&self) -> FileId {
        ROOT
    }
    fn capabilities(&self) -> Capabilities {
        self.caps
    }
    fn validate_setattr(&self, changes: SetAttr) -> VfsResult<()> {
        self.setattr_support.validate(changes)
    }
    async fn statfs(&self) -> VfsResult<StatFs> {
        self.call(|v| v.statfs()).await
    }
    async fn getattr(&self, id: FileId) -> VfsResult<FileAttr> {
        self.call(move |v| v.getattr(id)).await
    }
    async fn getattr_with_birthtime(&self, id: FileId) -> VfsResult<(FileAttr, Option<Timestamp>)> {
        let report_birthtime = self.report_birthtime;
        self.call(move |v| v.metadata(id, report_birthtime)).await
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
        let named = want_named && self.caps.xattrs;
        let report_birthtime = self.report_birthtime;
        self.call(move |v| {
            let rows = ids
                .into_iter()
                .map(|id| v.dir_attr(id, named, report_birthtime))
                .collect();
            Ok(Some(rows))
        })
        .await
    }
    async fn lookup(&self, parent: FileId, name: &str) -> VfsResult<FileId> {
        self.check_name(name, false)?;
        let name = name.to_owned();
        self.call(move |v| v.lookup(parent, &name)).await
    }
    async fn parent_of(&self, id: FileId) -> VfsResult<FileId> {
        self.call(move |v| v.parent(id)).await
    }
    async fn readdir(
        &self,
        dir: FileId,
        cookie: u64,
        limit: usize,
    ) -> VfsResult<(Vec<DirEntry>, bool)> {
        let no_appledouble = self.no_appledouble;
        self.call(move |v| v.readdir(dir, cookie, limit, no_appledouble))
            .await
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
        let (reply, result) = oneshot::channel();
        permit.send(Job::Call(Box::new(move |v| {
            let _ = reply.send(v.write(id, offset, &data));
        })));
        result.await.map_err(|_| VfsError::Stale)?
    }
    async fn create_file(&self, parent: FileId, name: &str, mode: u32) -> VfsResult<FileId> {
        self.writable()?;
        self.check_name(name, true)?;
        let name = name.to_owned();
        self.call(move |v| v.create(parent, &name, mode, false))
            .await
    }
    async fn create_dir(&self, parent: FileId, name: &str, mode: u32) -> VfsResult<FileId> {
        self.writable()?;
        self.check_name(name, true)?;
        let name = name.to_owned();
        self.call(move |v| v.create(parent, &name, mode, true))
            .await
    }
    async fn remove(&self, parent: FileId, name: &str) -> VfsResult<()> {
        self.writable()?;
        self.check_name(name, true)?;
        let name = name.to_owned();
        self.call(move |v| v.remove(parent, &name)).await
    }
    async fn rename(
        &self,
        parent: FileId,
        name: &str,
        new_parent: FileId,
        dest: &str,
    ) -> VfsResult<()> {
        self.writable()?;
        self.check_name(name, true)?;
        self.check_name(dest, true)?;
        let (name, dest) = (name.to_owned(), dest.to_owned());
        self.call(move |v| v.rename(parent, &name, new_parent, &dest))
            .await
    }
    async fn setattr(&self, id: FileId, changes: SetAttr) -> VfsResult<FileAttr> {
        self.writable()?;
        self.call(move |v| v.setattr(id, changes)).await
    }
    async fn open(&self, id: FileId, write: bool) -> VfsResult<()> {
        if write {
            self.writable()?;
        }
        let mut slots = self
            .jobs
            .as_ref()
            .ok_or(VfsError::Stale)?
            .reserve_many(2)
            .await
            .map_err(|_| VfsError::Stale)?;
        let (reply, result) = oneshot::channel();
        let pending = PendingOpen {
            id,
            pending: Some((slots.next().unwrap(), result)),
        };
        slots.next().unwrap().send(Job::Call(Box::new(move |v| {
            let _ = reply.send(v.open(id, write));
        })));
        pending.finish().await
    }
    async fn close(&self, id: FileId) -> VfsResult<()> {
        self.call(move |v| v.close(id)).await
    }
    async fn flush(&self, id: FileId) -> VfsResult<()> {
        self.call(move |v| v.flush(id)).await
    }
    async fn fsync(&self, id: FileId, data_only: bool) -> VfsResult<()> {
        self.call(move |v| v.fsync(id, data_only)).await
    }
    async fn listxattr(&self, id: FileId) -> VfsResult<Vec<String>> {
        self.call(move |v| v.listxattr(id)).await
    }
    async fn getxattr(&self, id: FileId, name: &str) -> VfsResult<Vec<u8>> {
        validate_name(name)?;
        let name = name.to_owned();
        self.call(move |v| v.getxattr(id, &name)).await
    }
    async fn xattr_size(&self, id: FileId, name: &str) -> VfsResult<u64> {
        validate_name(name)?;
        let name = name.to_owned();
        self.call(move |v| v.xattr_size(id, &name)).await
    }
    async fn setxattr(&self, id: FileId, name: &str, value: &[u8]) -> VfsResult<()> {
        self.writable()?;
        validate_name(name)?;
        if value.len() > volume::MAX_XATTR {
            return Err(VfsError::FileTooBig);
        }
        let permit = self.reserve().await?;
        let (name, value) = (name.to_owned(), value.to_vec());
        let (reply, result) = oneshot::channel();
        permit.send(Job::Call(Box::new(move |v| {
            let _ = reply.send(v.modify_xattr(id, &name, Some(&value)));
        })));
        result.await.map_err(|_| VfsError::Stale)?
    }
    async fn removexattr(&self, id: FileId, name: &str) -> VfsResult<()> {
        self.writable()?;
        validate_name(name)?;
        let name = name.to_owned();
        self.call(move |v| v.modify_xattr(id, &name, None)).await
    }
    async fn sync_volume(&self) -> VfsResult<()> {
        self.call(Volume::sync).await
    }
    async fn unmount(&self) -> VfsResult<()> {
        let (reply, result) = oneshot::channel();
        self.reserve().await?.send(Job::Stop(reply));
        result.await.map_err(|_| VfsError::Stale)?
    }
    async fn readlink(&self, id: FileId) -> VfsResult<String> {
        self.call(move |v| v.readlink(id)).await
    }
    async fn symlink(&self, parent: FileId, name: &str, target: &str) -> VfsResult<FileId> {
        self.writable()?;
        self.check_name(name, true)?;
        if target.len() > MAX_IO {
            return Err(VfsError::NameTooLong);
        }
        let permit = self.reserve().await?;
        let (name, target) = (name.to_owned(), target.to_owned());
        let (reply, result) = oneshot::channel();
        permit.send(Job::Call(Box::new(move |v| {
            let _ = reply.send(v.symlink(parent, &name, &target));
        })));
        result.await.map_err(|_| VfsError::Stale)?
    }
    async fn link(&self, id: FileId, parent: FileId, name: &str) -> VfsResult<()> {
        self.writable()?;
        self.check_name(name, true)?;
        let name = name.to_owned();
        self.call(move |v| v.link(id, parent, &name)).await
    }
}

/// Entry point used by the local C header.
///
/// # Safety
/// `argv` must contain `argc` valid NUL-terminated arguments. The same table
/// and callback requirements as [FuseVfs::from_raw] apply until this returns.
#[no_mangle]
pub unsafe extern "C" fn localnfs_fuse_main(
    argc: c_int,
    argv: *const *const c_char,
    operations: *const c_void,
    size: usize,
    version: c_int,
    data: *mut c_void,
) -> c_int {
    #[cfg(all(target_os = "macos", feature = "mount"))]
    {
        // SAFETY: C header forwards its argv and operations unchanged.
        match unsafe { mount::run(argc, argv, operations, size, version, data) } {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("localnfs-fuse: {e}");
                1
            }
        }
    }
    #[cfg(not(all(target_os = "macos", feature = "mount")))]
    {
        let _ = (argc, argv, operations, size, version, data);
        eprintln!("localnfs-fuse: mounting requires macOS and the mount feature");
        1
    }
}

#[cfg(test)]
mod tests;
