use super::*;
use std::{
    collections::{BTreeMap, HashMap},
    time::Instant,
};

const MAX_ENTRIES: usize = 4096;

struct Entry<V> {
    started: Instant,
    age: u64,
    value: V,
}

/// One bounded recency record per entry. Hits move the key without cloning
/// the name, and never extend the entry's TTL.
#[derive(Default)]
struct Order<K> {
    clock: u64,
    keys: BTreeMap<u64, K>,
    // A newer snapshot can itself be evicted before an older read returns.
    newest_evicted: Option<Instant>,
}

impl<K> Order<K> {
    fn insert(&mut self, key: K) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.keys.insert(self.clock, key);
        self.clock
    }

    fn touch(&mut self, age: &mut u64) {
        if *age == self.clock {
            return;
        }
        let key = self.keys.remove(age).unwrap();
        *age = self.insert(key);
    }

    fn evicted(&mut self, started: Instant) {
        self.newest_evicted = self.newest_evicted.max(Some(started));
    }

    fn accepts(&self, started: Instant) -> bool {
        self.newest_evicted.is_none_or(|at| at < started)
    }
}

#[derive(Default)]
struct Directory {
    names: HashMap<Arc<str>, Entry<FileId>>,
    invalidated: u64,
}

#[derive(Default)]
struct Aliases {
    count: usize,
    invalidated: u64,
}

struct CachedMetadata {
    file: (FileAttr, Option<Timestamp>),
    named: Option<bool>,
}

#[derive(Default)]
pub(super) struct Cache {
    generation: u64,
    changing: usize,
    attr_generation: u64,
    attrs_invalidated: u64,
    // The named-attribute bit shares its owner's TTL, generation and eviction.
    attrs: HashMap<FileId, Entry<CachedMetadata>>,
    attr_order: Order<FileId>,
    directories: HashMap<FileId, Directory>,
    name_order: Order<(FileId, Arc<str>)>,
    // Use the backend's actual identity, not guessed case folding or NFC.
    // Each group lives only while it has at least one cached spelling.
    aliases: HashMap<(FileId, FileId), Aliases>,
}

impl Cache {
    fn invalidate_attr(&mut self, id: FileId) {
        if let Some(entry) = self.attrs.remove(&id) {
            self.attr_order.keys.remove(&entry.age);
        }
    }

    fn invalidate_dir(&mut self, parent: FileId) {
        if let Some(dir) = self.directories.get_mut(&parent) {
            dir.invalidated = self.name_order.clock;
        }
    }

    fn invalidate_aliases(&mut self, parent: FileId, id: FileId) {
        if let Some(group) = self.aliases.get_mut(&(parent, id)) {
            group.invalidated = self.name_order.clock;
        }
    }

    fn lookup(&mut self, parent: FileId, name: &str, ttl: Duration) -> Option<FileId> {
        let dir = self.directories.get_mut(&parent)?;
        let entry = dir.names.get_mut(name)?;
        if entry.age <= dir.invalidated
            || entry.age <= self.aliases[&(parent, entry.value)].invalidated
            || entry.started.elapsed() >= ttl
        {
            return None;
        }
        self.name_order.touch(&mut entry.age);
        Some(entry.value)
    }

    fn remove_name(&mut self, parent: FileId, name: &str) -> Option<Entry<FileId>> {
        let dir = self.directories.get_mut(&parent)?;
        let entry = dir.names.remove(name)?;
        if dir.names.is_empty() {
            self.directories.remove(&parent);
        } else if dir.names.capacity() > 32 && dir.names.capacity() > 4 * dir.names.len() {
            // A previously hot directory can wind down to a single entry.
            dir.names.shrink_to_fit();
        }
        self.name_order.keys.remove(&entry.age);
        let key = (parent, entry.value);
        let group = self.aliases.get_mut(&key).unwrap();
        group.count -= 1;
        if group.count == 0 {
            self.aliases.remove(&key);
        }
        Some(entry)
    }

    fn insert_name(&mut self, parent: FileId, name: &str, value: FileId, started: Instant) {
        self.remove_name(parent, name);
        if self.name_order.keys.len() == MAX_ENTRIES {
            let (dir, victim) = self.name_order.keys.first_key_value().unwrap().1.clone();
            let evicted = self.remove_name(dir, &victim).unwrap();
            self.name_order.evicted(evicted.started);
        }
        let name: Arc<str> = name.into();
        let age = self.name_order.insert((parent, name.clone()));
        self.directories.entry(parent).or_default().names.insert(
            name,
            Entry {
                started,
                age,
                value,
            },
        );
        self.aliases.entry((parent, value)).or_default().count += 1;
    }
}

/// Only a volume teardown invalidates everything. Retain the generations so
/// reads that started before teardown cannot publish their snapshots later.
pub(super) struct Invalidate<'a>(pub &'a Mutex<Cache>);

impl Drop for Invalidate<'_> {
    fn drop(&mut self) {
        let mut cache = self.0.lock().unwrap();
        *cache = Cache {
            generation: cache.generation.wrapping_add(1),
            attr_generation: cache.attr_generation.wrapping_add(1),
            changing: cache.changing,
            ..Cache::default()
        };
    }
}

/// Drop guards also run after partial writes, errors and cancellation. No
/// cache lock is held across backend I/O.
pub(super) struct InvalidateAttr<'a>(pub &'a Mutex<Cache>, pub FileId);

impl Drop for InvalidateAttr<'_> {
    fn drop(&mut self) {
        let mut cache = self.0.lock().unwrap();
        cache.attr_generation = cache.attr_generation.wrapping_add(1);
        cache.invalidate_attr(self.1);
    }
}

struct Endpoint<'a> {
    parent: FileId,
    name: &'a str,
    id: Option<FileId>,
}

pub(super) struct NamespaceChange<'a> {
    cache: &'a Mutex<Cache>,
    generation: u64,
    source: Endpoint<'a>,
    dest: Option<Endpoint<'a>>,
    root: Option<FileId>,
    uncertain: bool,
}

impl NamespaceChange<'_> {
    pub(super) fn removed(&mut self, scope: &RemoveScope) {
        if matches!(scope, RemoveScope::Single { .. }) {
            // A root-level unlink still invalidates source.parent below.
            self.root = None;
        }
    }
}

impl Drop for NamespaceChange<'_> {
    fn drop(&mut self) {
        let mut cache = self.cache.lock().unwrap();
        cache.changing -= 1;
        // Concurrent namespace writers can replace either preimage between
        // lookup and dispatch. Never trust those IDs when operations overlap.
        let uncertain = self.uncertain || cache.changing > 0 || self.generation != cache.generation;
        cache.generation = cache.generation.wrapping_add(1);
        cache.attr_generation = cache.attr_generation.wrapping_add(1);
        if uncertain {
            // Logical eviction is constant time even on a backend without
            // reliable lookup. Stale slots are reclaimed by the usual LRU.
            cache.attrs_invalidated = cache.attr_order.clock;
        }
        if let Some(root) = self.root {
            // NTFS can create an internal backup link during unlink/replace.
            cache.invalidate_attr(root);
        }
        for end in std::iter::once(&self.source).chain(&self.dest) {
            cache.invalidate_attr(end.parent);
            if uncertain {
                cache.invalidate_dir(end.parent);
            } else {
                // A concurrent lookup may have seen a new binding before
                // the writer returned. Fence its aliases and metadata too.
                if let Some(cached) = cache.remove_name(end.parent, end.name) {
                    if Some(cached.value) != end.id {
                        cache.invalidate_attr(cached.value);
                        cache.invalidate_aliases(end.parent, cached.value);
                    }
                }
                if let Some(id) = end.id {
                    cache.invalidate_attr(id);
                    cache.invalidate_aliases(end.parent, id);
                }
            }
        }
    }
}

impl<F: Vfs> ExportFs<F> {
    pub(super) fn attr_change(&self, id: FileId) -> Option<InvalidateAttr<'_>> {
        (!self.cache_ttl.is_zero()).then(|| InvalidateAttr(&self.cache, id))
    }

    pub(super) fn atime_change(&self, id: FileId) -> Option<InvalidateAttr<'_>> {
        if self.inner.reads_update_atime() {
            self.attr_change(id)
        } else {
            None
        }
    }

    pub(super) fn adding<'a>(
        &'a self,
        parent: FileId,
        name: &'a str,
        id: Option<FileId>,
    ) -> Option<NamespaceChange<'a>> {
        if self.cache_ttl.is_zero() {
            return None;
        }
        let mut cache = self.cache.lock().unwrap();
        cache.changing += 1;
        Some(NamespaceChange {
            cache: &self.cache,
            generation: cache.generation,
            source: Endpoint { parent, name, id },
            dest: None,
            root: None,
            uncertain: false,
        })
    }

    /// GETATTR may have arrived via READDIR, a file handle, or an alternate
    /// spelling. Resolve cold preimages only if there is cache state to protect.
    /// A failed probe must never prevent an otherwise valid mutation.
    pub(super) async fn replacing<'a>(
        &'a self,
        parent: FileId,
        name: &'a str,
        dest: Option<(FileId, &'a str)>,
    ) -> Option<NamespaceChange<'a>> {
        let mut change = self.adding(parent, name, None)?;
        change.root = Some(self.root_id());
        change.dest = dest.map(|(parent, name)| Endpoint {
            parent,
            name,
            id: None,
        });
        for (index, end) in std::iter::once(&mut change.source)
            .chain(&mut change.dest)
            .enumerate()
        {
            {
                let mut cache = self.cache.lock().unwrap();
                end.id = cache.lookup(end.parent, end.name, self.cache_ttl);
                if end.id.is_some() {
                    continue;
                }
                if (cache.attrs.is_empty() || cache.attrs_invalidated == cache.attr_order.clock)
                    && !cache.directories.contains_key(&end.parent)
                {
                    // An overlapping reader might populate it before drop.
                    change.uncertain = true;
                    break;
                }
            }
            match self.inner.lookup(end.parent, end.name).await {
                Ok(id) => end.id = Some(id),
                Err(VfsError::NotFound) if index == 1 => (),
                Err(_) => {
                    change.uncertain = true;
                    break;
                }
            }
        }
        Some(change)
    }

    pub(super) async fn cached_attr(&self, id: FileId) -> VfsResult<(FileAttr, Option<Timestamp>)> {
        if self.cache_ttl.is_zero() {
            return self.inner.getattr_with_birthtime(id).await;
        }
        let generation = {
            let mut cache = self.cache.lock().unwrap();
            let Cache {
                attrs,
                attr_order,
                attrs_invalidated,
                ..
            } = &mut *cache;
            if let Some(entry) = attrs.get_mut(&id) {
                if entry.age > *attrs_invalidated && entry.started.elapsed() < self.cache_ttl {
                    attr_order.touch(&mut entry.age);
                    return Ok(entry.value.file.clone());
                }
            }
            cache.attr_generation
        };
        let started = Instant::now();
        let attr = self.inner.getattr_with_birthtime(id).await?;
        let mut cache = self.cache.lock().unwrap();
        if cache.attr_generation == generation
            && started.elapsed() < self.cache_ttl
            && cache.attr_order.accepts(started)
            && cache
                .attrs
                .get(&id)
                .is_none_or(|entry| entry.started <= started)
        {
            cache.invalidate_attr(id);
            if cache.attrs.len() == MAX_ENTRIES {
                let (_, victim) = cache.attr_order.keys.pop_first().unwrap();
                let evicted = cache.attrs.remove(&victim).unwrap();
                cache.attr_order.evicted(evicted.started);
            }
            let age = cache.attr_order.insert(id);
            cache.attrs.insert(
                id,
                Entry {
                    started,
                    age,
                    value: CachedMetadata {
                        file: attr.clone(),
                        named: None,
                    },
                },
            );
        }
        Ok(attr)
    }

    pub(super) async fn cached_named(&self, id: FileId) -> VfsResult<bool> {
        if self.cache_ttl.is_zero() {
            return self.inner.has_xattrs(id).await;
        }
        let generation = {
            let cache = self.cache.lock().unwrap();
            if let Some(entry) = cache.attrs.get(&id) {
                if entry.age > cache.attrs_invalidated && entry.started.elapsed() < self.cache_ttl {
                    if let Some(named) = entry.value.named {
                        return Ok(named);
                    }
                }
            }
            cache.attr_generation
        };
        let start = Instant::now();
        let named = self.inner.has_xattrs(id).await?;
        let mut cache = self.cache.lock().unwrap();
        if cache.attr_generation == generation {
            if let Some(entry) = cache.attrs.get_mut(&id) {
                if entry.started <= start {
                    entry.value.named = Some(named);
                }
            }
        }
        Ok(named)
    }

    pub(super) async fn cached_lookup(&self, parent: FileId, name: &str) -> VfsResult<FileId> {
        if self.cache_ttl.is_zero() {
            return self.inner.lookup(parent, name).await;
        }
        let generation = {
            let mut cache = self.cache.lock().unwrap();
            if let Some(id) = cache.lookup(parent, name, self.cache_ttl) {
                return Ok(id);
            }
            cache.generation
        };
        let started = Instant::now();
        let id = self.inner.lookup(parent, name).await?;
        let mut cache = self.cache.lock().unwrap();
        if cache.generation == generation
            && started.elapsed() < self.cache_ttl
            && cache.name_order.accepts(started)
            && cache
                .directories
                .get(&parent)
                .and_then(|dir| dir.names.get(name))
                .is_none_or(|entry| entry.started <= started)
        {
            cache.insert_name(parent, name, id, started);
        }
        Ok(id)
    }
}
