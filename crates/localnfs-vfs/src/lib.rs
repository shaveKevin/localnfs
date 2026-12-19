use async_trait::async_trait;
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

pub type FileId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    Regular,
    Directory,
    Symlink,
    AttrDirectory,
    NamedAttr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timestamp {
    pub secs: i64,
    pub nsecs: u32,
}

impl Timestamp {
    pub fn now() -> Self {
        let d = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            secs: d.as_secs() as i64,
            nsecs: d.subsec_nanos(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileAttr {
    pub id: FileId,
    pub file_type: FileType,
    pub size: u64,
    pub allocated: u64,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub change_id: u64,
    pub atime: Timestamp,
    pub mtime: Timestamp,
    pub ctime: Timestamp,
}

#[derive(Debug, Clone)]
pub struct DirEntry {
    pub id: FileId,
    pub name: String,
    pub cookie: u64,
}

/// A listing snapshot, never a grant of access to the underlying object.
/// Opaque entries expose only inert metadata for enumeration.
#[derive(Debug)]
pub struct DirAttr {
    pub attr: FileAttr,
    pub birthtime: Option<Timestamp>,
    pub has_named: bool,
    pub opaque: bool,
}

/// Limit speculative work when a READDIR reply runs out of space.
pub const MAX_DIR_BATCH: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VfsError {
    #[error("entry not found")]
    NotFound,
    #[error("entry already exists")]
    AlreadyExists,
    #[error("not a directory")]
    NotADirectory,
    #[error("is a directory")]
    IsADirectory,
    #[error("directory not empty")]
    NotEmpty,
    #[error("invalid argument")]
    InvalidArgument,
    #[error("permission denied")]
    PermissionDenied,
    #[error("i/o error: {0}")]
    Io(String),
    #[error("filesystem is read only")]
    ReadOnly,
    #[error("insufficient disk space")]
    NoSpace,
    #[error("file too large")]
    FileTooBig,
    #[error("name too long")]
    NameTooLong,
    #[error("stale file handle")]
    Stale,
    #[error("operation unsupported")]
    Unsupported,
    #[error("resource busy")]
    Busy,
    #[error("invalid directory cookie")]
    BadCookie,
}

pub type VfsResult<T> = Result<T, VfsError>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StatFs {
    pub total: u64,
    pub free: u64,
    pub available: u64,
    pub files: u64,
    pub files_free: u64,
    pub files_available: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetTime {
    Now,
    Exact(Timestamp),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SetAttr {
    pub size: Option<u64>,
    pub mode: Option<u32>,
    pub atime: Option<SetTime>,
    pub mtime: Option<SetTime>,
}

#[derive(Debug, Clone, Copy)]
pub struct Capabilities {
    pub read_only: bool,
    pub case_insensitive: bool,
    pub symlinks: bool,
    pub hardlinks: bool,
    pub xattrs: bool,
    pub max_file_size: u64,
    pub fsid: u64,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            read_only: false,
            case_insensitive: false,
            symlinks: false,
            hardlinks: false,
            xattrs: false,
            max_file_size: i64::MAX as u64,
            fsid: 1,
        }
    }
}

pub const MAX_IO: usize = 1024 * 1024;
pub const MAX_XATTR_SIZE: u64 = 16 * 1024 * 1024;

/// Validate one component before handing it to a backend. No path traversal.
pub fn validate_name(name: &str) -> VfsResult<()> {
    if name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\0']) {
        return Err(VfsError::InvalidArgument);
    }
    if name.encode_utf16().count() > 255 {
        return Err(VfsError::NameTooLong);
    }
    Ok(())
}

/// Scope of a successful unlink. Recovery links can also modify the root.
#[derive(Debug, PartialEq, Eq)]
pub enum RemoveScope {
    /// The last link to a closed object disappeared, with no retained
    /// alias or other namespace change. Report its actual spelling
    /// and stable ID, even for a request using a case or Unicode alias.
    Single {
        id: FileId,
        name: String,
    },
    MayTouchRoot,
}

/// File IDs must stay valid across rename, and must never be recycled into
/// another object while a client can still present the old handle.
#[async_trait]
pub trait Vfs: Send + Sync + 'static {
    fn root_id(&self) -> FileId;
    /// Whether reads may change atime and require metadata invalidation.
    fn reads_update_atime(&self) -> bool {
        true
    }
    /// Reject unsupported combinations before CREATE or a destructive resize.
    /// This is a side-effect-free backend check, not an authorization check.
    fn validate_setattr(&self, changes: SetAttr) -> VfsResult<()> {
        if changes
            .size
            .is_some_and(|size| size > self.capabilities().max_file_size)
        {
            return Err(VfsError::FileTooBig);
        }
        Ok(())
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }
    async fn statfs(&self) -> VfsResult<StatFs>;
    async fn getattr(&self, id: FileId) -> VfsResult<FileAttr>;
    /// Return the actual creation time when available. Never substitute ctime,
    /// which changes on metadata updates. Existing implementations may omit it.
    async fn getattr_with_birthtime(&self, id: FileId) -> VfsResult<(FileAttr, Option<Timestamp>)> {
        Ok((self.getattr(id).await?, None))
    }
    fn validate_birthtime(&self, _time: Timestamp) -> VfsResult<()> {
        Err(VfsError::Unsupported)
    }
    /// Apply all fields in one backend operation, after validating every field.
    async fn setattr_with_birthtime(
        &self,
        _id: FileId,
        _changes: SetAttr,
        _time: Timestamp,
    ) -> VfsResult<FileAttr> {
        Err(VfsError::Unsupported)
    }
    /// Optional single-worker batch. Return results in request order, including
    /// per-entry errors. None selects normal getattr/listxattr for this page.
    async fn readdir_attrs(
        &self,
        _ids: &[FileId],
        _want_named: bool,
    ) -> VfsResult<Option<Vec<VfsResult<DirAttr>>>> {
        Ok(None)
    }
    async fn lookup(&self, parent: FileId, name: &str) -> VfsResult<FileId>;
    async fn parent_of(&self, id: FileId) -> VfsResult<FileId>;
    /// Return at most limit entries, with unique non-reserved cookies >= 3.
    async fn readdir(
        &self,
        dir_id: FileId,
        cookie: u64,
        limit: usize,
    ) -> VfsResult<(Vec<DirEntry>, bool)>;
    async fn read(&self, id: FileId, offset: u64, count: u32) -> VfsResult<(Vec<u8>, bool)>;
    async fn write(&self, id: FileId, offset: u64, data: &[u8]) -> VfsResult<u32>;
    async fn create_file(&self, parent: FileId, name: &str, mode: u32) -> VfsResult<FileId>;
    /// A backend may install a creation timestamp while the new inode is
    /// open. Callers must verify it and apply a missing timestamp normally.
    async fn create_file_hint(
        &self,
        parent: FileId,
        name: &str,
        mode: u32,
        _birthtime: Option<Timestamp>,
    ) -> VfsResult<FileId> {
        self.create_file(parent, name, mode).await
    }
    async fn create_dir(&self, parent: FileId, name: &str, mode: u32) -> VfsResult<FileId>;
    async fn remove(&self, parent: FileId, name: &str) -> VfsResult<()>;
    /// An exclusive backend may provide a non-repeating revision. Every
    /// possible mutation advances it at least once, including failed and
    /// cancelled writes. Return None while dirty work is pending, on failure
    /// or when the namespace could change outside this backend.
    fn namespace_revision(&self) -> Option<u64> {
        None
    }
    /// Return Single only when the target and its immediate parent
    /// are the only objects whose cached attributes can have changed.
    async fn remove_scoped(&self, parent: FileId, name: &str) -> VfsResult<RemoveScope> {
        self.remove(parent, name).await?;
        Ok(RemoveScope::MayTouchRoot)
    }
    async fn rename(
        &self,
        old_parent: FileId,
        old_name: &str,
        new_parent: FileId,
        new_name: &str,
    ) -> VfsResult<()>;
    async fn setattr(&self, id: FileId, changes: SetAttr) -> VfsResult<FileAttr>;
    async fn open(&self, id: FileId, write: bool) -> VfsResult<()> {
        if write && self.capabilities().read_only {
            return Err(VfsError::ReadOnly);
        }
        self.getattr(id).await.map(|_| ())
    }
    async fn close(&self, _id: FileId) -> VfsResult<()> {
        Ok(())
    }
    async fn flush(&self, id: FileId) -> VfsResult<()> {
        self.fsync(id, false).await
    }
    async fn fsync(&self, id: FileId, data_only: bool) -> VfsResult<()>;
    async fn sync_volume(&self) -> VfsResult<()>;
    async fn unmount(&self) -> VfsResult<()> {
        self.sync_volume().await
    }
    async fn readlink(&self, _id: FileId) -> VfsResult<String> {
        Err(VfsError::Unsupported)
    }
    async fn symlink(&self, _parent: FileId, _name: &str, _target: &str) -> VfsResult<FileId> {
        Err(VfsError::Unsupported)
    }
    async fn link(&self, _id: FileId, _parent: FileId, _name: &str) -> VfsResult<()> {
        Err(VfsError::Unsupported)
    }
    async fn openattr(&self, _id: FileId, _create: bool) -> VfsResult<FileId> {
        Err(VfsError::Unsupported)
    }
    async fn listxattr(&self, _id: FileId) -> VfsResult<Vec<String>> {
        Err(VfsError::Unsupported)
    }
    /// FATTR4_NAMED_ATTR needs only existence, not a materialized list.
    async fn has_xattrs(&self, id: FileId) -> VfsResult<bool> {
        Ok(!self.listxattr(id).await?.is_empty())
    }
    /// Include streams outside the exported xattr namespace. Backends with
    /// private or foreign streams must override this before enabling legacy
    /// AppleDouble conversion, which can retire a verified companion file.
    async fn has_named_streams(&self, id: FileId) -> VfsResult<bool> {
        Ok(!self.listxattr(id).await?.is_empty())
    }
    async fn getxattr(&self, _id: FileId, _name: &str) -> VfsResult<Vec<u8>> {
        Err(VfsError::Unsupported)
    }
    /// Backends with named streams can avoid reading the value for metadata.
    async fn xattr_size(&self, id: FileId, name: &str) -> VfsResult<u64> {
        Ok(self.getxattr(id, name).await?.len() as u64)
    }
    /// Return at most MAX_IO bytes and whether this read reached EOF.
    async fn readxattr(
        &self,
        id: FileId,
        name: &str,
        offset: u64,
        count: u32,
    ) -> VfsResult<(Vec<u8>, bool)> {
        let value = self.getxattr(id, name).await?;
        let start = offset.min(value.len() as u64) as usize;
        let end = (start + (count as usize).min(MAX_IO)).min(value.len());
        Ok((value[start..end].to_vec(), end == value.len()))
    }
    /// Patch an existing value, preserving the tail and zero-filling gaps.
    /// ExportFs serializes the default read-modify-write with other mutations.
    async fn writexattr(&self, id: FileId, name: &str, offset: u64, data: &[u8]) -> VfsResult<()> {
        if data.len() > MAX_IO {
            return Err(VfsError::InvalidArgument);
        }
        let mut value = self.getxattr(id, name).await?;
        if data.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|&end| end <= MAX_XATTR_SIZE)
            .ok_or(VfsError::FileTooBig)? as usize;
        if end > value.len() {
            value.resize(end, 0);
        }
        value[offset as usize..end].copy_from_slice(data);
        self.setxattr(id, name, &value).await
    }
    /// Resize an existing value, zero-filling any extension.
    async fn truncatexattr(&self, id: FileId, name: &str, size: u64) -> VfsResult<()> {
        if size > MAX_XATTR_SIZE {
            return Err(VfsError::FileTooBig);
        }
        let mut value = self.getxattr(id, name).await?;
        if size == value.len() as u64 {
            return Ok(());
        }
        value.resize(size as usize, 0);
        self.setxattr(id, name, &value).await
    }
    async fn setxattr(&self, _id: FileId, _name: &str, _value: &[u8]) -> VfsResult<()> {
        Err(VfsError::Unsupported)
    }
    async fn removexattr(&self, _id: FileId, _name: &str) -> VfsResult<()> {
        Err(VfsError::Unsupported)
    }
}

mod memfs;
pub use memfs::MemFs;

mod appledouble;
mod export;
pub use export::ExportFs;
