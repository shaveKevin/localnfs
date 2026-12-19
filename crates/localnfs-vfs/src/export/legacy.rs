//! Coordinate the named-attribute view and the underlying directory under
//! one lock. A cancelled RPC drops its JoinHandle, never the transaction.
use super::*;
use crate::appledouble::Side;
use std::future::Future;

pub(super) type Guard = tokio::sync::OwnedRwLockWriteGuard<()>;

impl<F: Vfs> ExportFs<F> {
    /// Enable Darwin AppleDouble v2 interoperability on an exclusive backend.
    /// The raw ._ visibility option is independent of the named-attribute view.
    /// All access to the volume must go through this export. See the crate
    /// README for format, ownership and crash-recovery limitations.
    pub fn with_legacy_appledouble(mut self, enabled: bool) -> Self {
        self.legacy = enabled.then(|| Arc::new(appledouble::Legacy::new(self.inner.clone())));
        self
    }

    /// Copy and verify companion metadata as native streams, then retire
    /// the companion. Returns the number of converted attributes.
    pub async fn import_appledouble(&self, parent: FileId, name: &str) -> VfsResult<usize> {
        self.convert(parent, name, false).await
    }

    /// Make native metadata readable to legacy clients. Publish a verified
    /// companion before retiring the native streams. Returns their count.
    pub async fn export_appledouble(&self, parent: FileId, name: &str) -> VfsResult<usize> {
        self.convert(parent, name, true).await
    }

    async fn convert(&self, parent: FileId, name: &str, export: bool) -> VfsResult<usize> {
        self.writable()?;
        let ad = self.legacy.clone().ok_or(VfsError::Unsupported)?;
        let guard = self.attr_lock.clone().write_owned().await;
        let parent = self.object(parent)?.real()?;
        self.writable_name(parent, name)?;
        if name.starts_with("._") || !self.inner.capabilities().xattrs {
            return Err(VfsError::Unsupported);
        }
        let path = Path::new(parent, name);
        let owner = self.inner.lookup(parent, name).await?;
        let (_, count) = self
            .transaction(guard, async move {
                if export {
                    ad.export(owner, &path).await
                } else if let Some(side) = ad.at(owner, &path).await? {
                    ad.import(owner, side).await
                } else {
                    Ok(0)
                }
            })
            .await?;
        Ok(count)
    }

    pub(super) async fn transaction<T: Send + 'static>(
        &self,
        guard: Guard,
        work: impl Future<Output = VfsResult<T>> + Send + 'static,
    ) -> VfsResult<(Guard, T)> {
        let runtime = tokio::runtime::Handle::try_current().map_err(|_| VfsError::Unsupported)?;
        let cache = self.cache.clone();
        runtime
            .spawn(async move {
                let _invalidate = Invalidate(&cache);
                let result = work.await;
                drop(_invalidate);
                result.map(|value| (guard, value))
            })
            .await
            .map_err(|e| VfsError::Io(format!("AppleDouble worker failed ({e})")))?
    }

    /// Keep ordinary deletes and renames on the existing per-name cache
    /// invalidation path. Only a possible companion needs a detached worker
    /// and a cache fence covering additional, internally generated names.
    pub(super) async fn change_namespace(
        &self,
        dir: FileId,
        name: &str,
        dest: Option<(FileId, &str)>,
    ) -> VfsResult<RemoveScope> {
        // Only a rename destination or unlink may address a ZIP staging
        // record. A hidden name is never allowed as the source of a move.
        if dest.is_some() {
            self.writable_name(dir, name)?;
        }
        let (parent, target) = dest.unwrap_or((dir, name));
        let archive = self.no_appledouble && self.legacy.is_some() && Path::archive_name(target);
        if archive {
            validate_name(target)?;
        } else {
            self.writable_name(parent, target)?;
        }
        let write = self.lock_legacy().await;
        let mut read = None;
        if let Some(ad) = &self.legacy {
            let special = name.starts_with("._")
                || ad.possible(dir).await?
                || match dest {
                    Some((parent, target)) => {
                        target.starts_with("._") || ad.possible(parent).await?
                    }
                    None => false,
                };
            if special {
                let guard = write.ok_or(VfsError::Stale)?;
                let old = Path::new(dir, name);
                let new = dest.map(|(parent, target)| Path::new(parent, target));
                let ad = ad.clone();
                return self
                    .transaction(guard, async move {
                        match new {
                            Some(new) if archive => ad.stage_archive(&old, new).await,
                            None if archive => ad.unstage_archive(&old).await,
                            Some(new) => ad.renaming(&old, &new).await,
                            None => ad.removing(&old).await,
                        }
                    })
                    .await
                    .map(|_| RemoveScope::MayTouchRoot);
            }
            ad.forget(self.cached_lookup(dir, name).await?);
            if let Some((parent, target)) = dest {
                match self.cached_lookup(parent, target).await {
                    Ok(id) => ad.forget(id),
                    Err(VfsError::NotFound) => (),
                    Err(error) => return Err(error),
                }
            }
        } else {
            read = Some(self.attr_lock.read().await);
        }
        let _locks = (read, write);
        let mut change = self.replacing(dir, name, dest).await;
        match dest {
            Some((parent, target)) => {
                self.inner.rename(dir, name, parent, target).await?;
                Ok(RemoveScope::MayTouchRoot)
            }
            None => {
                let scope = self.inner.remove_scoped(dir, name).await?;
                if let RemoveScope::Single { id, .. } = &scope {
                    self.handles.lock().unwrap().forget_owner(*id);
                }
                if let Some(guard) = &mut change {
                    guard.removed(&scope);
                }
                Ok(scope)
            }
        }
    }

    pub(super) async fn lock_legacy(&self) -> Option<Guard> {
        if self.legacy.is_some() {
            Some(self.attr_lock.clone().write_owned().await)
        } else {
            None
        }
    }

    pub(super) async fn resolve_locked(&self, id: FileId) -> VfsResult<(Object, Option<Guard>)> {
        let guard = if self.indirect(id) || self.legacy.is_some() {
            Some(self.attr_lock.clone().write_owned().await)
        } else {
            None
        };
        Ok((self.object(id)?, guard))
    }

    pub(super) fn observed(
        &self,
        id: FileId,
        parent: FileId,
        name: &str,
        exact: bool,
    ) -> VfsResult<FileId> {
        if let Some(ad) = &self.legacy {
            ad.observe(id, parent, name, exact);
        }
        self.handle(Object::Real(id))
    }

    pub(super) async fn creating(&self, parent: FileId, name: &str) -> VfsResult<()> {
        self.writable_name(parent, name)?;
        if let Some(ad) = &self.legacy {
            ad.creating(&Path::new(parent, name)).await?;
        }
        Ok(())
    }

    pub(super) async fn protect(&self, real: FileId, write: Option<(u64, &[u8])>) -> VfsResult<()> {
        if let Some(ad) = &self.legacy {
            ad.protect(real, write).await?;
        }
        Ok(())
    }

    /// First mutation converts all values, including those unrelated to
    /// this operation. The caller keeps the very same guard after conversion.
    pub(super) async fn prepare_attrs(&self, owner: FileId, guard: Guard) -> VfsResult<Guard> {
        if let Some(ad) = &self.legacy {
            let (attr, _) = self.cached_attr(owner).await?;
            if attr.file_type == FileType::Regular && attr.nlink > 1 {
                ad.check_links(owner, attr.nlink).await?;
                return Ok(guard);
            }
            ad.protect(owner, None).await?;
            if let Some(side) = ad.side(owner).await? {
                let ad = ad.clone();
                return self
                    .transaction(guard, async move { ad.import(owner, side).await })
                    .await
                    .map(|r| r.0);
            }
        }
        Ok(guard)
    }

    pub(super) async fn has_legacy_attrs(&self, owner: FileId) -> VfsResult<bool> {
        let Some(ad) = &self.legacy else {
            return Ok(false);
        };
        match ad.side(owner).await {
            Ok(side) => Ok(side.is_some_and(|s| s.has_attrs())),
            // Keep owner data accessible. OPENATTR reports the validation
            // error when a caller actually requests the malformed metadata.
            Err(
                VfsError::InvalidArgument
                | VfsError::FileTooBig
                | VfsError::Unsupported
                | VfsError::AlreadyExists,
            ) => Ok(true),
            Err(error) => Err(error),
        }
    }

    pub(super) async fn legacy_value(
        &self,
        owner: FileId,
        name: &str,
    ) -> VfsResult<Option<(Side, std::ops::Range<usize>)>> {
        if let Some(ad) = &self.legacy {
            if let Some(side) = ad.side(owner).await? {
                if let Some(range) = side.range(name) {
                    if self.inner.has_xattrs(owner).await? {
                        side.missing(&*self.inner, owner, &self.inner.listxattr(owner).await?)
                            .await?;
                    }
                    return Ok(Some((side, range)));
                }
            }
        }
        Ok(None)
    }

    pub(super) async fn get_value(&self, owner: FileId, name: &str) -> VfsResult<Vec<u8>> {
        if let Some((side, range)) = self.legacy_value(owner, name).await? {
            return side.read(&*self.inner, range).await;
        }
        self.inner.getxattr(owner, name).await
    }

    pub(super) async fn value_size(&self, owner: FileId, name: &str) -> VfsResult<u64> {
        if let Some((_, range)) = self.legacy_value(owner, name).await? {
            return Ok(range.len() as u64);
        }
        self.inner.xattr_size(owner, name).await
    }

    pub(super) async fn read_value(
        &self,
        owner: FileId,
        name: &str,
        offset: u64,
        count: u32,
    ) -> VfsResult<(Vec<u8>, bool)> {
        if let Some((side, range)) = self.legacy_value(owner, name).await? {
            let start = range.start + offset.min(range.len() as u64) as usize;
            let end = (start + (count as usize).min(MAX_IO)).min(range.end);
            return Ok((side.read(&*self.inner, start..end).await?, end == range.end));
        }
        self.inner.readxattr(owner, name, offset, count).await
    }
}
