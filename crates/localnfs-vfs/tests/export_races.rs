//! A backend that can pause after taking a snapshot, yield during xattr
//! updates, and return a real file ID in the synthetic handle range.
use async_trait::async_trait;
use localnfs_vfs::*;
use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    task::{Context, Waker},
    time::Duration,
};
use tokio::sync::Notify;

const COLLISION: FileId = 0xffff_ffff_0000_0000;
const NAME: &str = "README.txt";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    BeforeSet,
    AfterSet,
    BeforeRemove,
    AfterRemove,
}

#[derive(Default)]
struct Probe {
    inner: MemFs,
    lookups: AtomicUsize,
    attrs: AtomicUsize,
    paused: AtomicBool,
    started: Notify,
    resume: Notify,
    read_only: bool,
    faults: Mutex<VecDeque<Fault>>,
    // Simulate a backend like NTFS that can preserve both UTF-16 spellings.
    exact: Option<Mutex<BTreeMap<String, Vec<u8>>>>,
}

impl Probe {
    fn fail(&self, stage: Fault) -> VfsResult<()> {
        let mut faults = self.faults.lock().unwrap();
        if faults.front() == Some(&stage) {
            faults.pop_front();
            return Err(VfsError::NoSpace);
        }
        Ok(())
    }

    async fn pause(&self) {
        if self.paused.swap(false, Ordering::SeqCst) {
            self.started.notify_one();
            self.resume.notified().await;
        }
    }
    async fn decode(&self, id: FileId) -> VfsResult<FileId> {
        if id == COLLISION {
            self.inner.lookup(self.root_id(), NAME).await
        } else {
            Ok(id)
        }
    }
}

#[async_trait]
impl Vfs for Probe {
    fn root_id(&self) -> FileId {
        self.inner.root_id()
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            read_only: self.read_only,
            ..self.inner.capabilities()
        }
    }
    async fn statfs(&self) -> VfsResult<StatFs> {
        self.inner.statfs().await
    }
    async fn getattr(&self, id: FileId) -> VfsResult<FileAttr> {
        self.attrs.fetch_add(1, Ordering::SeqCst);
        let mut attr = self.inner.getattr(self.decode(id).await?).await?;
        attr.id = id;
        self.pause().await;
        Ok(attr)
    }
    async fn lookup(&self, parent: FileId, name: &str) -> VfsResult<FileId> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let id = self.inner.lookup(parent, name).await?;
        self.pause().await;
        Ok(if name == NAME { COLLISION } else { id })
    }
    async fn readdir(
        &self,
        dir: FileId,
        cookie: u64,
        _limit: usize,
    ) -> VfsResult<(Vec<DirEntry>, bool)> {
        if dir == self.root_id() {
            return Ok((
                vec![DirEntry {
                    id: COLLISION,
                    name: NAME.into(),
                    cookie: 100,
                }],
                true,
            ));
        }
        if cookie == 0 && dir == 9 {
            return Ok((vec![], false));
        }
        Ok((
            vec![DirEntry {
                id: 3,
                name: "._hidden".into(),
                cookie: if cookie == 100 { 5 } else { 100 },
            }],
            false,
        ))
    }
    async fn parent_of(&self, id: FileId) -> VfsResult<FileId> {
        self.inner.parent_of(self.decode(id).await?).await
    }
    async fn read(&self, id: FileId, offset: u64, count: u32) -> VfsResult<(Vec<u8>, bool)> {
        self.inner.read(self.decode(id).await?, offset, count).await
    }
    async fn write(&self, id: FileId, offset: u64, data: &[u8]) -> VfsResult<u32> {
        self.inner.write(self.decode(id).await?, offset, data).await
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
    async fn rename(&self, p: FileId, name: &str, q: FileId, dest: &str) -> VfsResult<()> {
        self.inner.rename(p, name, q, dest).await
    }
    async fn setattr(&self, id: FileId, c: SetAttr) -> VfsResult<FileAttr> {
        self.inner.setattr(self.decode(id).await?, c).await
    }
    async fn fsync(&self, id: FileId, data_only: bool) -> VfsResult<()> {
        self.inner.fsync(self.decode(id).await?, data_only).await
    }
    async fn sync_volume(&self) -> VfsResult<()> {
        self.inner.sync_volume().await
    }
    async fn listxattr(&self, id: FileId) -> VfsResult<Vec<String>> {
        if let Some(exact) = &self.exact {
            return Ok(exact.lock().unwrap().keys().cloned().collect());
        }
        self.inner.listxattr(id).await
    }
    async fn getxattr(&self, id: FileId, name: &str) -> VfsResult<Vec<u8>> {
        if let Some(exact) = &self.exact {
            return exact
                .lock()
                .unwrap()
                .get(name)
                .cloned()
                .ok_or(VfsError::NotFound);
        }
        let snapshot = self.inner.getxattr(id, name).await;
        tokio::task::yield_now().await;
        snapshot
    }
    async fn setxattr(&self, id: FileId, name: &str, value: &[u8]) -> VfsResult<()> {
        self.fail(Fault::BeforeSet)?;
        if let Some(exact) = &self.exact {
            exact
                .lock()
                .unwrap()
                .insert(name.to_owned(), value.to_vec());
        } else {
            self.inner.setxattr(id, name, value).await?;
        }
        self.pause().await;
        self.fail(Fault::AfterSet)
    }

    async fn removexattr(&self, id: FileId, name: &str) -> VfsResult<()> {
        self.fail(Fault::BeforeRemove)?;
        if let Some(exact) = &self.exact {
            exact
                .lock()
                .unwrap()
                .remove(name)
                .ok_or(VfsError::NotFound)?;
        } else {
            self.inner.removexattr(id, name).await?;
        }
        self.pause().await;
        self.fail(Fault::AfterRemove)
    }
}

#[tokio::test]
async fn cancellation_after_backend_removal_cannot_revive_a_handle() -> VfsResult<()> {
    let probe = Arc::new(Probe::default());
    let fs = Arc::new(ExportFs::new(probe.clone(), false, false, Duration::ZERO));
    let owner = fs.root_id();
    let dir = fs.openattr(owner, true).await?;
    let old = fs.create_file(dir, "key", 0o600).await?;
    probe.paused.store(true, Ordering::SeqCst);
    let writer = fs.clone();
    let removal = tokio::spawn(async move { writer.removexattr(owner, "key").await });
    probe.started.notified().await;
    removal.abort();
    assert!(removal.await.unwrap_err().is_cancelled());
    fs.setxattr(owner, "key", b"replacement").await?;
    assert_eq!(fs.write(old, 0, b"bad").await, Err(VfsError::Stale));
    assert_eq!(fs.getxattr(owner, "key").await?, b"replacement");
    Ok(())
}

#[tokio::test]
async fn late_reads_cannot_repopulate_obsolete_cache_entries() -> VfsResult<()> {
    let probe = Arc::new(Probe::default());
    let fs = Arc::new(ExportFs::new(
        probe.clone(),
        false,
        false,
        Duration::from_secs(1),
    ));
    let root = fs.root_id();
    let id = fs.create_file(root, "x", 0o600).await?;
    probe.paused.store(true, Ordering::SeqCst);
    let reader = fs.clone();
    let pending = tokio::spawn(async move { reader.lookup(root, "x").await });
    probe.started.notified().await;
    fs.rename(root, "x", root, "y").await?;
    probe.resume.notify_one();
    assert_eq!(pending.await.unwrap()?, id);
    assert_eq!(fs.lookup(root, "x").await, Err(VfsError::NotFound));
    for _ in 0..3 {
        assert_eq!(fs.lookup(root, "y").await?, id);
    }
    assert_eq!(probe.lookups.load(Ordering::SeqCst), 3);

    probe.paused.store(true, Ordering::SeqCst);
    let reader = fs.clone();
    let pending = tokio::spawn(async move { reader.getattr(id).await });
    probe.started.notified().await;
    fs.write(id, 0, b"abc").await?;
    probe.resume.notify_one();
    assert_eq!(pending.await.unwrap()?.size, 0);
    for _ in 0..3 {
        assert_eq!(fs.getattr(id).await?.size, 3);
    }
    assert_eq!(probe.attrs.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn zero_ttl_and_expiry_refresh_external_changes() -> VfsResult<()> {
    let inner = Arc::new(MemFs::new());
    let root = inner.root_id();
    for ttl in [Duration::ZERO, Duration::from_millis(5)] {
        let fs = ExportFs::new(inner.clone(), false, false, ttl);
        let id = inner.create_file(root, "temp", 0o600).await?;
        fs.lookup(root, "temp").await?;
        fs.getattr(id).await?;
        inner.remove(root, "temp").await?;
        if !ttl.is_zero() {
            tokio::time::sleep(ttl * 2).await;
        }
        assert_eq!(fs.lookup(root, "temp").await, Err(VfsError::NotFound));
        assert!(fs.getattr(id).await.is_err());
    }
    Ok(())
}

#[tokio::test]
async fn backing_id_collision_and_nonprogressing_cookies_are_safe() -> VfsResult<()> {
    let fs = ExportFs::new(Arc::new(Probe::default()), true, false, Duration::ZERO);
    let root = fs.root_id();
    let dir = fs.openattr(root, true).await?;
    assert_eq!(dir, COLLISION);
    let file = fs.lookup(root, NAME).await?;
    assert_ne!(file, dir);
    assert_eq!(fs.getattr(file).await?.id, file);
    assert_eq!(fs.getattr(file).await?.file_type, FileType::Regular);
    assert_eq!(fs.readdir(root, 0, 1).await?.0[0].id, file);
    assert_eq!(fs.getattr(dir).await?.file_type, FileType::AttrDirectory);
    assert_eq!(fs.write(dir, 0, b"xyz").await, Err(VfsError::IsADirectory));
    fs.write(file, 0, b"abc").await?;
    assert_eq!(fs.read(file, 0, 3).await?.0, b"abc");
    for dir in [8, 9] {
        assert_eq!(
            fs.readdir(dir, 0, 1).await.unwrap_err(),
            VfsError::BadCookie
        );
    }
    Ok(())
}

#[tokio::test]
async fn disjoint_named_writes_survive_interleaving() -> VfsResult<()> {
    let fs = ExportFs::new(Arc::new(Probe::default()), true, false, Duration::ZERO);
    let root = fs.root_id();
    let dir = fs.openattr(root, true).await?;
    let id = fs.create_file(dir, "._attr", 0o600).await?;
    let (a, b) = tokio::join!(fs.write(id, 0, b"aa"), fs.write(id, 2, b"bb"));
    assert_eq!((a?, b?), (2, 2));
    assert_eq!(fs.getxattr(root, "._attr").await?, b"aabb");
    Ok(())
}

#[tokio::test]
async fn backend_readonly_is_preserved() {
    let probe = Arc::new(Probe {
        read_only: true,
        ..Probe::default()
    });
    let fs = ExportFs::new(probe, false, false, Duration::ZERO);
    assert!(fs.capabilities().read_only);
    assert_eq!(
        fs.create_file(fs.root_id(), "x", 0o600).await,
        Err(VfsError::ReadOnly)
    );
}

#[tokio::test]
async fn failures_before_and_after_both_mutations_restore_values_and_identities() -> VfsResult<()> {
    for faults in [
        &[Fault::BeforeSet][..],
        &[Fault::AfterSet],
        &[Fault::BeforeRemove],
        &[Fault::AfterRemove],
        &[Fault::AfterRemove, Fault::AfterSet],
    ] {
        for replace in [false, true] {
            let probe = Arc::new(Probe::default());
            let fs = ExportFs::new(probe.clone(), false, false, Duration::from_secs(1));
            let owner = fs.root_id();
            let dir = fs.openattr(owner, true).await?;
            fs.setxattr(owner, "src", b"source").await?;
            let src = fs.lookup(dir, "src").await?;
            fs.open(src, true).await?;
            let dest = if replace {
                fs.setxattr(owner, "dest", b"original").await?;
                Some(fs.lookup(dir, "dest").await?)
            } else {
                None
            };
            fs.getattr(owner).await?;
            probe.faults.lock().unwrap().extend(faults);
            assert_eq!(
                fs.rename(dir, "src", dir, "dest").await,
                Err(VfsError::NoSpace)
            );
            assert!(probe.faults.lock().unwrap().is_empty());
            assert_eq!(
                fs.getattr(owner).await?.change_id,
                probe.inner.getattr(owner).await?.change_id
            );
            assert_eq!(fs.lookup(dir, "src").await?, src);
            assert_eq!(fs.read(src, 0, 10).await?.0, b"source");
            if let Some(dest) = dest {
                assert_eq!(fs.lookup(dir, "dest").await?, dest);
                assert_eq!(fs.read(dest, 0, 10).await?.0, b"original");
            } else {
                assert_eq!(fs.lookup(dir, "dest").await, Err(VfsError::NotFound));
            }
            fs.close(src).await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn failed_recovery_retires_uncertain_bindings_and_reports_both_errors() -> VfsResult<()> {
    let probe = Arc::new(Probe::default());
    let fs = ExportFs::new(probe.clone(), false, false, Duration::ZERO);
    let owner = fs.root_id();
    let dir = fs.openattr(owner, true).await?;
    fs.setxattr(owner, "src", b"source").await?;
    fs.setxattr(owner, "dest", b"original").await?;
    let src = fs.lookup(dir, "src").await?;
    let dest = fs.lookup(dir, "dest").await?;
    fs.open(src, true).await?;
    probe
        .faults
        .lock()
        .unwrap()
        .extend([Fault::AfterRemove, Fault::BeforeSet]);
    let error = fs.rename(dir, "src", dir, "dest").await.unwrap_err();
    assert!(matches!(error, VfsError::Io(ref msg) if msg.contains("rollback failed")));
    assert!(probe.faults.lock().unwrap().is_empty());
    // When the source cannot be restored, do not discard its only copy.
    assert_eq!(fs.getxattr(owner, "dest").await?, b"source");
    fs.setxattr(owner, "src", b"replacement").await?;
    for old in [src, dest] {
        assert_eq!(fs.write(old, 0, b"!").await, Err(VfsError::Stale));
    }
    fs.close(src).await?;
    assert_ne!(fs.lookup(dir, "dest").await?, dest);
    assert_ne!(fs.lookup(dir, "src").await?, src);
    Ok(())
}

fn assert_pending<F: Future + ?Sized>(mut future: Pin<&mut F>) {
    let mut cx = Context::from_waker(Waker::noop());
    // The probe itself yields once on getxattr. Poll twice so that yield
    // cannot accidentally satisfy the check for a held export lock.
    for _ in 0..2 {
        assert!(future.as_mut().poll(&mut cx).is_pending());
    }
}

#[tokio::test]
async fn cancelled_rename_keeps_readers_and_sync_behind_completion_or_rollback() -> VfsResult<()> {
    for rollback in [false, true] {
        let probe = Arc::new(Probe::default());
        let fs = Arc::new(ExportFs::new(
            probe.clone(),
            false,
            false,
            Duration::from_secs(1),
        ));
        let owner = fs.root_id();
        let dir = fs.openattr(owner, true).await?;
        fs.setxattr(owner, "src", b"source").await?;
        fs.setxattr(owner, "dest", b"original").await?;
        let src = fs.lookup(dir, "src").await?;
        let dest = fs.lookup(dir, "dest").await?;
        fs.getattr(owner).await?;
        if rollback {
            probe.faults.lock().unwrap().push_back(Fault::AfterRemove);
        }
        probe.paused.store(true, Ordering::SeqCst);
        let writer = fs.clone();
        let rename = tokio::spawn(async move { writer.rename(dir, "src", dir, "dest").await });
        probe.started.notified().await;
        assert_eq!(probe.inner.getxattr(owner, "dest").await?, b"source");
        assert_eq!(probe.inner.getxattr(owner, "src").await?, b"source");
        rename.abort();
        assert!(rename.await.unwrap_err().is_cancelled());

        let mut names = fs.listxattr(owner);
        let mut value = fs.getxattr(owner, "dest");
        let mut attrs = fs.getattr(owner);
        let mut read = fs.read(dest, 0, 10);
        let mut entries = fs.readdir(dir, 0, 10);
        let mut lookup = fs.lookup(dir, "dest");
        let mut sync = fs.sync_volume();
        assert_pending(names.as_mut());
        assert_pending(value.as_mut());
        assert_pending(attrs.as_mut());
        assert_pending(read.as_mut());
        assert_pending(entries.as_mut());
        assert_pending(lookup.as_mut());
        assert_pending(sync.as_mut());
        probe.resume.notify_one();
        let (names, value, attrs, read, entries, lookup, sync) =
            tokio::join!(names, value, attrs, read, entries, lookup, sync);
        sync?;
        assert_eq!(
            attrs?.change_id,
            probe.inner.getattr(owner).await?.change_id
        );
        let names = names?;
        assert_eq!(
            entries?.0.into_iter().map(|e| e.name).collect::<Vec<_>>(),
            names
        );
        if rollback {
            assert_eq!(names, ["dest", "src"]);
            assert_eq!(value?, b"original");
            assert_eq!(lookup?, dest);
            assert_eq!(read?.0, b"original");
            assert_eq!(fs.lookup(dir, "src").await?, src);
        } else {
            assert_eq!(names, ["dest"]);
            assert_eq!(value?, b"source");
            assert_eq!(lookup?, src);
            assert_eq!(read, Err(VfsError::Stale));
            assert_eq!(fs.write(dest, 0, b"!").await, Err(VfsError::Stale));
        }
    }
    Ok(())
}

#[tokio::test]
async fn spelling_sensitive_backend_can_rename_between_distinct_equivalent_keys() -> VfsResult<()> {
    let probe = Probe {
        exact: Some(Mutex::default()),
        ..Probe::default()
    };
    let fs = ExportFs::new(Arc::new(probe), false, false, Duration::ZERO);
    let owner = fs.root_id();
    let dir = fs.openattr(owner, true).await?;
    let composed = "café";
    let decomposed = "cafe\u{301}";
    fs.setxattr(owner, composed, b"one").await?;
    let src = fs.lookup(dir, composed).await?;
    assert_eq!(fs.lookup(dir, decomposed).await, Err(VfsError::NotFound));
    assert_eq!(fs.remove(dir, decomposed).await, Err(VfsError::NotFound));
    fs.rename(dir, composed, dir, decomposed).await?;
    assert_eq!(fs.listxattr(owner).await?, [decomposed]);
    assert_eq!(fs.lookup(dir, decomposed).await?, src);
    fs.setxattr(owner, composed, b"two").await?;
    let target = fs.lookup(dir, composed).await?;
    assert_ne!(src, target);
    fs.rename(dir, decomposed, dir, composed).await?;
    assert_eq!(fs.listxattr(owner).await?, [composed]);
    assert_eq!(fs.lookup(dir, composed).await?, src);
    assert_eq!(fs.write(target, 0, b"bad").await, Err(VfsError::Stale));
    assert_eq!(fs.getxattr(owner, composed).await?, b"one");
    Ok(())
}

#[tokio::test]
async fn newer_cache_snapshot_wins_even_without_export_invalidation() -> VfsResult<()> {
    let probe = Arc::new(Probe::default());
    let fs = Arc::new(ExportFs::new(
        probe.clone(),
        false,
        false,
        Duration::from_secs(1),
    ));
    let root = fs.root_id();
    let id = fs.create_file(root, "key", 0o600).await?;
    probe.paused.store(true, Ordering::SeqCst);
    let reader = fs.clone();
    let old_attr = tokio::spawn(async move { reader.getattr(id).await });
    probe.started.notified().await;
    probe.inner.write(id, 0, b"new").await?;
    assert_eq!(fs.getattr(id).await?.size, 3);
    probe.resume.notify_one();
    assert_eq!(old_attr.await.unwrap()?.size, 0);
    assert_eq!(fs.getattr(id).await?.size, 3);
    assert_eq!(probe.attrs.load(Ordering::SeqCst), 2);

    probe.paused.store(true, Ordering::SeqCst);
    let reader = fs.clone();
    let old_lookup = tokio::spawn(async move { reader.lookup(root, "key").await });
    probe.started.notified().await;
    probe.inner.remove(root, "key").await?;
    let replacement = probe.inner.create_file(root, "key", 0o600).await?;
    assert_eq!(fs.lookup(root, "key").await?, replacement);
    probe.resume.notify_one();
    assert_eq!(old_lookup.await.unwrap()?, id);
    assert_eq!(fs.lookup(root, "key").await?, replacement);
    assert_eq!(probe.lookups.load(Ordering::SeqCst), 2);
    Ok(())
}
