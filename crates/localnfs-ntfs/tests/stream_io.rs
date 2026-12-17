//! A single-test executable so instrumentation never counts another volume.
//! The bridge links against these symbols here only. Forward its calls to the
//! real ntfs-3g dylib and measure requested payload bytes, independent of cache.
use localnfs_ntfs::{MountOptions, NtfsVfs};
#[allow(dead_code)]
mod common;
use common::Image;
use localnfs_vfs::{ExportFs, SetAttr, Vfs, VfsError, VfsResult};
use std::{
    ffi::c_void,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
        Arc,
    },
    time::Duration,
};

static READ: AtomicU64 = AtomicU64::new(0);
static WRITTEN: AtomicU64 = AtomicU64::new(0);
static FAIL_CLOSE: AtomicBool = AtomicBool::new(false);

fn take_bytes() -> (u64, u64) {
    (READ.swap(0, SeqCst), WRITTEN.swap(0, SeqCst))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn ntfs_attr_pread(na: *mut c_void, pos: i64, n: i64, buf: *mut u8) -> i64 {
    type Read = unsafe extern "C" fn(*mut c_void, i64, i64, *mut u8) -> i64;
    let next = libc::dlsym(libc::RTLD_NEXT, c"ntfs_attr_pread".as_ptr());
    assert!(!next.is_null());
    READ.fetch_add(n as u64, SeqCst);
    std::mem::transmute::<*mut c_void, Read>(next)(na, pos, n, buf)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn ntfs_attr_pwrite(na: *mut c_void, pos: i64, n: i64, buf: *const u8) -> i64 {
    type Write = unsafe extern "C" fn(*mut c_void, i64, i64, *const u8) -> i64;
    let next = libc::dlsym(libc::RTLD_NEXT, c"ntfs_attr_pwrite".as_ptr());
    assert!(!next.is_null());
    WRITTEN.fetch_add(n as u64, SeqCst);
    std::mem::transmute::<*mut c_void, Write>(next)(na, pos, n, buf)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn ntfs_attr_pclose(na: *mut c_void) -> i32 {
    type Close = unsafe extern "C" fn(*mut c_void) -> i32;
    let next = libc::dlsym(libc::RTLD_NEXT, c"ntfs_attr_pclose".as_ptr());
    assert!(!next.is_null());
    let result = std::mem::transmute::<*mut c_void, Close>(next)(na);
    if result == 0 && FAIL_CLOSE.swap(false, SeqCst) {
        *libc::__error() = libc::ENOSPC;
        return -1;
    }
    result
}

#[tokio::test]
async fn bounded_bridge_io_and_rollback_after_mutation() -> VfsResult<()> {
    const KEY: &str = "com.apple.ResourceFork";
    const SIZE: usize = 8 * 1024 * 1024;
    let img = Image::new();
    let fs = ExportFs::new(Arc::new(img.mount()), false, false, Duration::ZERO);
    let file = fs.create_file(fs.root_id(), "owner", 0o644).await?;
    let dir = fs.openattr(file, true).await?;
    let stream = fs.create_file(dir, KEY, 0o600).await?;
    let mut expected = vec![0x31; SIZE];
    take_bytes();
    fs.setxattr(file, KEY, &expected).await?;
    assert_eq!(take_bytes(), (0, SIZE as u64));

    assert_eq!(fs.getattr(stream).await?.size, SIZE as u64);
    assert_eq!(fs.parent_of(stream).await?, dir);
    fs.open(stream, true).await?;
    fs.fsync(stream, true).await?;
    assert_eq!(take_bytes(), (0, 0));
    assert_eq!(fs.read(stream, 65533, 7).await?, (vec![0x31; 7], false));
    assert_eq!(take_bytes(), (7, 0));
    fs.write(stream, 65533, b"payload").await?;
    expected[65533..65540].copy_from_slice(b"payload");
    assert_eq!(take_bytes(), (7, 7));
    fs.write(stream, SIZE as u64, b"tail").await?;
    expected.extend_from_slice(b"tail");
    assert_eq!(take_bytes(), (0, 4));

    let shrink = SetAttr {
        size: Some(SIZE as u64 - 7),
        ..Default::default()
    };
    FAIL_CLOSE.store(true, SeqCst);
    assert_eq!(
        fs.setattr(stream, shrink).await.unwrap_err(),
        VfsError::NoSpace
    );
    assert!(fs.getxattr(file, KEY).await? == expected);
    FAIL_CLOSE.store(true, SeqCst);
    assert_eq!(
        fs.write(stream, SIZE as u64, b"overlap").await,
        Err(VfsError::NoSpace)
    );
    assert!(fs.getxattr(file, KEY).await? == expected);
    take_bytes();
    fs.setattr(stream, shrink).await?;
    assert_eq!(take_bytes(), (11, 0));
    fs.setattr(
        stream,
        SetAttr {
            size: Some(SIZE as u64),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(take_bytes(), (0, 0));
    fs.close(stream).await?;
    fs.unmount().await
}
