//! Exercise the exported attribute handles against private regular-file images.
use localnfs_ntfs::{MountOptions, NtfsVfs};
#[allow(dead_code)]
mod common;
use common::{run, tool, Image};
use localnfs_vfs::{ExportFs, SetAttr, Vfs, VfsError, VfsResult, MAX_IO, MAX_XATTR_SIZE};
use std::{sync::Arc, time::Duration};

const KEY: &str = "com.apple.ResourceFork";

fn resize(size: u64) -> SetAttr {
    SetAttr {
        size: Some(size),
        ..Default::default()
    }
}

#[tokio::test]
async fn stream_ranges_preserve_tail_zero_gaps_and_survive_reopen() -> VfsResult<()> {
    let img = Image::with_sector(4096);
    let fs = ExportFs::new(Arc::new(img.mount()), false, false, Duration::ZERO);
    let file = fs.create_file(fs.root_id(), "owner", 0o644).await?;
    fs.write(file, 0, b"untouched").await?;
    let dir = fs.openattr(file, true).await?;
    let id = fs.create_file(dir, KEY, 0o600).await?;
    assert_eq!(fs.write(id, u64::MAX, b"").await?, 0);
    assert_eq!(fs.read(id, 0, 0).await?, (vec![], true));
    fs.write(id, 4, b"tail").await?;
    fs.write(id, 1, b"ab").await?;
    assert_eq!(fs.getxattr(file, KEY).await?, b"\0ab\0tail");
    fs.write(id, 16383, b"end").await?;
    fs.write(id, 4095, b"mid").await?;
    assert_eq!(fs.read(id, 0, 0).await?, (vec![], false));
    assert_eq!(fs.read(id, 4094, 5).await?, (b"\0mid\0".to_vec(), false));
    assert_eq!(fs.read(id, 16383, 10).await?, (b"end".to_vec(), true));
    assert_eq!(fs.read(id, u64::MAX, 1).await?, (vec![], true));
    let mut expected = vec![0; 16386];
    expected[..8].copy_from_slice(b"\0ab\0tail");
    expected[4095..4098].copy_from_slice(b"mid");
    expected[16383..].copy_from_slice(b"end");
    assert_eq!(fs.getxattr(file, KEY).await?, expected);
    assert_eq!(fs.setattr(id, resize(4096)).await?.size, 4096);
    expected.truncate(4096);
    fs.setattr(id, resize(20000)).await?;
    expected.resize(20000, 0);
    assert_eq!(fs.getxattr(file, KEY).await?, expected);
    fs.write(id, 19999, b"!").await?;
    expected[19999] = b'!';
    assert_eq!(fs.getattr(id).await?.size, 20000);
    assert_eq!(fs.getxattr(file, KEY).await?, expected);
    fs.unmount().await?;

    assert_eq!(
        run(tool("ntfscat")
            .args(["-n", "LocalNFS.xattr.com.apple.ResourceFork"])
            .arg(&img.path)
            .arg("/owner")),
        expected
    );
    let ro = img.ro();
    assert_eq!(ro.read(file, 0, 50).await?.0, b"untouched");
    assert_eq!(ro.xattr_size(file, KEY).await?, 20000);
    assert_eq!(ro.readxattr(file, KEY, 19999, 1).await?, (vec![b'!'], true));
    assert_eq!(
        ro.writexattr(file, KEY, 0, b"x").await,
        Err(VfsError::ReadOnly)
    );
    assert_eq!(
        ro.truncatexattr(file, KEY, 0).await,
        Err(VfsError::ReadOnly)
    );
    ro.unmount().await
}

#[tokio::test]
async fn bounded_ranges_and_stale_streams_across_rename_and_removal() -> VfsResult<()> {
    let img = Image::new();
    let backend = Arc::new(img.mount());
    let fs = ExportFs::new(backend.clone(), false, false, Duration::ZERO);
    let owner = fs.create_dir(fs.root_id(), "dir", 0o755).await?;
    let dir = fs.openattr(owner, true).await?;
    let id = fs.create_file(dir, KEY, 0o600).await?;
    fs.write(id, MAX_XATTR_SIZE - 1, b"x").await?;
    assert_eq!(fs.getattr(id).await?.size, MAX_XATTR_SIZE);
    assert_eq!(
        fs.write(id, u64::MAX, b"a").await,
        Err(VfsError::FileTooBig)
    );
    assert_eq!(
        fs.write(id, MAX_XATTR_SIZE, b"a").await,
        Err(VfsError::FileTooBig)
    );
    assert_eq!(
        fs.setattr(id, resize(MAX_XATTR_SIZE + 1))
            .await
            .unwrap_err(),
        VfsError::FileTooBig
    );
    assert_eq!(
        backend
            .writexattr(owner, KEY, 0, &vec![0; MAX_IO + 1])
            .await,
        Err(VfsError::InvalidArgument)
    );
    assert_eq!(fs.read(id, 0, u32::MAX).await?, (vec![0; MAX_IO], false));
    assert_eq!(
        fs.read(id, MAX_XATTR_SIZE - 2, 5).await?,
        (b"\0x".to_vec(), true)
    );
    fs.setattr(id, resize(0)).await?;
    fs.write(id, 0, b"original").await?;
    let replaced = fs.create_file(dir, "new", 0o600).await?;
    fs.rename(dir, KEY, dir, "new").await?;
    assert_eq!(fs.lookup(dir, "new").await?, id);
    assert_eq!(fs.write(replaced, 0, b"bad").await, Err(VfsError::Stale));
    assert_eq!(fs.read(id, 0, 9).await?.0, b"original");
    backend.removexattr(owner, "new").await?;
    assert_eq!(fs.write(id, 0, b"bad").await, Err(VfsError::Stale));
    assert_eq!(
        backend.truncatexattr(owner, "new", 1).await,
        Err(VfsError::NotFound)
    );
    assert!(backend.listxattr(owner).await?.is_empty());
    backend.setxattr(owner, "new", b"fresh").await?;
    assert_eq!(fs.read(id, 0, 9).await, Err(VfsError::Stale));
    assert_ne!(fs.lookup(dir, "new").await?, id);
    fs.unmount().await
}

#[tokio::test]
async fn compressed_stream_growth_and_in_place_overwrite() -> VfsResult<()> {
    let img = Image::new();
    run(tool("mkntfs").args(["-F", "-Q", "-q", "-C"]).arg(&img.path));
    let fs = img.mount();
    let id = fs.create_file(fs.root_id(), "owner", 0o644).await?;
    let mut expected = vec![0x52; 160_000];
    fs.setxattr(id, KEY, &expected).await?;
    fs.truncatexattr(id, KEY, 260_000).await?;
    expected.resize(260_000, 0);
    fs.writexattr(id, KEY, 65534, b"test").await?;
    expected[65534..65538].copy_from_slice(b"test");
    assert!(fs.getxattr(id, KEY).await? == expected);
    fs.truncatexattr(id, KEY, 73_555).await?;
    expected.truncate(73_555);
    fs.truncatexattr(id, KEY, 100_000).await?;
    expected.resize(100_000, 0);
    fs.unmount().await?;
    let reopened = img.ro();
    assert!(reopened.getxattr(id, KEY).await? == expected);
    reopened.unmount().await
}

#[tokio::test]
async fn preexisting_oversized_stream_cannot_be_partially_replaced() -> VfsResult<()> {
    let img = Image::new();
    let fs = img.mount();
    let file = fs.create_file(fs.root_id(), "owner", 0o644).await?;
    fs.unmount().await?;
    let src = img.dir.join("oversized.bin");
    let data = vec![0x7a; MAX_XATTR_SIZE as usize + 1];
    std::fs::write(&src, &data).unwrap();
    run(tool("ntfscp")
        .args(["-N", "LocalNFS.xattr.large"])
        .arg(&img.path)
        .arg(src)
        .arg("/owner"));
    let fs = ExportFs::new(Arc::new(img.mount()), false, false, Duration::ZERO);
    let dir = fs.openattr(file, false).await?;
    let id = fs.lookup(dir, "large").await?;
    assert_eq!(fs.getattr(id).await.unwrap_err(), VfsError::FileTooBig);
    assert_eq!(fs.read(id, 0, 1).await, Err(VfsError::FileTooBig));
    assert_eq!(fs.write(id, 0, b"!").await, Err(VfsError::FileTooBig));
    assert_eq!(
        fs.setattr(id, resize(1)).await.unwrap_err(),
        VfsError::FileTooBig
    );
    assert_eq!(
        fs.rename(dir, "large", dir, "small").await,
        Err(VfsError::FileTooBig)
    );
    fs.unmount().await?;
    assert!(
        run(tool("ntfscat")
            .args(["-n", "LocalNFS.xattr.large"])
            .arg(&img.path)
            .arg("/owner"))
            == data
    );
    Ok(())
}

#[tokio::test]
async fn enospc_restores_overlapping_write_and_original_size() -> VfsResult<()> {
    let img = Image::new();
    let fs = img.mount();
    let owner = fs.create_file(fs.root_id(), "owner", 0o644).await?;
    let filler = fs.create_file(fs.root_id(), "filler", 0o644).await?;
    let old = vec![0x31; 8201];
    fs.setxattr(owner, KEY, &old).await?;
    fs.setxattr(owner, "sparse", &old).await?;
    fs.writexattr(owner, "sparse", MAX_IO as u64 + 5, b"!")
        .await?;
    let sparse = fs.getxattr(owner, "sparse").await?;
    let block = vec![0x82; MAX_IO];
    let mut offset = 0;
    // Keep metadata headroom but leave too little room for the extension.
    loop {
        let n = fs
            .statfs()
            .await?
            .free
            .saturating_sub(128 * 1024)
            .min(MAX_IO as u64);
        if n == 0 {
            break;
        }
        let written = fs.write(filler, offset, &block[..n as usize]).await?;
        assert_eq!(u64::from(written), n);
        offset += n;
    }
    assert_eq!(
        fs.writexattr(owner, KEY, 8191, &block).await,
        Err(VfsError::NoSpace)
    );
    assert_eq!(fs.getxattr(owner, KEY).await?, old);
    assert_eq!(
        fs.writexattr(owner, "sparse", 0, &block).await,
        Err(VfsError::NoSpace)
    );
    assert!(fs.getxattr(owner, "sparse").await? == sparse);
    fs.unmount().await?;
    let reopened = img.mount();
    assert_eq!(reopened.getxattr(owner, KEY).await?, old);
    assert!(reopened.getxattr(owner, "sparse").await? == sparse);
    reopened.unmount().await
}

#[tokio::test]
async fn protect_foreign_streams_even_when_no_exported_xattrs_exist() -> VfsResult<()> {
    let img = Image::new();
    let backend = img.mount();
    let id = backend
        .create_file(backend.root_id(), "._owner", 0o600)
        .await?;
    assert!(!backend.has_named_streams(id).await?);
    backend.unmount().await?;
    let value = img.dir.join("unrelated");
    std::fs::write(&value, b"preserve").unwrap();
    run(tool("ntfscp")
        .args(["-N", "OtherApplication"])
        .arg(&img.path)
        .arg(value)
        .arg("/._owner"));
    let ro = img.ro();
    assert!(ro.has_named_streams(id).await?);
    assert!(!ro.has_xattrs(id).await?);
    assert!(ro.listxattr(id).await?.is_empty());
    ro.unmount().await
}
