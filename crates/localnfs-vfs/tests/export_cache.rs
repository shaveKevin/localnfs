//! Count backend calls, including during mixed namespace and metadata traffic.
use async_trait::async_trait;
use localnfs_vfs::*;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
        Arc,
    },
    task::{Context, Waker},
    time::Duration,
};

#[derive(Default)]
struct Probe {
    inner: MemFs,
    attrs: AtomicUsize,
    lists: AtomicUsize,
    lookups: AtomicUsize,
    no_atime: bool,
    unsupported_lookup: AtomicBool,
    before_rename: AtomicBool,
    after_commit: AtomicBool,
    pause_attr: AtomicBool,
    pause_lookup: AtomicBool,
}

impl Probe {
    fn export(self: &Arc<Self>) -> ExportFs<Self> {
        ExportFs::new(self.clone(), false, false, Duration::from_secs(1))
    }

    fn calls(&self) -> (usize, usize) {
        (self.attrs.load(Relaxed), self.lookups.load(Relaxed))
    }

    async fn after_commit(&self) -> VfsResult<()> {
        if self.after_commit.swap(false, Relaxed) {
            tokio::task::yield_now().await;
            return Err(VfsError::NoSpace);
        }
        Ok(())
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
    fn reads_update_atime(&self) -> bool {
        !self.no_atime
    }
    async fn statfs(&self) -> VfsResult<StatFs> {
        self.inner.statfs().await
    }
    async fn getattr(&self, id: FileId) -> VfsResult<FileAttr> {
        self.attrs.fetch_add(1, Relaxed);
        let mut attr = self.inner.getattr(id).await?;
        if self.pause_attr.swap(false, Relaxed) {
            tokio::task::yield_now().await;
        }
        if self.no_atime {
            attr.atime = Timestamp { secs: 0, nsecs: 0 };
        }
        Ok(attr)
    }
    async fn lookup(&self, dir: FileId, name: &str) -> VfsResult<FileId> {
        self.lookups.fetch_add(1, Relaxed);
        if self.unsupported_lookup.load(Relaxed) {
            return Err(VfsError::Unsupported);
        }
        let id = self.inner.lookup(dir, name).await?;
        if self.pause_lookup.swap(false, Relaxed) {
            tokio::task::yield_now().await;
        }
        Ok(id)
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
        self.inner.readdir(dir, cookie, limit).await
    }
    async fn read(&self, id: FileId, pos: u64, count: u32) -> VfsResult<(Vec<u8>, bool)> {
        self.inner.read(id, pos, count).await
    }
    async fn readlink(&self, id: FileId) -> VfsResult<String> {
        self.inner.readlink(id).await
    }
    async fn write(&self, id: FileId, pos: u64, bytes: &[u8]) -> VfsResult<u32> {
        let n = self.inner.write(id, pos, bytes).await?;
        self.after_commit().await?;
        Ok(n)
    }
    async fn create_file(&self, dir: FileId, name: &str, mode: u32) -> VfsResult<FileId> {
        self.inner.create_file(dir, name, mode).await
    }
    async fn create_dir(&self, dir: FileId, name: &str, mode: u32) -> VfsResult<FileId> {
        self.inner.create_dir(dir, name, mode).await
    }
    async fn remove(&self, dir: FileId, name: &str) -> VfsResult<()> {
        self.inner.remove(dir, name).await?;
        self.after_commit().await
    }
    async fn rename(&self, dir: FileId, old: &str, dest: FileId, new: &str) -> VfsResult<()> {
        if self.before_rename.swap(false, Relaxed) {
            tokio::task::yield_now().await;
        }
        self.inner.rename(dir, old, dest, new).await?;
        self.after_commit().await
    }
    async fn setattr(&self, id: FileId, changes: SetAttr) -> VfsResult<FileAttr> {
        self.inner.setattr(id, changes).await
    }
    async fn link(&self, id: FileId, dir: FileId, name: &str) -> VfsResult<()> {
        self.inner.link(id, dir, name).await
    }
    async fn open(&self, id: FileId, write: bool) -> VfsResult<()> {
        self.inner.open(id, write).await
    }
    async fn close(&self, id: FileId) -> VfsResult<()> {
        self.inner.close(id).await
    }
    async fn listxattr(&self, id: FileId) -> VfsResult<Vec<String>> {
        self.lists.fetch_add(1, Relaxed);
        self.inner.listxattr(id).await
    }
    async fn getxattr(&self, id: FileId, name: &str) -> VfsResult<Vec<u8>> {
        self.inner.getxattr(id, name).await
    }
    async fn setxattr(&self, id: FileId, name: &str, value: &[u8]) -> VfsResult<()> {
        self.inner.setxattr(id, name, value).await
    }
    async fn removexattr(&self, id: FileId, name: &str) -> VfsResult<()> {
        self.inner.removexattr(id, name).await
    }
    async fn fsync(&self, id: FileId, data_only: bool) -> VfsResult<()> {
        self.inner.fsync(id, data_only).await
    }
    async fn sync_volume(&self) -> VfsResult<()> {
        self.inner.sync_volume().await
    }
}

#[tokio::test]
async fn hot_sibling_survives_directory_and_data_traffic() -> VfsResult<()> {
    let probe = Arc::new(Probe::default());
    let fs = probe.export();
    let root = fs.root_id();
    let hot = fs.lookup(root, "README.txt").await?;
    let size = fs.getattr(hot).await?.size;
    for i in 0..2_000 {
        let name = i.to_string();
        let file = fs.create_file(root, &name, 0o600).await?;
        fs.open(file, true).await?;
        fs.write(file, 0, b"bytes").await?;
        fs.setattr(
            file,
            SetAttr {
                size: Some(0),
                ..Default::default()
            },
        )
        .await?;
        fs.close(file).await?;
        assert_eq!(fs.lookup(root, "README.txt").await?, hot);
        assert_eq!(fs.getattr(hot).await?.size, size);
    }
    assert_eq!(probe.calls(), (1, 1));
    let id = fs.lookup(root, "0").await?;
    assert_eq!(fs.getattr(id).await?.nlink, 1);
    let before = fs.getattr(root).await?.change_id;
    fs.link(id, root, "extra").await?;
    assert_ne!(fs.getattr(root).await?.change_id, before);
    assert_eq!(fs.getattr(id).await?.nlink, 2);
    fs.rename(root, "extra", root, "moved").await?;
    fs.remove(root, "moved").await?;
    assert_eq!(fs.getattr(id).await?.nlink, 1);
    let before = probe.calls();
    assert_eq!(fs.lookup(root, "README.txt").await?, hot);
    assert_eq!(fs.getattr(hot).await?.size, size);
    assert_eq!(probe.calls(), before);
    Ok(())
}

#[tokio::test]
async fn stream_changes_refresh_only_the_owner() -> VfsResult<()> {
    let probe = Arc::new(Probe::default());
    let fs = probe.export();
    let root = fs.root_id();
    let owner = fs.create_file(root, "owner", 0o600).await?;
    let hot = fs.lookup(root, "README.txt").await?;
    fs.getattr(hot).await?;
    let mut before = fs.getattr(owner).await?.change_id;
    let dir = fs.openattr(owner, true).await?;
    let stream = fs.create_file(dir, "first", 0o600).await?;
    for step in 0..5 {
        match step {
            0 => (),
            1 => assert_eq!(fs.write(stream, 0, b"data").await?, 4),
            2 => fs.rename(dir, "first", dir, "next").await?,
            3 => fs.setxattr(owner, "next", b"other").await?,
            _ => fs.removexattr(owner, "next").await?,
        }
        let after = fs.getattr(owner).await?.change_id;
        assert_ne!(after, before);
        before = after;
        let calls = probe.calls();
        assert_eq!(fs.lookup(root, "README.txt").await?, hot);
        fs.getattr(hot).await?;
        assert_eq!(probe.calls(), calls);
    }
    Ok(())
}

#[tokio::test]
async fn no_atime_retains_attributes_for_all_real_read_paths() -> VfsResult<()> {
    let probe = Arc::new(Probe {
        no_atime: true,
        ..Probe::default()
    });
    let fs = probe.export();
    assert!(!fs.reads_update_atime());
    let root = fs.root_id();
    let id = fs.lookup(root, "README.txt").await?;
    let symlink = probe.inner.symlink(root, "link", "README.txt").await?;
    for _ in 0..4 {
        for file in [id, root, symlink] {
            fs.getattr(file).await?;
        }
        fs.read(id, 0, 8).await?;
        fs.readdir(root, 0, 8).await?;
        fs.readlink(symlink).await?;
    }
    assert_eq!(probe.calls(), (3, 1));
    Ok(())
}

#[tokio::test]
async fn capacity_evicts_one_cold_entry_and_preserves_recent_hits() -> VfsResult<()> {
    let probe = Arc::new(Probe::default());
    let fs = probe.export();
    let root = fs.root_id();
    let mut ids = Vec::new();
    for i in 0..4097 {
        ids.push(probe.inner.create_file(root, &i.to_string(), 0).await?);
    }
    let access = |i: usize| {
        let fs = &fs;
        let id = ids[i];
        async move {
            assert_eq!(fs.lookup(root, &i.to_string()).await?, id);
            assert_eq!(fs.getattr(id).await?.id, id);
            VfsResult::Ok(())
        }
    };
    for i in 0..4096 {
        access(i).await?;
    }
    access(0).await?;
    access(4096).await?;
    access(0).await?;
    access(4095).await?;
    assert_eq!(probe.calls(), (4097, 4097));
    access(1).await?;
    assert_eq!(probe.calls(), (4098, 4098));
    Ok(())
}

#[tokio::test]
async fn delayed_reads_cannot_restore_a_snapshot_after_its_successor_is_evicted() -> VfsResult<()> {
    let probe = Arc::new(Probe::default());
    let fs = probe.export();
    let root = fs.root_id();
    let old = probe.inner.create_file(root, "name", 0).await?;
    let mut delayed_attr = fs.getattr(old);
    let mut delayed_lookup = fs.lookup(root, "name");
    probe.pause_attr.store(true, Relaxed);
    probe.pause_lookup.store(true, Relaxed);
    let mut cx = Context::from_waker(Waker::noop());
    assert!(delayed_attr.as_mut().poll(&mut cx).is_pending());
    assert!(delayed_lookup.as_mut().poll(&mut cx).is_pending());
    // Deliberately bypass the export so generation fencing alone cannot help.
    probe.inner.write(old, 0, b"new").await?;
    probe.inner.rename(root, "name", root, "moved").await?;
    let new = probe.inner.create_file(root, "name", 0).await?;
    assert_eq!(fs.getattr(old).await?.size, 3);
    assert_eq!(fs.lookup(root, "name").await?, new);
    for i in 0..4096 {
        let name = i.to_string();
        let id = probe.inner.create_file(root, &name, 0).await?;
        fs.getattr(id).await?;
        fs.lookup(root, &name).await?;
    }
    assert_eq!(delayed_attr.await?.size, 0);
    assert_eq!(delayed_lookup.await?, old);
    assert_eq!(fs.getattr(old).await?.size, 3);
    assert_eq!(fs.lookup(root, "name").await?, new);
    Ok(())
}

#[tokio::test]
async fn cross_directory_replace_invalidates_aliases_both_parents_and_both_inodes() -> VfsResult<()>
{
    let fs = ExportFs::new(Arc::new(MemFs::new()), false, false, Duration::from_secs(1));
    let old = fs.create_dir(fs.root_id(), "old", 0).await?;
    let new = fs.create_dir(fs.root_id(), "new", 0).await?;
    let name = "café";
    let alias = "cafe\u{301}";
    let src = fs.create_file(old, name, 0).await?;
    let dst = fs.create_file(new, name, 0).await?;
    fs.link(dst, old, "keep").await?;
    let before = [old, new, src, dst];
    let mut changes = Vec::new();
    for id in before {
        changes.push(fs.getattr(id).await?.change_id);
    }
    assert_eq!(fs.lookup(old, alias).await?, src);
    assert_eq!(fs.lookup(new, alias).await?, dst);
    fs.rename(old, name, new, name).await?;
    for (id, change) in before.into_iter().zip(changes) {
        assert_ne!(fs.getattr(id).await?.change_id, change);
    }
    assert_eq!(fs.getattr(dst).await?.nlink, 1);
    assert_eq!(fs.lookup(old, alias).await, Err(VfsError::NotFound));
    assert_eq!(fs.lookup(new, alias).await?, src);
    // No LOOKUP for "keep". A cached attribute alone must not survive unlink.
    fs.remove(old, "keep").await?;
    assert_eq!(fs.getattr(dst).await.unwrap_err(), VfsError::NotFound);
    Ok(())
}

#[tokio::test]
async fn errors_and_cancellation_after_commit_invalidate_preimages() -> VfsResult<()> {
    let probe = Arc::new(Probe::default());
    let fs = probe.export();
    let root = fs.root_id();
    let file = fs.create_file(root, "café", 0).await?;
    assert_eq!(fs.getattr(file).await?.size, 0);
    probe.after_commit.store(true, Relaxed);
    assert_eq!(fs.write(file, 0, b"done").await, Err(VfsError::NoSpace));
    assert_eq!(fs.getattr(file).await?.size, 4);
    let alias = "cafe\u{301}";
    assert_eq!(fs.lookup(root, alias).await?, file);
    let before = fs.getattr(root).await?.change_id;
    probe.after_commit.store(true, Relaxed);
    let mut removal = fs.remove(root, "café");
    assert!(removal
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_pending());
    drop(removal);
    assert_eq!(fs.lookup(root, alias).await, Err(VfsError::NotFound));
    assert_eq!(fs.getattr(file).await.unwrap_err(), VfsError::NotFound);
    assert_ne!(fs.getattr(root).await?.change_id, before);
    Ok(())
}

#[tokio::test]
async fn overlapping_writers_cannot_trust_an_old_destination_id() -> VfsResult<()> {
    let probe = Arc::new(Probe::default());
    let fs = probe.export();
    let root = fs.root_id();
    let src = fs.create_file(root, "src", 0).await?;
    let original = fs.create_file(root, "dst", 0).await?;
    assert_eq!(fs.lookup(root, "dst").await?, original);
    probe.before_rename.store(true, Relaxed);
    let mut pending = fs.rename(root, "src", root, "dst");
    assert!(pending
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_pending());
    fs.remove(root, "dst").await?;
    let replacement = fs.create_file(root, "dst", 0).await?;
    fs.getattr(replacement).await?;
    assert_eq!(fs.lookup(root, "dst").await?, replacement);
    pending.await?;
    assert_eq!(fs.lookup(root, "dst").await?, src);
    assert_eq!(
        fs.getattr(replacement).await.unwrap_err(),
        VfsError::NotFound
    );
    Ok(())
}

#[tokio::test]
async fn unsupported_identity_probe_cannot_hide_a_successful_remove() -> VfsResult<()> {
    let probe = Arc::new(Probe::default());
    let fs = probe.export();
    let root = fs.root_id();
    let file = fs.create_file(root, "café", 0).await?;
    assert_eq!(fs.lookup(root, "cafe\u{301}").await?, file);
    fs.getattr(file).await?;
    probe.unsupported_lookup.store(true, Relaxed);
    fs.remove(root, "café").await?;
    probe.unsupported_lookup.store(false, Relaxed);
    assert_eq!(
        fs.lookup(root, "cafe\u{301}").await,
        Err(VfsError::NotFound)
    );
    assert_eq!(fs.getattr(file).await.unwrap_err(), VfsError::NotFound);
    Ok(())
}

#[tokio::test]
async fn named_attribute_bit_shares_owner_cache_and_expires_on_stream_changes() -> VfsResult<()> {
    let probe = Arc::new(Probe::default());
    let fs = probe.export();
    let id = fs.lookup(fs.root_id(), "README.txt").await?;
    for expected in [false, true, false] {
        fs.getattr(id).await?;
        let before = probe.lists.load(Relaxed);
        for _ in 0..100 {
            assert_eq!(fs.has_xattrs(id).await?, expected);
        }
        assert_eq!(probe.lists.load(Relaxed), before + 1);
        if !expected {
            fs.setxattr(id, "user.test", b"meta").await?;
        } else {
            let dir = fs.openattr(id, false).await?;
            fs.remove(dir, "user.test").await?;
        }
    }
    Ok(())
}
