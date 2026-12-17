//! Whole-value xattrs. The NFS export handles offsets, partial writes and
//! resource forks. A callback sees position zero and a complete value.
use super::*;
use libc::c_char;
use std::ptr;

fn query_size(limit: usize, read: impl Fn(*mut c_char, usize) -> i32) -> VfsResult<usize> {
    let size = count(read(ptr::null_mut(), 0), i32::MAX as usize)?;
    if size > limit {
        return Err(VfsError::FileTooBig);
    }
    Ok(size)
}

fn fetch(limit: usize, read: impl Fn(*mut c_char, usize) -> i32) -> VfsResult<Vec<u8>> {
    let size = query_size(limit, &read)?;
    let mut value = vec![0; size];
    if size > 0 && count(read(value.as_mut_ptr().cast(), size), size)? != size {
        return Err(VfsError::Io("unstable xattr length".into()));
    }
    Ok(value)
}

fn names(bytes: &[u8]) -> VfsResult<Vec<String>> {
    let malformed = || VfsError::Io("malformed C xattr list".into());
    if bytes.is_empty() {
        return Ok(vec![]);
    }
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for part in bytes
        .strip_suffix(&[0])
        .ok_or_else(malformed)?
        .split(|&c| c == 0)
    {
        let name = std::str::from_utf8(part).map_err(|_| malformed())?;
        if names.len() >= 8192 || validate_name(name).is_err() || !seen.insert(name) {
            return Err(malformed());
        }
        names.push(name.to_owned());
    }
    Ok(names)
}

impl Volume {
    pub(crate) fn listxattr(&mut self, id: FileId) -> VfsResult<Vec<String>> {
        self.getattr(id)?;
        self.xattr_names(id)
    }

    pub(super) fn xattr_names(&self, id: FileId) -> VfsResult<Vec<String>> {
        let f = required(self.ops.common.listxattr)?;
        let path = cstr(self.path(id)?)?;
        names(&fetch(MAX_IO, |buf, size| f(path.as_ptr(), buf, size))?)
    }

    fn xattr_reader(
        &mut self,
        id: FileId,
        name: &str,
    ) -> VfsResult<impl Fn(*mut c_char, usize) -> i32> {
        self.getattr(id)?;
        let f = required(self.ops.common.getxattr)?;
        let path = cstr(self.path(id)?)?;
        let name = cstr(name)?;
        Ok(move |buf, size| {
            #[cfg(target_os = "macos")]
            return f(path.as_ptr(), name.as_ptr(), buf, size, 0);
            #[cfg(not(target_os = "macos"))]
            return f(path.as_ptr(), name.as_ptr(), buf, size);
        })
    }

    pub(crate) fn getxattr(&mut self, id: FileId, name: &str) -> VfsResult<Vec<u8>> {
        fetch(MAX_XATTR, self.xattr_reader(id, name)?)
    }

    pub(crate) fn xattr_size(&mut self, id: FileId, name: &str) -> VfsResult<u64> {
        query_size(MAX_XATTR, self.xattr_reader(id, name)?).map(|n| n as u64)
    }

    pub(crate) fn modify_xattr(
        &mut self,
        id: FileId,
        name: &str,
        value: Option<&[u8]>,
    ) -> VfsResult<()> {
        let kind = self.getattr(id)?.file_type;
        let ops = &self.ops.common;
        match kind {
            FileType::Regular if ops.fsync.is_some() => (),
            FileType::Directory if ops.fsyncdir.is_some() => (),
            _ => return Err(VfsError::Unsupported),
        }
        let path = cstr(self.path(id)?)?;
        let name = cstr(name)?;
        let (p, n) = (path.as_ptr(), name.as_ptr());
        if let Some(value) = value {
            let f = required(ops.setxattr)?;
            // A zero-length Vec may have a dangling address. Give C a
            // readable pointer even when the byte count is zero.
            let buf = if value.is_empty() {
                c"".as_ptr()
            } else {
                value.as_ptr().cast()
            };
            #[cfg(target_os = "macos")]
            status(f(p, n, buf, value.len(), 0, 0))?;
            #[cfg(not(target_os = "macos"))]
            status(f(p, n, buf, value.len(), 0))?;
        } else {
            status(required(ops.removexattr)?(p, n))?;
        }
        self.metadata_changed(id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_unstable_lengths_and_invalid_name_lists() {
        assert_eq!(fetch(3, |_, _| 4), Err(VfsError::FileTooBig));
        for n in [1, 3] {
            assert!(fetch(8, |_, capacity| if capacity == 0 { 2 } else { n }).is_err());
        }
        for list in [
            b"unterminated".as_slice(),
            b"\xff\0",
            b"dup\0dup\0",
            b"a\0\0",
            b"../file\0",
        ] {
            assert!(names(list).is_err());
        }
    }
}
