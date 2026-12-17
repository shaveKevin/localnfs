use super::*;
use std::collections::{BTreeMap, BTreeSet, HashMap};

// Backend IDs are opaque u64s (including NTFS sequence numbers). Escape real
// IDs in the synthetic range too, so even a future collision can never make
// an old handle refer to an unrelated backend file.
const FIRST_INDIRECT: FileId = 0xffff_ffff_0000_0000;
const MAX_HANDLES: usize = 8192;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Object {
    Real(FileId),
    Dir(FileId),
    Attr(FileId, String),
}

impl Object {
    pub(super) fn real(self) -> VfsResult<FileId> {
        match self {
            Self::Real(id) => Ok(id),
            _ => Err(VfsError::Unsupported),
        }
    }
}

struct Record {
    object: Object,
    age: u64,
    opens: usize,
    // PUTFH checks GETATTR even before CLOSE. Keep only metadata for
    // displaced open streams, never a route back to the reused name.
    open_attr: Option<Box<FileAttr>>,
}

impl Record {
    fn retired(&self) -> Option<&FileAttr> {
        self.open_attr.as_deref().filter(|a| a.nlink == 0)
    }
}

pub(super) struct Handles {
    next: FileId,
    clock: u64,
    // Keep one owner's attributes adjacent for reconciling a listing without
    // scanning handles from unrelated files on every GETATTR(named_attr).
    ids: BTreeMap<Object, FileId>,
    records: HashMap<FileId, Record>,
    idle: BTreeSet<(u64, FileId)>,
}

impl Default for Handles {
    fn default() -> Self {
        Self {
            next: FIRST_INDIRECT,
            clock: 0,
            ids: BTreeMap::new(),
            records: HashMap::new(),
            idle: BTreeSet::new(),
        }
    }
}

impl Handles {
    fn touch(&mut self, id: FileId) -> VfsResult<&mut Record> {
        let record = self.records.get_mut(&id).ok_or(VfsError::Stale)?;
        if record.retired().is_some() {
            return Err(VfsError::Stale);
        }
        self.clock = self.clock.wrapping_add(1);
        self.idle.remove(&(record.age, id));
        record.age = self.clock;
        if record.opens == 0 {
            self.idle.insert((record.age, id));
        }
        Ok(record)
    }

    fn intern(&mut self, root: FileId, object: Object) -> VfsResult<FileId> {
        if let Some(&id) = self.ids.get(&object) {
            self.touch(id)?;
            return Ok(id);
        }
        if self.records.len() >= MAX_HANDLES {
            let (_, victim) = self.idle.pop_first().ok_or(VfsError::Busy)?;
            let record = self.records.remove(&victim).unwrap();
            self.ids.remove(&record.object);
        }
        // Never recycle an evicted or deleted ID.
        if self.next == root {
            self.next = self.next.checked_add(1).ok_or(VfsError::NoSpace)?;
        }
        let id = self.next;
        self.next = id.checked_add(1).ok_or(VfsError::NoSpace)?;
        self.clock = self.clock.wrapping_add(1);
        self.ids.insert(object.clone(), id);
        self.records.insert(
            id,
            Record {
                object,
                age: self.clock,
                opens: 0,
                open_attr: None,
            },
        );
        self.idle.insert((self.clock, id));
        Ok(id)
    }

    pub(super) fn forget(&mut self, object: &Object) {
        if let Some(id) = self.ids.remove(object) {
            let record = self.records.get_mut(&id).unwrap();
            if let Some(attr) = &mut record.open_attr {
                attr.nlink = 0;
            } else {
                self.idle.remove(&(record.age, id));
                self.records.remove(&id);
            }
        }
    }

    pub(super) fn rename(&mut self, source: &Object, target: Object) {
        debug_assert_ne!(source, &target);
        self.forget(&target);
        if let Some(id) = self.ids.remove(source) {
            self.records.get_mut(&id).unwrap().object = target.clone();
            self.ids.insert(target, id);
        }
    }

    fn attrs(&self, owner: FileId) -> impl Iterator<Item = &Object> {
        self.ids
            .range(Object::Attr(owner, String::new())..)
            .map(|(key, _)| key)
            .take_while(move |key| matches!(key, Object::Attr(id, _) if *id == owner))
    }

    pub(super) fn tracks_attrs(&self, owner: FileId) -> bool {
        self.attrs(owner).next().is_some()
    }

    pub(super) fn reconcile(&mut self, owner: FileId, names: &[String]) {
        if !self.tracks_attrs(owner) {
            return;
        }
        let listed: HashSet<_> = names.iter().map(String::as_str).collect();
        let missing: Vec<_> = self
            .attrs(owner)
            .filter(|key| matches!(key, Object::Attr(_, name) if !listed.contains(name.as_str())))
            .cloned()
            .collect();
        for key in missing {
            self.forget(&key);
        }
    }

    pub(super) fn open_attr(&mut self, attr: FileAttr) -> VfsResult<()> {
        let id = attr.id;
        let record = self.touch(id)?;
        record.opens = record.opens.checked_add(1).ok_or(VfsError::Busy)?;
        record.open_attr = Some(Box::new(attr));
        let age = record.age;
        self.idle.remove(&(age, id));
        Ok(())
    }

    pub(super) fn contains(&self, object: &Object) -> bool {
        self.ids.contains_key(object)
    }
}

impl<F: Vfs> ExportFs<F> {
    pub(super) fn indirect(&self, id: FileId) -> bool {
        id >= FIRST_INDIRECT && id != self.root_id()
    }

    pub(super) fn handle(&self, object: Object) -> VfsResult<FileId> {
        if let Object::Real(id) = object {
            if !self.indirect(id) {
                return Ok(id);
            }
        }
        self.handles.lock().unwrap().intern(self.root_id(), object)
    }

    pub(super) fn object(&self, id: FileId) -> VfsResult<Object> {
        if self.indirect(id) {
            Ok(self.handles.lock().unwrap().touch(id)?.object.clone())
        } else {
            Ok(Object::Real(id))
        }
    }

    pub(super) fn retired_attr(&self, id: FileId) -> Option<FileAttr> {
        if !self.indirect(id) {
            return None;
        }
        let table = self.handles.lock().unwrap();
        table.records.get(&id)?.retired().cloned()
    }

    /// Serialize validation and use with xattr removal and read-modify-write.
    /// Direct file data I/O does not need the xattr lock.
    pub(super) async fn resolve(
        &self,
        id: FileId,
    ) -> VfsResult<(Object, Option<tokio::sync::RwLockWriteGuard<'_, ()>>)> {
        let guard = if self.indirect(id) {
            Some(self.attr_lock.write().await)
        } else {
            None
        };
        Ok((self.object(id)?, guard))
    }

    pub(super) fn pin(&self, id: FileId, open: bool) -> VfsResult<()> {
        if self.indirect(id) {
            let mut table = self.handles.lock().unwrap();
            let record = table.records.get_mut(&id).ok_or(VfsError::Stale)?;
            let age = record.age;
            if open {
                record.opens = record.opens.checked_add(1).ok_or(VfsError::Busy)?;
                table.idle.remove(&(age, id));
            } else {
                record.opens = record
                    .opens
                    .checked_sub(1)
                    .ok_or(VfsError::InvalidArgument)?;
                if record.opens == 0 {
                    if record.retired().is_some() {
                        table.records.remove(&id);
                    } else {
                        record.open_attr = None;
                        table.idle.insert((age, id));
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_handles_evict_idle_entries_and_never_reissue_ids() -> VfsResult<()> {
        let fs = ExportFs::new(Arc::new(MemFs::new()), false, false, Duration::ZERO);
        let pinned = fs.handle(Object::Dir(1))?;
        fs.pin(pinned, true)?;
        let idle = fs.handle(Object::Dir(2))?;
        for owner in 3..=(MAX_HANDLES as u64 + 1) {
            fs.handle(Object::Dir(owner))?;
        }
        assert_eq!(fs.handles.lock().unwrap().records.len(), MAX_HANDLES);
        assert_eq!(fs.object(idle), Err(VfsError::Stale));
        assert_ne!(fs.handle(Object::Dir(2))?, idle);
        assert_eq!(fs.object(pinned)?, Object::Dir(1));
        fs.pin(pinned, false)?;
        Ok(())
    }

    #[test]
    fn indirect_root_id_is_never_allocated() -> VfsResult<()> {
        let mut table = Handles::default();
        let root = FIRST_INDIRECT;
        assert_ne!(table.intern(root, Object::Dir(root))?, root);
        Ok(())
    }
}
