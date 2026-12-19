//! Legacy companions are resolved by real backend identity under the export
//! lock. Never pass a synthetic handle to the backend or derive a path from
//! the contents of a sidecar.
use crate::*;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    sync::{Arc, Mutex},
};
use unicode_normalization::UnicodeNormalization;

mod archive;
mod codec;
mod convert;
mod namespace;

const MAX_LOCATIONS: usize = 8192;
const MAX_TRANSFERS: usize = 4096;
const MAX_DIRS: usize = 1024;
const MAX_PAGES: usize = 512;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Path {
    dir: FileId,
    name: Arc<str>,
}

impl Path {
    pub(crate) fn new(dir: FileId, name: &str) -> Self {
        Self {
            dir,
            name: name.into(),
        }
    }

    fn side(&self) -> VfsResult<Self> {
        let name = format!("._{}", self.name);
        validate_name(&name)?;
        Ok(Self::new(self.dir, &name))
    }

    fn base(&self) -> Option<Self> {
        let name = self.name.strip_prefix("._")?;
        validate_name(name).ok()?;
        Some(Self::new(self.dir, name))
    }

    async fn lookup(&self, fs: &impl Vfs) -> VfsResult<Option<FileId>> {
        match fs.lookup(self.dir, &self.name).await {
            Ok(id) => Ok(Some(id)),
            Err(VfsError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn verify(&self, fs: &impl Vfs, id: FileId) -> VfsResult<()> {
        if self.lookup(fs).await? == Some(id) {
            Ok(())
        } else {
            Err(VfsError::Stale)
        }
    }
}

/// Recent paths are hints for ID-only operations. Never lose the ability to
/// find a companion because of eviction. A directory miss is valid only on
/// an exclusive backend, and is invalidated *before* introducing a ._ name.
#[derive(Default)]
struct Index {
    recent: HashMap<FileId, (Path, bool)>,
    previous: HashMap<FileId, (Path, bool)>,
    candidates: HashMap<FileId, bool>,
    staged: HashMap<FileId, Path>,
}

pub(crate) struct Legacy<F> {
    fs: Arc<F>,
    index: Mutex<Index>,
}

pub(crate) struct Side {
    id: FileId,
    path: Path,
    attrs: codec::Entries,
}

impl Side {
    pub(crate) fn has_attrs(&self) -> bool {
        !self.attrs.is_empty()
    }

    pub(crate) fn range(&self, name: &str) -> Option<Range<usize>> {
        self.attrs.get(name).cloned()
    }

    pub(crate) async fn read(&self, fs: &impl Vfs, range: Range<usize>) -> VfsResult<Vec<u8>> {
        bytes(fs, self.id, range).await
    }

    /// A collision must be resolved by a person, never by timestamps,
    /// enumeration order, or silently preferring one storage format.
    pub(crate) async fn missing<'a>(
        &'a self,
        fs: &impl Vfs,
        owner: FileId,
        names: &[String],
    ) -> VfsResult<Vec<&'a String>> {
        if names.len() > codec::MAX_KEYS + 2 {
            return Err(VfsError::FileTooBig);
        }
        let native: HashSet<_> = names.iter().map(|n| n.nfc().collect::<String>()).collect();
        let mut extra = Vec::new();
        for (name, range) in &self.attrs {
            if native.contains(&name.nfc().collect::<String>()) {
                if !names.contains(name)
                    || fs.xattr_size(owner, name).await? != range.len() as u64
                    || fs.getxattr(owner, name).await? != self.read(fs, range.clone()).await?
                {
                    return Err(VfsError::AlreadyExists);
                }
            } else {
                extra.push(name);
            }
        }
        Ok(extra)
    }
}

async fn bytes(fs: &impl Vfs, id: FileId, range: Range<usize>) -> VfsResult<Vec<u8>> {
    let mut out = Vec::with_capacity(range.len());
    let mut offset = range.start;
    let mut transfers = 0;
    while offset < range.end {
        transfers += 1;
        if transfers > MAX_TRANSFERS {
            return Err(VfsError::Busy);
        }
        let count = (range.end - offset).min(MAX_IO);
        let (part, eof) = fs.read(id, offset as u64, count as u32).await?;
        if part.is_empty() || part.len() > count || (eof && offset + part.len() < range.end) {
            return Err(VfsError::Io("short or invalid AppleDouble read".into()));
        }
        offset += part.len();
        out.extend_from_slice(&part);
    }
    Ok(out)
}

impl<F: Vfs> Legacy<F> {
    pub(crate) fn new(fs: Arc<F>) -> Self {
        Self {
            fs,
            index: Mutex::default(),
        }
    }

    pub(crate) fn observe(&self, id: FileId, dir: FileId, name: &str, exact: bool) {
        let mut index = self.index.lock().unwrap();
        // Never discard the prefix of a READDIR page while inserting its
        // suffix. READDIR_ATTRS will shortly ask about *all* those IDs.
        if index.recent.len() == MAX_LOCATIONS {
            let Index {
                recent, previous, ..
            } = &mut *index;
            previous.clear();
            std::mem::swap(recent, previous);
        }
        let old = index
            .recent
            .remove(&id)
            .or_else(|| index.previous.remove(&id));
        let entry = match old {
            Some(old) if !exact && old.1 => old,
            _ => (Path::new(dir, name), exact),
        };
        index.recent.insert(id, entry);
    }

    pub(crate) fn forget(&self, id: FileId) {
        let mut index = self.index.lock().unwrap();
        index.recent.remove(&id);
        index.previous.remove(&id);
    }

    fn mark(&self, dir: FileId, present: bool) {
        let mut index = self.index.lock().unwrap();
        if index.candidates.len() == MAX_DIRS {
            index.candidates.clear();
        }
        index.candidates.insert(dir, present);
    }

    async fn scan(&self, dir: FileId, id: Option<FileId>) -> VfsResult<Option<Path>> {
        let mut cookie = 0;
        let mut seen = HashSet::new();
        for _ in 0..MAX_PAGES {
            let (entries, eof) = self.fs.readdir(dir, cookie, 4096).await?;
            let mut found = None;
            for entry in entries {
                cookie = entry.cookie;
                let candidate = entry.name.starts_with("._");
                if candidate || id == Some(entry.id) {
                    validate_name(&entry.name)?;
                    // Keep this page's other exact companion spellings too.
                    // Hidden companions often arrive together in a long run.
                    self.observe(entry.id, dir, &entry.name, true);
                    if found.is_none() && (id.is_none() || id == Some(entry.id)) {
                        found = Some(Path::new(dir, &entry.name));
                    }
                }
            }
            if found.is_some() {
                return Ok(found);
            }
            if eof {
                return Ok(None);
            }
            if cookie < 3 || !seen.insert(cookie) {
                return Err(VfsError::BadCookie);
            }
        }
        Err(VfsError::Busy)
    }

    // Avoid an extra lookup for every GETATTR and every row of READDIR.
    // On an unusually large directory fall back to direct companion probes.
    pub(crate) async fn possible(&self, dir: FileId) -> VfsResult<bool> {
        if let Some(present) = self.index.lock().unwrap().candidates.get(&dir) {
            return Ok(*present);
        }
        let present = match self.scan(dir, None).await {
            Ok(found) => found.is_some(),
            Err(VfsError::Busy) => true,
            Err(e) => return Err(e),
        };
        self.mark(dir, present);
        Ok(present)
    }

    async fn location(&self, id: FileId, exact: bool) -> VfsResult<Option<Path>> {
        if id == self.fs.root_id() {
            return Ok(None);
        }
        let hint = {
            let index = self.index.lock().unwrap();
            index
                .recent
                .get(&id)
                .or_else(|| index.previous.get(&id))
                .cloned()
        };
        let dir = match hint {
            Some((path, known)) if !exact || known => return Ok(Some(path)),
            Some((path, _)) => path.dir,
            None => {
                if self.fs.getattr(id).await?.nlink == 0 {
                    return Ok(None);
                }
                self.fs.parent_of(id).await?
            }
        };
        if !exact && !self.possible(dir).await? {
            return Ok(None);
        }
        self.scan(dir, Some(id))
            .await?
            .ok_or(VfsError::Stale)
            .map(Some)
    }

    async fn probe(&self, path: &Path) -> VfsResult<Option<Side>> {
        let Some(id) = path.lookup(&*self.fs).await? else {
            return Ok(None);
        };
        let attr = self.fs.getattr(id).await?;
        if attr.file_type != FileType::Regular || attr.size < 4 {
            return Ok(None);
        }
        let first = bytes(&*self.fs, id, 0..attr.size.min(50) as usize).await?;
        if !first.starts_with(codec::MAGIC) {
            return Ok(None);
        }
        let (size, mut fork) = codec::split(&first, attr.size)?;
        if attr.nlink != 1 {
            return Err(VfsError::Unsupported);
        }
        let header = bytes(&*self.fs, id, 0..size).await?;
        if fork == codec::BLANK_LEN
            && bytes(&*self.fs, id, size..size + fork).await? == codec::blank_fork()
        {
            fork = 0;
        }
        let attrs = codec::parse(&header, fork)?;
        let stored = self.location(id, true).await?.ok_or(VfsError::Stale)?;
        if stored.dir != path.dir || stored.base().is_none() {
            return Err(VfsError::Stale);
        }
        stored.verify(&*self.fs, id).await?;
        Ok(Some(Side {
            id,
            path: stored,
            attrs,
        }))
    }

    async fn check_owner(&self, id: FileId) -> VfsResult<()> {
        let attr = self.fs.getattr(id).await?;
        match attr.file_type {
            FileType::Regular if attr.nlink == 1 => Ok(()),
            FileType::Directory => Ok(()),
            _ => Err(VfsError::Unsupported),
        }
    }

    pub(crate) async fn at(&self, owner: FileId, path: &Path) -> VfsResult<Option<Side>> {
        if path.name.starts_with("._") || !self.possible(path.dir).await? {
            return Ok(None);
        }
        let side = match path.side() {
            Ok(side) => side,
            Err(_) => {
                // A decomposed alias may exceed the NTFS limit even when
                // the stored owner and its actual companion do not.
                let stored = self.location(owner, true).await?.ok_or(VfsError::Stale)?;
                let Ok(side) = stored.side() else {
                    return Ok(None);
                };
                side
            }
        };
        let Some(file) = self.probe(&side).await? else {
            return Ok(None);
        };
        // Re-resolve the *stored* sidecar spelling. A case or NFC alias of
        // another file must never attach it to the supplied owner.
        file.path
            .base()
            .ok_or(VfsError::InvalidArgument)?
            .verify(&*self.fs, owner)
            .await?;
        self.check_owner(owner).await?;
        Ok(Some(file))
    }

    pub(crate) async fn side(&self, id: FileId) -> VfsResult<Option<Side>> {
        let Some(path) = self.location(id, false).await? else {
            return Ok(None);
        };
        self.at(id, &path).await
    }
}
