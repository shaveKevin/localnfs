//! Copy, verify and sync the destination before retiring *any* source.
//! Interrupted cleanup leaves equal duplicates that can be retried.
use super::*;
use std::hash::{BuildHasher, RandomState};

impl<F: Vfs> Legacy<F> {
    pub(crate) async fn import(&self, owner: FileId, side: Side) -> VfsResult<usize> {
        let fs = &*self.fs;
        if fs.has_named_streams(side.id).await? {
            return Err(VfsError::Unsupported);
        }
        let names = fs.listxattr(owner).await?;
        let missing = side.missing(fs, owner, &names).await?;
        let mut added = Vec::new();
        let copy = async {
            for &name in &missing {
                let range = &side.attrs[name];
                // Backends may accept aliases even when not in the listing.
                match fs.xattr_size(owner, name).await {
                    Err(VfsError::NotFound) => (),
                    Ok(_) => return Err(VfsError::AlreadyExists),
                    Err(e) => return Err(e),
                }
                let value = side.read(fs, range.clone()).await?;
                added.push(name);
                fs.setxattr(owner, name, &value).await?;
                if fs.getxattr(owner, name).await? != value {
                    return Err(VfsError::Io(
                        "AppleDouble import verification failed".into(),
                    ));
                }
            }
            let actual = fs.listxattr(owner).await?;
            if names.len() + missing.len() != actual.len()
                || !added.iter().all(|n| actual.contains(n))
            {
                return Err(VfsError::Unsupported);
            }
            fs.fsync(owner, false).await
        }
        .await;
        if let Err(error) = copy {
            // The original has not been removed. Retire only streams whose
            // absence we verified before the corresponding set, in reverse.
            side.path.verify(fs, side.id).await?;
            for name in added.into_iter().rev() {
                match fs.removexattr(owner, name).await {
                    Ok(()) | Err(VfsError::NotFound) => (),
                    Err(recovery) => {
                        return Err(VfsError::Io(format!(
                            "AppleDouble import failed ({error}), rollback failed ({recovery})"
                        )))
                    }
                }
            }
            return Err(error);
        }
        side.path.verify(fs, side.id).await?;
        side.path
            .base()
            .ok_or(VfsError::Stale)?
            .verify(fs, owner)
            .await?;
        self.forget(side.id);
        fs.remove(side.path.dir, &side.path.name).await?;
        fs.sync_volume().await?;
        Ok(side.attrs.len())
    }

    async fn stage(&self, side: &Path, bytes_out: &[u8]) -> VfsResult<FileId> {
        let fs = &*self.fs;
        let nonce = RandomState::new().hash_one((side.dir, &side.name));
        let temp = format!(".localnfs-appledouble-{nonce:016x}");
        let id = fs.create_file(side.dir, &temp, 0o600).await?;
        let result = async {
            let mut offset = 0;
            let mut transfers = 0;
            while offset < bytes_out.len() {
                transfers += 1;
                if transfers > MAX_TRANSFERS {
                    return Err(VfsError::Busy);
                }
                let part = &bytes_out[offset..bytes_out.len().min(offset + MAX_IO)];
                let written = fs.write(id, offset as u64, part).await? as usize;
                if written == 0 || written > part.len() {
                    return Err(VfsError::Io("invalid AppleDouble write length".into()));
                }
                offset += written;
            }
            fs.fsync(id, false).await?;
            for (i, part) in bytes_out.chunks(MAX_IO).enumerate() {
                let start = i * MAX_IO;
                if bytes(fs, id, start..start + part.len()).await? != part {
                    return Err(VfsError::Io(
                        "AppleDouble export verification failed".into(),
                    ));
                }
            }
            if fs.getattr(id).await?.size != bytes_out.len() as u64 {
                return Err(VfsError::Io("AppleDouble export size mismatch".into()));
            }
            if side.lookup(fs).await?.is_some() {
                return Err(VfsError::AlreadyExists);
            }
            // The export lock excludes all other namespace writers. The
            // backend's single rename protects publication of the staged file.
            self.mark(side.dir, true);
            fs.rename(side.dir, &temp, side.dir, &side.name).await?;
            side.verify(fs, id).await?;
            fs.sync_volume().await
        }
        .await;
        if let Err(error) = result {
            if fs.lookup(side.dir, &temp).await == Ok(id) {
                fs.remove(side.dir, &temp).await?;
            }
            return Err(error);
        }
        self.observe(id, side.dir, &side.name, true);
        Ok(id)
    }

    pub(crate) async fn export(&self, owner: FileId, name: &Path) -> VfsResult<usize> {
        let fs = &*self.fs;
        self.check_owner(owner).await?;
        let names = fs.listxattr(owner).await?;
        if names.is_empty() {
            return Ok(0);
        }
        if names.len() > codec::MAX_KEYS + 2 {
            return Err(VfsError::FileTooBig);
        }
        let real = self.location(owner, true).await?.ok_or(VfsError::Stale)?;
        name.verify(fs, owner).await?;
        real.verify(fs, owner).await?;
        let path = real.side()?;
        let side = if path.lookup(fs).await?.is_some() {
            // Retry after an interrupted removal of native streams. Do not
            // rewrite an existing file or discard any native-only value.
            let side = self.probe(&path).await?.ok_or(VfsError::AlreadyExists)?;
            side.path
                .base()
                .ok_or(VfsError::Stale)?
                .verify(fs, owner)
                .await?;
            side
        } else {
            let mut values = BTreeMap::new();
            let mut used = 0;
            for key in &names {
                let limit = if key == codec::RESOURCE {
                    MAX_XATTR_SIZE
                } else {
                    (codec::MAX_HEADER - used) as u64
                };
                if fs.xattr_size(owner, key).await? > limit {
                    return Err(VfsError::FileTooBig);
                }
                let value = fs.getxattr(owner, key).await?;
                if key == codec::RESOURCE {
                    if value == codec::blank_fork() {
                        return Err(VfsError::Unsupported);
                    }
                } else {
                    used += value.len();
                    if used > codec::MAX_HEADER {
                        return Err(VfsError::FileTooBig);
                    }
                }
                if values.insert(key.clone(), value).is_some() {
                    return Err(VfsError::AlreadyExists);
                }
            }
            let packed = codec::pack(values)?;
            let id = self.stage(&path, &packed).await?;
            let side = self.probe(&path).await?.ok_or(VfsError::Stale)?;
            if side.id != id {
                return Err(VfsError::Stale);
            }
            side
        };
        if fs.has_named_streams(side.id).await? {
            return Err(VfsError::Unsupported);
        }
        if !names.iter().all(|key| side.attrs.contains_key(key)) {
            return Err(VfsError::AlreadyExists);
        }
        side.missing(fs, owner, &names).await?;
        fs.fsync(side.id, false).await?;
        fs.sync_volume().await?;
        for key in &names {
            fs.removexattr(owner, key).await?;
        }
        fs.fsync(owner, false).await?;
        Ok(names.len())
    }
}
