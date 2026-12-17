//! Xattr backends such as NTFS provide get/set/remove, not transactions.
//! Keep both preimages in memory and hide each intermediate state from this
//! export. A crash, external writer or failure during rollback can still
//! leave partial changes on disk.
use super::{named::listed_name, *};

struct Rename {
    owner: FileId,
    source: String,
    target: String,
    value: Vec<u8>,
    previous: Option<Vec<u8>>,
    handles: Arc<Mutex<Handles>>,
    settled: bool,
}

impl<F: Vfs> ExportFs<F> {
    pub(super) async fn rename_attr(&self, owner: FileId, old: &str, new: &str) -> VfsResult<()> {
        let guard = self.attr_lock.clone().write_owned().await;
        let names = self.attr_names(owner).await.map_err(stale)?;
        let value = self.get_value(owner, old).await?;
        let source = listed_name(&names, old)?;
        if old == new || source == new {
            return Ok(());
        }
        let (target, previous) = match self.get_value(owner, new).await {
            Ok(data) => (listed_name(&names, new)?, Some(data)),
            Err(VfsError::NotFound) if names.iter().any(|entry| entry == new) => {
                // Never overwrite a listed stream without its rollback data.
                return Err(VfsError::Stale);
            }
            Err(VfsError::NotFound) => (new.to_owned(), None),
            Err(error) => return Err(error),
        };
        if source == target {
            return Ok(());
        }

        let guard = self.prepare_attrs(owner, guard).await?;
        // No writes until the task owns the lock. Cancelling the requesting
        // RPC then only drops its JoinHandle, never the in-progress recovery.
        let runtime = tokio::runtime::Handle::try_current().map_err(|_| VfsError::Unsupported)?;
        let inner = self.inner.clone();
        let cache = self.cache.clone();
        let handles = self.handles.clone();
        runtime
            .spawn(async move {
                let _guard = guard;
                let _change = InvalidateAttr(&cache, owner);
                let mut rename = Rename {
                    owner,
                    source,
                    target,
                    value,
                    previous,
                    handles,
                    settled: false,
                };
                rename.run(inner.as_ref()).await
            })
            .await
            .map_err(|e| VfsError::Io(format!("xattr rename worker failed ({e})")))?
    }
}

impl Rename {
    fn source(&self) -> Object {
        Object::Attr(self.owner, self.source.clone())
    }

    fn target(&self) -> Object {
        Object::Attr(self.owner, self.target.clone())
    }

    async fn run(&mut self, fs: &impl Vfs) -> VfsResult<()> {
        if let Err(error) = self.apply(fs).await {
            if let Err(recovery) = self.rollback(fs).await {
                return Err(VfsError::Io(format!(
                    "xattr rename failed ({error}), rollback failed ({recovery})"
                )));
            }
            self.settled = true;
            return Err(error);
        }
        self.handles
            .lock()
            .unwrap()
            .rename(&self.source(), self.target());
        self.settled = true;
        Ok(())
    }

    async fn apply(&mut self, fs: &impl Vfs) -> VfsResult<()> {
        fs.setxattr(self.owner, &self.target, &self.value).await?;
        if self.previous.is_none() {
            // A newly created name may have been normalized by the backend.
            let names = fs.listxattr(self.owner).await?;
            self.target = listed_name(&names, &self.target)?;
            if self.target == self.source {
                return Err(VfsError::Io("xattr destination aliases source".into()));
            }
        }
        fs.removexattr(self.owner, &self.source).await
    }

    async fn rollback(&self, fs: &impl Vfs) -> VfsResult<()> {
        // Either mutation may have committed before reporting an error.
        // Restore the source first so we never discard its only surviving copy.
        self.restore(fs, &self.source, Some(&self.value)).await?;
        if self.source == self.target {
            return Ok(());
        }
        self.restore(fs, &self.target, self.previous.as_deref())
            .await
    }

    async fn matches(&self, fs: &impl Vfs, name: &str, before: Option<&[u8]>) -> bool {
        match (fs.getxattr(self.owner, name).await, before) {
            (Ok(data), Some(old)) => data == old,
            (Err(VfsError::NotFound), None) => true,
            _ => false,
        }
    }

    async fn restore(&self, fs: &impl Vfs, name: &str, before: Option<&[u8]>) -> VfsResult<()> {
        if self.matches(fs, name, before).await {
            return Ok(());
        }
        let result = match before {
            Some(data) => fs.setxattr(self.owner, name, data).await,
            None => fs.removexattr(self.owner, name).await,
        };
        // Recovery writes can also return errors after the change took
        // effect. Verify the bytes before abandoning the remaining rollback.
        if result.is_err() && self.matches(fs, name, before).await {
            return Ok(());
        }
        result
    }
}

impl Drop for Rename {
    fn drop(&mut self) {
        if !self.settled {
            // Rollback failure or runtime shutdown: neither old handle may
            // subsequently act on data whose identity is now uncertain.
            let mut table = self.handles.lock().unwrap();
            table.forget(&self.source());
            table.forget(&self.target());
        }
    }
}
