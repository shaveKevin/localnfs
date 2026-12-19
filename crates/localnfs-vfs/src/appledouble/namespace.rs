use super::*;

impl<F: Vfs> Legacy<F> {
    /// Ordinary ._ files stay ordinary. Never allow direct writes to a
    /// companion (including through a handle obtained before pairing), or
    /// turn a ._ user file into metadata for an existing owner.
    async fn raw(&self, path: &Path, id: FileId, write: Option<(u64, &[u8])>) -> VfsResult<()> {
        let Some(base) = path.base() else {
            return Ok(());
        };
        if base.lookup(&*self.fs).await?.is_none() {
            return Ok(());
        }
        let attr = self.fs.getattr(id).await?;
        if attr.file_type != FileType::Regular {
            return Ok(());
        }
        let mut prefix = bytes(&*self.fs, id, 0..attr.size.min(4) as usize).await?;
        if prefix == codec::MAGIC {
            return Err(VfsError::PermissionDenied);
        }
        if let Some((offset, part)) = write.filter(|(offset, _)| *offset < 4) {
            prefix.resize(4, 0);
            let dst = &mut prefix[offset as usize..];
            let len = part.len().min(dst.len());
            dst[..len].copy_from_slice(&part[..len]);
            if prefix == codec::MAGIC {
                return Err(VfsError::PermissionDenied);
            }
        }
        Ok(())
    }

    pub(crate) async fn protect(&self, id: FileId, write: Option<(u64, &[u8])>) -> VfsResult<()> {
        // A staged ZIP record is complete. Only readback and unlink are needed.
        if self.index.lock().unwrap().staged.contains_key(&id) {
            return Err(VfsError::PermissionDenied);
        }
        if let Some(path) = self.location(id, false).await? {
            self.raw(&path, id, write).await?;
        }
        Ok(())
    }

    /// A named stream belongs to the inode. A companion belongs to just
    /// one spelling. A cached alias with no companion cannot prove that a
    /// different hard link has none. parent_of exposes only a single parent,
    /// so refuse a mutation if this scan cannot account for every link.
    pub(crate) async fn check_links(&self, id: FileId, links: u32) -> VfsResult<()> {
        let dir = self.fs.parent_of(id).await?;
        let mut seen = HashSet::new();
        let mut names = HashSet::new();
        let mut cookie = 0;
        for _ in 0..MAX_PAGES {
            let (entries, eof) = self.fs.readdir(dir, cookie, 4096).await?;
            for entry in entries {
                cookie = entry.cookie;
                if entry.id != id {
                    continue;
                }
                validate_name(&entry.name)?;
                let path = Path::new(dir, &entry.name);
                self.raw(&path, id, None).await?;
                if self.at(id, &path).await?.is_some() {
                    return Err(VfsError::Unsupported);
                }
                names.insert(entry.name);
                if names.len() > MAX_LOCATIONS {
                    return Err(VfsError::Unsupported);
                }
            }
            if eof {
                return if names.len() == links as usize {
                    Ok(())
                } else {
                    Err(VfsError::Unsupported)
                };
            }
            if cookie < 3 || !seen.insert(cookie) {
                return Err(VfsError::BadCookie);
            }
        }
        Err(VfsError::Busy)
    }

    /// Creating a fresh owner must not resurrect attributes left by a
    /// different object. Malformed AppleDouble is quarantined in place.
    pub(crate) async fn creating(&self, path: &Path) -> VfsResult<()> {
        if path.name.starts_with("._") {
            self.mark(path.dir, true);
        } else if self.possible(path.dir).await? {
            if let Ok(side) = path.side() {
                if self.probe(&side).await?.is_some() {
                    return Err(VfsError::AlreadyExists);
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn linking(&self, id: FileId, dest: &Path) -> VfsResult<()> {
        self.creating(dest).await?;
        self.protect(id, None).await?;
        self.raw(dest, id, None).await?;
        if self.side(id).await?.is_some() {
            return Err(VfsError::Unsupported);
        }
        Ok(())
    }

    pub(crate) async fn removing(&self, path: &Path) -> VfsResult<()> {
        let fs = &*self.fs;
        let id = path.lookup(fs).await?.ok_or(VfsError::NotFound)?;
        if let Some((owner, side)) = self.companion_of(path, id).await? {
            // Deleting a verified companion of an existing owner (rm -rf on a
            // tree written by an AppleDouble client) never drops metadata:
            // move it to native streams, which retires the companion.
            self.import(owner, side).await?;
            return Ok(());
        }
        self.raw(path, id, None).await?;
        if let Some(side) = self.at(id, path).await? {
            if fs.getattr(id).await?.file_type == FileType::Directory {
                let (children, eof) = fs.readdir(id, 0, 1).await?;
                if !children.is_empty() || !eof {
                    return Err(VfsError::NotEmpty);
                }
            }
            // An open-unlinked owner must retain its named attributes.
            // An interrupted remove can leave a fully migrated owner.
            self.import(id, side).await?;
        }
        self.forget(id);
        fs.remove(path.dir, &path.name).await
    }

    /// The owner and parsed companion when `path` names the verified
    /// companion `id` of an existing owner, as `at` pairs them.
    async fn companion_of(&self, path: &Path, id: FileId) -> VfsResult<Option<(FileId, Side)>> {
        let Some(base) = path.base() else {
            return Ok(None);
        };
        let Some(owner) = base.lookup(&*self.fs).await? else {
            return Ok(None);
        };
        Ok(self
            .at(owner, &base)
            .await?
            .filter(|side| side.id == id)
            .map(|side| (owner, side)))
    }

    pub(crate) async fn renaming(&self, old: &Path, new: &Path) -> VfsResult<()> {
        let fs = &*self.fs;
        let id = old.lookup(fs).await?.ok_or(VfsError::NotFound)?;
        self.raw(old, id, None).await?;
        self.raw(new, id, None).await?;
        let dst = new.lookup(fs).await?;
        if let Some(dst) = dst {
            self.raw(new, dst, None).await?;
            if id != dst && self.at(dst, new).await?.is_some() {
                return Err(VfsError::AlreadyExists);
            }
        }
        let side = self.at(id, old).await?;
        if dst != Some(id) {
            if side.is_some() && (dst.is_some() || new.name.starts_with("._")) {
                return Err(VfsError::AlreadyExists);
            }
            self.creating(new).await?;
        }
        self.forget(id);
        if let Some(dst) = dst {
            self.forget(dst);
        }
        let Some(side) = side else {
            return fs.rename(old.dir, &old.name, new.dir, &new.name).await;
        };
        side.missing(fs, id, &fs.listxattr(id).await?).await?;
        let target = new.side()?;
        self.forget(side.id);
        self.mark(target.dir, true);
        if dst == Some(id) {
            // Both spellings must resolve to the same two objects. The old
            // spelling still works if the second case-only rename fails.
            target.verify(fs, side.id).await?;
            fs.rename(old.dir, &old.name, new.dir, &new.name).await?;
            return fs
                .rename(side.path.dir, &side.path.name, target.dir, &target.name)
                .await;
        }
        if target.lookup(fs).await?.is_some() {
            return Err(VfsError::AlreadyExists);
        }
        if !fs.capabilities().hardlinks {
            return Err(VfsError::Unsupported);
        }
        // Never remove the old companion before the owner is durably at its
        // new name. A crash can leave two links, which the parser rejects
        // for automatic conversion until inspected. Never replace a target.
        let result = async {
            fs.link(side.id, target.dir, &target.name).await?;
            target.verify(fs, side.id).await?;
            fs.sync_volume().await?;
            fs.rename(old.dir, &old.name, new.dir, &new.name).await?;
            new.verify(fs, id).await?;
            fs.sync_volume().await
        }
        .await;
        if let Err(error) = result {
            // A late backend error may mean publication already happened.
            // Roll back only on a verified, unchanged original namespace.
            if old.lookup(fs).await == Ok(Some(id))
                && new.lookup(fs).await == Ok(None)
                && side.path.lookup(fs).await == Ok(Some(side.id))
                && target.lookup(fs).await == Ok(Some(side.id))
            {
                fs.remove(target.dir, &target.name).await?;
            }
            return Err(error);
        }
        side.path.verify(fs, side.id).await?;
        fs.remove(side.path.dir, &side.path.name).await?;
        fs.sync_volume().await
    }
}
