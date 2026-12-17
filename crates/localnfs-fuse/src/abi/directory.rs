//! One opendir lifetime. A seek offset belongs to the same file info that
//! produced it, even when a callback returns different offsets on each open.
use super::*;
use localnfs_vfs::validate_name;
use std::{collections::HashSet, ffi::CString, slice, str};

pub(crate) struct Directory {
    path: CString,
    info: FileInfo,
    release: Option<Handle>,
}

impl Directory {
    pub fn open(ops: &Ops, path: CString) -> VfsResult<Self> {
        let mut info = FileInfo::default();
        if let Some(f) = ops.common.opendir {
            status(f(path.as_ptr(), &mut info))?;
        }
        Ok(Self {
            path,
            info,
            release: ops.common.releasedir,
        })
    }

    fn release(&mut self) -> VfsResult<()> {
        if let Some(f) = self.release.take() {
            status(f(self.path.as_ptr(), &mut self.info))?;
        }
        Ok(())
    }

    pub fn close(mut self) -> VfsResult<()> {
        self.release()
    }

    pub fn sync(ops: &Ops, path: CString, data_only: bool) -> VfsResult<()> {
        let f = required(ops.common.fsyncdir)?;
        let mut dir = Self::open(ops, path)?;
        status(f(dir.path.as_ptr(), data_only.into(), &mut dir.info))?;
        dir.close()
    }

    pub fn read(
        &mut self,
        ops: &Ops,
        offset: off_t,
        skip: u64,
        limit: usize,
        no_appledouble: bool,
    ) -> VfsResult<Page> {
        let mut page = Page {
            skip,
            no_appledouble,
            limit: limit.min(4096),
            entries: Vec::new(),
            seekable: self.info.nonseekable == 0,
            error: None,
        };
        let buf = ptr::from_mut(&mut page).cast();
        let path = self.path.as_ptr();
        let rc = match ops.api {
            Api::Two(v) => required(v.readdir)?(path, buf, fill2, offset, &mut self.info),
            Api::Three(v) => required(v.readdir)?(path, buf, fill3, offset, &mut self.info, 0),
        };
        if let Some(error) = page.error {
            return Err(error);
        }
        // Only offset rejection is recoverable. In particular, a bad name
        // from the filler above must not be mistaken for a failed seek.
        if offset != 0
            && page.entries.is_empty()
            && [
                -libc::EINVAL,
                -libc::ESPIPE,
                -libc::EOVERFLOW,
                -libc::ENOSYS,
                -libc::EOPNOTSUPP,
                -libc::ENOTSUP,
            ]
            .contains(&rc)
        {
            return Err(VfsError::BadCookie);
        }
        status(rc)?;
        if page.skip != 0 {
            return Err(VfsError::BadCookie);
        }
        page.seekable &= self.info.nonseekable == 0;
        Ok(page)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        // Error paths preserve the primary error and still pair the open.
        let _ = self.release();
    }
}

pub(crate) struct Page {
    no_appledouble: bool,
    skip: u64,
    limit: usize,
    // At most one extra visible name, rejected by the filler. It gives us
    // both accurate EOF and a way to detect a callback ignoring the offset.
    pub entries: Vec<(String, off_t)>,
    seekable: bool,
    error: Option<VfsError>,
}

impl Page {
    pub fn eof(&self) -> bool {
        self.entries.len() <= self.limit
    }

    pub fn positions(&self) -> Option<Vec<(off_t, String)>> {
        if self.eof() || !self.seekable {
            return None;
        }
        let mut seen = HashSet::with_capacity(self.entries.len());
        if !self.entries.iter().all(|(_, off)| seen.insert(*off)) {
            return None;
        }
        // A short NFS reply may stop after *any* entry in this page.
        Some(
            self.entries
                .windows(2)
                .map(|w| (w[0].1, w[1].0.clone()))
                .collect(),
        )
    }
}

extern "C" fn fill3(buf: *mut c_void, name: Path, st: *const stat, off: off_t, _: c_uint) -> c_int {
    fill2(buf, name, st, off)
}

extern "C" fn fill2(buf: *mut c_void, name: Path, _: *const stat, off: off_t) -> c_int {
    if buf.is_null() {
        return 1;
    }
    // SAFETY: a synchronous callback passes our unmodified, borrowed page
    // back and supplies a NUL-terminated name. Neither pointer can escape.
    // The optional stat may be partial or stale. Never dereference it.
    let page = unsafe { &mut *buf.cast::<Page>() };
    if !page.eof() || page.error.is_some() {
        return 1;
    }
    if name.is_null() {
        page.error = Some(VfsError::InvalidArgument);
        return 1;
    }
    // No valid name can take more than three UTF-8 bytes per UTF-16
    // code unit. Bound the scan before creating a slice or decoding UTF-8.
    const MAX_NAME: usize = 255 * 3;
    // SAFETY: the callback supplies a readable NUL-terminated string.
    let len = unsafe { libc::strnlen(name, MAX_NAME + 1) };
    if len > MAX_NAME {
        page.error = Some(VfsError::NameTooLong);
        return 1;
    }
    // SAFETY: strnlen just read these bytes. They are borrowed for fill.
    let bytes = unsafe { slice::from_raw_parts(name.cast::<u8>(), len) };
    let Ok(name) = str::from_utf8(bytes) else {
        page.error = Some(VfsError::InvalidArgument);
        return 1;
    };
    if matches!(name, "." | "..") || page.no_appledouble && name.starts_with("._") {
        return 0;
    }
    if let Err(e) = validate_name(name) {
        page.error = Some(e);
        return 1;
    }
    page.seekable &= off > 0;
    if page.skip > 0 {
        page.skip -= 1;
    } else {
        page.entries.push((name.to_owned(), off));
    }
    (!page.eof()).into()
}
