use super::{
    attrs::{available, bitmap, get_mask, Attributes, NAMED_ATTR, RDATTR_ERROR},
    open::rollback,
    protocol::*,
    Handles, Nfs4State,
};
use crate::xdr::{pad4, XdrReader, XdrWriter};
use localnfs_vfs::{FileAttr, FileId, FileType, Vfs, VfsError, MAX_DIR_BATCH, MAX_IO};
use std::{collections::HashSet, hash::BuildHasher};

impl<F: Vfs> Nfs4State<F> {
    pub(super) async fn directory(&self, file: FileId, mode: u32) -> Result<FileAttr> {
        let attr = self.attr(file).await?;
        if attr.file_type == FileType::Symlink {
            return Err(Error(NFS4ERR_SYMLINK));
        }
        if !is_dir(attr.file_type) {
            return Err(Error(NFS4ERR_NOTDIR));
        }
        permission(&attr, mode)?;
        Ok(attr)
    }

    pub(super) async fn create(
        &self,
        dir: FileId,
        r: &mut XdrReader<'_>,
        w: &mut XdrWriter,
    ) -> Result<FileId> {
        let target = match r.read_u32()? {
            2 => None,
            5 => {
                if !self.fs.capabilities().symlinks {
                    return Err(Error(NFS4ERR_BADTYPE));
                }
                let target =
                    std::str::from_utf8(r.read_opaque()?).map_err(|_| Error(NFS4ERR_INVAL))?;
                if target.is_empty() || target.contains('\0') {
                    return Err(Error(NFS4ERR_INVAL));
                }
                if target.len() > MAX_IO {
                    return Err(Error(NFS4ERR_NAMETOOLONG));
                }
                Some(target)
            }
            _ => return Err(Error(NFS4ERR_BADTYPE)),
        };
        let name = component(r.read_opaque()?)?;
        let attrs = Attributes::decode(r)?;
        if attrs.changes.size.is_some() {
            return Err(Error(NFS4ERR_INVAL));
        }
        self.writable()?;
        let parent = self.directory(dir, 0o300).await?;
        if parent.file_type == FileType::AttrDirectory {
            return Err(Error(NFS4ERR_BADTYPE));
        }
        attrs.check_owner(&parent)?;
        attrs.preflight(self.fs.as_ref())?;
        let file = match target {
            Some(link) => self.fs.symlink(dir, name, link).await?,
            None => {
                self.fs
                    .create_dir(dir, name, attrs.changes.mode.unwrap_or(0o755))
                    .await?
            }
        };
        let result = async {
            let mask = attrs
                .apply(self.fs.as_ref(), &self.attr(file).await?, true)
                .await?;
            self.fs.sync_volume().await?;
            let after = self.attr(dir).await?;
            change_info(w, parent.change_id, after.change_id);
            bitmap(w, mask);
            Ok(file)
        }
        .await;
        if result.is_err() {
            rollback(self.fs.as_ref(), dir, name, file).await;
        }
        result
    }

    pub(super) async fn mutate_directory(
        &self,
        fh: &mut Handles,
        op: u32,
        r: &mut XdrReader<'_>,
        w: &mut XdrWriter,
    ) -> Result<()> {
        let name = component(r.read_opaque()?)?;
        let dest = fh.file()?;
        let dir = self.directory(dest, 0o300).await?;
        self.writable()?;
        let mut renamed_from = None;
        match op {
            OP_REMOVE => {
                if dir.file_type == FileType::Directory && permission(&dir, 0o400).is_ok() {
                    let verifier = self.handles.key.hash_one((dest, dir.change_id));
                    self.before_remove((dest, verifier)).await?;
                }
                let scope = self.fs.remove_scoped(dest, name).await?;
                let revision = self.fs.namespace_revision();
                self.continuations
                    .lock()
                    .unwrap()
                    .removed(dest, scope, revision);
            }
            OP_LINK => {
                if !self.fs.capabilities().hardlinks {
                    return Err(Error(NFS4ERR_NOTSUPP));
                }
                let file = self.attr(fh.saved()?).await?;
                if is_dir(file.file_type) {
                    return Err(Error(NFS4ERR_ISDIR));
                }
                if dir.file_type == FileType::AttrDirectory
                    && file.file_type == FileType::NamedAttr
                    && self.fs.parent_of(file.id).await? == dest
                {
                    return Err(Error(NFS4ERR_NOTSUPP));
                }
                if dir.file_type == FileType::AttrDirectory || file.file_type == FileType::NamedAttr
                {
                    return Err(Error(NFS4ERR_XDEV));
                }
                self.fs.link(file.id, dest, name).await?;
            }
            OP_RENAME => {
                let new_name = component(r.read_opaque()?)?;
                let source = if fh.saved()? == dest {
                    dir.clone()
                } else {
                    self.directory(fh.saved()?, 0o300).await?
                };
                if source.file_type != dir.file_type
                    || (dir.file_type == FileType::AttrDirectory && source.id != dest)
                {
                    return Err(Error(NFS4ERR_XDEV));
                }
                self.fs
                    .rename(source.id, name, dest, new_name)
                    .await
                    .map_err(|e| match e {
                        // Both parent handles have already been validated. An
                        // incompatible or nonempty replacement is EXIST (§16.27).
                        VfsError::IsADirectory | VfsError::NotADirectory | VfsError::NotEmpty => {
                            Error(NFS4ERR_EXIST)
                        }
                        _ => Error::from(e),
                    })?;
                renamed_from = Some(source);
            }
            _ => return Err(Error(NFS4ERR_OP_ILLEGAL)),
        }
        // All three operations have committed a namespace change. Protect
        // retries and fence it before either fallible change_info lookup.
        fh.mutated = true;
        self.fs.sync_volume().await?;
        let after = self.attr(dest).await?.change_id;
        if let Some(source) = renamed_from {
            let source_after = if source.id == dest {
                after
            } else {
                self.attr(source.id).await?.change_id
            };
            change_info(w, source.change_id, source_after);
        }
        change_info(w, dir.change_id, after);
        Ok(())
    }

    pub(super) async fn readdir(
        &self,
        file: FileId,
        r: &mut XdrReader<'_>,
        w: &mut XdrWriter,
        budget: usize,
    ) -> Result<()> {
        let cookie = r.read_u64()?;
        let verifier = r.read_u64()?;
        let dircount = r.read_u32()? as usize;
        let maxcount = (r.read_u32()? as usize).min(MAX_IO).min(budget);
        let mask = get_mask(r, false)?;
        let dir = self.directory(file, 0o400).await?;
        if matches!(cookie, 1 | 2) {
            return Err(Error(NFS4ERR_BAD_COOKIE));
        }
        let expected = self.handles.key.hash_one((file, dir.change_id));
        // READDIR4resok includes cookieverf, the terminating null pointer
        // and eof. Per-entry lengths include the "next" list discriminant.
        if maxcount < 16 {
            return Err(Error(NFS4ERR_TOOSMALL));
        }
        let limit = ((maxcount - 16) / 28).clamp(1, 4096);
        let continuing = cookie != 0 && verifier != expected;
        let (entries, mut eof) = if continuing {
            self.resume_after_remove((file, verifier), cookie, limit)
                .await?
        } else {
            self.fs.readdir(file, cookie, limit).await?
        };
        if entries.len() > limit || entries.is_empty() && !eof {
            return Err(Error(NFS4ERR_SERVERFAULT));
        }
        let complete = eof;
        let stat = self.stat_for(mask).await;
        let mut seen = HashSet::new();
        let mut batching = mask != 0 && stat.is_ok();
        let mut batch = Vec::new().into_iter();
        let mut names = 0;
        let start = w.as_slice().len();
        w.write_u64(if continuing { verifier } else { expected });
        for (index, entry) in entries.iter().enumerate() {
            if entry.cookie < 3
                || entry.cookie == cookie
                || !seen.insert(entry.cookie)
                || component(entry.name.as_bytes()).is_err()
            {
                return Err(Error(NFS4ERR_SERVERFAULT));
            }
            let name_bytes = 12 + pad4(entry.name.len());
            if dircount != 0 && names != 0 && names + name_bytes > dircount {
                eof = false;
                break;
            }
            let before = w.as_slice().len();
            if batching && batch.len() == 0 {
                // Batch only the entries likely to fit on this page. Exact
                // XDR byte accounting below remains authoritative.
                let avg = (before - start - 8).checked_div(index).unwrap_or(28);
                let mut n = ((maxcount - (before - start) - 8) / avg).clamp(1, MAX_DIR_BATCH);
                if dircount != 0 {
                    n = n.min((dircount.saturating_sub(names) / 16).max(1));
                }
                let ids: Vec<_> = entries[index..].iter().take(n).map(|e| e.id).collect();
                match self.fs.readdir_attrs(&ids, mask & NAMED_ATTR != 0).await? {
                    Some(rows) if rows.len() == ids.len() => batch = rows.into_iter(),
                    Some(_) => return Err(Error(NFS4ERR_SERVERFAULT)),
                    None => batching = false,
                }
            }
            w.write_bool(true);
            w.write_u64(entry.cookie);
            w.write_string(&entry.name);
            let vals = async {
                if mask == 0 {
                    return Ok((0, XdrWriter::new()));
                }
                let (attr, named, birth) = match batch.next() {
                    Some(Ok(row)) if row.attr.id != entry.id => {
                        return Err(Error(NFS4ERR_SERVERFAULT))
                    }
                    Some(Ok(row)) if row.opaque && mask & RDATTR_ERROR != 0 => {
                        return Err(Error(NFS4ERR_NOTSUPP))
                    }
                    Some(Ok(row)) => (row.attr, Some(row.has_named), row.birthtime),
                    Some(Err(VfsError::NotFound)) => return Err(Error(NFS4ERR_STALE)),
                    Some(Err(e)) => return Err(e.into()),
                    None => {
                        let (attr, birth) = self.metadata(entry.id).await?;
                        (attr, None, birth)
                    }
                };
                let mask = available(mask, birth);
                Ok((mask, self.values(&attr, mask, &stat?, named, birth).await?))
            }
            .await;
            match vals {
                Ok((mask, vals)) => {
                    bitmap(w, mask);
                    w.write_opaque(vals.as_slice());
                }
                Err(e) if mask & RDATTR_ERROR != 0 => {
                    bitmap(w, RDATTR_ERROR);
                    w.write_opaque(&e.0.to_be_bytes());
                }
                Err(e) => return Err(e),
            }
            if w.as_slice().len() - start + 8 > maxcount {
                w.truncate(before);
                if names == 0 {
                    return Err(Error(NFS4ERR_TOOSMALL));
                }
                eof = false;
                break;
            }
            names += name_bytes;
        }
        w.write_bool(false);
        w.write_bool(eof);
        if cookie == 0 && dir.file_type == FileType::Directory && !self.fs.capabilities().read_only
        {
            self.remember_scan((file, expected), entries, complete)
                .await?;
        }
        Ok(())
    }
}
