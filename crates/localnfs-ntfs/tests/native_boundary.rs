//! Only disposable regular images made in the private test directory.
//! The fixtures exercise individual NTFS records, never a host mount.
use localnfs_ntfs::{MountOptions, NtfsVfs};
use localnfs_vfs::{FileType, SetAttr, Vfs, VfsError};
use std::{
    fs::{self, File},
    os::unix::fs::FileExt,
};
#[allow(dead_code)]
mod common;
use common::{run, tool, Image};

fn word(b: &[u8], i: usize) -> usize {
    usize::from(u16::from_le_bytes([b[i], b[i + 1]]))
}

fn dword(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}

// mkntfs here uses a contiguous first MFT run, 512-byte sectors and 1 KiB
// records. Change a single field without touching the sector fixup words.
fn edit(img: &Image, id: u64, ty: u32, field: impl FnOnce(&[u8]) -> (usize, Vec<u8>)) {
    let file = File::options()
        .read(true)
        .write(true)
        .open(&img.path)
        .unwrap();
    let mut boot = [0; 512];
    file.read_exact_at(&mut boot, 0).unwrap();
    assert_eq!((word(&boot, 11), boot[64] as i8), (512, -10));
    let cluster = 512 * u64::from(boot[13]);
    let start = u64::from_le_bytes(boot[48..56].try_into().unwrap()) * cluster;
    let offset = start + (id & 0xffff_ffff_ffff) * 1024;
    let mut record = [0; 1024];
    file.read_exact_at(&mut record, offset).unwrap();
    assert_eq!(&record[..4], b"FILE");
    assert_eq!(word(&record, 16) as u64, id >> 48);
    assert_eq!(u64::from(dword(&record, 44)), id & 0xffff_ffff_ffff);
    let mut pos = word(&record, 20);
    loop {
        let found = dword(&record, pos);
        assert_ne!(found, u32::MAX, "missing attribute {ty:x}");
        let bytes = dword(&record, pos + 4) as usize;
        assert!(bytes >= 24 && pos + bytes <= record.len());
        if found == ty {
            let (rel, value) = field(&record[pos..pos + bytes]);
            assert!(rel + value.len() <= bytes);
            assert!((pos + rel) % 512 + value.len() <= 510);
            file.write_all_at(&value, offset + (pos + rel) as u64)
                .unwrap();
            break;
        }
        pos += bytes;
    }
}

fn add_flags(img: &Image, id: u64, flags: u32) {
    edit(img, id, 0x10, |a| {
        let i = word(a, 20) + 32;
        (i, (dword(a, i) | flags).to_le_bytes().to_vec())
    });
}

fn put_attribute(img: &Image, id: u64, arguments: &[&str], data: &[u8]) {
    let payload = img.dir.join("attribute");
    fs::write(&payload, data).unwrap();
    run(tool("ntfscp")
        .arg("-i")
        .args(arguments)
        .arg(&img.path)
        .arg(payload)
        .arg((id & 0xffff_ffff_ffff).to_string()));
}

fn symlink_data(path: &str) -> Vec<u8> {
    // Real Windows byte layout, with a separate print name preceding the
    // substitute name. The terminator between them is outside both ranges.
    let value: Vec<_> = path.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let n = value.len() as u16;
    let mut data = Vec::from(0xa000_000cu32.to_le_bytes());
    for field in [14 + 2 * n, 0, n + 2, n, 0, n] {
        data.extend(field.to_le_bytes());
    }
    data.extend(1u32.to_le_bytes());
    data.extend(&value);
    data.extend([0, 0]);
    data.extend(value);
    data
}

#[test]
fn reject_malformed_geometry_before_entering_the_native_parser() {
    let img = Image::new();
    let file = File::options()
        .read(true)
        .write(true)
        .open(&img.path)
        .unwrap();
    let before = fs::read(&img.path).unwrap();
    let mut boot = [0; 512];
    file.read_exact_at(&mut boot, 0).unwrap();
    let sectors = u64::from_le_bytes(boot[40..48].try_into().unwrap());
    let clusters = sectors / u64::from(boot[13]);
    for (at, replacement) in [
        (13, vec![0]),
        (13, vec![3]),
        (13, vec![240]),
        (13, vec![241]),
        (13, vec![254]),
        (40, i64::MAX.to_le_bytes().to_vec()),
        (48, clusters.to_le_bytes().to_vec()),
        (56, u64::MAX.to_le_bytes().to_vec()),
        (56, boot[48..56].to_vec()),
        (64, vec![0]),
        (64, vec![0x80]),
        (64, vec![64]),
        (68, vec![0xe1]),
        (68, vec![32]),
        (510, vec![0, 0]),
    ] {
        file.write_all_at(&replacement, at).unwrap();
        for read_only in [false, true] {
            let options = MountOptions {
                read_only,
                ..Default::default()
            };
            let err = NtfsVfs::mount(&img.path, options).unwrap_err();
            assert_eq!(err.code(), "NOT_NTFS", "offset {at}, {replacement:?}");
        }
        file.write_all_at(&boot, 0).unwrap();
    }
    assert!(before == fs::read(&img.path).unwrap());
}

#[tokio::test]
async fn read_only_windows_symlinks_reject_other_tags_unsafe_targets_and_malformed_records() {
    let img = Image::new();
    let fs = img.mount();
    let root = fs.root_id();
    let link = fs.create_file(root, "filelink", 0o644).await.unwrap();
    let dir = fs.create_dir(root, "dirlink", 0o755).await.unwrap();
    let mixed = fs.create_file(root, "mixed", 0o644).await.unwrap();
    let unflagged = fs.create_file(root, "hidden", 0o644).await.unwrap();
    let good = symlink_data(r"目录\😀.txt");
    let mut junction = good.clone();
    junction[..4].copy_from_slice(&0xa000_0003u32.to_le_bytes());
    let mut malformed = good.clone();
    malformed[8..10].copy_from_slice(&65534u16.to_le_bytes());
    let mut bad = vec![(mixed, good.clone()), (unflagged, good.clone())];
    for payload in [
        junction,
        malformed,
        symlink_data(r"..\escape"),
        symlink_data(r"C:\system"),
        symlink_data(r"\\server\share"),
        symlink_data(r"folder\COM¹.txt"),
        symlink_data("doc:secret"),
    ] {
        let id = fs
            .create_file(root, &format!("bad{}", bad.len()), 0o644)
            .await
            .unwrap();
        bad.push((id, payload));
    }
    fs.unmount().await.unwrap();
    for (id, payload) in [(link, &good), (dir, &good)]
        .into_iter()
        .chain(bad.iter().map(|(id, bytes)| (*id, bytes)))
    {
        put_attribute(&img, id, &["-a", "192"], payload);
        if id != unflagged {
            add_flags(&img, id, if id == mixed { 0x4400 } else { 0x400 });
        }
    }
    let before = fs::read(&img.path).unwrap();
    let fs = img.mount();
    for (name, id) in [("filelink", link), ("dirlink", dir)] {
        assert_eq!(fs.lookup(root, name).await.unwrap(), id);
        assert_eq!(fs.readlink(id).await.unwrap(), "目录/😀.txt");
        let metadata = fs.getattr(id).await.unwrap();
        assert_eq!(metadata.file_type, FileType::Symlink);
        assert_eq!(metadata.size, "目录/😀.txt".len() as u64);
        assert_eq!(metadata.mode & 0o222, 0);
        let row = fs
            .readdir_attrs(&[id], true)
            .await
            .unwrap()
            .unwrap()
            .pop()
            .unwrap()
            .unwrap();
        assert_eq!(row.attr.file_type, FileType::Symlink);
        assert!(!row.opaque && !row.has_named);
        assert_eq!(fs.read(id, 0, 1).await, Err(VfsError::Unsupported));
        assert_eq!(fs.write(id, 0, b"x").await, Err(VfsError::Unsupported));
        assert_eq!(
            fs.readdir(id, 0, 1).await.unwrap_err(),
            VfsError::Unsupported
        );
        assert_eq!(fs.lookup(id, "x").await, Err(VfsError::Unsupported));
        assert_eq!(fs.setxattr(id, "x", b"x").await, Err(VfsError::Unsupported));
        assert_eq!(fs.link(id, root, "alias").await, Err(VfsError::Unsupported));
        assert_eq!(fs.remove(root, name).await, Err(VfsError::Unsupported));
        assert_eq!(
            fs.rename(root, name, root, "new").await,
            Err(VfsError::Unsupported)
        );
    }
    for (id, _) in bad {
        assert_eq!(fs.readlink(id).await, Err(VfsError::Unsupported));
        assert_eq!(fs.getattr(id).await.unwrap_err(), VfsError::Unsupported);
        let row = fs
            .readdir_attrs(&[id], true)
            .await
            .unwrap()
            .unwrap()
            .pop()
            .unwrap()
            .unwrap();
        assert!(row.opaque && !row.has_named);
        assert_eq!(row.attr.mode, 0);
        assert_eq!(fs.write(id, 0, b"x").await, Err(VfsError::Unsupported));
    }
    fs.unmount().await.unwrap();
    assert!(before == fs::read(&img.path).unwrap());
    let ro = img.ro();
    assert_eq!(ro.readlink(link).await.unwrap(), "目录/😀.txt");
    ro.unmount().await.unwrap();
}

#[tokio::test]
async fn refuse_unflagged_efs_metadata_and_preserve_windows_security_descriptor() {
    let img = Image::new();
    let fs = img.mount();
    let root = fs.root_id();
    let efs = fs.create_file(root, "encrypted", 0o644).await.unwrap();
    let stream = fs.create_file(root, "encrypted-data", 0o644).await.unwrap();
    let ordinary = fs.create_file(root, "owner", 0o644).await.unwrap();
    fs.write(efs, 0, b"opaque").await.unwrap();
    fs.write(stream, 0, b"opaque").await.unwrap();
    fs.unmount().await.unwrap();
    // Logged utility stream evidence only. No decryptable keys or ciphertext.
    put_attribute(&img, efs, &["-a", "256", "-N", "$EFS"], b"protected");
    edit(&img, stream, 0x80, |_| {
        (12, 0x4000u16.to_le_bytes().to_vec())
    });
    let before = fs::read(&img.path).unwrap();
    let fs = img.mount();
    assert_eq!(fs.read(stream, 0, 10).await, Err(VfsError::Unsupported));
    assert_eq!(fs.write(stream, 0, b"x").await, Err(VfsError::Unsupported));
    assert_eq!(fs.read(efs, 0, 10).await, Err(VfsError::Unsupported));
    assert_eq!(fs.write(efs, 0, b"x").await, Err(VfsError::Unsupported));
    assert_eq!(
        fs.setxattr(efs, "x", b"x").await,
        Err(VfsError::Unsupported)
    );
    assert_eq!(
        fs.remove(root, "encrypted").await,
        Err(VfsError::Unsupported)
    );
    assert_eq!(
        fs.rename(root, "owner", root, "encrypted").await,
        Err(VfsError::Unsupported)
    );
    fs.unmount().await.unwrap();
    assert!(before == fs::read(&img.path).unwrap());

    let descriptor = |path: &str| run(tool("ntfscat").args(["-a", "80"]).arg(&img.path).arg(path));
    let acl = descriptor("/owner");
    assert!(acl.len() >= 20);
    let fs = img.mount();
    fs.setattr(
        ordinary,
        SetAttr {
            mode: Some(0o600),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    fs.write(ordinary, 0, b"data").await.unwrap();
    fs.setxattr(ordinary, "user.example", b"value")
        .await
        .unwrap();
    fs.rename(root, "owner", root, "renamed").await.unwrap();
    fs.unmount().await.unwrap();
    assert_eq!(descriptor("/renamed"), acl);
}

#[tokio::test]
async fn parent_lookup_rejects_stale_sequence_numbers() {
    let img = Image::new();
    let fs = img.mount();
    let parent = fs.create_dir(fs.root_id(), "dir", 0o755).await.unwrap();
    let child = fs.create_file(parent, "child", 0o644).await.unwrap();
    assert_eq!(fs.parent_of(child).await.unwrap(), parent);
    fs.unmount().await.unwrap();
    edit(&img, child, 0x30, |a| {
        let start = word(a, 20);
        assert_eq!(&a[start..start + 8], &parent.to_le_bytes());
        (start, (parent ^ (2 << 48)).to_le_bytes().to_vec())
    });
    let before = fs::read(&img.path).unwrap();
    let fs = img.mount();
    assert_eq!(fs.parent_of(child).await, Err(VfsError::Stale));
    fs.unmount().await.unwrap();
    assert!(before == fs::read(&img.path).unwrap());
}

#[tokio::test]
async fn reserve_windows_device_stems_on_all_destinations() {
    let img = Image::new();
    let fs = img.mount();
    let root = fs.root_id();
    let id = fs.create_file(root, "source", 0o644).await.unwrap();
    for name in [
        "cOn .doc",
        "pRn...",
        "Aux.log",
        "Nul .txt",
        "CONIN$",
        "ConOut$.txt",
        "cLoCk$",
        "com0",
        "LpT0.bin",
        "COM9.log",
        "Lpt¹",
        "coM².tar.gz",
        "LPT³ .txt",
    ] {
        assert_eq!(
            fs.create_file(root, name, 0o644).await,
            Err(VfsError::InvalidArgument)
        );
        assert_eq!(
            fs.create_dir(root, name, 0o755).await,
            Err(VfsError::InvalidArgument)
        );
        assert_eq!(
            fs.symlink(root, name, "source").await,
            Err(VfsError::InvalidArgument)
        );
        assert_eq!(
            fs.link(id, root, name).await,
            Err(VfsError::InvalidArgument)
        );
        assert_eq!(
            fs.rename(root, "source", root, name).await,
            Err(VfsError::InvalidArgument)
        );
    }
    assert_eq!(fs.lookup(root, "source").await.unwrap(), id);
    for name in ["com10", "LPTx", "console", ".aux", "a".repeat(255).as_str()] {
        fs.create_file(root, name, 0o644).await.unwrap();
    }
    fs.unmount().await.unwrap();
}

#[tokio::test]
async fn refuse_inconsistent_nonresident_lengths_before_native_io() {
    let img = Image::new();
    let fs = img.mount();
    let id = fs.create_file(fs.root_id(), "data", 0o644).await.unwrap();
    fs.write(id, 0, &[7; 8192]).await.unwrap();
    fs.unmount().await.unwrap();
    for init in [-1i64, 8193, i64::MAX] {
        edit(&img, id, 0x80, |a| {
            assert_eq!(a[8], 1);
            (56, init.to_le_bytes().to_vec())
        });
        let before = fs::read(&img.path).unwrap();
        let fs = img.mount();
        assert!(matches!(fs.read(id, 0, 128).await, Err(VfsError::Io(_))));
        fs.unmount().await.unwrap();
        assert!(before == fs::read(&img.path).unwrap());
    }
}

#[tokio::test]
async fn windows_readonly_blocks_named_and_unnamed_writes_until_explicit_mode_change() {
    let img = Image::new();
    let fs = img.mount();
    let id = fs
        .create_file(fs.root_id(), "protected", 0o644)
        .await
        .unwrap();
    fs.write(id, 0, b"data").await.unwrap();
    fs.setxattr(id, "note", b"note").await.unwrap();
    fs.unmount().await.unwrap();
    add_flags(&img, id, 1);
    let before = fs::read(&img.path).unwrap();
    let fs = img.mount();
    assert_eq!(fs.getattr(id).await.unwrap().mode & 0o222, 0);
    assert_eq!(fs.write(id, 0, b"x").await, Err(VfsError::PermissionDenied));
    assert_eq!(
        fs.setxattr(id, "note", b"x").await,
        Err(VfsError::PermissionDenied)
    );
    assert_eq!(
        fs.writexattr(id, "note", 0, b"x").await,
        Err(VfsError::PermissionDenied)
    );
    assert_eq!(
        fs.truncatexattr(id, "note", 1).await,
        Err(VfsError::PermissionDenied)
    );
    assert_eq!(
        fs.removexattr(id, "note").await,
        Err(VfsError::PermissionDenied)
    );
    fs.unmount().await.unwrap();
    assert!(before == fs::read(&img.path).unwrap());
    let fs = img.mount();
    fs.setattr(
        id,
        SetAttr {
            mode: Some(0o644),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    fs.writexattr(id, "note", 0, b"N").await.unwrap();
    assert_eq!(fs.getxattr(id, "note").await.unwrap(), b"Note");
    fs.unmount().await.unwrap();
}

#[tokio::test]
async fn malformed_mode_is_detected_before_a_compound_truncate() {
    let img = Image::new();
    let fs = img.mount();
    let id = fs.create_file(fs.root_id(), "file", 0o644).await.unwrap();
    fs.write(id, 0, b"preserve").await.unwrap();
    fs.unmount().await.unwrap();
    put_attribute(&img, id, &["-N", "LocalNFS.mode"], &[0xff, 0xff]);
    let before = fs::read(&img.path).unwrap();
    let fs = img.mount();
    let update = SetAttr {
        mode: Some(0o600),
        size: Some(0),
        ..Default::default()
    };
    assert!(matches!(fs.setattr(id, update).await, Err(VfsError::Io(_))));
    fs.unmount().await.unwrap();
    assert!(before == fs::read(&img.path).unwrap());
}
