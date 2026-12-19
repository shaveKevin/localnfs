//! Portable mirror inside a freshly allocated NTFS named stream. Its map
//! exists only in this writer's memory. A foreign stream can supply bytes
//! to the read-only parser, never addresses for a write.
use super::*;
use crate::ffi::{rn_portable_barrier, rn_portable_stream, Drive, Name};
use std::collections::HashSet;

pub(super) const SIZE: usize = 16 << 20;
const PAGES: usize = SIZE / ALIGN;
const START: usize = 2 * ALIGN;
const TAG: &[u8; 8] = b"LNFSW23\0";
const NAME: &str = "LocalNFS.Delete.v23";
pub(super) fn name() -> Name {
    Name::new(NAME).expect("fixed stream name")
}

#[link(name = "z")]
unsafe extern "C" {
    fn compress2(dst: *mut u8, n: *mut usize, src: *const u8, len: usize, level: i32) -> i32;
    fn uncompress(dst: *mut u8, n: *mut usize, src: *const u8, len: usize) -> i32;
}

fn status(code: i32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code))
    }
}

fn number(data: &[u8], p: usize) -> usize {
    usize::from_le_bytes(data[p..p + 8].try_into().unwrap())
}

// The first 4 KiB of each aligned frame includes the size and checksum.
// Compression has a raw fallback and cannot allocate based on untrusted
// sizes. Keep two independent copies even for incompressible payloads.
fn pack(data: &[u8]) -> Vec<u8> {
    let mut n = data.len();
    let mut buf = vec![0; 48 + n];
    // SAFETY: destination has n writable bytes, source is an initialized slice.
    let compressed =
        unsafe { compress2(buf[48..].as_mut_ptr(), &mut n, data.as_ptr(), data.len(), 1) } == 0;
    if !compressed || n >= data.len() {
        n = data.len();
        buf[48..].copy_from_slice(data);
    }
    buf[..8].copy_from_slice(&data.len().to_le_bytes());
    buf[8..16].copy_from_slice(&n.to_le_bytes());
    buf[16..48].copy_from_slice(&digest(data));
    buf.resize((48 + n).next_multiple_of(ALIGN), 0);
    buf.extend_from_within(..);
    buf
}

fn unpack(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < ALIGN {
        return None;
    }
    let len = number(data, 0);
    let n = number(data, 8);
    if !(ALIGN..=MAX_FRAME).contains(&len)
        || !len.is_multiple_of(ALIGN)
        || n == 0
        || n > len
        || (n + 48).next_multiple_of(ALIGN) != data.len()
    {
        return None;
    }
    let mut frame = vec![0; len];
    if n == len {
        frame.copy_from_slice(&data[48..48 + n]);
    } else {
        let mut got = len;
        // SAFETY: both lengths were checked against their respective buffers.
        if unsafe { uncompress(frame.as_mut_ptr(), &mut got, data[48..].as_ptr(), n) } != 0
            || got != len
        {
            return None;
        }
    }
    (digest(&frame) == data[16..48]).then_some(frame)
}

pub(super) struct Mirror {
    map: Vec<u64>,
    offsets: HashSet<u64>,
    generation: u64,
    nonce: [u8; 16],
    owner: u32,
    cursor: usize,
    high: usize,
    last: Vec<u8>,
}
impl Mirror {
    fn header(&self, hash: Hash) -> Vec<u8> {
        let mut h = vec![0; ALIGN];
        h[..8].copy_from_slice(TAG);
        h[8..16].copy_from_slice(&self.generation.to_le_bytes());
        h[16..24].copy_from_slice(&self.cursor.to_le_bytes());
        h[24..28].copy_from_slice(&self.owner.to_le_bytes());
        h[28..44].copy_from_slice(&self.nonce);
        h[44..76].copy_from_slice(&hash);
        let sum = digest(&h[..76]);
        h[76..108].copy_from_slice(&sum);
        h.extend_from_within(..);
        h
    }

    // Adjacent physical pages are transferred together. Do not follow
    // runlists from a recovery log or re-resolve the stream for writes.
    fn transfer(&self, file: &File, offset: usize, data: &[u8], write: bool) -> io::Result<()> {
        require(
            offset.is_multiple_of(ALIGN)
                && data.len().is_multiple_of(ALIGN)
                && offset <= SIZE
                && data.len() <= SIZE - offset,
        )?;
        let start = offset / ALIGN;
        let mut i = 0;
        while i < data.len() {
            let pos = self.map[start + i / ALIGN];
            let mut n = ALIGN;
            while i + n < data.len()
                && n < 1 << 20
                && self.map[start + (i + n) / ALIGN] == pos + n as u64
            {
                n += ALIGN;
            }
            if write {
                file.write_all_at(&data[i..i + n], pos)?;
            } else {
                let mut actual = vec![0; n];
                file.read_exact_at(&mut actual, pos)?;
                require(actual == data[i..i + n])?;
            }
            i += n;
        }
        Ok(())
    }
    pub(super) fn barrier(file: &File) -> io::Result<()> {
        // SAFETY: the volume lock owns this fd for the whole synchronous call.
        status(unsafe { rn_portable_barrier(file.as_raw_fd()) })
    }

    pub(super) fn create(
        raw: Drive,
        root: u64,
        src: &File,
        owner: u32,
        limit: u64,
    ) -> io::Result<Self> {
        let mut m = Self {
            map: vec![0; PAGES],
            offsets: HashSet::with_capacity(PAGES),
            generation: 1,
            nonce: [0; 16],
            owner,
            cursor: START,
            high: START,
            last: Vec::new(),
        };
        // SAFETY: fixed-size initialized writable array.
        unsafe { libc::arc4random_buf(m.nonce.as_mut_ptr().cast(), m.nonce.len()) };
        m.last = m.header([0; 32]);
        let mut initial = vec![0; SIZE];
        initial[..START].copy_from_slice(&m.last);
        // Mark every allocated page so a stale mapping or reordered
        // extent cannot pass a readback based on identical zeroes.
        for (i, chunk) in initial
            .as_chunks_mut::<ALIGN>()
            .0
            .iter_mut()
            .enumerate()
            .skip(2)
        {
            chunk[..16].copy_from_slice(&m.nonce);
            chunk[16..24].copy_from_slice(&i.to_le_bytes());
        }
        // SAFETY: exclusive live Drive, SIZE bytes, PAGES u64s.
        status(unsafe {
            rn_portable_stream(raw, root, &mut name(), m.map.as_mut_ptr(), initial.as_ptr())
        })?;
        for &off in &m.map {
            require(
                off >= ALIGN as u64
                    && off.is_multiple_of(ALIGN as u64)
                    && off <= limit - ALIGN as u64
                    && m.offsets.insert(off),
            )?;
        }
        m.transfer(src, 0, &initial, false)?;
        Ok(m)
    }

    pub(super) fn append(
        &mut self,
        src: &File,
        frame: &[u8],
        hash: Hash,
        pages: &BTreeMap<u64, Sector>,
    ) -> io::Result<()> {
        for &pos in pages.keys() {
            require(!self.offsets.contains(&(pos & !(ALIGN as u64 - 1))))?;
        }
        let data = pack(frame);
        let at = self.cursor;
        self.transfer(src, at, &data, true)?;
        self.cursor += data.len();
        self.high = self.high.max(self.cursor);
        #[cfg(test)]
        crate::crash::after_sync("portable_payload");
        self.publish(src, hash)?;
        self.transfer(src, at, &data, false)?;
        #[cfg(test)]
        crate::crash::after_sync("portable_durable");
        Ok(())
    }
    fn publish(&mut self, src: &File, hash: Hash) -> io::Result<()> {
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| io::Error::other("generation overflow"))?;
        self.last = self.header(hash);
        self.transfer(src, 0, &self.last, true)?;
        #[cfg(test)]
        crate::crash::before_sync("portable_flush")
            .map_err(|_| io::Error::other("portable flush failed"))?;
        Self::barrier(src)?;
        self.transfer(src, 0, &self.last, false)
    }
    pub(super) fn retire(&mut self, src: &File) -> io::Result<()> {
        self.cursor = START;
        self.publish(src, [0; 32])
    }
    pub(super) fn finish(&mut self, raw: Drive, root: u64, src: &File) -> io::Result<()> {
        require(self.cursor == START)?;
        self.transfer(src, 0, &self.last, false)?;
        if self.high > START {
            let zeros = vec![0; self.high - START];
            self.transfer(src, START, &zeros, true)?;
            Self::barrier(src)?;
            self.transfer(src, START, &zeros, false)?;
        }
        // SAFETY: map comes exclusively from this live allocation. C
        // rechecks each extent again before removing the named stream.
        status(unsafe {
            rn_portable_stream(
                raw,
                root,
                &mut name(),
                self.map.as_mut_ptr(),
                std::ptr::null(),
            )
        })
    }
}

pub(super) fn decode(data: &[u8]) -> io::Result<(u32, Hash, Vec<u8>)> {
    require(data.len() == SIZE)?;
    let valid = |h: &[u8]| &h[..8] == TAG && h[76..108] == digest(&h[..76]) && number(h, 8) > 0;
    let (a, b) = (&data[..ALIGN], &data[ALIGN..START]);
    let h = match (valid(a), valid(b)) {
        (true, true) if a == b => a,
        (true, false) => a,
        (false, true) => b,
        _ => return Err(io::Error::other("conflicting or missing journal heads")),
    };
    let end = number(h, 16);
    require((START..=SIZE).contains(&end) && end.is_multiple_of(ALIGN))?;
    let mut at = START;
    let mut log = Vec::new();
    while at < end {
        let bytes = &data[at..end];
        let first = number(bytes, 8);
        let max = (bytes.len() / 2).min(MAX_FRAME + ALIGN);
        let n = first.min(MAX_FRAME) + 48;
        let normal = n.next_multiple_of(ALIGN);
        let pair = if normal <= max {
            unpack(&bytes[..normal]).map(|f| (normal, f))
        } else {
            None
        };
        let (stride, frame) = pair
            .or_else(|| {
                (ALIGN..=max).step_by(ALIGN).find_map(|i| {
                    let candidate = &bytes[i..2 * i];
                    if number(candidate, 8)
                        .checked_add(48)?
                        .checked_next_multiple_of(ALIGN)?
                        != i
                    {
                        return None;
                    }
                    unpack(candidate).map(|f| (i, f))
                })
            })
            .ok_or_else(|| io::Error::other("invalid portable record"))?;
        if let Some(other) = unpack(&bytes[stride..2 * stride]) {
            require(other == frame)?;
        }
        require(log.len() + frame.len() * 2 <= MAX_LOG)?;
        log.extend_from_slice(&frame);
        log.extend_from_slice(&frame);
        at += stride * 2;
    }
    Ok((
        u32::from_le_bytes(h[24..28].try_into().unwrap()),
        h[44..76].try_into().unwrap(),
        log,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn damaged_mirror_copies_and_lengths() {
        let frame = vec![12u8; ALIGN * 3];
        let record = pack(&frame);
        let m = Mirror {
            map: Vec::new(),
            offsets: HashSet::new(),
            generation: 9,
            nonce: [0xab; 16],
            owner: 502,
            cursor: START + record.len(),
            high: START + record.len(),
            last: Vec::new(),
        };
        let mut data = vec![0; SIZE];
        data[..START].copy_from_slice(&m.header([3; 32]));
        data[START..m.cursor].copy_from_slice(&record);
        let expected = [&frame[..], &frame[..]].concat();
        assert_eq!(decode(&data).unwrap().2, expected);
        for i in [0, ALIGN, START, START + record.len() / 2] {
            let prev = data[i..i + 16].to_vec();
            data[i..i + 16].fill(255);
            assert_eq!(decode(&data).unwrap().2, expected);
            data[i..i + 16].copy_from_slice(&prev);
        }
        data[START + 48] ^= 1;
        data[START + record.len() / 2 + 48] ^= 1;
        assert!(decode(&data).is_err());
        data[START..m.cursor].copy_from_slice(&record);
        data[0] ^= 1;
        data[ALIGN] ^= 1;
        assert!(decode(&data).is_err());
        assert!(decode(&data[..SIZE - 1]).is_err());
    }
}
