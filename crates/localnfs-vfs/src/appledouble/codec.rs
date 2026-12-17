//! Darwin's two-entry, big-endian AppleDouble v2 layout. All offsets,
//! including those in ATTR, are absolute file offsets. Resource forks are
//! described by a range so even a one-byte read needn't copy a large fork.
use super::*;
use std::{collections::BTreeMap, ops::Range};
use unicode_normalization::UnicodeNormalization;

pub(super) const MAGIC: &[u8] = b"\0\x05\x16\x07";
const PREFIX: &[u8] = b"\0\x05\x16\x07\0\x02\0\0Mac OS X        \0\x02";
const FINDER: &str = "com.apple.FinderInfo";
pub(super) const RESOURCE: &str = "com.apple.ResourceFork";
const DATA: usize = 120;
pub(super) const MAX_HEADER: usize = 65536;
pub(super) const MAX_KEYS: usize = 1024;
pub(super) const BLANK_LEN: usize = 286;
pub(super) type Entries = BTreeMap<String, Range<usize>>;

pub(super) fn blank_fork() -> [u8; BLANK_LEN] {
    let mut fork = [0u8; BLANK_LEN];
    let msg = b"This resource fork intentionally left blank   ";
    fork[16..16 + msg.len()].copy_from_slice(msg);
    for start in [0, 256] {
        fork[start..start + 16].copy_from_slice(&[0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 30]);
    }
    fork[280..].copy_from_slice(&[0, 28, 0, 30, 255, 255]);
    fork
}

fn valid(ok: bool) -> VfsResult<()> {
    if ok {
        Ok(())
    } else {
        Err(VfsError::InvalidArgument)
    }
}

fn key(name: &str) -> VfsResult<()> {
    validate_name(name)?;
    valid(name.len() <= 127 && !name.contains([':', '\\']) && !name.chars().any(char::is_control))
}

fn aligned(n: usize) -> usize {
    (n + 3) & !3
}

fn word(bytes: &[u8], i: usize) -> usize {
    u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap()) as usize
}

fn short(bytes: &[u8], i: usize) -> usize {
    u16::from_be_bytes(bytes[i..i + 2].try_into().unwrap()) as usize
}

/// The fixed descriptor table must account for the entire physical file.
/// Never interpret another AppleDouble dialect as one we can retire.
pub(super) fn split(bytes: &[u8], size: u64) -> VfsResult<(usize, usize)> {
    valid(bytes.len() >= 50 && bytes.starts_with(PREFIX))?;
    valid(word(bytes, 26) == 9 && word(bytes, 30) == 50 && word(bytes, 38) == 2)?;
    let header = word(bytes, 42);
    let fork = word(bytes, 46);
    if header > MAX_HEADER || fork as u64 > MAX_XATTR_SIZE {
        return Err(VfsError::FileTooBig);
    }
    valid(header >= 82 && word(bytes, 34) == header - 50 && size == (header + fork) as u64)?;
    Ok((header, fork))
}

pub(super) fn parse(header: &[u8], fork: usize) -> VfsResult<Entries> {
    let mut entries = Entries::new();
    valid((82..=MAX_HEADER).contains(&header.len()))?;
    if header[50..82].iter().any(|&b| b != 0) {
        entries.insert(FINDER.into(), 50..82);
    }
    if fork > 0 {
        entries.insert(RESOURCE.into(), header.len()..header.len() + fork);
    }
    if header.len() == 82 {
        return Ok(entries);
    }
    valid(header.len() >= DATA && &header[82..88] == b"\0\0ATTR")?;
    valid(word(header, 88) == 0 && word(header, 92) == header.len())?;
    valid(header[104..118].iter().all(|&b| b == 0))?;
    let start = word(header, 96);
    let len = word(header, 100);
    let count = short(header, 118);
    valid(
        count <= MAX_KEYS && start >= DATA && start <= header.len() && len <= header.len() - start,
    )?;
    let mut cursor = DATA;
    let mut data = start;
    let mut unique = HashSet::new();
    for _ in 0..count {
        valid(cursor + 11 <= start)?;
        let offset = word(header, cursor);
        let size = word(header, cursor + 4);
        let n = header[cursor + 10] as usize;
        let end = cursor + 11 + n;
        valid(n > 1 && end <= start && short(header, cursor + 8) == 0 && header[end - 1] == 0)?;
        let name = std::str::from_utf8(&header[cursor + 11..end - 1])
            .map_err(|_| VfsError::InvalidArgument)?;
        key(name)?;
        valid(name != RESOURCE && name != FINDER && unique.insert(name.nfc().collect::<String>()))?;
        valid(offset == data && size <= start + len - data)?;
        data += size;
        entries.insert(name.to_owned(), offset..data);
        cursor = aligned(end);
        valid(cursor <= start && header[end..cursor].iter().all(|&b| b == 0))?;
    }
    valid(cursor == start && data == start + len && header[data..].iter().all(|&b| b == 0))?;
    Ok(entries)
}

fn put(bytes: &mut [u8], i: usize, value: usize) {
    bytes[i..i + 4].copy_from_slice(&(value as u32).to_be_bytes());
}

pub(super) fn pack(mut values: BTreeMap<String, Vec<u8>>) -> VfsResult<Vec<u8>> {
    let finder = values.remove(FINDER);
    if let Some(ref value) = finder {
        valid(value.len() == 32 && value.iter().any(|&b| b != 0))?;
    }
    let fork = values
        .remove(RESOURCE)
        .unwrap_or_else(|| blank_fork().to_vec());
    valid(!fork.is_empty())?;
    if values.len() > MAX_KEYS || fork.len() as u64 > MAX_XATTR_SIZE {
        return Err(VfsError::FileTooBig);
    }
    let mut start = DATA;
    let mut len = 0;
    for (name, value) in &values {
        key(name)?;
        start += aligned(12 + name.len());
        len += value.len();
        if start + len > MAX_HEADER {
            return Err(VfsError::FileTooBig);
        }
    }
    // The ordinary no-fork file is one 4 KiB block including Darwin's
    // empty-resource sentinel. Larger packed areas grow in 4 KiB blocks.
    let header = (start + len + BLANK_LEN).next_multiple_of(4096) - BLANK_LEN;
    if header > MAX_HEADER {
        return Err(VfsError::FileTooBig);
    }
    let mut bytes = vec![0u8; header + fork.len()];
    bytes[..PREFIX.len()].copy_from_slice(PREFIX);
    for (offset, value) in [
        (26, 9),
        (30, 50),
        (34, header - 50),
        (38, 2),
        (42, header),
        (46, fork.len()),
        (92, header),
        (96, start),
        (100, len),
    ] {
        put(&mut bytes, offset, value);
    }
    if let Some(value) = finder {
        bytes[50..82].copy_from_slice(&value);
    }
    bytes[84..88].copy_from_slice(b"ATTR");
    bytes[118..120].copy_from_slice(&(values.len() as u16).to_be_bytes());
    let mut cursor = DATA;
    let mut data = start;
    for (name, value) in values {
        put(&mut bytes, cursor, data);
        put(&mut bytes, cursor + 4, value.len());
        bytes[cursor + 10] = (name.len() + 1) as u8;
        bytes[cursor + 11..cursor + 11 + name.len()].copy_from_slice(name.as_bytes());
        cursor += aligned(12 + name.len());
        bytes[data..data + value.len()].copy_from_slice(&value);
        data += value.len();
    }
    bytes[header..].copy_from_slice(&fork);
    // Reject ambiguous native spellings before staging any bytes.
    parse(&bytes[..header], fork.len())?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_or_shortened_companions_only_return_bounded_disjoint_slices() {
        let fixture = include_bytes!("../../tests/fixtures/fuset-all.bin");
        let verify = |bytes: &[u8]| {
            let Ok((header, fork)) = split(bytes, bytes.len() as u64) else {
                return false;
            };
            let Ok(entries) = parse(&bytes[..header], fork) else {
                return false;
            };
            assert!(entries.len() <= MAX_KEYS + 2);
            let mut slices: Vec<_> = entries.into_values().filter(|r| !r.is_empty()).collect();
            slices.sort_unstable_by_key(|r| r.start);
            let mut end = 50;
            for range in slices {
                assert!(end <= range.start && range.end <= bytes.len());
                end = range.end;
            }
            true
        };
        assert!(verify(fixture));
        for length in 0..fixture.len() {
            assert!(!verify(&fixture[..length]));
        }
        let mut changed = *fixture;
        for i in 0..fixture.len() {
            changed[i] ^= 0xff;
            verify(&changed);
            changed[i] = fixture[i];
        }
        for i in [26, 30, 34, 38, 42, 46, 88, 92, 96, 100, 120, 124, 152, 156] {
            for value in [0, 1, 81, 82, DATA, MAX_HEADER, u32::MAX as usize] {
                let mut changed = *fixture;
                put(&mut changed, i, value);
                verify(&changed);
            }
        }
    }
}
