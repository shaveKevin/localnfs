//! Build native C consumers in the isolated Cargo target directory. No
//! mountpoint, system FUSE installation, external service or signing identity.
use super::*;
use std::{
    ffi::{CStr, CString},
    fs,
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
    process::Command,
    ptr,
    sync::atomic::{AtomicUsize, Ordering},
};

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct Counts {
    init: c_int,
    destroy: c_int,
    open: c_int,
    release: c_int,
    flush: c_int,
    sync: c_int,
    data_only: c_int,
    opendir: c_int,
    releasedir: c_int,
    entries: c_int,
    seeks: c_int,
    syncdir: c_int,
    truncates: c_int,
    links: c_int,
    mknods: c_int,
    fstats: c_int,
    ftruncates: c_int,
    fchmods: c_int,
    ftimes: c_int,
}

// Fault and offset modes in tests/fixture.c.
const ZERO_OFFSETS: i32 = 4;
const OPAQUE_OFFSETS: i32 = 5;
const MIXED_OFFSETS: i32 = 6;
const REPEATED_OFFSETS: i32 = 7;
const IGNORED_OFFSETS: i32 = 8;
const REJECTED_OFFSETS: i32 = 9;
const NO_CHMOD: i32 = 10;
const NO_UTIMENS: i32 = 11;
const NO_SYNCDIR: i32 = 12;
const SYNCDIR_ERROR: i32 = 13;
const RELEASEDIR_ERROR: i32 = 14;
const NONSEEKABLE: i32 = 15;
const SEEK_ERROR: i32 = 16;
const INVALID_ENTRY: i32 = 17;
const NO_LINK: i32 = 18;
const PRELINKED: i32 = 19;
const MKNOD_ONLY: i32 = 20;
const HANDLE_ONLY: i32 = 21;
const LONG_ENTRY: i32 = 22;
const NULL_ENTRY: i32 = 23;

struct Library(*mut c_void);
impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: fs is dropped first and has joined the C callback worker.
        unsafe {
            libc::dlclose(self.0);
        }
    }
}

struct Fixture {
    fs: VfsResult<FuseVfs>,
    events: *const Counts,
    _library: Library,
}
impl Fixture {
    fn new(version: i32, mode: i32, read_only: bool) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!("c-fuse-{}-{id}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let path = dir.join("fixture.so");
        let mut compiler = Command::new("cc");
        // A translated test process must load a fixture of its own architecture.
        #[cfg(target_os = "macos")]
        compiler.args([
            "-arch",
            if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                "x86_64"
            },
        ]);
        let output = compiler
            .args([
                "-std=gnu11",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-shared",
                "-fPIC",
                "-Iinclude",
            ])
            .arg(format!("-DFUSE_USE_VERSION={version}"))
            .arg("tests/fixture.c")
            .arg("-o")
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        type Load = extern "C" fn(
            extern "C" fn() -> *mut abi::Context,
            c_int,
            *mut usize,
            *mut *const Counts,
        ) -> *const c_void;
        let filename = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: we just built this fixture from our own source with the
        // matching ABI. Each instance has its own private native globals.
        let library = unsafe { libc::dlopen(filename.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if library.is_null() {
            panic!("cannot load fixture: {:?}", unsafe {
                CStr::from_ptr(libc::dlerror())
            });
        }
        let library = Library(library);
        fs::remove_file(&path).unwrap();
        fs::remove_dir(dir).unwrap();
        let symbol = unsafe { libc::dlsym(library.0, c"fixture".as_ptr()) };
        assert!(!symbol.is_null());
        let load = unsafe { std::mem::transmute::<*mut c_void, Load>(symbol) };
        let mut size = 0;
        let mut events = ptr::null();
        let ops = load(abi::localnfs_fuse_get_context, mode, &mut size, &mut events);
        assert!(!events.is_null());
        let fs =
            unsafe { FuseVfs::from_raw(ops, size, version, events.cast_mut().cast(), read_only) };
        Self {
            fs,
            events,
            _library: library,
        }
    }
    fn fs(&self) -> &FuseVfs {
        self.fs.as_ref().unwrap()
    }
    fn finish(self) -> Counts {
        drop(self.fs);
        // SAFETY: no callback can modify events after the worker exits.
        unsafe { *self.events }
    }
}

#[tokio::test]
async fn c_callbacks_both_versions() -> VfsResult<()> {
    for version in [29, 31] {
        let fixture = Fixture::new(version, 0, false);
        let fs = fixture.fs();
        let root = fs.root_id();
        assert_eq!(fs.parent_of(root).await?, root);
        assert_eq!(fs.getattr(root).await?.file_type, FileType::Directory);
        let stats = fs.statfs().await?;
        assert_eq!(
            (stats.files, stats.total, stats.files_available),
            (128, 128 * 1024 * 1024, 126)
        );
        let id = fs.lookup(root, "hello.txt").await?;
        let attr = fs.getattr(id).await?;
        assert_eq!(attr.size, 21);
        assert_eq!(attr.mode, 0o644);
        fs.open(id, false).await?;
        assert_eq!(fs.read(id, 6, 4).await?, (b"from".to_vec(), false));
        fs.open(id, true).await?;
        fs.close(id).await?;
        assert_eq!(fs.write(id, 6, b"abcd").await?, 4);
        assert_ne!(fs.getattr(id).await?.change_id, attr.change_id);
        fs.flush(id).await?;
        fs.fsync(id, true).await?;
        assert_eq!(
            fs.read(id, 0, 1024).await?,
            (b"Hello abcd LocalNFS!\n".to_vec(), true)
        );
        assert_eq!(fs.read(id, 21, 1).await?, (vec![], true));
        let time = Timestamp {
            secs: 1_000_000_000,
            nsecs: 123_456_789,
        };
        let attr = fs
            .setattr(
                id,
                SetAttr {
                    mode: Some(0o600),
                    size: Some(10),
                    mtime: Some(SetTime::Exact(time)),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!((attr.mode, attr.size, attr.mtime), (0o600, 10, time));
        fs.sync_volume().await?;
        fs.close(id).await?;
        fs.unmount().await?;
        assert_eq!(fs.getattr(root).await.unwrap_err(), VfsError::Stale);
        assert_eq!(fs.unmount().await, Err(VfsError::Stale));
        let events = fixture.finish();
        assert_eq!((events.init, events.destroy), (1, 1));
        assert_eq!((events.open, events.release), (2, 2));
        assert_eq!((events.flush, events.sync, events.data_only), (3, 2, 1));
    }
    Ok(())
}

#[tokio::test]
async fn replay_zero_offset_directories_and_validate_cookies() -> VfsResult<()> {
    for version in [29, 312] {
        let fixture = Fixture::new(version, ZERO_OFFSETS, false);
        let fs = fixture.fs();
        let initial = fs.getattr(ROOT).await?.change_id;
        for i in 0..14 {
            fs.create_file(ROOT, &format!("file{i}"), 0o600).await?;
        }
        assert_ne!(initial, fs.getattr(ROOT).await?.change_id);
        let mut names = Vec::new();
        let mut cookie = 0;
        loop {
            let (page, eof) = fs.readdir(ROOT, cookie, 3).await?;
            assert_eq!(page.len(), 3);
            for entry in page {
                assert_eq!(entry.cookie, 3 + names.len() as u64);
                assert_eq!(entry.id, fs.lookup(ROOT, &entry.name).await?);
                cookie = entry.cookie;
                names.push(entry.name);
            }
            if eof {
                break;
            }
        }
        assert_eq!(names.len(), 15);
        assert_eq!(
            (&names[0], &names[14]),
            (&"hello.txt".to_owned(), &"file13".to_owned())
        );
        let (page, eof) = fs.readdir(ROOT, cookie, 3).await?;
        assert!(page.is_empty() && eof);
        for invalid in [1, 2, cookie + 1, u64::MAX] {
            assert_eq!(
                fs.readdir(ROOT, invalid, 3).await.unwrap_err(),
                VfsError::BadCookie
            );
        }
        assert_eq!(
            fs.readdir(ROOT, 0, 0).await.unwrap_err(),
            VfsError::InvalidArgument
        );
        let events = fixture.finish();
        assert_eq!(events.seeks, 0);
        assert!(events.opendir > 0);
        assert_eq!(events.releasedir, events.opendir);
        assert_eq!(events.destroy, 1);
    }
    Ok(())
}

#[tokio::test]
async fn rename_subtree_overwrite_and_retire_deleted_ids() -> VfsResult<()> {
    for version in [29, 31] {
        let fixture = Fixture::new(version, 0, false);
        let fs = fixture.fs();
        let dir = fs.create_dir(ROOT, "a", 0o755).await?;
        let peer = fs.create_dir(ROOT, "ab", 0o755).await?;
        let child = fs.create_file(dir, "child", 0o644).await?;
        let old = fs.create_file(peer, "dst", 0o600).await?;
        fs.open(child, true).await?;
        fs.write(child, 2, b"ok").await?;
        fs.rename(ROOT, "a", peer, "sub").await?;
        assert_eq!(fs.lookup(peer, "sub").await?, dir);
        assert_eq!(fs.parent_of(dir).await?, peer);
        assert_eq!(fs.lookup(dir, "child").await?, child);
        assert_eq!(fs.read(child, 0, 100).await?, (b"\0\0ok".to_vec(), true));
        fs.open(old, false).await?;
        assert_eq!(
            fs.rename(dir, "child", peer, "dst").await,
            Err(VfsError::Busy)
        );
        fs.close(old).await?;
        fs.rename(dir, "child", peer, "dst").await?;
        assert_eq!(fs.getattr(old).await.unwrap_err(), VfsError::Stale);
        assert_eq!(fs.lookup(peer, "dst").await?, child);
        assert_eq!(fs.parent_of(child).await?, peer);
        assert_eq!(fs.remove(peer, "dst").await, Err(VfsError::Busy));
        fs.close(child).await?;
        assert_eq!(fs.remove(ROOT, "ab").await, Err(VfsError::NotEmpty));
        fs.remove(peer, "sub").await?;
        fs.remove(peer, "dst").await?;
        fs.remove(ROOT, "ab").await?;
        for id in [dir, peer, child] {
            assert_eq!(fs.getattr(id).await.unwrap_err(), VfsError::Stale);
        }
        assert_eq!(fs.lookup(ROOT, "a").await, Err(VfsError::NotFound));
        let id = fs.create_file(ROOT, "no-inode", 0o644).await?;
        fs.remove(ROOT, "no-inode").await?;
        assert_ne!(fs.create_file(ROOT, "no-inode", 0o644).await?, id);
        assert_eq!(fs.write(id, 0, b"wrong").await, Err(VfsError::Stale));
        let external = fs.create_file(ROOT, "replace", 0o600).await?;
        assert_eq!(fs.getattr(external).await.unwrap_err(), VfsError::Stale);
        assert_ne!(fs.lookup(ROOT, "replace").await?, external);
        fs.unmount().await?;
    }
    Ok(())
}

#[tokio::test]
async fn errors_lengths_and_link_capabilities() -> VfsResult<()> {
    let fixture = Fixture::new(31, NO_LINK, false);
    let fs = fixture.fs();
    for bad in ["", ".", "..", "a/b", "a\0b"] {
        assert_eq!(
            fs.create_file(ROOT, bad, 0o644).await,
            Err(VfsError::InvalidArgument)
        );
        assert_eq!(fs.lookup(ROOT, bad).await, Err(VfsError::InvalidArgument));
    }
    assert_eq!(
        fs.lookup(ROOT, "denied").await,
        Err(VfsError::PermissionDenied)
    );
    assert_eq!(
        fs.create_file(ROOT, "hello.txt", 0o600).await,
        Err(VfsError::AlreadyExists)
    );
    let id = fs.create_file(ROOT, "overflow", 0o600).await?;
    assert!(matches!(fs.read(id, 0, 10).await, Err(VfsError::Io(_))));
    assert!(matches!(fs.write(id, 0, b"x").await, Err(VfsError::Io(_))));
    assert_eq!(
        fs.write(id, u64::MAX, b"x").await,
        Err(VfsError::FileTooBig)
    );
    assert_eq!(
        fs.write(id, 0, &vec![0; MAX_IO + 1]).await,
        Err(VfsError::InvalidArgument)
    );
    assert_eq!(fs.lookup(id, "bad").await, Err(VfsError::NotADirectory));
    assert_eq!(fs.read(ROOT, 0, 1).await, Err(VfsError::IsADirectory));
    assert!(fs.capabilities().symlinks);
    let link = fs.symlink(ROOT, "link", "hello.txt").await?;
    assert_eq!(fs.getattr(link).await?.file_type, FileType::Symlink);
    assert_eq!(fs.readlink(link).await?, "hello.txt");
    assert!(!fs.capabilities().hardlinks);
    assert_eq!(fs.link(id, ROOT, "other").await, Err(VfsError::Unsupported));
    assert!(fs.listxattr(id).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn errors_reach_close_sync_and_unmount_but_release_and_destroy_still_run() -> VfsResult<()> {
    let fixture = Fixture::new(29, 0, false);
    let fs = fixture.fs();
    let a = fs.create_file(ROOT, "sync-error", 0o600).await?;
    let b = fs.create_file(ROOT, "flush-error", 0o600).await?;
    fs.open(a, true).await?;
    fs.open(b, false).await?;
    fs.write(a, 0, b"outstanding").await?;
    assert_eq!(fs.fsync(a, false).await, Err(VfsError::NoSpace));
    assert_eq!(fs.sync_volume().await, Err(VfsError::NoSpace));
    assert_eq!(fs.close(a).await, Err(VfsError::NoSpace));
    assert!(matches!(fs.close(b).await, Err(VfsError::Io(_))));
    assert_eq!(fs.unmount().await, Err(VfsError::NoSpace));
    let events = fixture.finish();
    assert_eq!((events.release, events.destroy), (4, 1));
    Ok(())
}

#[tokio::test]
async fn read_only_policy_missing_callbacks_and_init_failure() -> VfsResult<()> {
    let failed = Fixture::new(31, 1, false);
    assert!(matches!(failed.fs, Err(VfsError::NotADirectory)));
    let counts = failed.finish();
    assert_eq!((counts.init, counts.destroy), (1, 1));
    for (mode, ro) in [(0, true), (3, false)] {
        let fixture = Fixture::new(31, mode, ro);
        let fs = fixture.fs();
        assert!(fs.capabilities().read_only);
        let id = fs.lookup(ROOT, "hello.txt").await?;
        assert_eq!(fs.open(id, true).await, Err(VfsError::ReadOnly));
        assert_eq!(fs.remove(ROOT, "hello.txt").await, Err(VfsError::ReadOnly));
        assert_eq!(fs.link(id, ROOT, "other").await, Err(VfsError::ReadOnly));
        assert_eq!(fs.write(id, 0, b"x").await, Err(VfsError::ReadOnly));
        assert_eq!(fs.read(id, 0, 5).await?.0, b"Hello");
    }
    let fixture = Fixture::new(29, 2, false);
    let fs = fixture.fs();
    let id = fs.lookup(ROOT, "hello.txt").await?;
    assert_eq!(fs.statfs().await?, StatFs::default());
    assert!(!fs.capabilities().symlinks);
    assert_eq!(fs.fsync(id, true).await, Err(VfsError::Unsupported));
    assert_eq!(fs.write(id, 0, b"unsafe").await, Err(VfsError::Unsupported));
    assert_eq!(fs.read(id, 0, 5).await?.0, b"Hello");
    assert_eq!(
        fs.readdir(ROOT, 0, 1).await.unwrap_err(),
        VfsError::Unsupported
    );
    let both = SetAttr {
        mode: Some(0o700),
        size: Some(0),
        ..Default::default()
    };
    assert_eq!(
        fs.setattr(id, both).await.unwrap_err(),
        VfsError::Unsupported
    );
    assert_eq!(fs.getattr(id).await?.size, 21);
    Ok(())
}

#[tokio::test]
async fn apple_double_is_opt_in_and_skipped_before_paging() -> VfsResult<()> {
    let mut fixture = Fixture::new(31, 0, false);
    let fs = fixture.fs();
    let sidecar = fs.create_file(ROOT, "._file", 0o600).await?;
    assert_eq!(fs.lookup(ROOT, "._file").await?, sidecar);
    let normal = fs.create_file(ROOT, "file", 0o600).await?;
    fixture.fs.as_mut().unwrap().no_appledouble = true;
    let fs = fixture.fs();
    assert_eq!(fs.lookup(ROOT, "._file").await, Err(VfsError::NotFound));
    assert_eq!(
        fs.link(normal, ROOT, "._new").await,
        Err(VfsError::PermissionDenied)
    );
    assert_eq!(
        fs.create_file(ROOT, "._new", 0o600).await,
        Err(VfsError::PermissionDenied)
    );
    assert_eq!(
        fs.remove(ROOT, "._file").await,
        Err(VfsError::PermissionDenied)
    );
    assert_eq!(
        fs.rename(ROOT, "file", ROOT, "._file").await,
        Err(VfsError::PermissionDenied)
    );
    assert_eq!(
        fs.rename(ROOT, "._file", ROOT, "file").await,
        Err(VfsError::PermissionDenied)
    );
    let (first, eof) = fs.readdir(ROOT, 0, 1).await?;
    assert!(!eof);
    let (second, eof) = fs.readdir(ROOT, first[0].cookie, 1).await?;
    assert!(eof);
    assert_eq!(second[0].id, normal);
    assert_eq!(second[0].cookie, 4);
    fixture.fs.as_mut().unwrap().no_appledouble = false;
    assert_eq!(fixture.fs().lookup(ROOT, "._file").await?, sidecar);
    Ok(())
}

#[tokio::test]
async fn anonymous_io_and_partial_setattr_are_synchronized() -> VfsResult<()> {
    let fixture = Fixture::new(31, 0, false);
    let fs = fixture.fs();
    let id = fs.create_file(ROOT, "deny-mode", 0o644).await?;
    assert_eq!(fs.write(id, 2, b"bytes").await?, 5);
    assert_eq!(fs.read(id, 0, 10).await?.0, b"\0\0bytes");
    let two_changes = SetAttr {
        size: Some(4),
        mode: Some(0o600),
        ..Default::default()
    };
    assert_eq!(
        fs.setattr(id, two_changes).await.unwrap_err(),
        VfsError::PermissionDenied
    );
    assert_eq!(fs.getattr(id).await?.size, 4);
    fs.unmount().await?;
    let counts = fixture.finish();
    assert_eq!((counts.flush, counts.sync), (1, 2));
    assert_eq!(counts.release, counts.open + 1);
    Ok(())
}

#[tokio::test]
async fn c_xattrs_roundtrip_and_require_durable_callbacks() -> VfsResult<()> {
    for version in [29, 31, 312] {
        let fixture = Fixture::new(version, 0, false);
        let fs = fixture.fs();
        assert!(fs.capabilities().xattrs);
        let file = fs.lookup(ROOT, "hello.txt").await?;
        for id in [ROOT, file] {
            let key = "com.apple.ResourceFork";
            assert_eq!(fs.getxattr(id, key).await, Err(VfsError::NotFound));
            fs.setxattr(id, key, b"").await?;
            assert_eq!(fs.xattr_size(id, key).await?, 0);
            assert_eq!(fs.getxattr(id, key).await?, b"");
            fs.setxattr(id, key, b"a\0b").await?;
            assert_eq!(fs.xattr_size(id, key).await?, 3);
            assert_eq!(fs.xattr_size(id, "query-only").await?, 4096);
            assert_eq!(
                fs.xattr_size(id, "oversize").await,
                Err(VfsError::FileTooBig)
            );
            assert_eq!(fs.listxattr(id).await?, [key]);
            assert_eq!(fs.getxattr(id, key).await?, b"a\0b");
            assert_eq!(
                fs.setxattr(id, key, &vec![0; 65537]).await,
                Err(VfsError::FileTooBig)
            );
            fs.sync_volume().await?;
            fs.removexattr(id, key).await?;
            assert!(fs.listxattr(id).await?.is_empty());
            assert_eq!(fs.removexattr(id, key).await, Err(VfsError::NotFound));
            fs.fsync(id, false).await?;
        }
        fs.unmount().await?;
        let events = fixture.finish();
        assert_eq!(events.opendir, events.releasedir);
        assert_eq!(events.opendir, 2);
    }
    for (mode, ro, error) in [
        (0, true, VfsError::ReadOnly),
        (2, false, VfsError::Unsupported),
    ] {
        let fixture = Fixture::new(31, mode, ro);
        let fs = fixture.fs();
        let file = fs.lookup(ROOT, "hello.txt").await?;
        assert_eq!(fs.setxattr(file, "key", b"test").await, Err(error));
        assert!(fs.listxattr(file).await?.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn native_offsets_handle_short_replies_and_stale_stat_hints() -> VfsResult<()> {
    for version in [29, 312] {
        let fixture = Fixture::new(version, OPAQUE_OFFSETS, false);
        let fs = fixture.fs();
        let hello = fs.lookup(ROOT, "hello.txt").await?;
        for i in 0..14 {
            fs.create_file(ROOT, &format!("file{i}"), 0o600).await?;
        }
        let (first, eof) = fs.readdir(ROOT, 0, 4).await?;
        assert!(!eof);
        assert_eq!(first[0].id, hello);
        assert_eq!(fs.getattr(hello).await?.file_type, FileType::Regular);
        // Only two of four entries fit in the client's first reply.
        let mut cookie = first[1].cookie;
        assert_eq!(cookie, 4);
        let mut index = 1;
        loop {
            let (entries, eof) = fs.readdir(ROOT, cookie, 3).await?;
            for entry in entries {
                assert_eq!(entry.name, format!("file{index}"));
                assert_eq!(entry.cookie, cookie + 1);
                cookie = entry.cookie;
                index += 1;
            }
            if eof {
                break;
            }
        }
        assert_eq!(index, 14);
        let counts = fixture.finish();
        // 4 + peek, then four pages of 3 + peek and a last page of 1.
        assert_eq!((counts.entries, counts.seeks), (22, 5));
        assert_eq!((counts.opendir, counts.releasedir), (2, 2)); // enumeration and fsyncdir
        assert_eq!(counts.syncdir, 1);
    }
    Ok(())
}

#[tokio::test]
async fn unusable_offsets_replay_the_same_visible_sequence() -> VfsResult<()> {
    for (mode, seeks) in [
        (MIXED_OFFSETS, 0),
        (REPEATED_OFFSETS, 0),
        (NONSEEKABLE, 0),
        (IGNORED_OFFSETS, 1),
        (REJECTED_OFFSETS, 1),
    ] {
        let fixture = Fixture::new(31, mode, false);
        let fs = fixture.fs();
        fs.create_file(ROOT, "two", 0o600).await?;
        fs.create_file(ROOT, "three", 0o600).await?;
        let mut cookie = 0;
        for (i, name) in ["hello.txt", "two", "three"].into_iter().enumerate() {
            let (page, eof) = fs.readdir(ROOT, cookie, 1).await?;
            assert_eq!(page.len(), 1);
            assert_eq!(eof, i == 2);
            assert_eq!(page[0].name, name);
            cookie = page[0].cookie;
            assert_eq!(cookie, i as u64 + 3);
        }
        let counts = fixture.finish();
        assert_eq!(counts.seeks, seeks);
        assert_eq!(counts.opendir, counts.releasedir);
    }
    Ok(())
}

#[tokio::test]
async fn cookies_outside_the_page_and_namespace_changes_restart_safely() -> VfsResult<()> {
    let fixture = Fixture::new(29, OPAQUE_OFFSETS, false);
    let fs = fixture.fs();
    let dir = fs.create_dir(ROOT, "dir", 0o755).await?;
    for i in 0..5 {
        fs.create_file(dir, &format!("n{i}"), 0o600).await?;
    }
    assert_eq!(fs.readdir(dir, 0, 1).await?.0[0].name, "n0");
    assert_eq!(fs.readdir(dir, 5, 1).await?.0[0].name, "n3");
    assert_eq!(fs.readdir(dir, 3, 1).await?.0[0].name, "n1");
    fs.rename(ROOT, "dir", ROOT, "moved").await?;
    assert_eq!(fs.readdir(dir, 4, 1).await?.0[0].name, "n2");
    fs.remove(dir, "n0").await?;
    assert_eq!(fs.readdir(dir, 5, 1).await?.0[0].name, "n4");
    assert_eq!(
        fs.readdir(dir, 7, 1).await.unwrap_err(),
        VfsError::BadCookie
    );
    let counts = fixture.finish();
    assert_eq!(counts.seeks, 0);
    assert_eq!(counts.opendir, counts.releasedir);
    Ok(())
}

#[tokio::test]
async fn directory_errors_release_each_handle_once() -> VfsResult<()> {
    for mode in [SEEK_ERROR, INVALID_ENTRY, RELEASEDIR_ERROR] {
        let fixture = Fixture::new(31, mode, false);
        let fs = fixture.fs();
        fs.create_file(ROOT, "second", 0o600).await?;
        if mode == INVALID_ENTRY {
            assert_eq!(
                fs.readdir(ROOT, 0, 1).await.unwrap_err(),
                VfsError::InvalidArgument
            );
        } else {
            let (page, eof) = fs.readdir(ROOT, 0, 1).await?;
            assert!(!eof);
            if mode == SEEK_ERROR {
                assert!(matches!(
                    fs.readdir(ROOT, page[0].cookie, 1).await,
                    Err(VfsError::Io(_))
                ));
            } else {
                // Unmount a partially consumed, still-open directory.
                assert!(matches!(fs.unmount().await, Err(VfsError::Io(_))));
            }
        }
        let counts = fixture.finish();
        assert_eq!(counts.opendir, counts.releasedir);
        assert_eq!(counts.destroy, 1);
    }
    Ok(())
}

#[tokio::test]
async fn setattr_preflight_runs_before_truncate_for_both_apis() -> VfsResult<()> {
    let resize = SetAttr {
        size: Some(0),
        ..Default::default()
    };
    let invalid_time = Some(SetTime::Exact(Timestamp {
        secs: 0,
        nsecs: 1_000_000_000,
    }));
    for version in [29, 31] {
        for mode in [0, NO_CHMOD, NO_UTIMENS] {
            let fixture = Fixture::new(version, mode, false);
            let fs = fixture.fs();
            let id = fs.lookup(ROOT, "hello.txt").await?;
            for (changes, error) in [
                (
                    SetAttr {
                        mode: Some(0o10000),
                        ..resize
                    },
                    VfsError::InvalidArgument,
                ),
                (
                    SetAttr {
                        size: Some(u64::MAX),
                        ..resize
                    },
                    VfsError::FileTooBig,
                ),
                (
                    SetAttr {
                        atime: invalid_time,
                        ..resize
                    },
                    VfsError::InvalidArgument,
                ),
                (
                    SetAttr {
                        mtime: invalid_time,
                        ..resize
                    },
                    VfsError::InvalidArgument,
                ),
            ] {
                assert_eq!(fs.validate_setattr(changes), Err(error.clone()));
                assert_eq!(fs.setattr(id, changes).await.unwrap_err(), error);
            }
            if mode != 0 {
                let changes = SetAttr {
                    mode: Some(0o600),
                    mtime: Some(SetTime::Now),
                    ..resize
                };
                assert_eq!(fs.validate_setattr(changes), Err(VfsError::Unsupported));
                assert_eq!(
                    fs.setattr(id, changes).await.unwrap_err(),
                    VfsError::Unsupported
                );
            }
            let attr = fs.getattr(id).await?;
            assert_eq!((attr.size, attr.mode), (21, 0o644));
            let counts = fixture.finish();
            assert_eq!((counts.truncates, counts.sync), (0, 0));
        }
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_flushes_pending_handle_before_sync_and_release() -> VfsResult<()> {
    let fixture = Fixture::new(31, 0, false);
    let fs = fixture.fs();
    let id = fs.create_file(ROOT, "buffered", 0o600).await?;
    fs.open(id, true).await?;
    fs.write(id, 0, b"pending").await?;
    fs.unmount().await?;
    let counts = fixture.finish();
    assert_eq!((counts.flush, counts.sync, counts.syncdir), (1, 1, 1));
    assert_eq!((counts.release, counts.destroy), (2, 1));
    Ok(())
}

#[tokio::test]
async fn data_only_sync_preserves_metadata_and_directory_failures_are_retried() -> VfsResult<()> {
    let fixture = Fixture::new(31, SYNCDIR_ERROR, false);
    let fs = fixture.fs();
    let id = fs.create_file(ROOT, "pending", 0o600).await?;
    fs.setattr(
        id,
        SetAttr {
            mode: Some(0o640),
            ..Default::default()
        },
    )
    .await?;
    fs.fsync(id, true).await?;
    assert_eq!(fs.sync_volume().await, Err(VfsError::NoSpace));
    fs.sync_volume().await?;
    fs.sync_volume().await?;
    let counts = fixture.finish();
    assert_eq!((counts.sync, counts.data_only), (2, 1));
    assert_eq!(
        (counts.opendir, counts.releasedir, counts.syncdir),
        (2, 2, 2)
    );

    let fixture = Fixture::new(29, NO_SYNCDIR, false);
    let fs = fixture.fs();
    fs.create_dir(ROOT, "self-sync", 0o700).await?;
    fs.sync_volume().await?;
    assert_eq!(fs.fsync(ROOT, false).await, Err(VfsError::Unsupported));
    assert_eq!(
        fs.setxattr(ROOT, "key", b"v").await,
        Err(VfsError::Unsupported)
    );
    assert_eq!(fixture.finish().opendir, 0);
    Ok(())
}

#[tokio::test]
async fn directory_attribute_batches_validate_identity_and_preserve_row_errors() -> VfsResult<()> {
    let fixture = Fixture::new(31, 0, false);
    let fs = fixture.fs();
    let hello = fs.lookup(ROOT, "hello.txt").await?;
    fs.setxattr(hello, "key", b"value").await?;
    let stale = fs.create_file(ROOT, "replace", 0o600).await?;
    let ids = [hello, stale, ROOT, hello];
    let rows = fs.readdir_attrs(&ids, true).await?.unwrap();
    assert_eq!(rows.len(), ids.len());
    let first = rows[0].as_ref().unwrap();
    assert_eq!(
        (first.attr.id, first.has_named, first.opaque),
        (hello, true, false)
    );
    assert!(matches!(rows[1], Err(VfsError::Stale)));
    let root = rows[2].as_ref().unwrap();
    assert_eq!((root.attr.id, root.has_named), (ROOT, false));
    assert_eq!(rows[3].as_ref().unwrap().attr.id, hello);
    let rows = fs.readdir_attrs(&[hello], false).await?.unwrap();
    assert!(!rows[0].as_ref().unwrap().has_named);
    assert_eq!(
        fs.readdir_attrs(&[ROOT; MAX_DIR_BATCH + 1], false)
            .await
            .unwrap_err(),
        VfsError::InvalidArgument
    );
    let read_only = Fixture::new(29, 3, true);
    let rows = read_only.fs().readdir_attrs(&[ROOT], true).await?.unwrap();
    assert!(!rows[0].as_ref().unwrap().has_named);
    Ok(())
}

mod operations;
