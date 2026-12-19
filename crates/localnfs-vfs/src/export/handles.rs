use super::*;
use std::collections::{BTreeMap, HashMap};

// Backend IDs are opaque u64s (including NTFS sequence numbers). Escape real
// IDs in the synthetic range too, so even a future collision can never make
// an old handle refer to an unrelated backend file.
const FIRST_INDIRECT: FileId = 0xffff_ffff_0000_0000;
// CLOSE only releases an OPEN stateid. Clients can keep a filehandle
// until the object disappears. Bound admission instead of evicting a live
// identity. Each bounded component string is shared by both indexes.
const MAX_IDENTITIES: usize = 524_288;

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
    object: Arc<Object>,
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
    limit: usize,
    // Keep one owner's attributes adjacent for reconciling a listing without
    // scanning handles from unrelated files on every GETATTR(named_attr).
    ids: BTreeMap<Arc<Object>, FileId>,
    records: HashMap<FileId, Record>,
}

impl Default for Handles {
    fn default() -> Self {
        Self {
            next: FIRST_INDIRECT,
            limit: MAX_IDENTITIES,
            ids: BTreeMap::new(),
            records: HashMap::new(),
        }
    }
}

impl Handles {
    fn live(&mut self, id: FileId) -> VfsResult<&mut Record> {
        let record = self.records.get_mut(&id).ok_or(VfsError::Stale)?;
        if record.retired().is_some() {
            return Err(VfsError::Stale);
        }
        Ok(record)
    }

    fn intern(&mut self, root: FileId, object: Object) -> VfsResult<FileId> {
        if let Some(&id) = self.ids.get(&object) {
            return Ok(id);
        }
        if self.records.len() >= self.limit {
            return Err(VfsError::Busy);
        }
        // Never recycle a deleted ID.
        if self.next == root {
            self.next = self.next.checked_add(1).ok_or(VfsError::NoSpace)?;
        }
        let id = self.next;
        self.next = id.checked_add(1).ok_or(VfsError::NoSpace)?;
        let object = Arc::new(object);
        self.ids.insert(object.clone(), id);
        self.records.insert(
            id,
            Record {
                object,
                opens: 0,
                open_attr: None,
            },
        );
        Ok(id)
    }

    pub(super) fn forget(&mut self, object: &Object) {
        if let Some(id) = self.ids.remove(object) {
            let record = self.records.get_mut(&id).unwrap();
            if let Some(attr) = &mut record.open_attr {
                attr.nlink = 0;
            } else {
                self.records.remove(&id);
            }
        }
    }

    // Only called after the backend confirms a last-link unlink. Aliases,
    // retained links and failed or ambiguous mutations keep their identities.
    pub(super) fn forget_owner(&mut self, owner: FileId) {
        if self.ids.is_empty() {
            return;
        }
        self.forget(&Object::Dir(owner));
        if owner >= FIRST_INDIRECT {
            self.forget(&Object::Real(owner));
        }
        let keys: Vec<_> = self.attrs(owner).cloned().collect();
        for key in keys {
            self.forget(&key);
        }
    }

    pub(super) fn rename(&mut self, source: &Object, target: Object) {
        debug_assert_ne!(source, &target);
        self.forget(&target);
        if let Some(id) = self.ids.remove(source) {
            let target = Arc::new(target);
            self.records.get_mut(&id).unwrap().object = target.clone();
            self.ids.insert(target, id);
        }
    }

    fn attrs(&self, owner: FileId) -> impl Iterator<Item = &Object> {
        self.ids
            .range::<Object, _>(Object::Attr(owner, String::new())..)
            .map(|(key, _)| key.as_ref())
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
        let record = self.live(id)?;
        record.opens = record.opens.checked_add(1).ok_or(VfsError::Busy)?;
        record.open_attr = Some(Box::new(attr));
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
            Ok(self
                .handles
                .lock()
                .unwrap()
                .live(id)?
                .object
                .as_ref()
                .clone())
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
            if open {
                record.opens = record.opens.checked_add(1).ok_or(VfsError::Busy)?;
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
    fn closed_handles_survive_unrelated_copies_until_last_unlink() -> VfsResult<()> {
        let fs = ExportFs::new(Arc::new(MemFs::new()), false, false, Duration::ZERO);
        let directory = fs.handle(Object::Dir(1))?;
        let stream = Object::Attr(1, "com.example.tag".into());
        let id = fs.handle(stream.clone())?;
        fs.pin(id, true)?;
        fs.pin(id, false)?;
        for owner in 2..=20_177 {
            fs.handle(Object::Dir(owner))?;
            fs.handle(Object::Attr(owner, "com.example.tag".into()))?;
        }
        assert_eq!(fs.object(directory)?, Object::Dir(1));
        assert_eq!(fs.object(id)?, stream);
        assert_eq!(fs.handle(stream.clone())?, id);
        fs.handles.lock().unwrap().forget_owner(1);
        assert_eq!(fs.object(directory), Err(VfsError::Stale));
        assert_eq!(fs.object(id), Err(VfsError::Stale));
        assert_ne!(fs.handle(stream)?, id);
        Ok(())
    }

    #[test]
    fn full_table_refuses_new_names_without_breaking_issued_handles() -> VfsResult<()> {
        let mut table = Handles {
            limit: 2,
            ..Handles::default()
        };
        let first = table.intern(1, Object::Dir(2))?;
        let second = table.intern(1, Object::Dir(3))?;
        assert_eq!(table.intern(1, Object::Dir(4)), Err(VfsError::Busy));
        assert_eq!(table.intern(1, Object::Dir(2))?, first);
        table.forget_owner(2);
        assert_ne!(table.intern(1, Object::Dir(4))?, first);
        assert_eq!(table.intern(1, Object::Dir(3))?, second);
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
