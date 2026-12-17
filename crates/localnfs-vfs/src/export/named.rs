//! OPENATTR exposes a directory whose children are the owner's xattrs.
//! Callers hold attr_lock across xattr validation and modification.
use super::*;
use unicode_normalization::UnicodeNormalization;

pub(super) fn stale(error: VfsError) -> VfsError {
    match error {
        VfsError::NotFound => VfsError::Stale,
        other => other,
    }
}

/// Only resolve aliases after the backend confirmed a successful lookup.
/// An exact UTF-16 name wins even when several streams are NFC equivalent.
pub(super) fn listed_name(names: &[String], name: &str) -> VfsResult<String> {
    if names.iter().any(|entry| entry == name) {
        return Ok(name.to_owned());
    }
    let mut aliases = names.iter().filter(|entry| entry.nfc().eq(name.nfc()));
    if let (Some(alias), None) = (aliases.next(), aliases.next()) {
        return Ok(alias.clone());
    }
    // A guessed spelling could redirect a write to a different stream.
    Err(VfsError::Io("cannot identify listed xattr".into()))
}

fn metadata(mut attr: FileAttr, id: FileId, size: Option<u64>) -> FileAttr {
    attr.id = id;
    attr.nlink = 1;
    attr.mode &= 0o666;
    attr.size = size.unwrap_or(0);
    attr.allocated = attr.size;
    if size.is_some() {
        attr.file_type = FileType::NamedAttr;
    } else {
        attr.file_type = FileType::AttrDirectory;
        attr.mode |= (attr.mode & 0o444) >> 2;
    }
    attr
}

/// Clients can replay the inherited metadata alongside a resize. Validate
/// the whole request before writing bytes, and never chmod or retime the owner.
fn check_inherited(attr: &FileAttr, changes: SetAttr) -> VfsResult<()> {
    if changes.mode.is_some_and(|mode| mode != attr.mode) {
        return Err(VfsError::Unsupported);
    }
    for (request, actual) in [(changes.atime, attr.atime), (changes.mtime, attr.mtime)] {
        match request {
            None => (),
            Some(SetTime::Exact(t)) if t.nsecs >= 1_000_000_000 => {
                return Err(VfsError::InvalidArgument);
            }
            Some(SetTime::Exact(t)) if t == actual => (),
            _ => return Err(VfsError::Unsupported),
        }
    }
    Ok(())
}

impl<F: Vfs> ExportFs<F> {
    pub(super) async fn attr_names(&self, owner: FileId) -> VfsResult<Vec<String>> {
        let mut names = self.inner.listxattr(owner).await?;
        if let Some(ad) = &self.legacy {
            if let Some(side) = ad.side(owner).await? {
                let missing = side.missing(&*self.inner, owner, &names).await?;
                names.extend(missing.into_iter().cloned());
                names.sort_unstable();
            }
        }
        self.handles.lock().unwrap().reconcile(owner, &names);
        Ok(names)
    }

    async fn existing_attr(&self, owner: FileId, name: &str) -> VfsResult<Object> {
        let names = self.attr_names(owner).await?;
        if !names.iter().any(|entry| entry == name) {
            // The backend may preserve both spellings, or resolve an alias.
            self.value_size(owner, name).await?;
        }
        Ok(Object::Attr(owner, listed_name(&names, name)?))
    }

    pub(super) async fn attr_dir(&self, owner: FileId, create: bool) -> VfsResult<FileId> {
        if !self.inner.capabilities().xattrs {
            return Err(VfsError::Unsupported);
        }
        let directory = Object::Dir(owner);
        let names = self.attr_names(owner).await?;
        // Empty xattr directories have no persistent representation.
        if !create && names.is_empty() && !self.handles.lock().unwrap().contains(&directory) {
            return Err(VfsError::NotFound);
        }
        self.handle(directory)
    }

    pub(super) async fn attr_metadata(
        &self,
        id: FileId,
        owner: FileId,
        name: Option<&str>,
    ) -> VfsResult<FileAttr> {
        let attr = self.inner.getattr(owner).await.map_err(stale)?;
        let size = match name {
            Some(name) => Some(self.attr_value(owner, name).await?),
            None => None,
        };
        Ok(metadata(attr, id, size))
    }

    // Validate the handle using just the value length, including on fsync.
    pub(super) async fn attr_value(&self, owner: FileId, name: &str) -> VfsResult<u64> {
        self.attr_result(owner, name, self.value_size(owner, name).await)
    }

    pub(super) fn attr_result<T>(
        &self,
        owner: FileId,
        name: &str,
        result: VfsResult<T>,
    ) -> VfsResult<T> {
        match result {
            Err(VfsError::NotFound | VfsError::Stale) => {
                self.handles
                    .lock()
                    .unwrap()
                    .forget(&Object::Attr(owner, name.to_owned()));
                Err(VfsError::Stale)
            }
            result => result,
        }
    }

    pub(super) async fn lookup_attr(
        &self,
        owner: FileId,
        name: &str,
        create: Option<legacy::Guard>,
    ) -> VfsResult<FileId> {
        self.inner.getattr(owner).await.map_err(stale)?;
        let object = Object::Attr(owner, name.to_owned());
        match self.existing_attr(owner, name).await {
            Ok(_) if create.is_some() => Err(VfsError::AlreadyExists),
            Ok(listed) => self.handle(listed),
            Err(VfsError::NotFound) => {
                self.handles.lock().unwrap().forget(&object);
                let Some(guard) = create else {
                    return Err(VfsError::NotFound);
                };
                let _guard = self.prepare_attrs(owner, guard).await?;
                let id = self.handle(object.clone())?;
                if let Err(error) = self.inner.setxattr(owner, name, &[]).await {
                    self.handles.lock().unwrap().forget(&object);
                    return Err(error);
                }
                // The create is committed. A failed spelling probe must not
                // report a failed create or cause an overwrite on retry.
                let Ok(names) = self.inner.listxattr(owner).await else {
                    return Ok(id);
                };
                if let Ok(listed) = listed_name(&names, name) {
                    let listed = Object::Attr(owner, listed);
                    if object != listed {
                        self.handles.lock().unwrap().rename(&object, listed);
                    }
                }
                Ok(id)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) async fn remove_attr(
        &self,
        owner: FileId,
        name: &str,
        guard: legacy::Guard,
    ) -> VfsResult<()> {
        let listed = self.existing_attr(owner, name).await?;
        let _guard = self.prepare_attrs(owner, guard).await?;
        // Retire before dispatch: cancellation or a late I/O error does not
        // tell us whether the backend already removed the stream.
        self.handles.lock().unwrap().forget(&listed);
        self.inner.removexattr(owner, name).await
    }

    pub(super) async fn read_attr_dir(
        &self,
        owner: FileId,
        cookie: u64,
        limit: usize,
    ) -> VfsResult<(Vec<DirEntry>, bool)> {
        let mut names = self.attr_names(owner).await.map_err(stale)?;
        names.retain(|name| validate_name(name).is_ok());
        names.sort_unstable();
        names.dedup();
        let start = cookie.saturating_sub(2);
        if start > names.len() as u64 {
            return Err(VfsError::BadCookie);
        }
        let start = start as usize;
        let eof = names.len() - start <= limit;
        let entries = names
            .into_iter()
            .enumerate()
            .skip(start)
            .take(limit)
            .map(|(i, name)| {
                Ok(DirEntry {
                    id: self.handle(Object::Attr(owner, name.clone()))?,
                    name,
                    cookie: i as u64 + 3,
                })
            })
            .collect::<VfsResult<_>>()?;
        Ok((entries, eof))
    }

    pub(super) async fn write_attr(
        &self,
        owner: FileId,
        name: &str,
        offset: u64,
        data: &[u8],
        guard: legacy::Guard,
    ) -> VfsResult<u32> {
        if data.len() as u64 > MAX_XATTR_SIZE.saturating_sub(offset) {
            // Keep stale-handle errors ahead of range errors even for a
            // backend with a less restrictive native stream size limit.
            self.attr_value(owner, name).await?;
            return Err(VfsError::FileTooBig);
        }
        if data.is_empty() {
            self.attr_value(owner, name).await?;
            return Ok(0);
        }
        let _guard = self.prepare_attrs(owner, guard).await?;
        let result = self.inner.writexattr(owner, name, offset, data).await;
        self.attr_result(owner, name, result)?;
        Ok(data.len() as u32)
    }

    pub(super) async fn setattr_named(
        &self,
        id: FileId,
        owner: FileId,
        name: Option<&str>,
        changes: SetAttr,
        guard: legacy::Guard,
    ) -> VfsResult<FileAttr> {
        let Some(name) = name else {
            if changes.size.is_some() {
                return Err(VfsError::IsADirectory);
            }
            let attr = self.attr_metadata(id, owner, None).await?;
            check_inherited(&attr, changes)?;
            return Ok(attr);
        };
        if changes.size.is_some_and(|size| size > MAX_XATTR_SIZE) {
            return Err(VfsError::FileTooBig);
        }
        let attr = self.attr_metadata(id, owner, Some(name)).await?;
        check_inherited(&attr, changes)?;
        let Some(size) = changes.size.filter(|&size| size != attr.size) else {
            return Ok(attr);
        };
        let _guard = self.prepare_attrs(owner, guard).await?;
        let result = self.inner.truncatexattr(owner, name, size).await;
        self.attr_result(owner, name, result)?;
        let updated = self.inner.getattr(owner).await.map_err(stale)?;
        Ok(metadata(updated, id, Some(size)))
    }
}
