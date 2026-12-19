//! Darwin ditto stages an AppleDouble record with a same-directory rename
//! under __MACOSX, reads it back by name, then unlinks it. Keep the normal
//! hidden namespace closed, including to old staging files after a remount.
use super::*;

const MAX_STAGED: usize = 1024;
const MAX_DEPTH: usize = 128;

impl Path {
    pub(crate) fn archive_name(name: &str) -> bool {
        name.strip_prefix("._")
            .and_then(|s| s.strip_suffix("__"))
            .is_some_and(|s| validate_name(s).is_ok())
    }
}

impl<F: Vfs> Legacy<F> {
    // Resolve real ancestors, not a caller-supplied path or a symlink.
    async fn archive_dir(&self, mut dir: FileId) -> VfsResult<bool> {
        for _ in 0..MAX_DEPTH {
            let Some(path) = self.location(dir, true).await? else {
                return Ok(false);
            };
            path.verify(&*self.fs, dir).await?;
            if &*path.name == "__MACOSX" {
                return Ok(true);
            }
            dir = path.dir;
        }
        Ok(false)
    }

    // Called inside the same exclusive, cancellation-safe transaction as
    // ordinary renames. Never let a hidden target be silently replaced.
    pub(crate) async fn stage_archive(&self, old: &Path, new: Path) -> VfsResult<()> {
        let fs = &*self.fs;
        let base = new.base().ok_or(VfsError::InvalidArgument)?;
        if old.dir != new.dir
            || old.name.strip_prefix(".BC.T_").is_none_or(str::is_empty)
            || self.index.lock().unwrap().staged.len() >= MAX_STAGED
            || !self.archive_dir(old.dir).await?
            || new.lookup(fs).await?.is_some()
            || base.lookup(fs).await?.is_some()
        {
            return Err(VfsError::PermissionDenied);
        }
        let id = old.lookup(fs).await?.ok_or(VfsError::NotFound)?;
        let attr = fs.getattr(id).await?;
        if attr.file_type != FileType::Regular || attr.nlink != 1 || attr.size < 50 {
            return Err(VfsError::PermissionDenied);
        }
        let prefix = bytes(fs, id, 0..50).await?;
        let (header, fork) = codec::split(&prefix, attr.size)?;
        codec::parse(&bytes(fs, id, 0..header).await?, fork)?;
        self.renaming(old, &new).await?;
        self.index.lock().unwrap().staged.insert(id, new);
        Ok(())
    }

    pub(crate) async fn staged_archive(&self, path: &Path) -> VfsResult<FileId> {
        if self.index.lock().unwrap().staged.is_empty() {
            return Err(VfsError::NotFound);
        }
        let id = path.lookup(&*self.fs).await?.ok_or(VfsError::NotFound)?;
        if self.index.lock().unwrap().staged.get(&id) != Some(path) {
            return Err(VfsError::NotFound);
        }
        Ok(id)
    }

    pub(crate) async fn unstage_archive(&self, path: &Path) -> VfsResult<()> {
        let id = self.staged_archive(path).await?;
        self.removing(path).await?;
        self.index.lock().unwrap().staged.remove(&id);
        Ok(())
    }
}
