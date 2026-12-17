//! Bound speculative work, inject failures before/after commit, and abort a
//! requesting task while the export still owns a multi-step operation.
use async_trait::async_trait;
use localnfs_vfs::*;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::sync::Notify;

const FIXTURE: &[u8] = include_bytes!("fixtures/fuset-all.bin");
const NAME: &str = "owner";
const SIDE: &str = "._owner";
const KEY: &str = "com.purentfs.test";
const VALUE: &[u8] = b"abc\0xyz";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Point {
    AfterSet,
    AfterRemoval,
    AfterLink,
    BeforeRename,
    AfterWrite,
    Sync,
}

#[derive(Default)]
struct Probe {
    inner: MemFs,
    fail: Mutex<Option<Point>>,
    pause: Mutex<Option<Point>>,
    entered: Notify,
    resume: Notify,
    scans: AtomicUsize,
    lookups: AtomicUsize,
    bytes_read: AtomicUsize,
    short_io: bool,
}

impl Probe {
    fn inject(&self, point: Point) {
        *self.fail.lock().unwrap() = Some(point);
    }
    async fn event(&self, point: Point) -> VfsResult<()> {
        let pause = self
            .pause
            .lock()
            .unwrap()
            .take_if(|current| *current == point)
            .is_some();
        if pause {
            self.entered.notify_one();
            self.resume.notified().await;
        }
        if self
            .fail
            .lock()
            .unwrap()
            .take_if(|current| *current == point)
            .is_some()
        {
            return Err(VfsError::NoSpace);
        }
        Ok(())
    }

    async fn setup(
        native: bool,
        short_io: bool,
    ) -> VfsResult<(Arc<Self>, Arc<ExportFs<Self>>, FileId)> {
        let probe = Arc::new(Self {
            short_io,
            ..Default::default()
        });
        let fs = Arc::new(
            ExportFs::new(probe.clone(), true, false, Duration::from_secs(1))
                .with_legacy_appledouble(true),
        );
        let inner = &probe.inner;
        let id = inner.create_file(inner.root_id(), NAME, 0o600).await?;
        if native {
            inner.setxattr(id, KEY, VALUE).await?;
            inner.setxattr(id, "second", b"value").await?;
        } else {
            let side = inner.create_file(inner.root_id(), SIDE, 0o600).await?;
            inner.write(side, 0, FIXTURE).await?;
        }
        Ok((probe, fs, id))
    }
}

#[async_trait]
impl Vfs for Probe {
    fn root_id(&self) -> FileId {
        self.inner.root_id()
    }
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
    async fn statfs(&self) -> VfsResult<StatFs> {
        self.inner.statfs().await
    }
    async fn getattr(&self, id: FileId) -> VfsResult<FileAttr> {
        self.inner.getattr(id).await
    }
    async fn lookup(&self, parent: FileId, name: &str) -> VfsResult<FileId> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        self.inner.lookup(parent, name).await
    }
    async fn parent_of(&self, id: FileId) -> VfsResult<FileId> {
        self.inner.parent_of(id).await
    }
    async fn readdir(
        &self,
        dir: FileId,
        cookie: u64,
        limit: usize,
    ) -> VfsResult<(Vec<DirEntry>, bool)> {
        self.scans.fetch_add(1, Ordering::Relaxed);
        self.inner.readdir(dir, cookie, limit).await
    }
    async fn readdir_attrs(
        &self,
        ids: &[FileId],
        want_named: bool,
    ) -> VfsResult<Option<Vec<VfsResult<DirAttr>>>> {
        let mut rows = Vec::new();
        for &id in ids {
            rows.push(Ok(DirAttr {
                attr: self.inner.getattr(id).await?,
                birthtime: None,
                has_named: want_named && self.inner.has_xattrs(id).await?,
                opaque: false,
            }));
        }
        Ok(Some(rows))
    }
    async fn read(&self, id: FileId, offset: u64, count: u32) -> VfsResult<(Vec<u8>, bool)> {
        let result = self
            .inner
            .read(
                id,
                offset,
                if self.short_io { count.min(13) } else { count },
            )
            .await?;
        self.bytes_read.fetch_add(result.0.len(), Ordering::Relaxed);
        Ok(result)
    }
    async fn write(&self, id: FileId, offset: u64, data: &[u8]) -> VfsResult<u32> {
        let written = self
            .inner
            .write(
                id,
                offset,
                if self.short_io {
                    &data[..data.len().min(37)]
                } else {
                    data
                },
            )
            .await?;
        self.event(Point::AfterWrite).await?;
        Ok(written)
    }
    async fn create_file(&self, parent: FileId, name: &str, mode: u32) -> VfsResult<FileId> {
        self.inner.create_file(parent, name, mode).await
    }
    async fn create_dir(&self, parent: FileId, name: &str, mode: u32) -> VfsResult<FileId> {
        self.inner.create_dir(parent, name, mode).await
    }
    async fn remove(&self, parent: FileId, name: &str) -> VfsResult<()> {
        self.inner.remove(parent, name).await
    }
    async fn link(&self, id: FileId, parent: FileId, name: &str) -> VfsResult<()> {
        self.inner.link(id, parent, name).await?;
        self.event(Point::AfterLink).await
    }
    async fn rename(&self, p: FileId, name: &str, q: FileId, new: &str) -> VfsResult<()> {
        self.event(Point::BeforeRename).await?;
        self.inner.rename(p, name, q, new).await
    }
    async fn setattr(&self, id: FileId, changes: SetAttr) -> VfsResult<FileAttr> {
        self.inner.setattr(id, changes).await
    }
    async fn fsync(&self, id: FileId, data_only: bool) -> VfsResult<()> {
        self.event(Point::Sync).await?;
        self.inner.fsync(id, data_only).await
    }
    async fn sync_volume(&self) -> VfsResult<()> {
        self.inner.sync_volume().await
    }
    async fn listxattr(&self, id: FileId) -> VfsResult<Vec<String>> {
        self.inner.listxattr(id).await
    }
    async fn getxattr(&self, id: FileId, name: &str) -> VfsResult<Vec<u8>> {
        self.inner.getxattr(id, name).await
    }
    async fn setxattr(&self, id: FileId, name: &str, value: &[u8]) -> VfsResult<()> {
        self.inner.setxattr(id, name, value).await?;
        self.event(Point::AfterSet).await
    }
    async fn removexattr(&self, id: FileId, name: &str) -> VfsResult<()> {
        self.inner.removexattr(id, name).await?;
        self.event(Point::AfterRemoval).await
    }
}

#[tokio::test]
async fn aborted_rpc_cannot_skip_completion_or_release_the_export_lock() -> VfsResult<()> {
    for point in [Point::AfterSet, Point::AfterRemoval, Point::AfterLink] {
        let (probe, fs, id) = Probe::setup(point == Point::AfterRemoval, false).await?;
        let root = fs.root_id();
        *probe.pause.lock().unwrap() = Some(point);
        let task = tokio::spawn({
            let fs = fs.clone();
            async move {
                match point {
                    Point::AfterSet => fs.import_appledouble(root, NAME).await.map(drop),
                    Point::AfterRemoval => fs.export_appledouble(root, NAME).await.map(drop),
                    _ => fs.rename(root, NAME, root, "renamed").await,
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(3), probe.entered.notified())
            .await
            .expect("transaction did not begin");
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(
            tokio::time::timeout(Duration::from_millis(5), fs.listxattr(id))
                .await
                .is_err()
        );
        probe.resume.notify_one();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), fs.getxattr(id, KEY))
                .await
                .unwrap()?,
            VALUE
        );
        match point {
            Point::AfterSet => {
                assert_eq!(
                    probe.inner.lookup(root, SIDE).await,
                    Err(VfsError::NotFound)
                );
                assert_eq!(probe.inner.listxattr(id).await?.len(), 4);
            }
            Point::AfterRemoval => {
                assert!(probe.inner.listxattr(id).await?.is_empty());
                assert!(probe.inner.lookup(root, SIDE).await.is_ok());
            }
            _ => {
                assert_eq!(
                    probe.inner.lookup(root, SIDE).await,
                    Err(VfsError::NotFound)
                );
                assert_eq!(fs.lookup(root, "renamed").await?, id);
                let side = probe.inner.lookup(root, "._renamed").await?;
                assert_eq!(probe.inner.read(side, 0, 10000).await?.0, FIXTURE);
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn failed_import_rolls_back_only_new_streams_and_retains_verified_source() -> VfsResult<()> {
    for failure in [Point::AfterSet, Point::Sync] {
        let (probe, fs, id) = Probe::setup(false, false).await?;
        let root = fs.root_id();
        probe.inner.setxattr(id, KEY, VALUE).await?;
        probe.inject(failure);
        assert_eq!(
            fs.import_appledouble(root, NAME).await,
            Err(VfsError::NoSpace)
        );
        assert_eq!(probe.inner.listxattr(id).await?, [KEY]);
        let side = probe.inner.lookup(root, SIDE).await?;
        assert_eq!(probe.inner.read(side, 0, 10000).await?.0, FIXTURE);
        assert_eq!(fs.import_appledouble(root, NAME).await?, 4);
    }
    Ok(())
}

#[tokio::test]
async fn failed_stage_cleans_up_and_interrupted_retirement_is_retryable() -> VfsResult<()> {
    for failure in [
        Point::Sync,
        Point::AfterWrite,
        Point::BeforeRename,
        Point::AfterRemoval,
    ] {
        let (probe, fs, id) = Probe::setup(true, false).await?;
        let root = fs.root_id();
        probe.inject(failure);
        assert_eq!(
            fs.export_appledouble(root, NAME).await,
            Err(VfsError::NoSpace)
        );
        assert_eq!(fs.getxattr(id, KEY).await?, VALUE);
        let count = if failure == Point::AfterRemoval { 1 } else { 2 };
        assert_eq!(probe.inner.listxattr(id).await?.len(), count);
        assert_eq!(
            probe.inner.readdir(root, 0, 50).await?.0.len(),
            if count == 1 { 3 } else { 2 }
        );
        assert_eq!(fs.export_appledouble(root, NAME).await?, count);
        assert_eq!(fs.getxattr(id, KEY).await?, VALUE);
        assert_eq!(fs.getxattr(id, "second").await?, b"value");
    }
    Ok(())
}

#[tokio::test]
async fn rename_failure_removes_only_the_newly_created_link() -> VfsResult<()> {
    let (probe, fs, id) = Probe::setup(false, false).await?;
    let root = fs.root_id();
    for failure in [Point::BeforeRename, Point::AfterLink] {
        probe.inject(failure);
        assert_eq!(
            fs.rename(root, NAME, root, "moved").await,
            Err(VfsError::NoSpace)
        );
        assert_eq!(fs.lookup(root, NAME).await?, id);
        assert_eq!(
            probe.inner.lookup(root, "._moved").await,
            Err(VfsError::NotFound)
        );
        assert_eq!(fs.getxattr(id, KEY).await?, VALUE);
    }
    Ok(())
}

#[tokio::test]
async fn short_io_and_named_batch_detection() -> VfsResult<()> {
    let (probe, fs, id) = Probe::setup(false, true).await?;
    let root = fs.root_id();
    assert!(
        !fs.readdir_attrs(&[id], false).await?.unwrap()[0]
            .as_ref()
            .unwrap()
            .has_named
    );
    assert!(
        fs.readdir_attrs(&[id], true).await?.unwrap()[0]
            .as_ref()
            .unwrap()
            .has_named
    );
    assert!(probe.bytes_read.load(Ordering::Relaxed) < FIXTURE.len());
    assert_eq!(fs.import_appledouble(root, NAME).await?, 4);
    assert_eq!(fs.export_appledouble(root, NAME).await?, 4);
    let side = probe.inner.lookup(root, SIDE).await?;
    assert_eq!(probe.inner.read(side, 0, 10000).await?.0, FIXTURE);
    Ok(())
}

#[tokio::test]
async fn ordinary_tree_uses_one_negative_scan_and_no_per_file_companion_lookups() -> VfsResult<()> {
    let (probe, fs, _) = Probe::setup(true, false).await?;
    let root = fs.root_id();
    for i in 0..100 {
        let id = fs.create_file(root, &format!("file-{i}"), 0o600).await?;
        fs.write(id, 0, b"data").await?;
        assert!(!fs.has_xattrs(id).await?);
        assert!(fs.listxattr(id).await?.is_empty());
    }
    assert_eq!(probe.scans.load(Ordering::Relaxed), 1);
    assert_eq!(probe.lookups.load(Ordering::Relaxed), 0);
    assert_eq!(probe.bytes_read.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn cold_read_after_cache_rotation_and_batched_metadata_across_a_page_boundary(
) -> VfsResult<()> {
    let (probe, fs, id) = Probe::setup(false, false).await?;
    let root = fs.root_id();
    let dir = fs.create_dir(root, "large", 0o755).await?;
    assert_eq!(fs.getxattr(id, KEY).await?, VALUE);
    let mut ids = Vec::new();
    for n in 0..17000 {
        ids.push(
            probe
                .inner
                .create_file(dir, &format!("n{n}"), 0o644)
                .await?,
        );
    }
    let mut cookie = 0;
    loop {
        let (page, eof) = fs.readdir(dir, cookie, 4096).await?;
        let batch = page
            .iter()
            .take(MAX_DIR_BATCH)
            .map(|e| e.id)
            .collect::<Vec<_>>();
        let rows = fs.readdir_attrs(&batch, true).await?.unwrap();
        assert!(rows.into_iter().all(|r| r.is_ok_and(|a| !a.has_named)));
        cookie = page.last().unwrap().cookie;
        if eof {
            break;
        }
    }
    // Five listing pages and one bounded five-page negative scan. No extra
    // per-row scans during rotation even with this many distinct file IDs.
    assert!(probe.scans.load(Ordering::Relaxed) <= 14);
    assert_eq!(fs.getxattr(id, KEY).await?, VALUE);
    fs.rename(dir, "n0", dir, "replaced").await?;
    assert_eq!(fs.lookup(dir, "replaced").await?, ids[0]);
    fs.remove(dir, "replaced").await?;
    assert_eq!(fs.lookup(dir, "replaced").await, Err(VfsError::NotFound));
    Ok(())
}
