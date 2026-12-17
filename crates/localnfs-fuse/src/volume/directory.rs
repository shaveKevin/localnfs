//! VFS cookies count visible entries starting at 3. Native offsets are
//! opaque hints held for at most one page on one open directory per volume.
use super::*;
use crate::abi::{Directory, Page};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Listing {
    id: FileId,
    change_id: u64,
    no_appledouble: bool,
}

pub(super) struct Cursor {
    listing: Listing,
    dir: Directory,
    first_cookie: u64,
    positions: Vec<(libc::off_t, String)>,
}

impl Cursor {
    fn resume(
        &mut self,
        ops: &Ops,
        listing: Listing,
        cookie: u64,
        limit: usize,
    ) -> VfsResult<Option<Page>> {
        if self.listing != listing {
            return Ok(None);
        }
        let Some((off, expected)) = cookie
            .checked_sub(self.first_cookie)
            .and_then(|n| usize::try_from(n).ok())
            .and_then(|i| self.positions.get(i))
        else {
            return Ok(None);
        };
        let page = self.dir.read(ops, *off, 0, limit, listing.no_appledouble)?;
        if !page
            .entries
            .first()
            .is_some_and(|(name, _)| name == expected)
        {
            // Some callbacks report offsets but always start at zero.
            return Err(VfsError::BadCookie);
        }
        Ok(Some(page))
    }
}

impl Volume {
    pub fn dir_attr(
        &mut self,
        id: FileId,
        want_named: bool,
        report_birthtime: bool,
    ) -> VfsResult<DirAttr> {
        // Check identity once on the worker, including for named attributes.
        let (attr, birthtime) = self.metadata(id, report_birthtime)?;
        Ok(DirAttr {
            birthtime,
            attr,
            has_named: want_named && !self.xattr_names(id)?.is_empty(),
            opaque: false,
        })
    }

    pub(super) fn close_directory(&mut self) -> VfsResult<()> {
        if let Some(old) = self.cursor.take() {
            old.dir.close()?;
        }
        Ok(())
    }

    pub(super) fn retire_directory(&mut self, path: &str) {
        if self
            .cursor
            .as_ref()
            .is_some_and(|c| self.path(c.listing.id).is_ok_and(|p| within(p, path)))
        {
            // As for stale file handles, release only. Do not seek again.
            let _ = self.close_directory();
        }
    }

    pub fn readdir(
        &mut self,
        id: FileId,
        cookie: u64,
        limit: usize,
        no_appledouble: bool,
    ) -> VfsResult<(Vec<DirEntry>, bool)> {
        if matches!(cookie, 1 | 2) {
            return Err(VfsError::BadCookie);
        }
        if limit == 0 {
            return Err(VfsError::InvalidArgument);
        }
        let attr = self.getattr(id)?;
        if attr.file_type != FileType::Directory {
            return Err(VfsError::NotADirectory);
        }
        let listing = Listing {
            id,
            change_id: attr.change_id,
            no_appledouble,
        };
        let mut seekable = true;
        if let Some(mut old) = self.cursor.take() {
            match old.resume(&self.ops, listing, cookie, limit) {
                Ok(Some(page)) => return self.finish_page(listing, cookie, old.dir, page, true),
                Ok(None) => (),
                Err(VfsError::BadCookie) => seekable = false,
                Err(e) => return Err(e),
            }
            old.dir.close()?;
        }
        let mut dir = Directory::open(&self.ops, cstr(self.path(id)?)?)?;
        let page = dir.read(
            &self.ops,
            0,
            cookie.saturating_sub(2),
            limit,
            no_appledouble,
        )?;
        self.finish_page(listing, cookie, dir, page, seekable)
    }

    fn finish_page(
        &mut self,
        listing: Listing,
        cookie: u64,
        dir: Directory,
        mut page: Page,
        seekable: bool,
    ) -> VfsResult<(Vec<DirEntry>, bool)> {
        let eof = page.eof();
        let positions = if seekable { page.positions() } else { None };
        if !eof {
            page.entries.pop();
        }
        let parent = self.path(listing.id)?.to_owned();
        let mut entries = Vec::with_capacity(page.entries.len());
        let mut next = cookie.max(2);
        for (name, _) in page.entries {
            next = next.checked_add(1).ok_or(VfsError::BadCookie)?;
            let id = self.intern(child(&parent, &name)?)?;
            entries.push(DirEntry {
                id,
                name,
                cookie: next,
            });
        }
        if let Some(positions) = positions {
            self.cursor = Some(Cursor {
                listing,
                dir,
                first_cookie: entries[0].cookie,
                positions,
            });
        } else {
            dir.close()?;
        }
        Ok((entries, eof))
    }
}
