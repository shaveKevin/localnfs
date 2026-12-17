// SPDX-License-Identifier: GPL-2.0-or-later
use localnfs_ntfs::{MountOptions, NtfsVfs};
use localnfs_vfs::{Vfs, VfsError, VfsResult};
#[allow(dead_code)]
mod common;
use common::Image;

#[tokio::test]
async fn preflight_rejects_ambiguous_batches_and_preserves_existing_data() -> VfsResult<()> {
    let image = Image::new();
    let fs = image.mount();
    let r = fs.root_id();
    let contents = [("hello", b"text".as_slice())];
    for pair in [
        ["A", "a"],
        ["é", "e\u{301}"],
        ["a", "../b"],
        ["c", "LPT1"],
        ["base", "._base"],
    ] {
        assert!(fs
            .publish_directory(r, "new", &[(pair[0], b""), (pair[1], b"")])
            .await
            .is_err());
    }
    assert!(fs.publish_directory(r, "new", &[]).await.is_err());
    assert!(fs
        .publish_directory(r, "new", &[("a", &vec![0; 65537])])
        .await
        .is_err());
    assert!(fs
        .publish_directory(r, "new", &vec![contents[0]; 4097])
        .await
        .is_err());
    let data = [0; 65536];
    assert_eq!(
        fs.publish_directory(r, "new", &vec![("a", data.as_slice()); 257])
            .await,
        Err(VfsError::FileTooBig)
    );
    assert!(fs.readdir(r, 0, 10).await?.0.is_empty());
    let id = fs.create_file(r, "._new", 0o644).await?;
    fs.write(id, 0, b"keep").await?;
    assert_eq!(
        fs.publish_directory(r, "new", &contents).await,
        Err(VfsError::AlreadyExists)
    );
    assert_eq!(fs.read(id, 0, 4).await?.0, b"keep");
    assert_eq!(
        fs.publish_directory(r, "$Recycle.Bin", &contents).await,
        Err(VfsError::PermissionDenied)
    );
    fs.unmount().await?;
    let ro = image.ro();
    assert_eq!(
        ro.publish_directory(r, "unused", &contents).await,
        Err(VfsError::ReadOnly)
    );
    ro.unmount().await
}

#[tokio::test]
async fn publish_reopen_and_verify_every_small_file() -> VfsResult<()> {
    let image = Image::new();
    let fs = image.mount();
    let r = fs.root_id();
    let items: Vec<_> = (0..500)
        .map(|n| (format!("资料-{n:07}.txt"), n.to_string()))
        .collect();
    let files: Vec<_> = items
        .iter()
        .map(|(n, v)| (n.as_str(), v.as_bytes()))
        .collect();
    let start = std::time::Instant::now();
    let dir = fs.publish_directory(r, "published", &files).await?;
    eprintln!(
        "500 files staged, read back and committed in {:?}",
        start.elapsed()
    );
    assert_eq!(
        fs.publish_directory(r, "PUBLISHED", &files).await,
        Err(VfsError::AlreadyExists)
    );
    fs.unmount().await?;
    let ro = image.ro();
    assert_eq!(ro.lookup(r, "published").await?, dir);
    assert_eq!(ro.readdir(r, 0, 3).await?.0.len(), 1);
    assert_eq!(ro.readdir(dir, 0, 501).await?.0.len(), 500);
    for (name, expected) in files {
        let id = ro.lookup(dir, name).await?;
        assert_eq!(ro.read(id, 0, 256).await?.0, expected);
    }
    assert!(ro.recovery_report().await?.is_empty());
    ro.unmount().await
}

#[tokio::test]
async fn enospc_never_publishes_an_incomplete_batch() -> VfsResult<()> {
    let image = Image::new();
    let fs = image.mount();
    let root = fs.root_id();
    let sentinel = fs.create_file(root, "original", 0o600).await?;
    fs.write(sentinel, 0, b"unchanged").await?;
    let filler = fs.create_file(root, "filler", 0o600).await?;
    let block = vec![42; localnfs_vfs::MAX_IO];
    let mut offset = 0u64;
    loop {
        let n = fs
            .statfs()
            .await?
            .free
            .saturating_sub(512 * 1024)
            .min(block.len() as u64);
        if n == 0 {
            break;
        }
        assert_eq!(
            fs.write(filler, offset, &block[..n as usize]).await? as u64,
            n
        );
        offset += n;
    }
    let names: Vec<_> = (0..32).map(|i| format!("part-{i}")).collect();
    let files: Vec<_> = names
        .iter()
        .map(|name| (name.as_str(), &block[..65536]))
        .collect();
    assert_eq!(
        fs.publish_directory(root, "new", &files).await,
        Err(VfsError::NoSpace)
    );
    assert_eq!(fs.lookup(root, "new").await, Err(VfsError::NotFound));
    fs.unmount().await?;
    let ro = image.ro();
    assert_eq!(ro.lookup(root, "new").await, Err(VfsError::NotFound));
    assert_eq!(ro.read(sentinel, 0, 20).await?.0, b"unchanged");
    let (items, eof) = ro.readdir(root, 0, 10).await?;
    assert!(eof);
    let stages: Vec<_> = items
        .iter()
        .filter(|e| e.name.starts_with(".localnfs-batch-"))
        .collect();
    assert_eq!(stages.len(), 1);
    assert_eq!(ro.getattr(stages[0].id).await?.mode & 0o777, 0o700);
    assert!(ro.recovery_report().await?.is_empty());
    ro.unmount().await
}
