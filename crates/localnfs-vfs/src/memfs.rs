use super::*;
use std::{
    collections::{hash_map::RandomState, BTreeMap, BTreeSet},
    hash::BuildHasher,
    ops::Bound::{Excluded, Unbounded},
    sync::{Mutex, MutexGuard},
};
use unicode_normalization::UnicodeNormalization;

const ROOT: FileId = 1;
const BLOCK: u64 = 4096;
const MAX_SIZE: u64 = i64::MAX as u64;
// Match the export layer's maximum value. Regular READ/WRITE requests have
// a separate, smaller MAX_IO limit.
const MAX_ATTR_SIZE: u64 = 16 * 1024 * 1024;
const CAPACITY: u64 = 256 * 1024 * 1024;
const MAX_NODES: u64 = 65_536;
// Also account for directory indices and names, including every hard link.
const ENTRY_COST: u64 = 2048;
const README: &[u8] =
    b"Hello from Rust NFSv4 kext-less VFS!\nYou can read, write, create, and delete files here.\n";

fn component(name: &str) -> VfsResult<String> {
    validate_name(name)?;
    let name: String = name.nfc().collect();
    validate_name(&name)?;
    Ok(name)
}

#[derive(Default)]
struct Blocks(BTreeMap<u64, Box<[u8; BLOCK as usize]>>);

impl Blocks {
    fn allocated(&self) -> u64 {
        self.0.len() as u64 * BLOCK
    }

    fn read(&self, mut offset: u64, count: usize) -> Vec<u8> {
        let mut result = vec![0; count];
        let mut rest = &mut result[..];
        while !rest.is_empty() {
            let start = (offset % BLOCK) as usize;
            let n = rest.len().min(BLOCK as usize - start);
            if let Some(page) = self.0.get(&(offset / BLOCK)) {
                rest[..n].copy_from_slice(&page[start..start + n]);
            }
            offset += n as u64;
            rest = &mut rest[n..];
        }
        result
    }

    fn write(&mut self, mut offset: u64, mut data: &[u8]) {
        while !data.is_empty() {
            let page = self
                .0
                .entry(offset / BLOCK)
                .or_insert_with(|| Box::new([0; BLOCK as usize]));
            let start = (offset % BLOCK) as usize;
            let n = data.len().min(BLOCK as usize - start);
            page[start..start + n].copy_from_slice(&data[..n]);
            offset += n as u64;
            data = &data[n..];
        }
    }

    fn truncate(&mut self, size: u64) {
        self.0.split_off(&size.div_ceil(BLOCK));
        // Bytes beyond the new EOF must not reappear on a later extension.
        if let Some(tail) = self.0.get_mut(&(size / BLOCK)) {
            tail[(size % BLOCK) as usize..].fill(0);
        }
    }
}

#[derive(Clone, Copy)]
struct Change {
    serial: u64,
    now: Timestamp,
}

#[derive(Default)]
struct Directory {
    // Use NFC keys for lookup and preserve ordinary filenames for enumeration.
    names: BTreeMap<String, u64>,
    cookies: BTreeMap<u64, DirEntry>,
}

impl Directory {
    fn lookup(&self, key: &str) -> Option<FileId> {
        self.names.get(key).map(|cookie| self.cookies[cookie].id)
    }
}

struct Node {
    attr: FileAttr,
    birthtime: Timestamp,
    // One backlink per name. A directory (including an attribute directory)
    // has a single parent, while a file can have several names in one parent.
    links: BTreeSet<(FileId, u64)>,
    opens: u32,
    children: Directory,
    blocks: Blocks,
    target: String,
    attrdir: Option<FileId>,
}

impl Node {
    fn new(kind: FileType, mode: u32, owner: (u32, u32), change: Change) -> Self {
        let directory = matches!(kind, FileType::Directory | FileType::AttrDirectory);
        Self {
            birthtime: change.now,
            attr: FileAttr {
                id: change.serial,
                file_type: kind,
                size: if kind == FileType::Directory {
                    BLOCK
                } else {
                    0
                },
                allocated: if directory || kind == FileType::Symlink {
                    BLOCK
                } else {
                    0
                },
                mode: mode & 0o7777,
                nlink: if directory { 2 } else { 0 },
                uid: owner.0,
                gid: owner.1,
                change_id: change.serial,
                atime: change.now,
                mtime: change.now,
                ctime: change.now,
            },
            links: BTreeSet::new(),
            opens: 0,
            children: Directory::default(),
            blocks: Blocks::default(),
            target: String::new(),
            attrdir: None,
        }
    }

    fn parent(&self) -> VfsResult<FileId> {
        self.links
            .first()
            .map(|&(id, _)| id)
            .ok_or(VfsError::NotFound)
    }

    fn is_dir(&self) -> bool {
        matches!(
            self.attr.file_type,
            FileType::Directory | FileType::AttrDirectory
        )
    }

    fn directory(&self) -> VfsResult<&Directory> {
        if !self.is_dir() {
            return Err(VfsError::NotADirectory);
        }
        Ok(&self.children)
    }

    fn size_limit(&self) -> VfsResult<u64> {
        match self.attr.file_type {
            FileType::Regular => Ok(MAX_SIZE),
            FileType::NamedAttr => Ok(MAX_ATTR_SIZE),
            FileType::Symlink => Err(VfsError::InvalidArgument),
            _ => Err(VfsError::IsADirectory),
        }
    }

    fn attribute_dir(&self) -> VfsResult<Option<FileId>> {
        match self.attr.file_type {
            FileType::AttrDirectory | FileType::NamedAttr => Err(VfsError::Unsupported),
            _ => Ok(self.attrdir),
        }
    }

    fn check_xattr_list_size(&self, added: usize, removed: usize) -> VfsResult<()> {
        // An attribute directory's size is the NUL-separated xattr name list.
        // Keep it possible to list the complete set after every mutation.
        if self.attr.file_type == FileType::AttrDirectory
            && self.attr.size as usize + added > MAX_IO + removed
        {
            return Err(VfsError::NoSpace);
        }
        Ok(())
    }

    fn touch(&mut self, change: Change, content: bool) {
        self.attr.change_id = change.serial;
        self.attr.ctime = change.now;
        if content {
            self.attr.mtime = change.now;
        }
    }
}

struct Volume {
    owner: (u32, u32),
    nodes: BTreeMap<FileId, Node>,
    serial: u64,
    used: u64,
}

impl Volume {
    fn node(&self, id: FileId) -> VfsResult<&Node> {
        self.nodes.get(&id).ok_or(VfsError::NotFound)
    }

    fn node_mut(&mut self, id: FileId) -> VfsResult<&mut Node> {
        self.nodes.get_mut(&id).ok_or(VfsError::NotFound)
    }

    fn lookup(&self, parent: FileId, key: &str) -> VfsResult<FileId> {
        self.node(parent)?
            .directory()?
            .lookup(key)
            .ok_or(VfsError::NotFound)
    }

    fn reserve(&self, bytes: u64, nodes: u64) -> VfsResult<()> {
        if bytes > CAPACITY - self.used || nodes > MAX_NODES - self.nodes.len() as u64 {
            return Err(VfsError::NoSpace);
        }
        Ok(())
    }

    // Leave room for a non-reserved cookie one greater than each new serial.
    fn check_serials(&self, count: u64) -> VfsResult<()> {
        if u64::MAX - self.serial <= count {
            return Err(VfsError::NoSpace);
        }
        Ok(())
    }

    // A single sequence supplies never-recycled IDs, change attributes and
    // cookies. A transaction adds at most one name per directory.
    fn change(&mut self) -> VfsResult<Change> {
        self.check_serials(1)?;
        self.serial += 1;
        Ok(Change {
            serial: self.serial,
            now: Timestamp::now(),
        })
    }

    fn touch(&mut self, id: FileId, change: Change, content: bool) {
        let node = self.nodes.get_mut(&id).expect("validated inode");
        node.touch(change, content);
        // Stream changes affect the owning object's metadata, not its mtime.
        let owner = match node.attr.file_type {
            FileType::AttrDirectory => node.parent().ok(),
            FileType::NamedAttr => node
                .parent()
                .ok()
                .and_then(|dir| self.nodes[&dir].parent().ok()),
            _ => None,
        };
        if let Some(owner) = owner {
            self.nodes
                .get_mut(&owner)
                .expect("attribute owner")
                .touch(change, false);
        }
    }

    // All validation and space checks precede namespace changes. The same two
    // helpers maintain link counts and both lookup indices for every mutation.
    fn attach(&mut self, parent: FileId, key: String, name: &str, id: FileId, change: Change) {
        let cookie = change.serial + 1; // root is serial 1, first cookie is 3
        let child = self.nodes.get_mut(&id).expect("validated child");
        child.links.insert((parent, cookie));
        let directory = child.is_dir();
        if !directory {
            child.attr.nlink = child.links.len() as u32;
        }
        child.touch(change, false);
        let dir = self.nodes.get_mut(&parent).expect("validated parent");
        if directory {
            dir.attr.nlink += 1;
        }
        // Attribute handles are keyed by the canonical xattr name.
        let name = if dir.attr.file_type == FileType::AttrDirectory {
            dir.attr.size += (key.len() + 1) as u64;
            key.clone()
        } else {
            name.to_owned()
        };
        dir.children
            .cookies
            .insert(cookie, DirEntry { id, cookie, name });
        dir.children.names.insert(key, cookie);
        self.used += ENTRY_COST;
        self.touch(parent, change, true);
    }

    fn detach(&mut self, parent: FileId, name: &str, change: Change) {
        let dir = self.nodes.get_mut(&parent).expect("validated parent");
        let cookie = dir.children.names.remove(name).expect("validated name");
        let entry = dir.children.cookies.remove(&cookie).expect("indexed entry");
        if dir.attr.file_type == FileType::AttrDirectory {
            dir.attr.size -= (name.len() + 1) as u64;
        }
        let child = self.nodes.get_mut(&entry.id).expect("validated child");
        child.links.remove(&(parent, entry.cookie));
        child.touch(change, false);
        if child.is_dir() {
            self.nodes
                .get_mut(&parent)
                .expect("validated parent")
                .attr
                .nlink -= 1;
        } else {
            child.attr.nlink = child.links.len() as u32;
        }
        self.used -= ENTRY_COST;
        self.touch(parent, change, true);
    }

    fn reap(&mut self, id: FileId, change: Change) {
        let node = &self.nodes[&id];
        if node.opens != 0 || !node.links.is_empty() {
            return;
        }
        let node = self.nodes.remove(&id).expect("unlinked inode");
        self.used -= node.attr.allocated;
        if let Some(dir) = node.attrdir {
            // Attribute streams with their own open references survive unlink.
            let dir = self.nodes.remove(&dir).expect("attribute directory");
            self.used -= dir.attr.allocated;
            for entry in dir.children.cookies.into_values() {
                self.used -= ENTRY_COST;
                let attr = self.nodes.get_mut(&entry.id).expect("attribute");
                attr.links.clear();
                attr.attr.nlink = 0;
                attr.touch(change, false);
                self.reap(entry.id, change);
            }
        }
    }

    fn create(
        &mut self,
        parent: FileId,
        name: &str,
        kind: FileType,
        mode: u32,
        target: &str,
    ) -> VfsResult<FileId> {
        let key = component(name)?;
        let p = self.node(parent)?;
        if p.directory()?.names.contains_key(&key) {
            return Err(VfsError::AlreadyExists);
        }
        p.check_xattr_list_size(key.len() + 1, 0)?;
        let kind = if p.attr.file_type == FileType::AttrDirectory {
            if kind != FileType::Regular {
                return Err(VfsError::Unsupported);
            }
            FileType::NamedAttr
        } else {
            kind
        };
        let change = self.change()?;
        let mut node = Node::new(kind, mode, self.owner, change);
        self.reserve(ENTRY_COST + node.attr.allocated, 1)?;
        if kind == FileType::Symlink {
            node.target = target.to_owned();
            node.attr.size = target.len() as u64;
        }
        self.used += node.attr.allocated;
        self.nodes.insert(change.serial, node);
        self.attach(parent, key, name, change.serial, change);
        Ok(change.serial)
    }

    fn remove(&mut self, parent: FileId, name: &str) -> VfsResult<()> {
        let id = self.lookup(parent, name)?;
        if !self.node(id)?.children.names.is_empty() {
            return Err(VfsError::NotEmpty);
        }
        let change = self.change()?;
        self.detach(parent, name, change);
        self.reap(id, change);
        Ok(())
    }

    fn openattr(&mut self, id: FileId, create: bool) -> VfsResult<FileId> {
        if let Some(dir) = self.node(id)?.attribute_dir()? {
            return Ok(dir);
        }
        if !create {
            return Err(VfsError::NotFound);
        }
        self.reserve(BLOCK, 1)?;
        let change = self.change()?;
        let mut dir = Node::new(FileType::AttrDirectory, 0o700, self.owner, change);
        dir.links.insert((id, 0));
        self.nodes.insert(change.serial, dir);
        self.used += BLOCK;
        self.node_mut(id)?.attrdir = Some(change.serial);
        self.touch(id, change, false);
        Ok(change.serial)
    }
}

/// A volatile filesystem with a 256 MiB allocation budget. Sparse holes use
/// no blocks. Mutations, including replacement and unlink, commit under one
/// lock and never hold it across an await.
pub struct MemFs {
    fsid: u64,
    volume: Mutex<Volume>,
}

impl MemFs {
    fn set_metadata(
        &self,
        id: FileId,
        changes: SetAttr,
        birthtime: Option<Timestamp>,
    ) -> VfsResult<FileAttr> {
        let mut v = self.lock()?;
        let node = v.node(id)?;
        if birthtime.is_none() && changes == SetAttr::default() {
            return Ok(node.attr.clone());
        }
        if let Some(size) = changes.size {
            if size > node.size_limit()? {
                return Err(VfsError::FileTooBig);
            }
        }
        let change = v.change()?;
        let atime = changes
            .atime
            .map(|t| resolve_time(t, change.now))
            .transpose()?;
        let mtime = changes
            .mtime
            .map(|t| resolve_time(t, change.now))
            .transpose()?;
        v.touch(id, change, changes.size.is_some());
        let node = v.node_mut(id)?;
        let old = node.attr.allocated;
        if let Some(size) = changes.size {
            if size < node.attr.size {
                node.blocks.truncate(size);
                node.attr.allocated = node.blocks.allocated();
            }
            node.attr.size = size;
        }
        if let Some(mode) = changes.mode {
            node.attr.mode = mode & 0o7777;
        }
        if let Some(t) = atime {
            node.attr.atime = t;
        }
        if let Some(t) = mtime {
            node.attr.mtime = t;
        }
        if let Some(t) = birthtime {
            node.birthtime = t;
        }
        let attr = node.attr.clone();
        v.used -= old - attr.allocated;
        Ok(attr)
    }

    pub fn new() -> Self {
        Self::with_owner(501, 20)
    }

    pub fn with_owner(uid: u32, gid: u32) -> Self {
        let owner = (uid, gid);
        let first = Change {
            serial: ROOT,
            now: Timestamp::now(),
        };
        let mut root = Node::new(FileType::Directory, 0o755, owner, first);
        root.links.insert((ROOT, 0));
        let mut volume = Volume {
            owner,
            nodes: BTreeMap::from([(ROOT, root)]),
            serial: ROOT,
            used: BLOCK,
        };
        let id = volume
            .create(ROOT, "README.txt", FileType::Regular, 0o644, "")
            .expect("empty volume");
        let file = volume.nodes.get_mut(&id).expect("README");
        file.blocks.write(0, README);
        file.attr.size = README.len() as u64;
        file.attr.allocated = file.blocks.allocated();
        volume.used += file.attr.allocated;
        Self {
            // A fresh volatile volume can start its inode sequence at 1 again.
            fsid: RandomState::new().hash_one(ROOT),
            volume: Mutex::new(volume),
        }
    }

    fn lock(&self) -> VfsResult<MutexGuard<'_, Volume>> {
        self.volume
            .lock()
            .map_err(|_| VfsError::Io("poisoned MemFs lock".into()))
    }
}

impl Default for MemFs {
    fn default() -> Self {
        Self::new()
    }
}

fn resolve_time(value: SetTime, now: Timestamp) -> VfsResult<Timestamp> {
    match value {
        SetTime::Now => Ok(now),
        SetTime::Exact(t) if t.nsecs < 1_000_000_000 => Ok(t),
        _ => Err(VfsError::InvalidArgument),
    }
}

#[async_trait]
impl Vfs for MemFs {
    fn root_id(&self) -> FileId {
        ROOT
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            fsid: self.fsid,
            symlinks: true,
            hardlinks: true,
            xattrs: true,
            max_file_size: MAX_SIZE,
            ..Capabilities::default()
        }
    }

    async fn statfs(&self) -> VfsResult<StatFs> {
        let v = self.lock()?;
        let free = CAPACITY - v.used;
        let files_free = MAX_NODES - v.nodes.len() as u64;
        Ok(StatFs {
            total: CAPACITY,
            free,
            available: free,
            files: MAX_NODES,
            files_free,
            files_available: files_free,
        })
    }

    async fn getattr(&self, id: FileId) -> VfsResult<FileAttr> {
        Ok(self.lock()?.node(id)?.attr.clone())
    }

    async fn getattr_with_birthtime(&self, id: FileId) -> VfsResult<(FileAttr, Option<Timestamp>)> {
        let v = self.lock()?;
        let node = v.node(id)?;
        Ok((node.attr.clone(), Some(node.birthtime)))
    }

    fn validate_birthtime(&self, time: Timestamp) -> VfsResult<()> {
        resolve_time(SetTime::Exact(time), time).map(|_| ())
    }

    async fn setattr_with_birthtime(
        &self,
        id: FileId,
        changes: SetAttr,
        time: Timestamp,
    ) -> VfsResult<FileAttr> {
        self.validate_birthtime(time)?;
        self.set_metadata(id, changes, Some(time))
    }

    async fn lookup(&self, parent: FileId, name: &str) -> VfsResult<FileId> {
        self.lock()?.lookup(parent, &component(name)?)
    }

    async fn parent_of(&self, id: FileId) -> VfsResult<FileId> {
        self.lock()?.node(id)?.parent()
    }

    async fn readdir(
        &self,
        dir_id: FileId,
        cookie: u64,
        limit: usize,
    ) -> VfsResult<(Vec<DirEntry>, bool)> {
        let mut v = self.lock()?;
        let node = v.node_mut(dir_id)?;
        let dir = node.directory()?;
        if cookie != 0 && !dir.cookies.contains_key(&cookie) {
            return Err(VfsError::BadCookie);
        }
        let mut iter = dir.cookies.range((Excluded(cookie), Unbounded));
        let entries = iter
            .by_ref()
            .take(limit.min(4096))
            .map(|(_, entry)| entry.clone())
            .collect();
        let eof = iter.next().is_none();
        node.attr.atime = Timestamp::now();
        Ok((entries, eof))
    }

    async fn read(&self, id: FileId, offset: u64, count: u32) -> VfsResult<(Vec<u8>, bool)> {
        let mut v = self.lock()?;
        let node = v.node_mut(id)?;
        node.size_limit()?;
        let remaining = node.attr.size.saturating_sub(offset);
        let count = remaining.min(count as u64).min(MAX_IO as u64);
        if count > 0 {
            node.attr.atime = Timestamp::now();
        }
        Ok((node.blocks.read(offset, count as usize), count == remaining))
    }

    async fn write(&self, id: FileId, offset: u64, data: &[u8]) -> VfsResult<u32> {
        let mut v = self.lock()?;
        let node = v.node(id)?;
        let max_size = node.size_limit()?;
        if data.len() > MAX_IO {
            return Err(VfsError::InvalidArgument);
        }
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|&n| n <= max_size)
            .ok_or(VfsError::FileTooBig)?;
        if data.is_empty() {
            return Ok(0);
        }
        let pages = offset / BLOCK..end.div_ceil(BLOCK);
        let present = node.blocks.0.range(pages.clone()).count() as u64;
        let growth = (pages.end - pages.start - present) * BLOCK;
        v.reserve(growth, 0)?;
        let change = v.change()?;
        let node = v.node_mut(id)?;
        node.blocks.write(offset, data);
        node.attr.size = node.attr.size.max(end);
        node.attr.allocated = node.blocks.allocated();
        v.used += growth;
        v.touch(id, change, true);
        Ok(data.len() as u32)
    }

    async fn create_file(&self, parent: FileId, name: &str, mode: u32) -> VfsResult<FileId> {
        self.lock()?
            .create(parent, name, FileType::Regular, mode, "")
    }

    async fn create_dir(&self, parent: FileId, name: &str, mode: u32) -> VfsResult<FileId> {
        self.lock()?
            .create(parent, name, FileType::Directory, mode, "")
    }

    async fn remove(&self, parent: FileId, name: &str) -> VfsResult<()> {
        self.lock()?.remove(parent, &component(name)?)
    }

    async fn rename(
        &self,
        old_parent: FileId,
        old_name: &str,
        new_parent: FileId,
        new_name: &str,
    ) -> VfsResult<()> {
        let old_name = component(old_name)?;
        let new_key = component(new_name)?;
        let mut v = self.lock()?;
        let id = v.lookup(old_parent, &old_name)?;
        let dest = v.node(new_parent)?;
        let target = dest.directory()?.lookup(&new_key);
        if dest.attr.file_type != v.node(old_parent)?.attr.file_type {
            return Err(VfsError::InvalidArgument);
        }
        if target.is_none() {
            let removed = if old_parent == new_parent {
                old_name.len() + 1
            } else {
                0
            };
            dest.check_xattr_list_size(new_key.len() + 1, removed)?;
        }
        let directory = v.node(id)?.is_dir();
        if let Some(target_id) = target {
            // This includes two hard links to the same inode.
            if target_id == id {
                return Ok(());
            }
            let existing = v.node(target_id)?;
            match (directory, existing.is_dir()) {
                (true, false) => return Err(VfsError::NotADirectory),
                (false, true) => return Err(VfsError::IsADirectory),
                (true, true) if !existing.children.names.is_empty() => {
                    return Err(VfsError::NotEmpty)
                }
                _ => {}
            }
        }
        if directory && old_parent != new_parent {
            let mut ancestor = new_parent;
            while ancestor != ROOT {
                if ancestor == id {
                    return Err(VfsError::InvalidArgument);
                }
                ancestor = v.node(ancestor)?.parent()?;
            }
        }
        let change = v.change()?;
        if let Some(target_id) = target {
            v.detach(new_parent, &new_key, change);
            v.reap(target_id, change);
        }
        v.detach(old_parent, &old_name, change);
        v.attach(new_parent, new_key, new_name, id, change);
        Ok(())
    }

    async fn setattr(&self, id: FileId, changes: SetAttr) -> VfsResult<FileAttr> {
        self.set_metadata(id, changes, None)
    }

    async fn open(&self, id: FileId, _write: bool) -> VfsResult<()> {
        let mut v = self.lock()?;
        let node = v.node_mut(id)?;
        node.size_limit()?;
        node.opens = node.opens.checked_add(1).ok_or(VfsError::Busy)?;
        Ok(())
    }

    async fn close(&self, id: FileId) -> VfsResult<()> {
        let mut v = self.lock()?;
        let node = v.node(id)?;
        let remaining = node.opens.checked_sub(1).ok_or(VfsError::InvalidArgument)?;
        if remaining == 0 && node.links.is_empty() {
            let change = v.change()?;
            v.node_mut(id)?.opens = 0;
            v.reap(id, change);
        } else {
            v.node_mut(id)?.opens = remaining;
        }
        Ok(())
    }

    async fn fsync(&self, id: FileId, _data_only: bool) -> VfsResult<()> {
        self.lock()?.node(id)?;
        Ok(())
    }

    async fn sync_volume(&self) -> VfsResult<()> {
        // Writes reach this volatile volume before returning. Taking the same
        // lock also waits for any transaction in progress.
        drop(self.lock()?);
        Ok(())
    }

    async fn readlink(&self, id: FileId) -> VfsResult<String> {
        let mut v = self.lock()?;
        let node = v.node_mut(id)?;
        if node.attr.file_type != FileType::Symlink {
            return Err(VfsError::InvalidArgument);
        }
        node.attr.atime = Timestamp::now();
        Ok(node.target.clone())
    }

    async fn symlink(&self, parent: FileId, name: &str, target: &str) -> VfsResult<FileId> {
        if target.len() > BLOCK as usize {
            return Err(VfsError::NameTooLong);
        }
        if target.is_empty() || target.contains('\0') {
            return Err(VfsError::InvalidArgument);
        }
        self.lock()?
            .create(parent, name, FileType::Symlink, 0o777, target)
    }

    async fn link(&self, id: FileId, parent: FileId, name: &str) -> VfsResult<()> {
        let key = component(name)?;
        let mut v = self.lock()?;
        let node = v.node(id)?;
        if node.is_dir() {
            return Err(VfsError::PermissionDenied);
        }
        if node.links.is_empty() {
            return Err(VfsError::NotFound);
        }
        let dest = v.node(parent)?;
        if dest.directory()?.names.contains_key(&key) {
            return Err(VfsError::AlreadyExists);
        }
        if dest.attr.file_type == FileType::AttrDirectory
            || node.attr.file_type == FileType::NamedAttr
        {
            return Err(VfsError::Unsupported);
        }
        v.reserve(ENTRY_COST, 0)?;
        let change = v.change()?;
        v.attach(parent, key, name, id, change);
        Ok(())
    }

    async fn openattr(&self, id: FileId, create: bool) -> VfsResult<FileId> {
        self.lock()?.openattr(id, create)
    }

    async fn listxattr(&self, id: FileId) -> VfsResult<Vec<String>> {
        let v = self.lock()?;
        let Some(dir) = v.node(id)?.attribute_dir()? else {
            return Ok(Vec::new());
        };
        Ok(v.node(dir)?.children.names.keys().cloned().collect())
    }

    async fn getxattr(&self, id: FileId, name: &str) -> VfsResult<Vec<u8>> {
        let name = component(name)?;
        let v = self.lock()?;
        let dir = v.node(id)?.attribute_dir()?.ok_or(VfsError::NotFound)?;
        let attr = v.node(v.lookup(dir, &name)?)?;
        Ok(attr.blocks.read(0, attr.attr.size as usize))
    }

    async fn setxattr(&self, id: FileId, name: &str, value: &[u8]) -> VfsResult<()> {
        let key = component(name)?;
        if value.len() as u64 > MAX_ATTR_SIZE {
            return Err(VfsError::FileTooBig);
        }
        let mut v = self.lock()?;
        let dir = v.node(id)?.attribute_dir()?;
        let existing = dir.and_then(|dir| v.nodes[&dir].children.lookup(&key));
        // Preflight both hidden inodes and the full replacement value before
        // publishing an attribute directory or truncating an existing stream.
        let old = existing.map_or(0, |id| v.nodes[&id].attr.allocated);
        let new = (value.len() as u64).div_ceil(BLOCK) * BLOCK;
        let need_dir = u64::from(dir.is_none());
        let need_file = u64::from(existing.is_none());
        v.check_serials(need_dir + need_file + 1)?;
        v.reserve(
            need_dir * BLOCK + need_file * ENTRY_COST + new.saturating_sub(old),
            need_dir + need_file,
        )?;
        let dir = v.openattr(id, true)?;
        let stream = match existing {
            Some(id) => id,
            None => v.create(dir, name, FileType::Regular, 0o600, "")?,
        };
        let change = v.change()?;
        let node = v.node_mut(stream)?;
        node.blocks.0.clear();
        node.blocks.write(0, value);
        node.attr.size = value.len() as u64;
        node.attr.allocated = new;
        v.used = v.used - old + new;
        v.touch(stream, change, true);
        Ok(())
    }

    async fn removexattr(&self, id: FileId, name: &str) -> VfsResult<()> {
        let name = component(name)?;
        let mut v = self.lock()?;
        let dir = v.node(id)?.attribute_dir()?.ok_or(VfsError::NotFound)?;
        v.remove(dir, &name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn exhaustion_never_wraps_cookies_or_partially_publishes_attributes() -> VfsResult<()> {
        let fs = MemFs::new();
        fs.lock()?.serial = u64::MAX - 3;
        let before = fs.statfs().await?;
        assert_eq!(fs.setxattr(ROOT, "key", b"a").await, Err(VfsError::NoSpace));
        assert_eq!(fs.openattr(ROOT, false).await, Err(VfsError::NotFound));
        assert_eq!(fs.statfs().await?, before);
        fs.create_file(ROOT, "first", 0o600).await?;
        fs.create_file(ROOT, "last", 0o600).await?;
        assert_eq!(
            fs.create_file(ROOT, "overflow", 0o600).await,
            Err(VfsError::NoSpace)
        );
        let last = fs.readdir(ROOT, u64::MAX - 1, 1).await?.0;
        assert_eq!((last[0].name.as_str(), last[0].cookie), ("last", u64::MAX));
        assert!(fs.readdir(ROOT, u64::MAX, 1).await?.1);
        Ok(())
    }

    #[tokio::test]
    async fn no_space_is_atomic_and_overwrites_and_reclamation_still_work() -> VfsResult<()> {
        let fs = MemFs::new();
        let id = fs.create_file(ROOT, "file", 0o600).await?;
        fs.write(id, BLOCK - 1, b"x").await?;
        fs.setxattr(id, "key", b"small").await?;
        // Simulate other users consuming the remaining budget without allocating
        // hundreds of MiB in the test process.
        fs.lock()?.used = CAPACITY;
        let full = fs.statfs().await?;
        let before = fs.getattr(id).await?;
        assert_eq!(full.available, 0);
        assert_eq!(fs.write(id, BLOCK - 1, b"yz").await, Err(VfsError::NoSpace));
        assert_eq!(
            fs.setxattr(id, "key", &vec![0; BLOCK as usize + 1]).await,
            Err(VfsError::NoSpace)
        );
        assert_eq!(fs.setxattr(ROOT, "new", b"").await, Err(VfsError::NoSpace));
        assert_eq!(fs.openattr(ROOT, false).await, Err(VfsError::NotFound));
        assert_eq!(fs.create_file(ROOT, "new", 0).await, Err(VfsError::NoSpace));
        assert_eq!(fs.link(id, ROOT, "hard").await, Err(VfsError::NoSpace));
        assert_eq!(fs.getattr(id).await?.change_id, before.change_id);
        assert_eq!(fs.read(id, BLOCK - 1, 2).await?.0, b"x");
        assert_eq!(fs.getxattr(id, "key").await?, b"small");
        assert_eq!(fs.statfs().await?, full);
        fs.write(id, BLOCK - 1, b"y").await?;
        fs.setxattr(id, "key", b"also small").await?;
        fs.rename(ROOT, "file", ROOT, "renamed").await?;
        assert_eq!(fs.statfs().await?, full);
        fs.setattr(
            id,
            SetAttr {
                size: Some(0),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(fs.statfs().await?.free, BLOCK);
        fs.write(id, 0, b"z").await?;
        assert_eq!(fs.statfs().await?, full);
        Ok(())
    }
}
