//! Host-side redo for direct NTFS deletes. The protected file is opened by
//! the broker, never by device-supplied pathname. Only the live writer may
//! submit device writes. A restarted worker can only overlay validated pages
//! on read-only reads. A log is never an instruction to modify a device.
mod portable;
use std::{
    cell::Cell,
    collections::BTreeMap,
    ffi::c_void,
    fs::File,
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{FileExt, MetadataExt},
    },
    panic::{catch_unwind, AssertUnwindSafe},
};

const MAGIC: &[u8; 8] = b"LNFSD21\0";
const ALIGN: usize = 4096;
const MAX_FRAME: usize = 4 << 20;
const MAX_LOG: usize = 16 << 20;
const MAX_DATA: usize = 1 << 20;
const HEADER: usize = 8 + 8 + 32 + 32 + 8;
type Hash = [u8; 32];
unsafe extern "C" {
    fn CC_SHA256(data: *const c_void, len: u32, out: *mut u8) -> *mut u8;
}
fn digest(data: &[u8]) -> Hash {
    let mut hash = [0; 32];
    // SAFETY: all inputs are bounded, initialized slices, output is 32 bytes.
    unsafe {
        CC_SHA256(
            data.as_ptr().cast(),
            data.len().try_into().unwrap(),
            hash.as_mut_ptr(),
        );
    }
    hash
}
fn require(ok: bool) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::Error::other("invalid delete journal or media mismatch"))
    }
}
fn flush(f: &File) -> io::Result<()> {
    // No fsync fallback on the log: the on-host record must survive a power cut.
    if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_FULLFSYNC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
struct Sector {
    before: Vec<u8>,
    after: Vec<u8>,
}

pub(crate) struct Journal {
    log: Option<File>,
    mirror: Option<portable::Mirror>,
    recovered: Option<Vec<u8>>,
    block: usize,
    limit: u64,
    identity: Hash,
    owner: u32,
    chain: Hash,
    cursor: usize,
    pages: BTreeMap<u64, Sector>,
    pending: BTreeMap<u64, Sector>,
    // Only in-memory hints for ordering writes already staged by NTFS.
    release: BTreeMap<u64, (u64, bool)>,
    fences: Cell<(u64, u64)>,
}

impl Journal {
    pub fn new(log: File, source: &File, ro: bool, owner: u32) -> io::Result<Box<Self>> {
        let meta = log.metadata()?;
        let device = source.metadata()?;
        let flags = unsafe { libc::fcntl(log.as_raw_fd(), libc::F_GETFL) };
        require(
            meta.is_file()
                && meta.nlink() == 1
                && meta.mode() & 0o077 == 0
                && (meta.dev(), meta.ino()) != (device.dev(), device.ino())
                && flags >= 0
                && flags & (libc::O_APPEND | libc::O_ACCMODE)
                    == if ro { libc::O_RDONLY } else { libc::O_RDWR },
        )?;
        if unsafe { libc::flock(log.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Box::new(Self {
            log: Some(log),
            mirror: None,
            recovered: None,
            block: 0,
            limit: 0,
            identity: [0; 32],
            owner,
            chain: [0; 32],
            cursor: 0,
            pages: BTreeMap::new(),
            pending: BTreeMap::new(),
            release: BTreeMap::new(),
            fences: Cell::default(),
        }))
    }

    fn open(&mut self, src: &File, sector: usize, limit: u64, ro: bool) -> io::Result<()> {
        require(matches!(sector, 512 | 1024 | 2048 | 4096) && limit.is_multiple_of(sector as u64))?;
        self.block = sector;
        self.limit = limit;
        let recovery = self
            .recovered
            .take()
            .map(|bytes| portable::decode(&bytes))
            .transpose()?;
        if let Some((owner, _, _)) = &recovery {
            require(ro)?;
            self.owner = *owner;
        }
        let mut boot = vec![0; 4096];
        src.read_exact_at(&mut boot, 0)?;
        boot.extend_from_slice(&limit.to_le_bytes());
        boot.extend_from_slice(&(sector as u64).to_le_bytes());
        boot.extend(self.owner.to_le_bytes());
        self.identity = digest(&boot);
        if let Some((_, chain, data)) = recovery {
            self.replay(src, &data)?;
            return require(self.chain == chain);
        }
        let log = self
            .log
            .as_ref()
            .ok_or_else(|| io::Error::other("missing log"))?;
        let size = log.metadata()?.len();
        if size == 0 {
            return Ok(());
        }
        require(ro && size <= MAX_LOG as u64)?;
        let mut data = vec![0; size as usize];
        log.read_exact_at(&mut data, 0)?;
        self.replay(src, &data)
    }

    fn range(&self, offset: u64, n: usize) -> io::Result<()> {
        require(
            offset >= 4096
                && offset.is_multiple_of(self.block as u64)
                && n.is_multiple_of(self.block)
                && offset
                    .checked_add(n as u64)
                    .is_some_and(|end| end <= self.limit),
        )
    }

    fn mark(&mut self, start: u64, n: usize, bitmap: bool) -> io::Result<()> {
        self.range(start, n)?;
        require(n > 0 && self.release.len() < 65536)?;
        let end = start + n as u64;
        if let Some(&prior) = self.release.get(&start) {
            return require(prior == (end, bitmap));
        }
        require(
            self.release
                .range(..start)
                .next_back()
                .is_none_or(|(_, &(stop, _))| stop <= start)
                && self.release.range(start..end).next().is_none(),
        )?;
        self.release.insert(start, (end, bitmap));
        Ok(())
    }

    fn covered(&self, off: u64, data: &mut [u8]) -> io::Result<bool> {
        require(off.is_multiple_of(self.block as u64) && data.len().is_multiple_of(self.block))?;
        for (i, out) in data.chunks_exact_mut(self.block).enumerate() {
            let at = off + (i * self.block) as u64;
            let Some(s) = self.pages.get(&at).or_else(|| self.pending.get(&at)) else {
                return Ok(false);
            };
            out.copy_from_slice(&s.after);
        }
        Ok(true)
    }

    fn stage(&mut self, src: &File, off: u64, data: &[u8]) -> io::Result<()> {
        self.range(off, data.len())?;
        // One contiguous read for a native transfer, even on 512-byte media.
        let mut base = Vec::new();
        for (i, chunk) in data.chunks_exact(self.block).enumerate() {
            let pos = off + (i * self.block) as u64;
            if let Some(page) = self.pages.get_mut(&pos) {
                page.after.copy_from_slice(chunk);
            } else {
                require(self.pages.len() < MAX_DATA / self.block)?;
                if base.is_empty() {
                    base.resize(data.len(), 0);
                    if !self.covered(off, &mut base)? {
                        src.read_exact_at(&mut base, off)?;
                        self.overlay(off, &mut base)?;
                    }
                }
                let before = base[i * self.block..(i + 1) * self.block].to_vec();
                self.pages.insert(
                    pos,
                    Sector {
                        before,
                        after: chunk.to_vec(),
                    },
                );
            }
        }
        Ok(())
    }

    fn overlay(&self, off: u64, data: &mut [u8]) -> io::Result<()> {
        require(off.is_multiple_of(self.block as u64) && data.len().is_multiple_of(self.block))?;
        let range = off..off + data.len() as u64;
        for (&pos, entry) in self
            .pending
            .range(range.clone())
            .chain(self.pages.range(range))
        {
            let start = (pos - off) as usize;
            data[start..start + self.block].copy_from_slice(&entry.after);
        }
        Ok(())
    }

    fn encode(&self) -> io::Result<(Vec<u8>, Hash)> {
        let len = (HEADER + self.pages.len() * (8 + 2 * self.block) + 32).next_multiple_of(ALIGN);
        require(!self.pages.is_empty() && len <= MAX_FRAME && self.cursor + 2 * len <= MAX_LOG)?;
        let mut frame = Vec::with_capacity(len);
        frame.extend(MAGIC);
        frame.extend((len as u64).to_le_bytes());
        frame.extend(self.identity);
        frame.extend(self.chain);
        frame.extend((self.pages.len() as u64).to_le_bytes());
        for (off, s) in &self.pages {
            frame.extend(off.to_le_bytes());
            frame.extend(&s.before);
            frame.extend(&s.after);
        }
        frame.resize(len - 32, 0);
        let hash = digest(&frame);
        frame.extend(hash);
        Ok((frame, hash))
    }

    fn commit(&mut self, src: &File) -> io::Result<usize> {
        // NTFS often rewrites an entire index block with only a few
        // changed sectors. A byte-identical sector needs no I/O or redo.
        self.pages.retain(|_, s| s.before != s.after);
        let (frame, hash) = self.encode()?;
        let mut pair = frame;
        pair.extend_from_within(..);
        let offset = self.cursor as u64;
        #[cfg(test)]
        crate::crash::before_sync("redo_write")
            .map_err(|_| io::Error::other("log write failed"))?;
        let log = self
            .log
            .as_ref()
            .ok_or_else(|| io::Error::other("missing log"))?;
        log.write_all_at(&pair, offset)?;
        #[cfg(test)]
        crate::crash::before_sync("redo_flush")
            .map_err(|_| io::Error::other("log flush failed"))?;
        flush(log)?;
        let mut check = vec![0; pair.len()];
        log.read_exact_at(&mut check, offset)?;
        require(check == pair)?;
        self.cursor += pair.len();
        self.chain = hash;
        #[cfg(test)]
        crate::crash::after_sync("redo_durable");
        if let Some(mirror) = self.mirror.as_mut() {
            mirror.append(src, &pair[..pair.len() / 2], hash, &self.pages)?;
            // Both logs are fully durable and read back. The worker
            // overlays committed pages until the next checkpoint. An
            // intervening non-delete, flush, or shutdown drains them.
            for (off, page) in std::mem::take(&mut self.pages) {
                if let Some(prev) = self.pending.get_mut(&off) {
                    require(prev.after == page.before)?;
                    prev.after = page.after;
                } else {
                    self.pending.insert(off, page);
                }
            }
            return Ok(0);
        }
        let n = self.apply(src, &self.pages)?;
        self.release.clear();
        self.pages.clear();
        Ok(n)
    }

    fn apply(&self, src: &File, pages: &BTreeMap<u64, Sector>) -> io::Result<usize> {
        // Never order by physical offset alone: $Bitmap often precedes
        // the live directory. Only a clear-only bitmap update can wait.
        let mut live = Vec::new();
        let mut free = Vec::new();
        for (&off, s) in pages {
            if s.before == s.after {
                continue;
            }
            let late = match self.release.range(..=off).next_back() {
                Some((_, &(end, bitmap))) if off < end => {
                    if bitmap {
                        let gains = s.before.iter().zip(&s.after).any(|(a, b)| b & !a != 0);
                        let drops = s.before.iter().zip(&s.after).any(|(a, b)| a & !b != 0);
                        // Mixed allocation/release needs a separate reservation
                        // transaction. Never speculate or issue a partial change.
                        require(!(gains && drops))?;
                        drops
                    } else {
                        true
                    }
                }
                _ => false,
            };
            let runs = if late { &mut free } else { &mut live };
            Self::extend_run(runs, off, &s.after);
        }
        require(!live.is_empty())?;
        let mut total = 0;
        let mut check = Vec::new();
        for (namespace, runs) in [(true, live), (false, free)] {
            for (off, bytes) in &runs {
                src.write_all_at(bytes, *off)?;
                total += bytes.len();
                #[cfg(test)]
                crate::crash::after_sync("redo_first_write");
            }
            if namespace {
                #[cfg(test)]
                crate::crash::before_sync("namespace_flush")
                    .map_err(|_| io::Error::other("namespace flush failed"))?;
                let start = std::time::Instant::now();
                let status = portable::Mirror::barrier(src);
                let (count, ns) = self.fences.get();
                self.fences
                    .set((count + 1, ns + start.elapsed().as_nanos() as u64));
                status?;
            }
            for (off, bytes) in runs {
                check.resize(bytes.len(), 0);
                src.read_exact_at(&mut check, off)?;
                #[cfg(test)]
                if namespace && crate::crash::before_sync("namespace_readback").is_err() {
                    check[0] ^= 1;
                }
                require(check == bytes)?;
            }
            #[cfg(test)]
            if namespace {
                crate::crash::after_sync("namespace_durable");
            }
        }
        #[cfg(test)]
        crate::crash::after_sync("redo_applied");
        Ok(total)
    }

    fn extend_run(runs: &mut Vec<(u64, Vec<u8>)>, off: u64, data: &[u8]) {
        if let Some((start, bytes)) = runs.last_mut() {
            if *start + bytes.len() as u64 == off && bytes.len() + data.len() <= MAX_DATA {
                bytes.extend_from_slice(data);
                return;
            }
        }
        runs.push((off, data.to_vec()));
    }

    fn retire(&mut self, src: &File) -> io::Result<()> {
        if self.cursor > 0 {
            require(self.pending.is_empty())?;
            if let Some(mirror) = self.mirror.as_mut() {
                mirror.retire(src)?;
            }
            let log = self
                .log
                .as_ref()
                .ok_or_else(|| io::Error::other("missing log"))?;
            log.set_len(0)?;
            flush(log)?;
            self.cursor = 0;
            self.chain = [0; 32];
            #[cfg(test)]
            crate::crash::checkpoint_completed()?;
        }
        Ok(())
    }

    fn decode<'a>(&self, frame: &'a [u8]) -> Option<(&'a [u8], Hash)> {
        let len = usize::from_le_bytes(frame.get(8..16)?.try_into().ok()?);
        if !(ALIGN..=MAX_FRAME).contains(&len) || !len.is_multiple_of(ALIGN) {
            return None;
        }
        let frame = frame.get(..len)?;
        if &frame[..8] != MAGIC || frame[16..48] != self.identity || frame[48..80] != self.chain {
            return None;
        }
        let hash = digest(&frame[..len - 32]);
        (frame[len - 32..] == hash).then_some((frame, hash))
    }

    fn replay(&mut self, src: &File, mut data: &[u8]) -> io::Result<()> {
        // Validate the complete chain, not just the last record. Build a
        // byte mask of observed device values that occur in a recorded
        // version; a torn multi-sector transfer can mix those versions.
        let mut observed = BTreeMap::<u64, (Vec<u8>, Vec<bool>)>::new();
        while !data.is_empty() {
            let (frame, hash) = self
                .decode(data)
                .or_else(|| {
                    // The length field itself may be torn. The mirror is aligned
                    // and must describe exactly its own distance from the start.
                    (ALIGN..=MAX_FRAME.min(data.len() / 2))
                        .step_by(ALIGN)
                        .find_map(|i| self.decode(&data[i..]).filter(|(f, _)| f.len() == i))
                })
                .ok_or_else(|| io::Error::other("unreadable delete log pair"))?;
            let len = frame.len();
            require(data.len() >= len * 2)?;
            if let Some((_, mirror)) = self.decode(&data[len..]) {
                require(hash == mirror)?;
            }
            let count = usize::from_le_bytes(frame[80..88].try_into().unwrap());
            let stride = 8 + 2 * self.block;
            require(
                count > 0
                    && count <= MAX_DATA / self.block
                    && (HEADER + count * stride + 32).next_multiple_of(ALIGN) == len,
            )?;
            let mut last = 0;
            for row in frame[HEADER..HEADER + count * stride].chunks_exact(stride) {
                let off = u64::from_le_bytes(row[..8].try_into().unwrap());
                self.range(off, self.block)?;
                require(off > last)?;
                last = off;
                let (before, after) = row[8..].split_at(self.block);
                if let Some(prev) = self.pages.get(&off) {
                    require(prev.after == before)?;
                }
                if let std::collections::btree_map::Entry::Vacant(entry) = observed.entry(off) {
                    let mut actual = vec![0; self.block];
                    src.read_exact_at(&mut actual, off)?;
                    entry.insert((actual, vec![false; self.block]));
                }
                let (disk, valid) = observed.get_mut(&off).unwrap();
                for i in 0..self.block {
                    valid[i] |= disk[i] == before[i] || disk[i] == after[i];
                }
                self.pages.insert(
                    off,
                    Sector {
                        before: Vec::new(),
                        after: after.to_vec(),
                    },
                );
            }
            self.chain = hash;
            data = &data[len * 2..];
        }
        require(observed.values().all(|(_, ok)| ok.iter().all(|v| *v)))
    }
}

// SAFETY: the opaque context belongs to Volume on this one worker. No
// callback retains a borrow or unwinds across C. The fd belongs to its lock.
#[no_mangle]
unsafe extern "C" fn rn_delete_log(
    ctx: *mut Journal,
    fd: i32,
    op: i32,
    off: u64,
    buf: *mut u8,
    n: usize,
) -> i64 {
    catch_unwind(AssertUnwindSafe(|| -> io::Result<i64> {
        let j = unsafe { &mut *ctx };
        let src = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
        match op {
            0 | 1 => {
                j.open(&src, n, off, op == 1)?;
                return Ok(i64::from(!j.pages.is_empty()));
            }
            2 => j.stage(&src, off, unsafe { std::slice::from_raw_parts(buf, n) })?,
            3 => j.overlay(off, unsafe { std::slice::from_raw_parts_mut(buf, n) })?,
            4 => return Ok(j.commit(&src)? as i64),
            7 => {
                if j.pending.is_empty() {
                    return Ok(0);
                }
                require(j.mirror.is_some() && j.pages.is_empty())?;
                let bytes = j.apply(&src, &j.pending)?;
                j.release.clear();
                j.pending.clear();
                return Ok(bytes as i64);
            }
            8 | 9 => j.mark(off, n, op == 9)?,
            10 => {
                // The caller may pass uninitialized storage. A miss causes
                // a complete native read before any byte is used.
                require(n.is_multiple_of(j.block))?;
                for i in (0..n).step_by(j.block) {
                    let at = off + i as u64;
                    let Some(page) = j.pages.get(&at).or_else(|| j.pending.get(&at)) else {
                        return Ok(0);
                    };
                    // SAFETY: the C destination is n writable bytes and
                    // cannot alias the private journal.
                    unsafe {
                        std::ptr::copy_nonoverlapping(page.after.as_ptr(), buf.add(i), j.block)
                    };
                }
                return Ok(1);
            }
            5 => j.retire(&src)?,
            6 => return Ok(i64::from(j.cursor >= MAX_LOG / 2)),
            _ => return Err(io::Error::other("unknown journal operation")),
        }
        Ok(0)
    }))
    .ok()
    .and_then(Result::ok)
    .unwrap_or(-1)
}

// Keep the allocation at a stable address until after rn_unmount. No Rust
// reference to the journal survives a call across the bridge.
pub(crate) struct Handle(*mut Journal);
impl Handle {
    pub(super) fn enable(
        &mut self,
        raw: crate::ffi::Drive,
        root: u64,
        src: &File,
    ) -> io::Result<()> {
        // Copy out scalars before re-entering C. A sync callback may
        // access this Journal and must never alias a live Rust borrow.
        let (owner, limit) = unsafe { ((*self.0).owner, (*self.0).limit) };
        let m = portable::Mirror::create(raw, root, src, owner, limit)?;
        unsafe { (*self.0).mirror = Some(m) };
        Ok(())
    }
    pub(super) fn fences(&self) -> (u64, u64) {
        // Only sampled on the serial worker outside callbacks.
        unsafe { (*self.0).fences.get() }
    }
    pub(super) fn mirrored(&self) -> bool {
        unsafe { (*self.0).mirror.is_some() }
    }
    pub(super) fn active(&self) -> bool {
        unsafe { !(*self.0).pages.is_empty() }
    }
    pub(super) fn finish(
        &mut self,
        raw: crate::ffi::Drive,
        root: u64,
        src: &File,
    ) -> io::Result<()> {
        let Some(mut m) = (unsafe { (*self.0).mirror.take() }) else {
            return Ok(());
        };
        m.finish(raw, root, src)
    }
    // Read an existing stream through NTFS. No recovered extent or
    // recorded UID is used for authorization or for writing the source.
    pub(super) fn probe(raw: crate::ffi::Drive, root: u64) -> io::Result<Option<Self>> {
        use crate::ffi::rn_read_stream;
        let mut size = 0;
        let mut name = portable::name();
        let max = portable::SIZE as u32;
        let e = unsafe {
            rn_read_stream(
                raw,
                root,
                &mut name,
                0,
                std::ptr::null_mut(),
                0,
                max,
                &mut size,
            )
        };
        if e == libc::ENOENT {
            return Ok(None);
        }
        require(e == 0 && size == max)?;
        let mut buf = vec![0; portable::SIZE];
        let e = unsafe {
            rn_read_stream(
                raw,
                root,
                &mut name,
                0,
                buf.as_mut_ptr(),
                max,
                max,
                &mut size,
            )
        };
        require(e == 0 && size == max)?;
        Ok(Some(Self::new(Box::new(Journal {
            log: None,
            mirror: None,
            recovered: Some(buf),
            block: 0,
            limit: 0,
            identity: [0; 32],
            owner: 0,
            chain: [0; 32],
            cursor: 0,
            pages: BTreeMap::new(),
            pending: BTreeMap::new(),
            release: BTreeMap::new(),
            fences: Cell::default(),
        }))))
    }

    /// Only for the private offline staging inode, after the read-only
    /// native volume has been shut down. Never accept a device descriptor.
    pub(crate) fn materialize(self, stage: &File) -> io::Result<()> {
        let meta = stage.metadata()?;
        require(meta.is_file() && meta.nlink() == 1 && meta.mode() & 0o777 == 0o600)?;
        // SAFETY: the owner has detached C and consumed its sole handle.
        let journal = unsafe { &*self.0 };
        require(!journal.pages.is_empty() && meta.len() >= journal.limit)?;
        for (&pos, page) in &journal.pages {
            stage.write_all_at(&page.after, pos)?;
            #[cfg(test)]
            crate::crash::after_sync("delete_copy_write");
        }
        flush(stage)?;
        let mut check = vec![0; journal.block];
        for (&pos, page) in &journal.pages {
            stage.read_exact_at(&mut check, pos)?;
            require(check == page.after)?;
        }
        Ok(())
    }

    pub fn new(j: Box<Journal>) -> Self {
        Self(Box::into_raw(j))
    }
    pub fn context(&self) -> *mut c_void {
        self.0.cast()
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: sole owner of the pointer obtained by Box::into_raw.
        unsafe {
            drop(Box::from_raw(self.0));
        }
    }
}

// A concurrent fork may momentarily inherit a file description before
// close-on-exec. Release the lock explicitly, just like VolumeLock.
impl Drop for Journal {
    fn drop(&mut self) {
        if let Some(log) = &self.log {
            let _ = log.unlock();
        }
    }
}
