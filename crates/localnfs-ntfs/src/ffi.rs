//! Private ABI of bridge.c. No libntfs-3g structs cross into Rust.
//! Drive pointers are exclusively owned by the mounting thread. Every
//! buffer is borrowed only for one synchronous call. Lengths count bytes
//! except for Name, rn_upcase, rn_create, rn_readlink and Visitor (u16).
use localnfs_vfs::{validate_name, VfsResult};
use std::{
    ffi::{c_int, c_void},
    mem::{offset_of, size_of},
};

pub type Drive = *mut c_void;

#[repr(C)]
#[derive(Default)]
pub struct IoStats {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub barriers: u64,
    pub barrier_ns: u64,
}

#[repr(C)]
#[derive(Default)]
pub struct Info {
    pub size: u64,
    pub allocated: u64,
    pub atime: i64,
    pub mtime: i64,
    pub ctime: i64,
    pub birthtime: i64,
    pub kind: u32,
    pub nlink: u32,
    pub mode: u32,
    pub opaque: u32,
}

#[repr(C)]
#[derive(Default)]
pub struct Space {
    pub total: u64,
    pub free: u64,
    pub files: u64,
    pub files_free: u64,
}

#[repr(C)]
pub struct Name {
    units: [u16; 256],
    len: u16,
}

const _: () = {
    assert!(size_of::<Name>() == 514 && offset_of!(Name, len) == 512);
    assert!(size_of::<Info>() == 64);
    assert!(size_of::<Space>() == 32 && size_of::<IoStats>() == 32);
};

impl Name {
    pub fn new(name: &str) -> VfsResult<Self> {
        validate_name(name)?;
        let mut result = Self {
            units: [0; 256],
            len: 0,
        };
        for (i, u) in name.encode_utf16().enumerate() {
            result.units[i] = u;
            result.len += 1;
        }
        Ok(result)
    }
}

pub type Visitor = unsafe extern "C" fn(*mut c_void, *const u16, u32, u64, u64, c_int) -> c_int;

// SYMLINK_REPARSE_BUFFER has a byte-addressed UTF-16 PathBuffer. Its
// substitute name is authoritative. Do not trust a different display name,
// consult the host file system, or resolve any component while decoding.
const MAX_REPARSE: usize = 16 * 1024;
const MAX_LINK: usize = 4096;

fn windows_symlink(data: &[u8]) -> Option<Vec<u16>> {
    const SYMLINK: u32 = 0xa000_000c;
    const RELATIVE: u32 = 1;
    let paths = data.get(20..)?;
    let word = |at: usize| usize::from(u16::from_le_bytes([data[at], data[at + 1]]));
    if data.len() > MAX_REPARSE
        || paths.len() % 2 != 0
        || data[..4] != SYMLINK.to_le_bytes()
        || word(4) != data.len() - 8
        || word(6) != 0
        || data[16..20] != RELATIVE.to_le_bytes()
    {
        return None;
    }
    let field = |at| {
        let (offset, bytes) = (word(at), word(at + 2));
        if (offset | bytes) & 1 != 0 {
            return None;
        }
        paths.get(offset..offset + bytes)
    };
    let name = field(8)?;
    let display = field(12)?;
    if name.is_empty() || name.len() > 2 * MAX_LINK || (!display.is_empty() && display != name) {
        return None;
    }
    let units: Vec<_> = name
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| match u16::from_le_bytes(*pair) {
            0x5c => u16::from(b'/'),
            unit => unit,
        })
        .collect();
    let target = String::from_utf16(&units).ok()?;
    // Includes absolute/UNC paths, drive-relative paths, ADS, embedded NUL,
    // traversal, empty components and the same DOS devices as creation.
    if target.len() > MAX_LINK
        || target
            .split('/')
            .any(|s| crate::volume::destination(s).is_err())
    {
        return None;
    }
    Some(units)
}

// SAFETY: bridge.c passes the exact initialized prefix of its local byte
// array. target is null for validation or a distinct writeable Rust buffer
// of cap units with a separate len output. Never unwind into C.
#[unsafe(no_mangle)]
unsafe extern "C" fn rn_decode_windows_symlink(
    raw: *const u8,
    bytes: u32,
    target: *mut u16,
    cap: u32,
    len: *mut u32,
) -> c_int {
    if raw.is_null() || bytes as usize > MAX_REPARSE {
        return libc::EINVAL;
    }
    std::panic::catch_unwind(|| {
        // SAFETY: raw and bytes are checked above and borrowed for this call.
        let data = unsafe { std::slice::from_raw_parts(raw, bytes as usize) };
        let Some(units) = windows_symlink(data) else {
            return libc::EOPNOTSUPP;
        };
        if !target.is_null() {
            if len.is_null() || !len.is_aligned() || !target.is_aligned() {
                return libc::EINVAL;
            }
            if units.len() > cap as usize {
                return libc::ENAMETOOLONG;
            }
            // SAFETY: fresh Vec, bounded length, and independent outputs.
            unsafe {
                target.copy_from_nonoverlapping(units.as_ptr(), units.len());
                len.write(units.len() as u32);
            }
        }
        0
    })
    .unwrap_or(libc::EIO)
}

unsafe extern "C" {
    pub fn rn_is_dirty(d: Drive) -> c_int;
    pub fn rn_mount(
        fd: c_int,
        ro: c_int,
        remove_hiber: c_int,
        journal: *mut c_void,
        drive: *mut Drive,
        root: *mut u64,
        fsid: *mut u64,
        hibernated: *mut c_int,
    ) -> c_int;
    /// Only for a freshly created, exclusively held private copy of a dirty
    /// regular image. No journal reset, hibernation removal or flag clearing.
    pub fn rn_mount_recovery_copy(
        fd: c_int,
        drive: *mut Drive,
        root: *mut u64,
        fsid: *mut u64,
        hibernated: *mut c_int,
    ) -> c_int;
    pub fn rn_unmount(d: Drive, clean: c_int) -> c_int;
    pub fn rn_remove_reads(d: Drive, begin: c_int);
    pub fn rn_metadata_reads(d: Drive, ttl_ns: u64);
    pub fn rn_stats(d: Drive, out: *mut IoStats);
    pub fn rn_sync(d: Drive, id: u64, single: c_int, level: c_int) -> c_int;
    pub fn rn_unflushed(d: Drive) -> c_int;
    pub fn rn_space(d: Drive, out: *mut Space);
    pub fn rn_upcase(d: Drive, name: *mut u16, len: u32);
    pub fn rn_lookup(d: Drive, parent: u64, name: *const Name, out: *mut u64) -> c_int;
    pub fn rn_parent(d: Drive, id: u64, out: *mut u64) -> c_int;
    pub fn rn_scan(d: Drive, parent: u64, start: u64, visit: Visitor, ctx: *mut c_void) -> c_int;
    pub fn rn_stat(d: Drive, id: u64, info: *mut Info, listing: c_int, removing: c_int) -> c_int;
    pub fn rn_readlink(d: Drive, id: u64, target: *mut u16, cap: u32, len: *mut u32) -> c_int;
    pub fn rn_read(
        d: Drive,
        id: u64,
        offset: i64,
        data: *mut u8,
        cap: u32,
        len: *mut u32,
        eof: *mut c_int,
    ) -> c_int;
    pub fn rn_write(
        d: Drive,
        id: u64,
        offset: i64,
        data: *const u8,
        count: u32,
        written: *mut u32,
    ) -> c_int;
    pub fn rn_setattr(
        d: Drive,
        id: u64,
        size: i64,
        mode: c_int,
        atime: i64,
        mtime: i64,
        birthtime: i64,
    ) -> c_int;
    pub fn rn_create(
        d: Drive,
        parent: u64,
        name: *const Name,
        dir: c_int,
        mode: c_int,
        target: *const u16,
        len: c_int,
        birthtime: i64,
        out: *mut u64,
    ) -> c_int;
    pub fn rn_check_empty(d: Drive, id: u64) -> c_int;
    pub fn rn_link(d: Drive, id: u64, parent: u64, name: *const Name) -> c_int;
    pub fn rn_unlink(d: Drive, id: u64, parent: u64, name: *const Name, direct: c_int) -> c_int;
    pub fn rn_verify_link(d: Drive, id: u64, parent: u64, name: *const Name) -> c_int;
    pub fn rn_portable_stream(
        d: Drive,
        root: u64,
        name: *mut Name,
        map: *mut u64,
        initial: *const u8,
    ) -> c_int;
    pub fn rn_portable_barrier(fd: c_int) -> c_int;
    pub fn rn_create_intent(
        d: Drive,
        root: u64,
        name: *mut Name,
        value: *const u8,
        len: u32,
    ) -> c_int;
    pub fn rn_remove_intent(d: Drive, root: u64, name: *mut Name) -> c_int;
    pub fn rn_streams(d: Drive, id: u64, visit: Visitor, ctx: *mut c_void) -> c_int;
    pub fn rn_get_stream(
        d: Drive,
        id: u64,
        name: *mut Name,
        buf: *mut u8,
        cap: u32,
        len: *mut u32,
    ) -> c_int;
    pub fn rn_read_stream(
        d: Drive,
        id: u64,
        name: *mut Name,
        offset: u64,
        buf: *mut u8,
        cap: u32,
        max_size: u32,
        size: *mut u32,
    ) -> c_int;
    pub fn rn_patch_stream(
        d: Drive,
        id: u64,
        name: *mut Name,
        offset: u64,
        data: *const u8,
        len: u32,
        max_size: u32,
    ) -> c_int;
    pub fn rn_set_stream(
        d: Drive,
        id: u64,
        name: *mut Name,
        data: *const u8,
        len: u32,
        max_size: u32,
    ) -> c_int;
}

#[cfg(test)]
mod tests {
    use super::*;

    // Minimal Windows relative link with an empty display name.
    fn point(path: &str) -> Vec<u8> {
        let mut data = vec![0u8; 20];
        data[..4].copy_from_slice(&0xa000_000cu32.to_le_bytes());
        data[16] = 1;
        let n = (2 * path.encode_utf16().count()) as u16;
        data[4..6].copy_from_slice(&(n + 12).to_le_bytes());
        data[10..12].copy_from_slice(&n.to_le_bytes());
        data.extend(path.encode_utf16().flat_map(u16::to_le_bytes));
        data
    }

    #[test]
    fn windows_targets_require_complete_consistent_utf16_ranges() {
        let valid = point(r"dir\file");
        assert_eq!(
            windows_symlink(&valid).unwrap(),
            "dir/file".encode_utf16().collect::<Vec<_>>()
        );
        for n in 0..valid.len() {
            assert!(windows_symlink(&valid[..n]).is_none());
        }
        for (at, value) in [
            (0, 0),
            (4, 10),
            (6, 1),
            (8, 1),
            (10, 7),
            (12, u16::MAX),
            (14, 2),
            (14, 4096),
            (16, 0),
            (16, 3),
            (18, 1),
            (20, 0xd800),
        ] {
            let mut bad = valid.clone();
            bad[at..at + 2].copy_from_slice(&value.to_le_bytes());
            assert!(windows_symlink(&bad).is_none(), "field at {at}");
        }
        let mut oversized = valid;
        oversized.resize(MAX_REPARSE + 2, 0);
        oversized[4..6].copy_from_slice(&((MAX_REPARSE - 6) as u16).to_le_bytes());
        assert!(windows_symlink(&oversized).is_none());
    }

    #[test]
    fn windows_targets_stay_relative_and_compatible_with_windows_names() {
        for path in [
            "",
            ".",
            "..",
            "./file",
            "/root",
            r"\root",
            r"\\?\C:\a",
            r"\??\C:\a",
            "C:relative",
            "dir//file",
            "dir/../other",
            "path/.",
            "dir/x.",
            "dir/aux.txt",
            r"dir\NUL",
            "child:stream",
            "bad\0text",
            "a\u{1}b",
            &"a".repeat(256),
            &format!("{}x", "汉/".repeat(1050)),
        ] {
            assert!(windows_symlink(&point(path)).is_none(), "{path:?}");
        }
    }

    #[test]
    fn decoder_never_partially_fills_an_undersized_output() {
        let data = point("😀x");
        let mut output = [0xfefe; 4];
        let mut count = 0;
        // SAFETY: both live output buffers are independent of the input.
        let mut decode = |cap| unsafe {
            rn_decode_windows_symlink(
                data.as_ptr(),
                data.len() as u32,
                output.as_mut_ptr(),
                cap,
                &mut count,
            )
        };
        assert_eq!(decode(2), libc::ENAMETOOLONG);
        assert_eq!(count, 0);
        assert_eq!(output, [0xfefe; 4]);
    }
}
