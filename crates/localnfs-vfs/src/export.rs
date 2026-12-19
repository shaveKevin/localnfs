//! Per-export policy. Keep backend file names intact: a backend may normalize
//! aliases on lookup, or legitimately store both composed and decomposed names.
use super::*;
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};

mod cache;
mod handles;
mod legacy;
mod named;
mod rename;
use appledouble::Path;
use cache::{Cache, Invalidate, InvalidateAttr};
use handles::{Handles, Object};
use named::stale;

const HIDDEN_ROOT: &[&str] = &[
    "$MFT",
    "$MFTMirr",
    "$LogFile",
    "$Volume",
    "$AttrDef",
    "$Bitmap",
    "$Boot",
    "$BadClus",
    "$Secure",
    "$UpCase",
    "$Extend",
    "$Quota",
    "$ObjId",
    "$Reparse",
    "$UsnJrnl",
    "$RmMetadata",
    "$Recycle.Bin",
    "System Volume Information",
];

/// Export one backing filesystem. Metadata caches are positive-only and
/// expire within one second. Route mutations through the same export to
/// invalidate aliases and retire removed xattr handles immediately.
/// Same-owner stream rename is serialized within this export. Backends
/// without transactions cannot guarantee recovery after a crash or power loss.
pub struct ExportFs<F: Vfs> {
    inner: Arc<F>,
    no_appledouble: bool,
    legacy: Option<Arc<appledouble::Legacy<F>>>,
    hide_ntfs_root: bool,
    read_only: bool,
    cache_ttl: Duration,
    cache: Arc<Mutex<Cache>>,
    handles: Arc<Mutex<Handles>>,
    attr_lock: Arc<tokio::sync::RwLock<()>>,
}

impl<F: Vfs> ExportFs<F> {
    pub fn new(inner: Arc<F>, no_appledouble: bool, read_only: bool, cache_ttl: Duration) -> Self {
        Self {
            inner,
            no_appledouble,
            legacy: None,
            hide_ntfs_root: true,
            read_only,
            cache_ttl: cache_ttl.min(Duration::from_secs(1)),
            cache: Arc::default(),
            handles: Arc::default(),
            attr_lock: Arc::default(),
        }
    }

    /// Generic callback filesystems may legitimately use NTFS-reserved names.
    /// This controls only the root namespace, not AppleDouble or write policy.
    pub fn with_ntfs_root_filter(mut self, enabled: bool) -> Self {
        self.hide_ntfs_root = enabled;
        self
    }

    fn hidden(&self, parent: FileId, name: &str) -> bool {
        (self.no_appledouble && name.starts_with("._"))
            || (self.hide_ntfs_root
                && parent == self.root_id()
                && HIDDEN_ROOT
                    .iter()
                    .any(|reserved| reserved.eq_ignore_ascii_case(name)))
    }

    fn writable(&self) -> VfsResult<()> {
        if self.capabilities().read_only {
            return Err(VfsError::ReadOnly);
        }
        Ok(())
    }

    fn writable_name(&self, parent: FileId, name: &str) -> VfsResult<()> {
        validate_name(name)?;
        if self.hidden(parent, name) {
            return Err(VfsError::PermissionDenied);
        }
        Ok(())
    }

    async fn read_dir(
        &self,
        parent: FileId,
        mut cookie: u64,
        limit: usize,
    ) -> VfsResult<(Vec<DirEntry>, bool)> {
        // Cookies are backend tokens, not indices in the filtered listing.
        // Keep looking if an entire backend page is hidden.
        let _atime = self.atime_change(parent);
        let mut seen = HashSet::new();
        seen.insert(cookie);
        loop {
            let (page, eof) = self.inner.readdir(parent, cookie, limit).await?;
            if page.is_empty() && !eof {
                return Err(VfsError::BadCookie);
            }
            let mut entries = Vec::new();
            for mut entry in page {
                cookie = entry.cookie;
                if cookie < 3 || !seen.insert(cookie) {
                    return Err(VfsError::BadCookie);
                }
                if validate_name(&entry.name).is_err() {
                    continue;
                }
                if self.hidden(parent, &entry.name) {
                    if let Some(ad) = &self.legacy {
                        if entry.name.starts_with("._") {
                            ad.observe(entry.id, parent, &entry.name, true);
                        }
                    }
                    continue;
                }
                if entries.len() == limit {
                    return Ok((entries, false));
                }
                entry.id = self.observed(entry.id, parent, &entry.name, true)?;
                entries.push(entry);
            }
            if eof || !entries.is_empty() {
                return Ok((entries, eof));
            }
        }
    }

    async fn sync_object(&self, id: FileId, data_only: Option<bool>) -> VfsResult<()> {
        let _guard = self.attr_lock.read().await;
        let owner = match self.object(id)? {
            Object::Real(real) => {
                return match data_only {
                    Some(data_only) => self.inner.fsync(real, data_only).await,
                    None => self.inner.flush(real).await,
                }
            }
            Object::Dir(owner) => owner,
            Object::Attr(owner, name) => {
                self.attr_value(owner, &name).await?;
                owner
            }
        };
        // Attribute data is metadata on the backing file.
        self.inner.fsync(owner, false).await.map_err(stale)
    }
}

#[async_trait]
impl<F: Vfs> Vfs for ExportFs<F> {
    fn root_id(&self) -> FileId {
        self.inner.root_id()
    }

    fn reads_update_atime(&self) -> bool {
        self.inner.reads_update_atime()
    }

    fn validate_setattr(&self, changes: SetAttr) -> VfsResult<()> {
        self.inner.validate_setattr(changes)
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = self.inner.capabilities();
        caps.read_only |= self.read_only;
        caps
    }

    async fn statfs(&self) -> VfsResult<StatFs> {
        let _guard = self.attr_lock.read().await;
        self.inner.statfs().await
    }

    async fn getattr(&self, id: FileId) -> VfsResult<FileAttr> {
        self.getattr_with_birthtime(id).await.map(|(attr, _)| attr)
    }

    async fn getattr_with_birthtime(&self, id: FileId) -> VfsResult<(FileAttr, Option<Timestamp>)> {
        let _guard = self.attr_lock.read().await;
        if let Some(attr) = self.retired_attr(id) {
            return Ok((attr, None));
        }
        match self.object(id)? {
            Object::Real(real) => {
                let (mut attr, birthtime) = self.cached_attr(real).await?;
                attr.id = id;
                Ok((attr, birthtime))
            }
            Object::Dir(owner) => Ok((self.attr_metadata(id, owner, None).await?, None)),
            Object::Attr(owner, name) => {
                Ok((self.attr_metadata(id, owner, Some(&name)).await?, None))
            }
        }
    }

    fn validate_birthtime(&self, time: Timestamp) -> VfsResult<()> {
        self.inner.validate_birthtime(time)
    }

    async fn setattr_with_birthtime(
        &self,
        id: FileId,
        changes: SetAttr,
        time: Timestamp,
    ) -> VfsResult<FileAttr> {
        self.writable()?;
        let (object, _guard) = self.resolve_locked(id).await?;
        let real = object.real()?;
        self.protect(real, None).await?;
        let _change = self.attr_change(real);
        let mut attr = self
            .inner
            .setattr_with_birthtime(real, changes, time)
            .await?;
        attr.id = id;
        Ok(attr)
    }

    async fn readdir_attrs(
        &self,
        ids: &[FileId],
        want_named: bool,
    ) -> VfsResult<Option<Vec<VfsResult<DirAttr>>>> {
        if ids.len() > MAX_DIR_BATCH {
            return Err(VfsError::InvalidArgument);
        }
        // Never pass synthetic export IDs to the underlying volume. Attribute
        // directories use the normal path, including its stale-handle checks.
        if ids.iter().any(|&id| self.indirect(id)) {
            return Ok(None);
        }
        let _guard = self.attr_lock.read().await;
        let mut rows = self.inner.readdir_attrs(ids, want_named).await?;
        if want_named && self.legacy.is_some() {
            if let Some(rows) = &mut rows {
                for row in rows {
                    if let Ok(attr) = row {
                        if !attr.opaque && !attr.has_named {
                            match self.has_legacy_attrs(attr.attr.id).await {
                                Ok(named) => attr.has_named = named,
                                Err(e) => *row = Err(e),
                            }
                        }
                    }
                }
            }
        }
        Ok(rows)
    }

    async fn lookup(&self, parent: FileId, name: &str) -> VfsResult<FileId> {
        validate_name(name)?;
        let (object, _guard) = self.resolve_locked(parent).await?;
        match object {
            Object::Real(real) => {
                if self.hidden(real, name) {
                    if self.no_appledouble && Path::archive_name(name) {
                        if let Some(ad) = &self.legacy {
                            let id = ad.staged_archive(&Path::new(real, name)).await?;
                            return self.observed(id, real, name, true);
                        }
                    }
                    return Err(VfsError::NotFound);
                }
                self.observed(self.cached_lookup(real, name).await?, real, name, false)
            }
            Object::Dir(owner) => self.lookup_attr(owner, name, None).await,
            Object::Attr(..) => Err(VfsError::NotADirectory),
        }
    }

    async fn parent_of(&self, id: FileId) -> VfsResult<FileId> {
        let (object, _guard) = self.resolve(id).await?;
        match object {
            Object::Real(real) => self.handle(Object::Real(self.inner.parent_of(real).await?)),
            Object::Dir(owner) => {
                self.inner.getattr(owner).await.map_err(stale)?;
                self.handle(Object::Real(owner))
            }
            Object::Attr(owner, name) => {
                self.attr_value(owner, &name).await?;
                self.handle(Object::Dir(owner))
            }
        }
    }

    async fn readdir(
        &self,
        dir_id: FileId,
        cookie: u64,
        limit: usize,
    ) -> VfsResult<(Vec<DirEntry>, bool)> {
        if matches!(cookie, 1 | 2) {
            return Err(VfsError::BadCookie);
        }
        if limit == 0 {
            return Err(VfsError::InvalidArgument);
        }
        let limit = limit.min(4096);
        let (object, _guard) = self.resolve_locked(dir_id).await?;
        match object {
            Object::Real(real) => self.read_dir(real, cookie, limit).await,
            Object::Dir(owner) => self.read_attr_dir(owner, cookie, limit).await,
            Object::Attr(..) => Err(VfsError::NotADirectory),
        }
    }

    async fn read(&self, id: FileId, offset: u64, count: u32) -> VfsResult<(Vec<u8>, bool)> {
        let (object, _guard) = self.resolve(id).await?;
        match object {
            Object::Real(real) => {
                let _atime = self.atime_change(real);
                self.inner.read(real, offset, count).await
            }
            Object::Dir(_) => Err(VfsError::IsADirectory),
            Object::Attr(owner, name) => {
                let count = count.min(MAX_IO as u32);
                let result = self.read_value(owner, &name, offset, count).await;
                self.attr_result(owner, &name, result)
            }
        }
    }

    async fn write(&self, id: FileId, offset: u64, data: &[u8]) -> VfsResult<u32> {
        self.writable()?;
        if data.len() > MAX_IO {
            return Err(VfsError::InvalidArgument);
        }
        let (object, _guard) = self.resolve_locked(id).await?;
        match object {
            Object::Real(real) => {
                let _change = self.attr_change(real);
                self.protect(real, Some((offset, data))).await?;
                self.inner.write(real, offset, data).await
            }
            Object::Dir(_) => Err(VfsError::IsADirectory),
            Object::Attr(owner, name) => {
                let _change = self.attr_change(owner);
                self.write_attr(owner, &name, offset, data, _guard.ok_or(VfsError::Stale)?)
                    .await
            }
        }
    }

    async fn create_file(&self, parent: FileId, name: &str, mode: u32) -> VfsResult<FileId> {
        self.create_file_hint(parent, name, mode, None).await
    }

    async fn create_file_hint(
        &self,
        parent: FileId,
        name: &str,
        mode: u32,
        birthtime: Option<Timestamp>,
    ) -> VfsResult<FileId> {
        self.writable()?;
        let (object, _guard) = self.resolve_locked(parent).await?;
        match object {
            Object::Real(real) => {
                self.creating(real, name).await?;
                let _change = self.adding(real, name, None);
                self.observed(
                    self.inner
                        .create_file_hint(real, name, mode, birthtime)
                        .await?,
                    real,
                    name,
                    true,
                )
            }
            Object::Dir(owner) => {
                validate_name(name)?;
                let _change = self.attr_change(owner);
                self.lookup_attr(owner, name, Some(_guard.ok_or(VfsError::Stale)?))
                    .await
            }
            Object::Attr(..) => Err(VfsError::NotADirectory),
        }
    }

    async fn create_dir(&self, parent: FileId, name: &str, mode: u32) -> VfsResult<FileId> {
        self.writable()?;
        let real = self.object(parent)?.real()?;
        let _guard = self.lock_legacy().await;
        self.creating(real, name).await?;
        let _change = self.adding(real, name, None);
        self.observed(
            self.inner.create_dir(real, name, mode).await?,
            real,
            name,
            true,
        )
    }

    fn namespace_revision(&self) -> Option<u64> {
        self.inner.namespace_revision()
    }

    async fn remove(&self, parent: FileId, name: &str) -> VfsResult<()> {
        self.remove_scoped(parent, name).await.map(drop)
    }

    async fn remove_scoped(&self, parent: FileId, name: &str) -> VfsResult<RemoveScope> {
        self.writable()?;
        match self.object(parent)? {
            Object::Real(real) => match self.change_namespace(real, name, None).await? {
                RemoveScope::Single { id, .. } if self.indirect(id) => {
                    Ok(RemoveScope::MayTouchRoot)
                }
                scope => Ok(scope),
            },
            Object::Dir(owner) => {
                validate_name(name)?;
                let guard = self.attr_lock.clone().write_owned().await;
                self.inner.getattr(owner).await.map_err(stale)?;
                let _change = self.attr_change(owner);
                self.remove_attr(owner, name, guard).await?;
                Ok(RemoveScope::MayTouchRoot)
            }
            Object::Attr(..) => Err(VfsError::NotADirectory),
        }
    }

    async fn rename(
        &self,
        old_parent: FileId,
        old_name: &str,
        new_parent: FileId,
        new_name: &str,
    ) -> VfsResult<()> {
        self.writable()?;
        match (self.object(old_parent)?, self.object(new_parent)?) {
            (Object::Real(old), Object::Real(new)) => self
                .change_namespace(old, old_name, Some((new, new_name)))
                .await
                .map(drop),
            (Object::Dir(old), Object::Dir(new)) if old == new => {
                validate_name(old_name)?;
                validate_name(new_name)?;
                self.rename_attr(old, old_name, new_name).await
            }
            _ => Err(VfsError::Unsupported),
        }
    }

    async fn setattr(&self, id: FileId, changes: SetAttr) -> VfsResult<FileAttr> {
        self.writable()?;
        let (object, _guard) = self.resolve_locked(id).await?;
        match object {
            Object::Real(real) => {
                let _change = self.attr_change(real);
                self.protect(real, None).await?;
                let mut attr = self.inner.setattr(real, changes).await?;
                attr.id = id;
                Ok(attr)
            }
            Object::Dir(owner) => {
                self.setattr_named(id, owner, None, changes, _guard.ok_or(VfsError::Stale)?)
                    .await
            }
            Object::Attr(owner, name) => {
                let _change = self.attr_change(owner);
                self.setattr_named(
                    id,
                    owner,
                    Some(&name),
                    changes,
                    _guard.ok_or(VfsError::Stale)?,
                )
                .await
            }
        }
    }

    async fn open(&self, id: FileId, write: bool) -> VfsResult<()> {
        if write && self.capabilities().read_only {
            return Err(VfsError::ReadOnly);
        }
        let (object, _guard) = self.resolve_locked(id).await?;
        match object {
            Object::Real(real) => {
                if write {
                    self.protect(real, None).await?;
                }
                self.inner.open(real, write).await?;
                if let Err(error) = self.pin(id, true) {
                    // Balance the backend open even if pinning fails.
                    let _change = self.attr_change(real);
                    let _root = self.attr_change(self.root_id());
                    self.inner.close(real).await?;
                    return Err(error);
                }
                Ok(())
            }
            Object::Dir(_) => Err(VfsError::IsADirectory),
            Object::Attr(owner, name) => {
                let attr = self.attr_metadata(id, owner, Some(&name)).await?;
                self.handles.lock().unwrap().open_attr(attr)
            }
        }
    }

    async fn close(&self, id: FileId) -> VfsResult<()> {
        let _guard = self.attr_lock.read().await;
        if self.retired_attr(id).is_some() {
            return self.pin(id, false);
        }
        if let Object::Real(real) = self.object(id)? {
            // Last close can release a retained NTFS link in the root.
            let _change = self.attr_change(real);
            let _root = self.attr_change(self.root_id());
            self.inner.close(real).await?;
        }
        self.pin(id, false)
    }

    async fn flush(&self, id: FileId) -> VfsResult<()> {
        self.sync_object(id, None).await
    }

    async fn fsync(&self, id: FileId, data_only: bool) -> VfsResult<()> {
        self.sync_object(id, Some(data_only)).await
    }

    async fn sync_volume(&self) -> VfsResult<()> {
        let _guard = self.attr_lock.read().await;
        self.inner.sync_volume().await
    }

    async fn unmount(&self) -> VfsResult<()> {
        let _guard = self.attr_lock.write().await;
        let _change = Invalidate(&self.cache);
        self.inner.unmount().await
    }

    async fn readlink(&self, id: FileId) -> VfsResult<String> {
        let real = self.object(id)?.real()?;
        let _atime = self.atime_change(real);
        self.inner.readlink(real).await
    }

    async fn symlink(&self, parent: FileId, name: &str, target: &str) -> VfsResult<FileId> {
        self.writable()?;
        let real = self.object(parent)?.real()?;
        let _guard = self.lock_legacy().await;
        self.creating(real, name).await?;
        let _change = self.adding(real, name, None);
        self.observed(
            self.inner.symlink(real, name, target).await?,
            real,
            name,
            true,
        )
    }

    async fn link(&self, id: FileId, parent: FileId, name: &str) -> VfsResult<()> {
        self.writable()?;
        let real = self.object(parent)?.real()?;
        self.writable_name(real, name)?;
        let source = self.object(id)?.real()?;
        let _guard = self.lock_legacy().await;
        if let Some(ad) = &self.legacy {
            ad.linking(source, &Path::new(real, name)).await?;
        }
        let _change = self.adding(real, name, Some(source));
        self.inner.link(source, real, name).await
    }

    async fn openattr(&self, id: FileId, create: bool) -> VfsResult<FileId> {
        if create {
            self.writable()?;
        }
        let _guard = self.attr_lock.write().await;
        self.attr_dir(self.object(id)?.real()?, create).await
    }

    async fn listxattr(&self, id: FileId) -> VfsResult<Vec<String>> {
        let _guard = self.attr_lock.read().await;
        self.attr_names(self.object(id)?.real()?).await
    }

    async fn has_xattrs(&self, id: FileId) -> VfsResult<bool> {
        let _guard = self.attr_lock.read().await;
        let owner = self.object(id)?.real()?;
        Ok(self.cached_named(owner).await? || self.has_legacy_attrs(owner).await?)
    }

    async fn getxattr(&self, id: FileId, name: &str) -> VfsResult<Vec<u8>> {
        validate_name(name)?;
        let _guard = self.attr_lock.read().await;
        let owner = self.object(id)?.real()?;
        self.get_value(owner, name).await
    }

    async fn xattr_size(&self, id: FileId, name: &str) -> VfsResult<u64> {
        validate_name(name)?;
        let _guard = self.attr_lock.read().await;
        self.value_size(self.object(id)?.real()?, name).await
    }

    async fn readxattr(
        &self,
        id: FileId,
        name: &str,
        offset: u64,
        count: u32,
    ) -> VfsResult<(Vec<u8>, bool)> {
        validate_name(name)?;
        let _guard = self.attr_lock.read().await;
        self.read_value(self.object(id)?.real()?, name, offset, count)
            .await
    }

    // Keep direct range updates under the same lock as named-handle I/O.
    // A separate get + set across migration could resurrect a removed value.
    async fn writexattr(&self, id: FileId, name: &str, offset: u64, data: &[u8]) -> VfsResult<()> {
        self.writable()?;
        validate_name(name)?;
        if data.len() > MAX_IO {
            return Err(VfsError::InvalidArgument);
        }
        let guard = self.attr_lock.clone().write_owned().await;
        let owner = self.object(id)?.real()?;
        self.value_size(owner, name).await?;
        if data.is_empty() {
            return Ok(());
        }
        if data.len() as u64 > MAX_XATTR_SIZE.saturating_sub(offset) {
            return Err(VfsError::FileTooBig);
        }
        let _guard = self.prepare_attrs(owner, guard).await?;
        let _change = self.attr_change(owner);
        self.inner.writexattr(owner, name, offset, data).await
    }

    async fn truncatexattr(&self, id: FileId, name: &str, size: u64) -> VfsResult<()> {
        self.writable()?;
        validate_name(name)?;
        if size > MAX_XATTR_SIZE {
            return Err(VfsError::FileTooBig);
        }
        let guard = self.attr_lock.clone().write_owned().await;
        let owner = self.object(id)?.real()?;
        if self.value_size(owner, name).await? == size {
            return Ok(());
        }
        let _guard = self.prepare_attrs(owner, guard).await?;
        let _change = self.attr_change(owner);
        self.inner.truncatexattr(owner, name, size).await
    }

    async fn setxattr(&self, id: FileId, name: &str, value: &[u8]) -> VfsResult<()> {
        self.writable()?;
        validate_name(name)?;
        let guard = self.attr_lock.clone().write_owned().await;
        let owner = self.object(id)?.real()?;
        if value.len() as u64 > MAX_XATTR_SIZE {
            return Err(VfsError::FileTooBig);
        }
        let _guard = self.prepare_attrs(owner, guard).await?;
        // A direct set can also create a new stream. Retire any missing
        // synthetic identity before the backend can reuse its name.
        if self.handles.lock().unwrap().tracks_attrs(owner) {
            self.attr_names(owner).await?;
        }
        let _change = self.attr_change(owner);
        self.inner.setxattr(owner, name, value).await
    }

    async fn removexattr(&self, id: FileId, name: &str) -> VfsResult<()> {
        self.writable()?;
        validate_name(name)?;
        let guard = self.attr_lock.clone().write_owned().await;
        let owner = self.object(id)?.real()?;
        let _change = self.attr_change(owner);
        self.remove_attr(owner, name, guard).await
    }
}
