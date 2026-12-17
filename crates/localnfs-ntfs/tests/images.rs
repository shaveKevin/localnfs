//! Real libntfs-3g tests. Only mkntfs newly-created regular files inside a
//! private temporary directory. No devices, system mounts or elevated access.
use localnfs_ntfs::{MountOptions, NtfsVfs};
mod common;
use common::{run, tool, Image};
use localnfs_vfs::{FileType, SetAttr, SetTime, Timestamp, Vfs, VfsError};
use std::{
    fs::{self, File},
    os::unix::fs::FileExt,
    process::Command,
    sync::Arc,
};

impl Image {
    fn copy(&self, name: &str, data: &[u8]) {
        let src = self.dir.join("source");
        fs::write(&src, data).unwrap();
        run(tool("ntfscp").arg(&self.path).arg(src).arg(name));
    }
}

#[tokio::test]
async fn reject_invalid_metadata_before_changing_size_or_creating_names() {
    let img = Image::new();
    let fs = img.mount();
    let root = fs.root_id();
    let file = fs.create_file(root, "protected", 0o640).await.unwrap();
    fs.write(file, 0, b"preserve these bytes").await.unwrap();
    let before = fs.getattr(file).await.unwrap();
    for mode in [0o4755, 0o2750, 0o1777, u32::MAX] {
        let changes = SetAttr {
            mode: Some(mode),
            size: Some(0),
            ..Default::default()
        };
        assert_eq!(fs.validate_setattr(changes), Err(VfsError::Unsupported));
        assert_eq!(
            fs.setattr(file, changes).await.unwrap_err(),
            VfsError::Unsupported
        );
        assert_eq!(
            fs.create_file(root, "absent", mode).await,
            Err(VfsError::Unsupported)
        );
        assert_eq!(fs.lookup(root, "absent").await, Err(VfsError::NotFound));
    }
    for secs in [i64::MIN, i64::MAX] {
        let invalid = SetAttr {
            size: Some(0),
            mtime: Some(SetTime::Exact(Timestamp { secs, nsecs: 0 })),
            ..Default::default()
        };
        assert_eq!(
            fs.setattr(file, invalid).await.unwrap_err(),
            VfsError::InvalidArgument
        );
    }
    let after = fs.getattr(file).await.unwrap();
    assert_eq!(
        (before.mode, before.size, before.ctime),
        (after.mode, after.size, after.ctime)
    );
    fs.unmount().await.unwrap();
    assert_eq!(
        run(tool("ntfscat").arg(&img.path).arg("/protected")),
        b"preserve these bytes"
    );
}

#[tokio::test]
async fn creation_time_survives_resize_rename_and_read_only_reopen() {
    let img = Image::new();
    let fs = img.mount();
    let root = fs.root_id();
    let id = fs.create_file(root, "original", 0o600).await.unwrap();
    fs.write(id, 0, b"data").await.unwrap();
    let birth = Timestamp {
        secs: -2,
        nsecs: 123_456_789,
    };
    let rounded = Timestamp {
        nsecs: 123_456_700,
        ..birth
    };
    let truncate = SetAttr {
        size: Some(0),
        ..Default::default()
    };
    for invalid in [
        Timestamp {
            secs: i64::MAX,
            ..birth
        },
        Timestamp {
            secs: -11_644_473_601,
            ..birth
        },
        Timestamp {
            nsecs: 1_000_000_000,
            ..birth
        },
    ] {
        assert_eq!(
            fs.setattr_with_birthtime(id, truncate, invalid).await,
            Err(VfsError::InvalidArgument)
        );
        assert_eq!(fs.read(id, 0, 4).await.unwrap().0, b"data");
    }
    let mtime = Timestamp {
        secs: 90,
        nsecs: 400,
    };
    fs.setattr_with_birthtime(
        id,
        SetAttr {
            size: Some(3),
            mtime: Some(SetTime::Exact(mtime)),
            ..Default::default()
        },
        birth,
    )
    .await
    .unwrap();
    fs.rename(root, "original", root, "renamed").await.unwrap();
    fs.unmount().await.unwrap();
    let ro = img.ro();
    let id = ro.lookup(root, "renamed").await.unwrap();
    let (attr, actual) = ro.getattr_with_birthtime(id).await.unwrap();
    assert_eq!((actual, attr.mtime, attr.size), (Some(rounded), mtime, 3));
    assert_ne!(attr.ctime, rounded);
    let rows = ro.readdir_attrs(&[id], false).await.unwrap().unwrap();
    assert_eq!(rows[0].as_ref().unwrap().birthtime, actual);
    assert_eq!(
        ro.setattr_with_birthtime(id, truncate, birth).await,
        Err(VfsError::ReadOnly)
    );
    ro.unmount().await.unwrap();
}

#[tokio::test]
async fn real_io_remount_and_exclusive_lock() {
    let img = Image::new();
    img.copy("/existing", b"from ntfscp");
    let fs = img.mount();
    let root = fs.root_id();
    assert_eq!(root & 0xffff_ffff_ffff, 5);
    assert_ne!(root >> 48, 0);
    assert_eq!(
        NtfsVfs::mount(&img.path, MountOptions::default())
            .unwrap_err()
            .code(),
        "BUSY"
    );
    assert_eq!(fs.parent_of(root).await.unwrap(), root);
    assert_eq!(
        fs.getattr(root).await.unwrap().file_type,
        FileType::Directory
    );
    let space = fs.statfs().await.unwrap();
    assert!(space.free > 0 && space.free < space.total && space.files_free > 0);
    let input = fs.lookup(root, "EXISTING").await.unwrap();
    assert_eq!(
        fs.read(input, 0, 20).await.unwrap(),
        (b"from ntfscp".to_vec(), true)
    );

    let file = fs.create_file(root, "example", 0o640).await.unwrap();
    let attr = fs.getattr(file).await.unwrap();
    assert_eq!((attr.mode, attr.uid, attr.gid), (0o640, 501, 20));
    assert_eq!(fs.write(file, 0, b"abc").await.unwrap(), 3);
    let bytes = vec![0x42; 130_000];
    assert_eq!(fs.write(file, 4096, &bytes).await.unwrap(), 130_000);
    assert!(fs.statfs().await.unwrap().free < space.free);
    assert_eq!(fs.read(file, 4096, u32::MAX).await.unwrap(), (bytes, true));
    assert_eq!(
        fs.read(file, 3, 4093).await.unwrap(),
        (vec![0; 4093], false)
    );
    let expected = Timestamp {
        secs: -10,
        nsecs: 123_456_700,
    };
    let attrs = fs
        .setattr(
            file,
            SetAttr {
                size: Some(3),
                mode: Some(0o600),
                atime: Some(SetTime::Now),
                mtime: Some(SetTime::Exact(expected)),
            },
        )
        .await
        .unwrap();
    assert_eq!(attrs.size, 3);
    assert_eq!(attrs.mtime, expected);
    assert!(attrs.atime.secs > 0);
    assert_ne!(attrs.change_id, attr.change_id);
    fs.fsync(file, false).await.unwrap();
    fs.flush(file).await.unwrap();
    fs.sync_volume().await.unwrap();
    fs.unmount().await.unwrap();
    assert_eq!(fs.lookup(root, "example").await, Err(VfsError::Stale));
    assert_eq!(run(tool("ntfscat").arg(&img.path).arg("/example")), b"abc");
    let ro = img.ro();
    assert_eq!(ro.capabilities().fsid, fs.capabilities().fsid);
    assert_eq!(ro.lookup(root, "example").await.unwrap(), file);
    let attrs = ro.getattr(file).await.unwrap();
    assert_eq!(attrs.mode, 0o600);
    assert_eq!(attrs.mtime, expected);
    assert_eq!(ro.read(file, 3, 20).await.unwrap(), (vec![], true));
    assert_eq!(ro.write(file, 0, b"x").await, Err(VfsError::ReadOnly));
    assert_eq!(
        ro.setxattr(file, "user.key", b"x").await,
        Err(VfsError::ReadOnly)
    );
    assert_eq!(ro.remove(root, "example").await, Err(VfsError::ReadOnly));
    ro.fsync(file, true).await.unwrap();
    ro.unmount().await.unwrap();
}

#[tokio::test]
async fn rename_links_and_streams() {
    let img = Image::new();
    let fs = img.mount();
    let root = fs.root_id();
    let dir = fs.create_dir(root, "dir", 0o750).await.unwrap();
    let sub = fs.create_dir(dir, "sub", 0o755).await.unwrap();
    let a = fs.create_file(dir, "original", 0o644).await.unwrap();
    let b = fs.create_file(root, "replace", 0o644).await.unwrap();
    fs.write(a, 0, b"payload").await.unwrap();
    fs.write(b, 0, b"old").await.unwrap();
    fs.link(b, dir, "other").await.unwrap();
    assert_eq!(fs.getattr(b).await.unwrap().nlink, 2);
    fs.rename(dir, "original", root, "replace").await.unwrap();
    assert_eq!(fs.lookup(root, "replace").await.unwrap(), a);
    assert_eq!(fs.lookup(dir, "original").await, Err(VfsError::NotFound));
    assert_eq!(fs.read(b, 0, 8).await.unwrap().0, b"old");
    assert_eq!(fs.getattr(b).await.unwrap().nlink, 1);
    assert_eq!(fs.parent_of(a).await.unwrap(), root);
    fs.remove(dir, "other").await.unwrap();
    assert_eq!(fs.getattr(b).await.unwrap_err(), VfsError::Stale);
    assert_eq!(
        fs.getattr(a ^ (1 << 48)).await.unwrap_err(),
        VfsError::Stale
    );
    let symlink = fs.symlink(sub, "link", "../../中文/file").await.unwrap();
    assert_eq!(fs.readlink(symlink).await.unwrap(), "../../中文/file");
    assert_eq!(
        fs.getattr(symlink).await.unwrap().file_type,
        FileType::Symlink
    );
    assert_eq!(
        fs.link(dir, root, "bad").await,
        Err(VfsError::PermissionDenied)
    );
    assert_eq!(fs.remove(root, "dir").await, Err(VfsError::NotEmpty));
    assert_eq!(
        fs.rename(root, "dir", sub, "cycle").await,
        Err(VfsError::InvalidArgument)
    );
    assert_eq!(
        fs.rename(root, "replace", root, "dir").await,
        Err(VfsError::IsADirectory)
    );
    let empty = fs.create_dir(root, "empty", 0o755).await.unwrap();
    assert_eq!(
        fs.rename(root, "empty", root, "dir").await,
        Err(VfsError::NotEmpty)
    );
    fs.rename(dir, "sub", root, "empty").await.unwrap();
    assert_eq!(fs.getattr(empty).await.unwrap_err(), VfsError::Stale);
    assert_eq!(fs.parent_of(sub).await.unwrap(), root);
    fs.remove(root, "dir").await.unwrap();
    fs.setxattr(a, "com.apple.FinderInfo", &[0; 32])
        .await
        .unwrap();
    fs.setxattr(a, "user.key", &[]).await.unwrap();
    assert_eq!(fs.getxattr(a, "user.key").await.unwrap(), b"");
    let blob = vec![0xaa; 1024 * 88];
    fs.setxattr(a, "user.key", &blob).await.unwrap();
    assert_eq!(fs.getxattr(a, "user.key").await.unwrap(), blob);
    fs.setxattr(a, "user.key", b"new").await.unwrap();
    assert_eq!(
        fs.listxattr(a).await.unwrap(),
        ["com.apple.FinderInfo", "user.key"]
    );
    fs.removexattr(a, "com.apple.FinderInfo").await.unwrap();
    assert_eq!(
        fs.getxattr(a, "com.apple.FinderInfo").await,
        Err(VfsError::NotFound)
    );
    fs.setxattr(sub, "user.dir", b"dir").await.unwrap();
    fs.unmount().await.unwrap();
    assert_eq!(
        run(tool("ntfscat").arg(&img.path).arg("/replace")),
        b"payload"
    );
    assert_eq!(
        run(tool("ntfscat")
            .args(["-n", "LocalNFS.xattr.user.key"])
            .arg(&img.path)
            .arg("/replace")),
        b"new"
    );
    let fs = img.mount();
    assert_eq!(fs.readlink(symlink).await.unwrap(), "../../中文/file");
    assert_eq!(fs.getxattr(sub, "user.dir").await.unwrap(), b"dir");
    assert_eq!(fs.getxattr(a, "user.key").await.unwrap(), b"new");
    fs.remove(sub, "link").await.unwrap();
    fs.remove(root, "empty").await.unwrap();
    fs.unmount().await.unwrap();
}

#[tokio::test]
async fn unicode_windows_rules_and_paged_directory() {
    let img = Image::new();
    let fs = Arc::new(img.mount());
    let root = fs.root_id();
    for name in [
        "",
        ".",
        "..",
        "CON",
        "nUl.txt",
        "aux .txt",
        "LPT²",
        "COM0",
        "lpt0.txt",
        "com7",
        "trail.",
        "space ",
        "file:stream",
        "a/b",
        "a\\b",
        "a*",
        "a\0b",
        "a\u{1}b",
    ] {
        assert_eq!(
            fs.create_file(root, name, 0o644).await,
            Err(VfsError::InvalidArgument),
            "{name:?}"
        );
    }
    assert_eq!(
        fs.create_file(root, &"🕊".repeat(128), 0o644).await,
        Err(VfsError::NameTooLong)
    );
    assert!(fs.lookup(root, "$MFT").await.is_err());
    assert!(fs.remove(root, "$MFT").await.is_err());
    assert_eq!(fs.getattr(0).await.unwrap_err(), VfsError::PermissionDenied);
    let original = "Cafe\u{301}-冬😀";
    let id = fs.create_file(root, original, 0o644).await.unwrap();
    assert_eq!(fs.lookup(root, "CAFÉ-冬😀").await.unwrap(), id);
    assert_eq!(
        fs.create_file(root, "CAFÉ-冬😀", 0o644).await,
        Err(VfsError::AlreadyExists)
    );
    assert_eq!(fs.readdir(root, 0, 1).await.unwrap().0[0].name, original);
    fs.rename(root, "café-冬😀", root, "CAFÉ-冬😀")
        .await
        .unwrap();
    assert_eq!(fs.readdir(root, 0, 2).await.unwrap().0[0].name, "CAFÉ-冬😀");
    fs.rename(root, "CAFÉ-冬😀", root, "café-冬😀")
        .await
        .unwrap();
    assert_eq!(fs.lookup(root, original).await.unwrap(), id);
    assert_eq!(
        fs.create_file(id, "child", 0o644).await,
        Err(VfsError::NotADirectory)
    );
    assert_eq!(
        fs.write(id, u64::MAX, b"x").await,
        Err(VfsError::FileTooBig)
    );
    assert_eq!(fs.read(root, 0, 3).await, Err(VfsError::IsADirectory));
    let mut jobs = Vec::new();
    for n in 0..128 {
        let fs = fs.clone();
        jobs.push(tokio::spawn(async move {
            let f = fs
                .create_file(root, &format!("File-{n:03}"), 0o644)
                .await
                .unwrap();
            fs.write(f, 0, &[n]).await.unwrap();
            f
        }));
    }
    for job in jobs {
        job.await.unwrap();
    }
    let mut seen = std::collections::HashSet::new();
    let mut cookie = 0;
    loop {
        let (page, eof) = fs.readdir(root, cookie, 7).await.unwrap();
        assert!(page.len() <= 7 && (!page.is_empty() || eof));
        for item in page {
            assert!(item.cookie >= 3 && seen.insert(item.cookie));
            assert_eq!(fs.lookup(root, &item.name).await.unwrap(), item.id);
            cookie = item.cookie;
        }
        if eof {
            break;
        }
    }
    assert_eq!(seen.len(), 129);
    assert_eq!(
        fs.readdir(root, u64::MAX, 1).await.unwrap_err(),
        VfsError::BadCookie
    );
    fs.remove(root, original).await.unwrap();
    drop(fs);
    let fs = img.mount();
    assert_eq!(fs.lookup(root, original).await, Err(VfsError::NotFound));
    assert_eq!(fs.readdir(root, 0, 200).await.unwrap().0.len(), 128);
}

#[tokio::test]
async fn hibernated_requires_explicit_removal_and_ro_preserves_image() {
    let img = Image::new();
    let mut data = vec![0; 4096];
    data[..4].copy_from_slice(b"HIBR");
    img.copy("/HiberFil.Sys", &data);
    let before = fs::read(&img.path).unwrap();
    let code = NtfsVfs::mount(&img.path, MountOptions::default()).unwrap_err();
    assert_eq!(code.code(), "HIBERNATED");
    let ro = img.ro();
    let id = ro.lookup(ro.root_id(), "hiberfil.sys").await.unwrap();
    assert_eq!(ro.read(id, 0, 4096).await.unwrap().0, data);
    ro.unmount().await.unwrap();
    assert!(before == fs::read(&img.path).unwrap());
    let options = MountOptions {
        remove_hiberfile: true,
        ..Default::default()
    };
    let fs = NtfsVfs::mount(&img.path, options).unwrap();
    assert_eq!(
        fs.lookup(fs.root_id(), "hiberfil.sys").await,
        Err(VfsError::NotFound)
    );
    fs.unmount().await.unwrap();
    let fs = img.mount();
    fs.unmount().await.unwrap();
}

#[test]
fn dirty_invalid_and_locked_images() {
    let img = Image::new();
    let file = File::options()
        .read(true)
        .write(true)
        .open(&img.path)
        .unwrap();
    let mut boot = [0u8; 512];
    file.read_exact_at(&mut boot, 0).unwrap();
    let cluster = u16::from_le_bytes(boot[11..13].try_into().unwrap()) as u64 * boot[13] as u64;
    let mft = u64::from_le_bytes(boot[48..56].try_into().unwrap()) * cluster;
    let exponent = boot[64] as i8;
    let record_size = if exponent < 0 {
        1 << -exponent
    } else {
        exponent as u64 * cluster
    };
    let volume_offset = mft + 3 * record_size;
    let mut record = vec![0; record_size as usize];
    file.read_exact_at(&mut record, volume_offset).unwrap();
    assert_eq!(&record[..4], b"FILE");
    // Set VOLUME_IS_DIRTY on this private image's $Volume information only.
    let mut pos = u16::from_le_bytes(record[20..22].try_into().unwrap()) as usize;
    loop {
        let kind = u32::from_le_bytes(record[pos..pos + 4].try_into().unwrap());
        if kind == 0x70 {
            break;
        }
        let len = u32::from_le_bytes(record[pos + 4..pos + 8].try_into().unwrap()) as usize;
        assert!(len > 0 && pos + len < record.len());
        pos += len;
    }
    // Mirror and primary agree, but both claim a value too short to contain
    // the flag. The bridge must refuse the unsafe flag writer.
    let mirror = u64::from_le_bytes(boot[56..64].try_into().unwrap()) * cluster;
    let lengths = [volume_offset, mirror + 3 * record_size].map(|base| base + pos as u64 + 16);
    assert_eq!(&record[pos + 16..pos + 20], &12u32.to_le_bytes());
    for offset in lengths {
        file.write_all_at(&10u32.to_le_bytes(), offset).unwrap();
    }
    let before = fs::read(&img.path).unwrap();
    assert_eq!(
        NtfsVfs::mount(&img.path, Default::default())
            .unwrap_err()
            .code(),
        "IO"
    );
    assert!(before == fs::read(&img.path).unwrap());
    drop(before);
    for offset in lengths {
        file.write_all_at(&12u32.to_le_bytes(), offset).unwrap();
    }
    pos += u16::from_le_bytes(record[pos + 20..pos + 22].try_into().unwrap()) as usize + 10;
    file.write_all_at(&[record[pos] | 1], volume_offset + pos as u64)
        .unwrap();
    // A mismatched $MFTMirr is corruption, distinct from a dirty but
    // structurally sound volume. Do not attempt to repair it.
    assert_eq!(
        NtfsVfs::mount(&img.path, Default::default())
            .unwrap_err()
            .code(),
        "IO"
    );
    file.write_all_at(&[record[pos] | 1], mirror + 3 * record_size + pos as u64)
        .unwrap();
    let before = fs::read(&img.path).unwrap();
    let err = NtfsVfs::mount(
        &img.path,
        MountOptions {
            remove_hiberfile: true,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(err.code(), "DIRTY");
    drop(img.ro());
    assert!(before == fs::read(&img.path).unwrap());
    file.write_all_at(b"-FVE-FS-", 3).unwrap();
    assert_eq!(
        NtfsVfs::mount(&img.path, Default::default())
            .unwrap_err()
            .code(),
        "LOCKED"
    );
    file.write_all_at(b"BAD BOOT", 3).unwrap();
    assert_eq!(
        NtfsVfs::mount(&img.path, Default::default())
            .unwrap_err()
            .code(),
        "NOT_NTFS"
    );
    let bad_options = MountOptions {
        read_only: true,
        remove_hiberfile: true,
        ..Default::default()
    };
    assert_eq!(
        NtfsVfs::mount(&img.path, bad_options).unwrap_err().code(),
        "INVALID"
    );
}

#[tokio::test]
async fn open_unlink_and_replace_hold_old_data_until_last_close() {
    let img = Image::new();
    let fs = img.mount();
    let root = fs.root_id();
    let dir = fs.create_dir(root, "folder", 0o755).await.unwrap();
    let file = fs.create_file(dir, "gone", 0o644).await.unwrap();
    fs.open(file, true).await.unwrap();
    fs.open(file, false).await.unwrap();
    fs.remove(dir, "gone").await.unwrap();
    fs.remove(root, "folder").await.unwrap();
    assert!(fs.readdir(root, 0, 100).await.unwrap().0.is_empty());
    assert_eq!(fs.getattr(file).await.unwrap().nlink, 0);
    fs.write(file, 0, b"held").await.unwrap();
    fs.close(file).await.unwrap();
    assert_eq!(fs.read(file, 0, 4).await.unwrap().0, b"held");
    fs.close(file).await.unwrap();
    assert_eq!(fs.getattr(file).await.unwrap_err(), VfsError::Stale);
    let orig = fs.create_file(root, "old", 0o644).await.unwrap();
    let dest = fs.create_file(root, "new", 0o644).await.unwrap();
    fs.write(dest, 0, b"before").await.unwrap();
    fs.open(dest, false).await.unwrap();
    fs.rename(root, "old", root, "new").await.unwrap();
    assert_eq!(fs.lookup(root, "new").await.unwrap(), orig);
    assert_eq!(fs.read(dest, 0, 6).await.unwrap().0, b"before");
    assert_eq!(fs.readdir(root, 0, 10).await.unwrap().0.len(), 1);
    fs.unmount().await.unwrap();
    let fs = img.mount();
    assert_eq!(fs.getattr(dest).await.unwrap_err(), VfsError::Stale);
    assert_eq!(fs.readdir(root, 0, 10).await.unwrap().0.len(), 1);
    fs.unmount().await.unwrap();
}

#[tokio::test]
async fn abrupt_exit_keeps_dirty_flag() {
    const CHILD: &str = "LOCALNFS_NTFS_TEST_ABRUPT_EXIT";
    if std::env::var_os(CHILD).is_some() {
        // Only the child creates and writes its own new, private image. Never
        // accept an image path from the environment, args or the test runner.
        let img = Image::new();
        let fs = img.mount();
        let file = fs
            .create_file(fs.root_id(), "committed", 0o644)
            .await
            .unwrap();
        fs.write(file, 0, b"test").await.unwrap();
        fs.fsync(file, false).await.unwrap();
        fs.sync_volume().await.unwrap();
        println!("CRASH_IMAGE={}", img.dir.display());
        std::process::exit(73); // skip destructors and clean unmount
    }
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "abrupt_exit_keeps_dirty_flag", "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert_eq!(child.status.code(), Some(73), "{child:?}");
    let stdout = String::from_utf8(child.stdout).unwrap();
    let img = Image::from_child(&stdout);
    let before = fs::read(&img.path).unwrap();
    assert_eq!(
        NtfsVfs::mount(&img.path, Default::default())
            .unwrap_err()
            .code(),
        "DIRTY"
    );
    let ro = img.ro();
    let file = ro.lookup(ro.root_id(), "committed").await.unwrap();
    assert_eq!(ro.read(file, 0, 20).await.unwrap().0, b"test");
    ro.unmount().await.unwrap();
    assert!(before == fs::read(&img.path).unwrap());
}

#[tokio::test]
async fn replace_preflights_exhausted_source_links() {
    let img = Image::new();
    let fs = img.mount();
    let root = fs.root_id();
    let src = fs.create_file(root, "source", 0o644).await.unwrap();
    let dst = fs.create_file(root, "target", 0o644).await.unwrap();
    fs.write(src, 0, b"source-payload").await.unwrap();
    fs.write(dst, 0, b"destination-payload").await.unwrap();
    fs.unmount().await.unwrap();

    // Simulate link-count exhaustion. Reject before changing either name.
    // Only touch a freshly formatted disposable image with a verified
    // resident payload, while it is unmounted.
    let raw = File::options()
        .read(true)
        .write(true)
        .open(&img.path)
        .unwrap();
    let mut boot = [0; 512];
    raw.read_exact_at(&mut boot, 0).unwrap();
    let cluster = u16::from_le_bytes(boot[11..13].try_into().unwrap()) as u64 * boot[13] as u64;
    let mft = u64::from_le_bytes(boot[48..56].try_into().unwrap()) * cluster;
    let record_size = 1usize << -(boot[64] as i8);
    let offset = mft + (src & 0xffff_ffff_ffff) * record_size as u64;
    let mut record = vec![0; record_size];
    raw.read_exact_at(&mut record, offset).unwrap();
    assert_eq!(&record[..4], b"FILE");
    assert!(record.windows(14).any(|w| w == b"source-payload"));
    assert_eq!(&record[18..20], &1u16.to_le_bytes());
    raw.write_all_at(&1024u16.to_le_bytes(), offset + 18)
        .unwrap();
    drop(raw);
    let fs = img.mount();
    assert_eq!(
        fs.rename(root, "source", root, "target").await,
        Err(VfsError::Unsupported)
    );
    assert_eq!(fs.lookup(root, "source").await.unwrap(), src);
    assert_eq!(fs.lookup(root, "target").await.unwrap(), dst);
    assert_eq!(fs.readdir(root, 0, 20).await.unwrap().0.len(), 2);
    fs.unmount().await.unwrap();
    assert_eq!(
        run(tool("ntfscat").arg(&img.path).arg("/source")),
        b"source-payload"
    );
    assert_eq!(
        run(tool("ntfscat").arg(&img.path).arg("/target")),
        b"destination-payload"
    );

    // Plausible but inconsistent count. An index entry exists, yet there
    // is only one FILE_NAME. Never free or unlink through that mismatch.
    let raw = File::options().write(true).open(&img.path).unwrap();
    raw.write_all_at(&2u16.to_le_bytes(), offset + 18).unwrap();
    drop(raw);
    let before = fs::read(&img.path).unwrap();
    let fs = img.mount();
    assert!(matches!(
        fs.remove(root, "source").await,
        Err(VfsError::Io(_))
    ));
    fs.unmount().await.unwrap();
    assert!(before == fs::read(&img.path).unwrap());
}

#[tokio::test]
async fn verified_descriptor_is_not_reopened_by_name() {
    let img = Image::new();
    let file = File::open(&img.path).unwrap();
    assert_eq!(
        NtfsVfs::mount_file(file, MountOptions::default())
            .unwrap_err()
            .code(),
        "READ_ONLY"
    );
    let file = File::options()
        .read(true)
        .append(true)
        .open(&img.path)
        .unwrap();
    assert_eq!(
        NtfsVfs::mount_file(file, MountOptions::default())
            .unwrap_err()
            .code(),
        "INVALID"
    );
    let file = File::options()
        .read(true)
        .write(true)
        .open(&img.path)
        .unwrap();
    let moved = img.dir.join("moved.raw");
    fs::rename(&img.path, &moved).unwrap();
    fs::write(&img.path, b"unrelated").unwrap();
    let volume = NtfsVfs::mount_file(file, MountOptions::default()).unwrap();
    let id = volume
        .create_file(volume.root_id(), "verified", 0o600)
        .await
        .unwrap();
    volume.write(id, 0, b"kept").await.unwrap();
    volume.fsync(id, false).await.unwrap();
    volume.unmount().await.unwrap();
    assert_eq!(fs::read(&img.path).unwrap(), b"unrelated");
    assert_eq!(run(tool("ntfscat").arg(moved).arg("/verified")), b"kept");
}

#[tokio::test]
async fn large_sectors_preserve_unaligned_edges_and_metadata() {
    let img = Image::with_sector(4096);
    let fs = img.mount();
    let root = fs.root_id();
    let mut bytes = vec![0x5a; 32769];
    let id = fs.create_file(root, "before", 0o600).await.unwrap();
    fs.write(id, 0, &bytes).await.unwrap();
    for (off, len) in [(1, 17), (4095, 8194), (32087, 681)] {
        bytes[off..off + len].fill(0x3c);
        let payload = &bytes[off..off + len];
        assert_eq!(fs.write(id, off as u64, payload).await.unwrap(), len as u32);
        fs.fsync(id, false).await.unwrap();
    }
    fs.setxattr(id, "edge", &[0x33; 8193]).await.unwrap();
    fs.create_file(root, "after", 0o644).await.unwrap();
    fs.rename(root, "before", root, "after").await.unwrap();
    fs.unmount().await.unwrap();
    let mut boot = [0; 512];
    File::open(&img.path)
        .unwrap()
        .read_exact_at(&mut boot, 0)
        .unwrap();
    assert_eq!(u16::from_le_bytes([boot[11], boot[12]]), 4096);
    assert!(run(tool("ntfscat").arg(&img.path).arg("/after")) == bytes);
    assert!(
        run(tool("ntfscat")
            .args(["-n", "LocalNFS.xattr.edge"])
            .arg(&img.path)
            .arg("/after"))
            == [0x33; 8193]
    );
    run(tool("ntfsfix").arg("--no-action").arg(&img.path));
    let ro = img.ro();
    assert_eq!(ro.getattr(id).await.unwrap().mode, 0o600);
    assert!(ro.recovery_report().await.unwrap().is_empty());
    ro.unmount().await.unwrap();
}

#[tokio::test]
async fn simultaneous_retention_never_claims_unrelated_links_or_xattrs() {
    let img = Image::new();
    let fs = img.mount();
    let root = fs.root_id();
    let decoy = ".localnfs-rename-0123456789abcdef0123456789abcdef";
    let unrelated = fs.create_file(root, decoy, 0o644).await.unwrap();
    fs.write(unrelated, 0, b"mine").await.unwrap();
    fs.setxattr(root, "LocalNFS.intent.user", b"also mine")
        .await
        .unwrap();
    assert_eq!(fs.recovery_report().await, Err(VfsError::PermissionDenied));
    let mut retained = Vec::new();
    for n in 0..10 {
        let original = format!("file-{n}");
        let id = fs.create_file(root, &original, 0o600).await.unwrap();
        fs.open(id, true).await.unwrap();
        fs.remove(root, &original).await.unwrap();
        fs.write(id, 0, &[n]).await.unwrap();
        retained.push(id);
        assert_eq!(fs.readdir(root, 0, 20).await.unwrap().0.len(), 1);
    }
    for (n, id) in retained.into_iter().enumerate().step_by(2) {
        assert_eq!(fs.read(id, 0, 1).await.unwrap().0, [n as u8]);
        fs.close(id).await.unwrap();
    }
    fs.unmount().await.unwrap(); // clean the other half during shutdown
    assert_eq!(
        run(tool("ntfscat").arg(&img.path).arg(format!("/{decoy}"))),
        b"mine"
    );
    let fs = img.mount();
    assert_eq!(fs.lookup(root, decoy).await.unwrap(), unrelated);
    assert_eq!(
        fs.getxattr(root, "LocalNFS.intent.user").await.unwrap(),
        b"also mine"
    );
    assert_eq!(fs.readdir(root, 0, 20).await.unwrap().0.len(), 1);
    fs.unmount().await.unwrap();
    run(tool("ntfsfix").arg("--no-action").arg(&img.path));
}

#[tokio::test]
async fn long_unicode_names_round_trip_nonresident_intent() {
    let img = Image::new();
    let fs = img.mount();
    let root = fs.root_id();
    let from = "甲".repeat(255);
    let to = "乙".repeat(255);
    let src = fs.create_file(root, &from, 0o644).await.unwrap();
    fs.write(src, 0, b"long").await.unwrap();
    fs.create_file(root, &to, 0o644).await.unwrap();
    fs.rename(root, &from, root, &to).await.unwrap();
    fs.unmount().await.unwrap();
    let fs = img.mount();
    assert_eq!(fs.lookup(root, &to).await.unwrap(), src);
    assert_eq!(fs.read(src, 0, 4).await.unwrap().0, b"long");
    fs.unmount().await.unwrap();
    run(tool("ntfsfix").arg("--no-action").arg(&img.path));
}

#[tokio::test]
async fn malformed_reserved_stream_on_clean_image_fails_closed() {
    let img = Image::new();
    let input = img.dir.join("malformed");
    fs::write(&input, b"untrusted").unwrap();
    let name = "LocalNFS.intent.0123456789abcdef0123456789abcdef";
    run(tool("ntfscp")
        .args(["-i", "-N", name])
        .arg(&img.path)
        .arg(&input)
        .arg("5"));
    let before = fs::read(&img.path).unwrap();
    let err = NtfsVfs::mount(&img.path, MountOptions::default()).unwrap_err();
    assert_eq!(err.code(), "DIRTY");
    assert!(err.to_string().contains("intent"));
    let ro = img.ro();
    assert!(matches!(ro.recovery_report().await, Err(VfsError::Io(_))));
    ro.unmount().await.unwrap();
    assert!(before == fs::read(&img.path).unwrap());
}

#[test]
fn truncated_and_invalid_sector_geometry_is_rejected_before_writes() {
    let img = Image::new();
    let raw = File::options().write(true).open(&img.path).unwrap();
    let length = raw.metadata().unwrap().len();
    raw.set_len(length - 8192).unwrap();
    let before = fs::read(&img.path).unwrap();
    assert_eq!(
        NtfsVfs::mount(&img.path, MountOptions::default())
            .unwrap_err()
            .code(),
        "IO"
    );
    assert!(before == fs::read(&img.path).unwrap());
    raw.set_len(length).unwrap();
    raw.write_all_at(&513u16.to_le_bytes(), 11).unwrap();
    assert_eq!(
        NtfsVfs::mount(&img.path, MountOptions::default())
            .unwrap_err()
            .code(),
        "NOT_NTFS"
    );
}

#[tokio::test]
async fn changed_boot_identity_prevents_clean_marker() {
    let img = Image::new();
    let fs = img.mount();
    let id = fs.create_file(fs.root_id(), "safe", 0o644).await.unwrap();
    fs.write(id, 0, b"saved").await.unwrap();
    fs.sync_volume().await.unwrap();
    // A changed boot serial invalidates ownership of the on-disk dirty bit.
    let raw = File::options().write(true).open(&img.path).unwrap();
    raw.write_all_at(&(fs.capabilities().fsid ^ 1).to_le_bytes(), 72)
        .unwrap();
    raw.sync_all().unwrap();
    drop(raw);
    assert!(matches!(fs.unmount().await, Err(VfsError::Io(_))));
    assert_eq!(
        NtfsVfs::mount(&img.path, Default::default())
            .unwrap_err()
            .code(),
        "DIRTY"
    );
    assert_eq!(
        run(tool("ntfscat").arg("-f").arg(&img.path).arg("/safe")),
        b"saved"
    );
}

#[tokio::test]
async fn shutdown_releases_lock_even_while_a_spawn_still_holds_a_descriptor() {
    let img = Image::new();
    let file = File::options()
        .read(true)
        .write(true)
        .open(&img.path)
        .unwrap();
    // Model the brief window between another thread's fork and exec. This
    // descriptor is deliberately never used for I/O.
    let inherited = file.try_clone().unwrap();
    let fs = NtfsVfs::mount_file(file, MountOptions::default()).unwrap();
    assert_eq!(
        NtfsVfs::mount(&img.path, Default::default())
            .unwrap_err()
            .code(),
        "BUSY"
    );
    fs.unmount().await.unwrap();
    let next = img.mount();
    drop(inherited);
    assert_eq!(
        NtfsVfs::mount(&img.path, Default::default())
            .unwrap_err()
            .code(),
        "BUSY"
    );
    next.unmount().await.unwrap();
}

#[tokio::test]
async fn listing_can_describe_opaque_entries_but_never_open_or_modify_them() {
    let img = Image::new();
    let fs = img.mount();
    let root = fs.root_id();
    let a = fs.create_file(root, "alpha", 0o644).await.unwrap();
    let b = fs.create_file(root, "beta", 0o644).await.unwrap();
    let c = fs.create_file(root, "gamma", 0o644).await.unwrap();
    fs.setxattr(b, "user.note", b"hello").await.unwrap();
    fs.unmount().await.unwrap();
    // Mark two disposable records in STANDARD_INFORMATION. This fixture checks
    // flag handling, not Windows EFS decryption or reparse target semantics.
    let raw = File::options()
        .read(true)
        .write(true)
        .open(&img.path)
        .unwrap();
    let mut boot = [0; 512];
    raw.read_exact_at(&mut boot, 0).unwrap();
    let cluster = u16::from_le_bytes(boot[11..13].try_into().unwrap()) as u64 * boot[13] as u64;
    let mft = u64::from_le_bytes(boot[48..56].try_into().unwrap()) * cluster;
    let record_size = 1usize << -(boot[64] as i8);
    for (id, flag) in [(a, 0x400u32), (c, 0x4000u32)] {
        let offset = mft + (id & 0xffff_ffff_ffff) * record_size as u64;
        let mut record = vec![0; record_size];
        raw.read_exact_at(&mut record, offset).unwrap();
        assert_eq!(&record[..4], b"FILE");
        let attr = u16::from_le_bytes(record[20..22].try_into().unwrap()) as usize;
        assert_eq!(&record[attr..attr + 4], &16u32.to_le_bytes());
        let value =
            attr + u16::from_le_bytes(record[attr + 20..attr + 22].try_into().unwrap()) as usize;
        let flags = u32::from_le_bytes(record[value + 32..value + 36].try_into().unwrap());
        raw.write_all_at(&(flags | flag).to_le_bytes(), offset + value as u64 + 32)
            .unwrap();
    }
    drop(raw);
    let before = fs::read(&img.path).unwrap();
    let fs = localnfs_vfs::ExportFs::new(
        Arc::new(img.mount()),
        false,
        false,
        std::time::Duration::ZERO,
    );
    let rows = fs.readdir_attrs(&[a, b, c], true).await.unwrap().unwrap();
    assert_eq!(rows.len(), 3);
    for (id, row) in [a, b, c].into_iter().zip(rows) {
        let row = row.unwrap();
        assert_eq!(row.attr.id, id);
        assert_eq!(row.has_named, id == b);
        assert_eq!(row.opaque, id != b);
        if id != b {
            assert_eq!(row.attr.mode, 0);
            assert_eq!(fs.getattr(id).await.unwrap_err(), VfsError::Unsupported);
            assert_eq!(fs.read(id, 0, 1).await, Err(VfsError::Unsupported));
            assert_eq!(fs.write(id, 0, b"x").await, Err(VfsError::Unsupported));
        }
    }
    assert_eq!(fs.getxattr(b, "user.note").await.unwrap(), b"hello");
    assert_eq!(
        fs.readdir_attrs(&[b; localnfs_vfs::MAX_DIR_BATCH + 1], true)
            .await
            .unwrap_err(),
        VfsError::InvalidArgument
    );
    fs.unmount().await.unwrap();
    assert_eq!(before, fs::read(&img.path).unwrap());
}

/// Byte offsets of the 16-bit $VOLUME_INFORMATION flags in $MFT and $MFTMirr.
fn volume_flag_offsets(file: &File) -> [u64; 2] {
    let mut boot = [0u8; 512];
    file.read_exact_at(&mut boot, 0).unwrap();
    let cluster = u16::from_le_bytes(boot[11..13].try_into().unwrap()) as u64 * boot[13] as u64;
    let mft = u64::from_le_bytes(boot[48..56].try_into().unwrap()) * cluster;
    let mirror = u64::from_le_bytes(boot[56..64].try_into().unwrap()) * cluster;
    let exponent = boot[64] as i8;
    let record_size = if exponent < 0 {
        1 << -exponent
    } else {
        exponent as u64 * cluster
    };
    let mut record = vec![0; record_size as usize];
    file.read_exact_at(&mut record, mft + 3 * record_size)
        .unwrap();
    assert_eq!(&record[..4], b"FILE");
    let mut pos = u16::from_le_bytes(record[20..22].try_into().unwrap()) as usize;
    while u32::from_le_bytes(record[pos..pos + 4].try_into().unwrap()) != 0x70 {
        let len = u32::from_le_bytes(record[pos + 4..pos + 8].try_into().unwrap()) as usize;
        assert!(len > 0 && pos + len < record.len());
        pos += len;
    }
    // VOLUME_INFORMATION: 8 reserved bytes, major, minor, then the flags.
    pos += u16::from_le_bytes(record[pos + 20..pos + 22].try_into().unwrap()) as usize + 10;
    // Never straddle an update sequence slot at the end of a 512-byte sector.
    assert!(pos % 512 < 510);
    [mft, mirror].map(|base| base + 3 * record_size + pos as u64)
}

fn volume_flags(file: &File) -> [u16; 2] {
    volume_flag_offsets(file).map(|offset| {
        let mut flags = [0u8; 2];
        file.read_exact_at(&mut flags, offset).unwrap();
        u16::from_le_bytes(flags)
    })
}

fn set_volume_flags(file: &File, flags: u16) {
    for offset in volume_flag_offsets(file) {
        file.write_all_at(&flags.to_le_bytes(), offset).unwrap();
    }
}

#[tokio::test]
async fn windows_short_name_flag_is_writable_and_preserved_other_unknown_bits_refused() {
    let img = Image::new();
    let file = File::options()
        .read(true)
        .write(true)
        .open(&img.path)
        .unwrap();
    assert_eq!(volume_flags(&file), [0, 0]);
    // Windows 8.1+ default for non-boot volumes: 8.3 name creation disabled.
    set_volume_flags(&file, 0x0080);

    let fs = img.mount();
    let id = fs
        .create_file(fs.root_id(), "kept.txt", 0o644)
        .await
        .unwrap();
    fs.write(id, 0, b"short names off").await.unwrap();
    fs.fsync(id, false).await.unwrap();
    // Dirty while mounted, with the preserved bit still set in both copies.
    assert_eq!(volume_flags(&file), [0x0081, 0x0081]);
    fs.unmount().await.unwrap();
    assert_eq!(volume_flags(&file), [0x0080, 0x0080]);
    let ro = img.ro();
    let id = ro.lookup(ro.root_id(), "kept.txt").await.unwrap();
    assert_eq!(ro.read(id, 0, 64).await.unwrap().0, b"short names off");
    ro.unmount().await.unwrap();

    // Any other bit outside the known mask still blocks a writable mount,
    // before anything is written. Read-only access is unaffected.
    set_volume_flags(&file, 0x0180);
    let before = fs::read(&img.path).unwrap();
    assert_eq!(
        NtfsVfs::mount(&img.path, Default::default())
            .unwrap_err()
            .code(),
        "UNSUPPORTED"
    );
    assert!(before == fs::read(&img.path).unwrap());
    let ro = img.ro();
    assert!(ro.lookup(ro.root_id(), "kept.txt").await.is_ok());
    ro.unmount().await.unwrap();
    assert_eq!(volume_flags(&file), [0x0180, 0x0180]);
}
