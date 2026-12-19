//! Tiny positive metadata snapshots for the GETATTR / OPENATTR bursts macOS
//! issues around each small file. No file data, open decisions, negative
//! lookups, namespace changes or sync operations are served from here.
use super::*;
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

type Stat = (FileAttr, Option<Timestamp>);

#[derive(Debug, Default)]
struct Snapshot {
    stat: [Option<Stat>; 2],
    has: Option<(FileId, bool)>,
    names: Option<(FileId, Vec<String>)>,
    size: Option<(FileId, String, u64)>,
}

#[derive(Debug, Default)]
struct State {
    ttl: Duration,
    pending: usize,
    revision: u64,
    disabled: bool,
    since: Option<Instant>,
    snapshot: Snapshot,
}

impl State {
    fn current(&mut self) -> Option<&mut Snapshot> {
        if self.disabled || self.pending != 0 || self.ttl.is_zero() {
            return None;
        }
        if self.since.is_none_or(|t| t.elapsed() >= self.ttl) {
            self.snapshot = Snapshot::default();
            self.since = Some(Instant::now());
        }
        Some(&mut self.snapshot)
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Hot(Arc<Mutex<State>>);

// Invalidate before enqueue, including for mutations whose future is
// subsequently dropped. Only the serial worker publishes new snapshots.
// It never publishes while even one mutation is outstanding.
impl Hot {
    // OPEN always validates against the volume. Reuse the resulting stat
    // for the client's following GETATTR only when no mutation is pending.
    pub(super) fn opened(&self, row: DirAttr) {
        if let Some(s) = self.0.lock().unwrap().current() {
            s.stat[1] = s.stat[0].replace((row.attr, row.birthtime));
        }
    }

    pub(super) fn read_window_ns(&self) -> u64 {
        let state = self.0.lock().unwrap();
        if state.pending == 0 && !state.disabled {
            state.ttl.as_nanos() as u64
        } else {
            0
        }
    }

    pub(super) fn begin(&self) {
        let mut state = self.0.lock().unwrap();
        state.pending += 1;
        state.revision = state.revision.saturating_add(1);
        state.since = None;
    }

    pub(super) fn revision(&self) -> Option<u64> {
        let s = self.0.lock().unwrap();
        (!s.disabled && !s.ttl.is_zero() && s.pending == 0 && s.revision != u64::MAX)
            .then_some(s.revision)
    }

    pub(super) fn finish(&self) {
        self.0.lock().unwrap().pending -= 1;
    }

    pub(super) fn disable(&self) {
        self.0.lock().unwrap().disabled = true;
    }
}

impl NtfsVfs {
    /// Enable short, mutation-coherent metadata reuse on an exclusive export.
    /// Off by default for direct backend users, inspection and recovery.
    pub fn with_metadata_cache(self, ttl: Duration) -> Self {
        let mut state = self.hot.0.lock().unwrap();
        state.ttl = ttl.min(Duration::from_millis(25));
        state.since = None;
        drop(state);
        self
    }

    async fn snapshot<T: Send + 'static>(
        &self,
        get: impl FnOnce(&Snapshot) -> Option<T>,
        read: impl FnOnce(&Volume) -> VfsResult<T> + Send + 'static,
        save: impl FnOnce(&mut Snapshot, &T) + Send + 'static,
    ) -> VfsResult<T> {
        if self.tx.as_ref().is_none_or(mpsc::Sender::is_closed) {
            return Err(VfsError::Stale);
        }
        if let Some(found) = self.hot.0.lock().unwrap().current().and_then(|s| get(s)) {
            return Ok(found);
        }
        let hot = self.hot.clone();
        self.observe(move |v| {
            let result = v.metadata_reads(hot.read_window_ns(), read)?;
            if let Some(s) = hot.0.lock().unwrap().current() {
                save(s, &result);
            }
            Ok(result)
        })
        .await
    }

    pub(super) async fn hot_stat(&self, id: FileId) -> VfsResult<Stat> {
        self.snapshot(
            |s| s.stat.iter().flatten().find(|row| row.0.id == id).cloned(),
            move |v| v.metadata(id, false, false).map(|r| (r.attr, r.birthtime)),
            |s, row| {
                s.stat[1] = s.stat[0].replace(row.clone());
            },
        )
        .await
    }

    pub(super) async fn hot_has(&self, id: FileId) -> VfsResult<bool> {
        self.snapshot(
            |s| s.has.filter(|n| n.0 == id).map(|n| n.1),
            move |v| v.has_xattrs(id),
            move |s, has| s.has = Some((id, *has)),
        )
        .await
    }

    pub(super) async fn hot_names(&self, id: FileId) -> VfsResult<Vec<String>> {
        self.snapshot(
            |s| {
                if s.has == Some((id, false)) {
                    return Some(Vec::new());
                }
                s.names.as_ref().filter(|n| n.0 == id).map(|n| n.1.clone())
            },
            move |v| v.list(id),
            move |s, names| {
                s.has = Some((id, !names.is_empty()));
                if names.len() <= 16 && names.iter().map(String::len).sum::<usize>() <= 2048 {
                    s.names = Some((id, names.clone()));
                }
            },
        )
        .await
    }

    pub(super) async fn hot_size(&self, id: FileId, name: &str) -> VfsResult<u64> {
        let key = stream(name)?;
        let exact = name.to_owned();
        self.snapshot(
            |s| {
                s.size
                    .as_ref()
                    .filter(|n| n.0 == id && n.1 == name)
                    .map(|n| n.2)
            },
            move |v| v.read_stream(id, key, 0, 0).map(|(_, size)| size),
            move |s, size| s.size = Some((id, exact, *size)),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crash::common::Image;

    #[test]
    fn snapshots_are_bounded_and_fail_closed() {
        let hot = Hot::default();
        assert!(hot.0.lock().unwrap().current().is_none());
        {
            let mut state = hot.0.lock().unwrap();
            state.ttl = Duration::from_millis(10);
            state.current().unwrap().has = Some((4, true));
            state.since = Some(Instant::now() - Duration::from_millis(11));
            assert!(state.current().unwrap().has.is_none());
            state.current().unwrap().has = Some((9, false));
        }
        hot.begin();
        hot.begin();
        hot.finish();
        assert!(hot.0.lock().unwrap().current().is_none());
        hot.finish();
        assert!(hot.0.lock().unwrap().current().unwrap().has.is_none());
        hot.disable();
        assert!(hot.0.lock().unwrap().current().is_none());
    }

    #[tokio::test]
    async fn only_confirmed_single_unlinks_can_advance_directory_streams() {
        let image = Image::new();
        let fs = image.mount();
        assert_eq!(fs.namespace_revision(), None);
        let fs = fs.with_metadata_cache(Duration::from_millis(25));
        let root = fs.root_id();
        let dir = fs.create_dir(root, "tree", 0o755).await.unwrap();
        let file = fs.create_file(dir, "Café", 0o644).await.unwrap();
        let revision = fs.namespace_revision().unwrap();
        fs.readdir_attrs(&[file], true).await.unwrap();
        assert_eq!(fs.namespace_revision(), Some(revision));
        assert_eq!(
            fs.remove_scoped(dir, "CAFÉ").await.unwrap(),
            RemoveScope::Single {
                id: file,
                name: "Café".into()
            }
        );
        assert_eq!(fs.namespace_revision(), Some(revision + 1));
        assert!(fs.remove(dir, "Café").await.is_err());
        assert_eq!(fs.namespace_revision(), Some(revision + 2));
        let new = fs.create_file(dir, "Café", 0o644).await.unwrap();
        assert_ne!(new, file);
        fs.link(new, dir, "alias").await.unwrap();
        assert_eq!(
            fs.remove_scoped(dir, "alias").await.unwrap(),
            RemoveScope::MayTouchRoot
        );
        fs.open(new, false).await.unwrap();
        assert_eq!(
            fs.remove_scoped(dir, "Café").await.unwrap(),
            RemoveScope::MayTouchRoot
        );
        fs.close(new).await.unwrap();
        fs.unmount().await.unwrap();
        assert_eq!(fs.namespace_revision(), None);
    }

    #[tokio::test]
    async fn exact_streams_truncation_aliases_and_reuse() {
        let image = Image::new();
        let fs = image.mount().with_metadata_cache(Duration::from_secs(1));
        assert_eq!(fs.hot.0.lock().unwrap().ttl, Duration::from_millis(25));
        let root = fs.root_id();
        let file = fs.create_file(root, "item", 0o644).await.unwrap();
        assert_eq!(fs.getattr(file).await.unwrap().size, 0);
        assert!(!fs.has_xattrs(file).await.unwrap());
        assert!(fs.listxattr(file).await.unwrap().is_empty());
        fs.write(file, 0, b"body").await.unwrap();
        assert_eq!(fs.getattr(file).await.unwrap().size, 4);
        fs.setxattr(file, "one", b"abcdef").await.unwrap();
        fs.setxattr(file, "two", b"a").await.unwrap();
        assert!(fs.has_xattrs(file).await.unwrap());
        assert_eq!(fs.listxattr(file).await.unwrap(), ["one", "two"]);
        assert_eq!(fs.xattr_size(file, "one").await.unwrap(), 6);
        assert_eq!(fs.xattr_size(file, "two").await.unwrap(), 1);
        fs.truncatexattr(file, "two", 3).await.unwrap();
        assert_eq!(fs.xattr_size(file, "two").await.unwrap(), 3);
        fs.removexattr(file, "two").await.unwrap();
        assert!(matches!(
            fs.xattr_size(file, "two").await,
            Err(VfsError::NotFound)
        ));
        fs.link(file, root, "alias").await.unwrap();
        assert_eq!(fs.getattr(file).await.unwrap().nlink, 2);
        fs.remove(root, "alias").await.unwrap();
        assert_eq!(fs.getattr(file).await.unwrap().nlink, 1);
        fs.remove(root, "item").await.unwrap();
        let next = fs.create_file(root, "item", 0o644).await.unwrap();
        assert_ne!(file, next);
        assert!(fs.getattr(file).await.is_err());
        assert!(fs.listxattr(next).await.unwrap().is_empty());
        fs.unmount().await.unwrap();
        assert!(matches!(fs.getattr(next).await, Err(VfsError::Stale)));
    }

    #[tokio::test]
    async fn cancelled_writer_cannot_leave_an_old_stat() {
        let image = Image::new();
        let fs = Arc::new(image.mount().with_metadata_cache(Duration::from_millis(25)));
        let id = fs.create_file(fs.root_id(), "cancel", 0o600).await.unwrap();
        assert_eq!(fs.getattr(id).await.unwrap().size, 0);
        let (started, waiting) = oneshot::channel();
        let (go, release) = startup::channel();
        let task = tokio::spawn({
            let fs = fs.clone();
            async move {
                fs.call(move |v| {
                    started.send(()).unwrap();
                    release.recv_timeout(Duration::from_secs(5)).unwrap();
                    v.write(id, 0, b"new")
                })
                .await
            }
        });
        waiting.await.unwrap();
        assert_eq!(fs.namespace_revision(), None);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(fs.hot.0.lock().unwrap().current().is_none());
        go.send(()).unwrap();
        assert_eq!(fs.getattr(id).await.unwrap().size, 3);
        fs.unmount().await.unwrap();
    }

    #[tokio::test]
    async fn error_disables_snapshots_and_does_not_mask_io_failure() {
        let image = Image::new();
        let fs = image.mount().with_metadata_cache(Duration::from_millis(25));
        let root = fs.root_id();
        fs.getattr(root).await.unwrap();
        let result: VfsResult<()> = fs.observe(|_| Err(VfsError::Io("injected".into()))).await;
        assert!(result.is_err());
        assert!(fs.hot.0.lock().unwrap().disabled);
        assert!(matches!(fs.getattr(root).await, Err(VfsError::Io(_))));
        let _ = fs.unmount().await;
    }

    #[tokio::test]
    async fn create_timestamp_survives_remount_and_invalid_time_never_creates() {
        let image = Image::new();
        let fs = image.mount().with_metadata_cache(Duration::from_millis(25));
        let root = fs.root_id();
        let mut time = Timestamp {
            secs: 1_700_000_000,
            nsecs: 123456789,
        };
        assert!(fs
            .create_file_hint(
                root,
                "bad",
                0o600,
                Some(Timestamp {
                    nsecs: 1_000_000_000,
                    ..time
                })
            )
            .await
            .is_err());
        assert!(matches!(
            fs.lookup(root, "bad").await,
            Err(VfsError::NotFound)
        ));
        let file = fs
            .create_file_hint(root, "ok", 0o600, Some(time))
            .await
            .unwrap();
        time.nsecs = 123456700;
        assert_eq!(fs.getattr_with_birthtime(file).await.unwrap().1, Some(time));
        fs.fsync(file, false).await.unwrap();
        fs.unmount().await.unwrap();
        let ro = image.ro();
        let (attr, birth) = ro.getattr_with_birthtime(file).await.unwrap();
        assert_eq!(birth, Some(time));
        assert_eq!(attr.mode & 0o777, 0o600);
        ro.unmount().await.unwrap();
    }

    #[tokio::test]
    async fn metadata_reads_do_not_escape_scope_or_survive_a_write() {
        let image = Image::new();
        let fs = image.mount().with_metadata_cache(Duration::from_millis(25));
        let id = fs.create_file(fs.root_id(), "item", 0o644).await.unwrap();
        fs.observe(move |v| {
            let result = v.metadata_reads(25_000_000, |v| {
                let start = v.stats().read_bytes;
                v.stat(id)?;
                let first = v.stats().read_bytes;
                v.stat(id)?;
                assert!(v.stats().read_bytes - first < first - start);
                Err::<(), _>(VfsError::NotFound)
            });
            assert!(matches!(result, Err(VfsError::NotFound)));
            let end = v.stats().read_bytes;
            v.stat(id)?;
            assert!(v.stats().read_bytes > end);
            Ok(())
        })
        .await
        .unwrap();
        fs.write(id, 0, b"new").await.unwrap();
        assert_eq!(fs.getattr(id).await.unwrap().size, 3);
        fs.unmount().await.unwrap();
    }

    #[tokio::test]
    async fn missing_probes_and_nonempty_package_retries_preserve_children() {
        let image = Image::new();
        let fs = image.mount().with_metadata_cache(Duration::from_millis(25));
        let root = fs.root_id();
        for name in ["Demo.xcodeproj", "编辑.xcworkspace", "App.bundle"] {
            let dir = fs.create_dir(root, name, 0o755).await.unwrap();
            assert!(matches!(
                fs.lookup(dir, "missing").await,
                Err(VfsError::NotFound)
            ));
            let id = fs.create_file(dir, "Café", 0o600).await.unwrap();
            fs.write(id, 0, b"unchanged").await.unwrap();
            for _ in 0..3 {
                assert!(matches!(
                    fs.remove(root, name).await,
                    Err(VfsError::NotEmpty)
                ));
                assert_eq!(fs.lookup(dir, "cafe\u{301}").await.unwrap(), id);
                assert_eq!(fs.read(id, 0, 32).await.unwrap().0, b"unchanged");
            }
            fs.remove(dir, "Café").await.unwrap();
            assert!(matches!(
                fs.lookup(dir, "Café").await,
                Err(VfsError::NotFound)
            ));
            fs.remove(root, name).await.unwrap();
            assert!(fs.lookup(dir, "missing").await.is_err());
        }
        fs.unmount().await.unwrap();
    }
}
