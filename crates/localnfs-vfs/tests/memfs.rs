use localnfs_vfs::{
    FileId, FileType, MemFs, SetAttr, SetTime, Timestamp, Vfs, VfsError::*, VfsResult, MAX_IO,
};
use std::{collections::BTreeSet, sync::Arc};

fn resize(size: u64) -> SetAttr {
    SetAttr {
        size: Some(size),
        ..SetAttr::default()
    }
}

async fn change(fs: &MemFs, id: FileId) -> u64 {
    fs.getattr(id).await.unwrap().change_id
}

#[tokio::test]
async fn initial_volume_and_owner() -> VfsResult<()> {
    let fs = MemFs::with_owner(1001, 42);
    let caps = fs.capabilities();
    assert!(caps.symlinks && caps.hardlinks && caps.xattrs);
    assert!(!caps.case_insensitive && !caps.read_only);
    let root = fs.root_id();
    assert_eq!(fs.parent_of(root).await?, root);
    let file = fs.lookup(root, "README.txt").await?;
    let (bytes, eof) = fs.read(file, 0, u32::MAX).await?;
    assert!(eof && bytes.starts_with(b"Hello from Rust NFSv4"));
    assert_eq!(fs.getattr(file).await?.size, bytes.len() as u64);
    let dir = fs.create_dir(root, "folder", 0o755).await?;
    let child = fs.create_file(dir, "file", 0).await?;
    let link = fs.symlink(root, "symlink", "folder/file").await?;
    for id in [root, file, dir, child, link] {
        let attr = fs.getattr(id).await?;
        assert_eq!((attr.id, attr.uid, attr.gid), (id, 1001, 42));
    }
    assert_eq!(fs.getattr(child).await?.mode, 0);
    let defaults = MemFs::default();
    assert_eq!(caps.fsid, fs.capabilities().fsid);
    assert_ne!(caps.fsid, defaults.capabilities().fsid);
    let owner = defaults.getattr(defaults.root_id()).await?;
    assert_eq!((owner.uid, owner.gid), (501, 20));
    Ok(())
}

#[tokio::test]
async fn single_components_and_unicode_identity() -> VfsResult<()> {
    let fs = MemFs::new();
    let root = fs.root_id();
    let file = fs.create_file(root, "café", 0o100640).await?;
    assert_eq!(fs.lookup(root, "cafe\u{301}").await?, file);
    assert_eq!(
        fs.create_dir(root, "cafe\u{301}", 0o755).await,
        Err(AlreadyExists)
    );
    assert_eq!(fs.lookup(root, "CAFÉ").await, Err(NotFound));
    assert_eq!(fs.getattr(file).await?.mode, 0o640);
    let spelling = "re\u{301}sume\u{301}";
    fs.link(file, root, spelling).await?;
    assert_eq!(fs.lookup(root, "résumé").await?, file);
    let entries = fs.readdir(root, 0, 10).await?.0;
    assert!(entries.iter().any(|e| e.name == spelling && e.id == file));
    fs.remove(root, "résumé").await?;
    let before = change(&fs, root).await;
    for name in ["", ".", "..", "a/b", "/a", "a\0b"] {
        assert_eq!(fs.create_file(root, name, 0).await, Err(InvalidArgument));
        assert_eq!(fs.create_dir(root, name, 0).await, Err(InvalidArgument));
        assert_eq!(fs.lookup(root, name).await, Err(InvalidArgument));
        assert_eq!(fs.remove(root, name).await, Err(InvalidArgument));
        assert_eq!(fs.rename(root, name, root, "x").await, Err(InvalidArgument));
        assert_eq!(
            fs.rename(root, "café", root, name).await,
            Err(InvalidArgument)
        );
        assert_eq!(fs.link(file, root, name).await, Err(InvalidArgument));
        assert_eq!(fs.symlink(root, name, "file").await, Err(InvalidArgument));
        assert_eq!(fs.setxattr(file, name, b"a").await, Err(InvalidArgument));
    }
    assert_eq!(change(&fs, root).await, before);
    let valid = format!("{}x", "😀".repeat(127));
    fs.create_file(root, &valid, 0).await?;
    assert_eq!(
        fs.create_file(root, &"😀".repeat(128), 0).await,
        Err(NameTooLong)
    );
    assert_eq!(fs.lookup(file, "child").await, Err(NotADirectory));
    assert_eq!(fs.create_file(file, "child", 0).await, Err(NotADirectory));
    assert_eq!(fs.remove(file, "child").await, Err(NotADirectory));
    assert_eq!(fs.readdir(file, 0, 1).await.unwrap_err(), NotADirectory);
    assert_eq!(fs.read(root, 0, 1).await, Err(IsADirectory));
    assert_eq!(fs.write(root, 0, b"a").await, Err(IsADirectory));
    assert_eq!(fs.setattr(root, resize(0)).await.unwrap_err(), IsADirectory);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guarded_create_has_exactly_one_winner_and_never_truncates() -> VfsResult<()> {
    let fs = Arc::new(MemFs::new());
    let root = fs.root_id();
    let mut attempts = Vec::new();
    for _ in 0..32 {
        let fs = Arc::clone(&fs);
        attempts.push(tokio::spawn(async move {
            fs.create_file(root, "guarded", 0o600).await
        }));
    }
    let mut winners = Vec::new();
    for attempt in attempts {
        match attempt.await.unwrap() {
            Ok(id) => winners.push(id),
            Err(AlreadyExists) => {}
            other => panic!("unexpected create result {other:?}"),
        }
    }
    let id = fs.lookup(root, "guarded").await?;
    assert_eq!(winners, [id]);
    fs.write(id, 0, b"protected").await?;
    let before = (change(&fs, root).await, change(&fs, id).await);
    assert_eq!(
        fs.create_file(root, "guarded", 0o777).await,
        Err(AlreadyExists)
    );
    assert_eq!(
        fs.create_dir(root, "guarded", 0o777).await,
        Err(AlreadyExists)
    );
    assert_eq!(
        fs.symlink(root, "guarded", "elsewhere").await,
        Err(AlreadyExists)
    );
    assert_eq!(fs.read(id, 0, 32).await?, (b"protected".to_vec(), true));
    assert_eq!(fs.getattr(id).await?.mode, 0o600);
    assert_eq!((change(&fs, root).await, change(&fs, id).await), before);
    Ok(())
}

#[tokio::test]
async fn sparse_large_offsets_and_io_limits() -> VfsResult<()> {
    let fs = MemFs::new();
    let root = fs.root_id();
    let initial = fs.statfs().await?;
    assert!(initial.total > initial.free && initial.files > initial.files_free);
    assert_eq!(
        (initial.available, initial.files_available),
        (initial.free, initial.files_free)
    );
    let id = fs.create_file(root, "sparse", 0o600).await?;
    let empty = fs.statfs().await?;
    assert_eq!(empty.files_free + 1, initial.files_free);
    let high = 1u64 << 48;
    fs.write(id, high, b"").await?;
    assert_eq!(fs.getattr(id).await?.size, 0);
    assert_eq!(fs.write(id, high - 1, b"abc").await?, 3);
    let attr = fs.getattr(id).await?;
    assert_eq!((attr.size, attr.allocated), (high + 2, 8192));
    assert_eq!(fs.statfs().await?.free + attr.allocated, empty.free);
    let (hole, eof) = fs.read(id, 0, u32::MAX).await?;
    assert!(!eof && hole.len() == MAX_IO && hole.iter().all(|&b| b == 0));
    assert_eq!(fs.read(id, high - 3, 8).await?, (b"\0\0abc".to_vec(), true));
    assert_eq!(fs.read(id, u64::MAX, u32::MAX).await?, (vec![], true));
    assert_eq!(fs.read(id, 0, 0).await?, (vec![], false));
    let max = fs.capabilities().max_file_size;
    fs.write(id, max - 1, b"z").await?;
    assert_eq!(fs.read(id, max - 2, u32::MAX).await?, (vec![0, b'z'], true));
    let before = change(&fs, id).await;
    for offset in [max, u64::MAX] {
        assert_eq!(fs.write(id, offset, b"z").await, Err(FileTooBig));
    }
    assert_eq!(
        fs.setattr(id, resize(u64::MAX)).await.unwrap_err(),
        FileTooBig
    );
    assert_eq!(
        fs.write(id, 0, &vec![1; MAX_IO + 1]).await,
        Err(InvalidArgument)
    );
    assert_eq!(change(&fs, id).await, before);
    fs.setattr(id, resize(0)).await?;
    assert_eq!(fs.statfs().await?, empty);
    fs.remove(root, "sparse").await?;
    assert_eq!(fs.statfs().await?, initial);
    Ok(())
}

#[tokio::test]
async fn partial_truncate_zeroes_tail_and_frees_whole_pages() -> VfsResult<()> {
    let fs = MemFs::new();
    let id = fs.create_file(fs.root_id(), "file", 0o600).await?;
    let bytes: Vec<_> = (0..MAX_IO).map(|i| (i % 251 + 1) as u8).collect();
    fs.write(id, 3, &bytes).await?;
    assert_eq!(fs.read(id, 3, u32::MAX).await?, (bytes.clone(), true));
    let space = fs.statfs().await?;
    fs.write(id, 4095, b"abcde").await?;
    assert_eq!(fs.statfs().await?, space);
    assert_eq!(fs.setattr(id, resize(4097)).await?.allocated, 8192);
    fs.setattr(id, resize(16384)).await?;
    assert_eq!(fs.read(id, 4095, 5).await?, (b"ab\0\0\0".to_vec(), false));
    assert_eq!(fs.setattr(id, resize(4096)).await?.allocated, 4096);
    fs.setattr(id, resize(8192)).await?;
    assert_eq!(fs.read(id, 4095, 2).await?, (vec![b'a', 0], false));
    Ok(())
}

#[tokio::test]
async fn times_and_size_are_applied_atomically() -> VfsResult<()> {
    let fs = MemFs::new();
    let file = fs.create_file(fs.root_id(), "times", 0o600).await?;
    fs.write(file, 0, b"abc").await?;
    let earlier = Timestamp {
        secs: -123,
        nsecs: 999_999_999,
    };
    let changed = fs
        .setattr(
            file,
            SetAttr {
                size: Some(2),
                mode: Some(0o107644),
                atime: Some(SetTime::Now),
                mtime: Some(SetTime::Exact(earlier)),
            },
        )
        .await?;
    assert_eq!(
        (changed.mode, changed.size, changed.mtime),
        (0o7644, 2, earlier)
    );
    assert_eq!(changed.ctime, changed.atime);
    let chmod = fs
        .setattr(
            file,
            SetAttr {
                mode: Some(0),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!((chmod.mtime, chmod.mode), (earlier, 0));
    assert!(chmod.change_id > changed.change_id);
    let invalid = SetAttr {
        size: Some(0),
        mode: Some(0o777),
        mtime: Some(SetTime::Exact(Timestamp {
            secs: 123,
            nsecs: 1_000_000_000,
        })),
        atime: Some(SetTime::Now),
    };
    assert_eq!(
        fs.setattr(file, invalid).await.unwrap_err(),
        InvalidArgument
    );
    let unchanged = fs.setattr(file, SetAttr::default()).await?;
    assert_eq!(
        (unchanged.change_id, unchanged.mode, unchanged.atime),
        (chmod.change_id, 0, chmod.atime)
    );
    assert_eq!(fs.read(file, 0, 3).await?, (b"ab".to_vec(), true));
    let now = fs
        .setattr(
            file,
            SetAttr {
                mtime: Some(SetTime::Now),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(now.mtime, now.ctime);
    assert!(now.change_id > chmod.change_id);
    Ok(())
}

#[tokio::test]
async fn directory_paging_stays_stable_across_mutations() -> VfsResult<()> {
    let fs = MemFs::new();
    let root = fs.root_id();
    let dir = fs.create_dir(root, "many", 0o755).await?;
    let (empty, eof) = fs.readdir(dir, 0, usize::MAX).await?;
    assert!(empty.is_empty() && eof);
    let mut expected = BTreeSet::new();
    for i in (0..5000).rev() {
        let name = format!("file-{i:04}");
        let id = fs.create_file(dir, &name, 0o600).await?;
        expected.insert((id, name));
    }
    let (none, eof) = fs.readdir(dir, 0, 0).await?;
    assert!(none.is_empty() && !eof);
    let before = change(&fs, dir).await;
    let mut cookie = 0;
    let mut actual = BTreeSet::new();
    loop {
        let (entries, eof) = fs.readdir(dir, cookie, 37).await?;
        assert!(!entries.is_empty() && entries.len() <= 37);
        for entry in entries {
            assert!(entry.cookie >= 3 && entry.cookie > cookie);
            cookie = entry.cookie;
            assert!(actual.insert((entry.id, entry.name)));
        }
        if eof {
            break;
        }
    }
    assert_eq!(actual, expected);
    assert_eq!(change(&fs, dir).await, before);
    let (empty, eof) = fs.readdir(dir, cookie, 2).await?;
    assert!(empty.is_empty() && eof);
    for invalid in [1, 2, u64::MAX, fs.readdir(root, 0, 1).await?.0[0].cookie] {
        assert_eq!(fs.readdir(dir, invalid, 1).await.unwrap_err(), BadCookie);
    }
    let (head, _) = fs.readdir(dir, 0, 3).await?;
    fs.remove(dir, &head[0].name).await?;
    fs.create_file(dir, "000-sort-before", 0o600).await?;
    assert!(change(&fs, dir).await > before);
    assert_eq!(
        fs.readdir(dir, head[0].cookie, 1).await.unwrap_err(),
        BadCookie
    );
    let next = fs.readdir(dir, head[1].cookie, 1).await?.0;
    assert_eq!((next[0].id, next[0].cookie), (head[2].id, head[2].cookie));
    let tail = fs.readdir(dir, cookie, 1).await?.0;
    assert_eq!(tail[0].name, "000-sort-before");
    assert!(tail[0].cookie > cookie);
    Ok(())
}

#[tokio::test]
async fn failed_rename_is_atomic_even_for_file_over_nonempty_dir() -> VfsResult<()> {
    let fs = MemFs::new();
    let root = fs.root_id();
    let dir = fs.create_dir(root, "dir", 0o755).await?;
    let sub = fs.create_dir(dir, "sub", 0o700).await?;
    let empty = fs.create_dir(root, "empty", 0o700).await?;
    let file = fs.create_file(root, "file", 0o600).await?;
    let before = (
        change(&fs, root).await,
        change(&fs, dir).await,
        fs.statfs().await?,
    );
    assert_eq!(
        fs.rename(root, "file", root, "dir").await,
        Err(IsADirectory)
    );
    assert_eq!(
        fs.rename(root, "file", root, "empty").await,
        Err(IsADirectory)
    );
    assert_eq!(
        fs.rename(root, "dir", root, "file").await,
        Err(NotADirectory)
    );
    assert_eq!(fs.rename(root, "empty", root, "dir").await, Err(NotEmpty));
    assert_eq!(fs.remove(root, "dir").await, Err(NotEmpty));
    assert_eq!(
        fs.rename(root, "file", u64::MAX, "file").await,
        Err(NotFound)
    );
    assert_eq!(fs.rename(root, "file", file, "x").await, Err(NotADirectory));
    assert_eq!(fs.rename(file, "x", root, "file").await, Err(NotADirectory));
    assert_eq!(
        fs.rename(root, "dir", dir, "itself").await,
        Err(InvalidArgument)
    );
    assert_eq!(
        fs.rename(root, "dir", sub, "ancestor").await,
        Err(InvalidArgument)
    );
    assert_eq!(fs.link(dir, root, "alias").await, Err(PermissionDenied));
    assert_eq!(fs.lookup(root, "file").await?, file);
    assert_eq!(fs.lookup(root, "empty").await?, empty);
    assert_eq!(fs.lookup(root, "dir").await?, dir);
    assert_eq!(fs.lookup(dir, "sub").await?, sub);
    assert_eq!(fs.parent_of(dir).await?, root);
    assert_eq!(
        (
            change(&fs, root).await,
            change(&fs, dir).await,
            fs.statfs().await?
        ),
        before
    );
    Ok(())
}

#[tokio::test]
async fn directory_moves_and_replacements_adjust_both_parents() -> VfsResult<()> {
    let fs = MemFs::new();
    let root = fs.root_id();
    let left = fs.create_dir(root, "left", 0o755).await?;
    let right = fs.create_dir(root, "right", 0o755).await?;
    let child = fs.create_dir(left, "child", 0o700).await?;
    let nested = fs.create_dir(child, "nested", 0o700).await?;
    let dest = fs.create_dir(right, "dest", 0o755).await?;
    let before = (
        change(&fs, left).await,
        change(&fs, right).await,
        change(&fs, child).await,
    );
    fs.rename(left, "child", right, "dest").await?;
    assert_eq!(fs.lookup(right, "dest").await?, child);
    assert_eq!(fs.lookup(left, "child").await, Err(NotFound));
    assert_eq!(fs.parent_of(child).await?, right);
    assert_eq!(fs.parent_of(nested).await?, child);
    assert_eq!(fs.getattr(dest).await.unwrap_err(), NotFound);
    for (id, nlink) in [(root, 4), (left, 2), (right, 3), (child, 3)] {
        assert_eq!(fs.getattr(id).await?.nlink, nlink);
    }
    assert!(change(&fs, left).await > before.0);
    assert!(change(&fs, right).await > before.1);
    assert!(change(&fs, child).await > before.2);
    fs.create_dir(right, "same-parent", 0o700).await?;
    assert_eq!(fs.getattr(right).await?.nlink, 4);
    fs.rename(right, "dest", right, "same-parent").await?;
    assert_eq!(fs.getattr(right).await?.nlink, 3);
    fs.rename(right, "same-parent", left, "again").await?;
    assert_eq!(fs.getattr(right).await?.nlink, 2);
    assert_eq!(fs.getattr(left).await?.nlink, 3);
    fs.remove(child, "nested").await?;
    fs.remove(left, "again").await?;
    assert_eq!(fs.getattr(left).await?.nlink, 2);
    Ok(())
}

#[tokio::test]
async fn hardlink_rename_and_open_replacement_preserve_identity() -> VfsResult<()> {
    let fs = MemFs::new();
    let root = fs.root_id();
    let dir = fs.create_dir(root, "d", 0o700).await?;
    let initial = fs.statfs().await?;
    let old = fs.create_file(root, "a", 0o600).await?;
    fs.write(old, 0, b"original").await?;
    fs.link(old, dir, "alias").await?;
    assert_eq!(fs.link(old, dir, "alias").await, Err(AlreadyExists));
    assert_eq!(fs.getattr(old).await?.nlink, 2);
    let before = change(&fs, old).await;
    fs.rename(root, "a", dir, "alias").await?;
    fs.rename(dir, "alias", dir, "alias").await?;
    assert_eq!(fs.lookup(root, "a").await?, old);
    assert_eq!(fs.lookup(dir, "alias").await?, old);
    assert_eq!(change(&fs, old).await, before);
    fs.remove(root, "a").await?;
    assert_eq!(fs.parent_of(old).await?, dir);
    assert_eq!(fs.getattr(old).await?.nlink, 1);
    fs.open(old, true).await?;
    fs.open(old, false).await?;
    let replacement = fs.create_file(root, "new", 0o600).await?;
    fs.write(replacement, 0, b"new").await?;
    fs.rename(root, "new", dir, "alias").await?;
    assert_eq!(fs.lookup(dir, "alias").await?, replacement);
    assert_eq!(fs.getattr(old).await?.nlink, 0);
    fs.close(old).await?;
    assert_eq!(fs.read(old, 0, 10).await?.0, b"original");
    fs.write(old, 0, b"O").await?;
    assert_eq!(fs.read(old, 0, 10).await?.0, b"Original");
    assert_eq!(fs.read(replacement, 0, 10).await?.0, b"new");
    fs.close(old).await?;
    assert_eq!(fs.getattr(old).await.unwrap_err(), NotFound);
    fs.remove(dir, "alias").await?;
    assert_eq!(fs.statfs().await?, initial);
    Ok(())
}

#[tokio::test]
async fn open_unlink_and_recreate_keep_old_handle_until_close() -> VfsResult<()> {
    let fs = MemFs::new();
    let root = fs.root_id();
    let id = fs.create_file(root, "tmp", 0o600).await?;
    fs.open(id, true).await?;
    fs.remove(root, "tmp").await?;
    assert_eq!(fs.lookup(root, "tmp").await, Err(NotFound));
    assert_eq!(fs.getattr(id).await?.nlink, 0);
    fs.write(id, 0, b"pending").await?;
    let other = fs.create_file(root, "tmp", 0o600).await?;
    assert_ne!(id, other);
    assert_eq!(fs.getattr(other).await?.size, 0);
    fs.flush(id).await?;
    fs.fsync(id, true).await?;
    fs.sync_volume().await?;
    assert_eq!(fs.read(id, 0, 7).await?.0, b"pending");
    fs.close(id).await?;
    assert_eq!(fs.read(id, 0, 1).await, Err(NotFound));
    assert_eq!(fs.flush(id).await, Err(NotFound));
    assert_eq!(fs.fsync(id, false).await, Err(NotFound));
    assert_eq!(fs.close(other).await, Err(InvalidArgument));
    fs.fsync(root, false).await?;
    fs.unmount().await?;
    Ok(())
}

#[tokio::test]
async fn symlinks_preserve_targets_without_following_them() -> VfsResult<()> {
    let fs = MemFs::new();
    let root = fs.root_id();
    let target = "../strange/路径";
    let id = fs.symlink(root, "symlink", target).await?;
    let attr = fs.getattr(id).await?;
    assert_eq!(
        (attr.file_type, attr.size),
        (FileType::Symlink, target.len() as u64)
    );
    assert_eq!(fs.readlink(id).await?, target);
    assert_eq!(fs.write(id, 0, b"escape").await, Err(InvalidArgument));
    assert_eq!(fs.read(id, 0, 12).await, Err(InvalidArgument));
    assert_eq!(fs.lookup(id, "child").await, Err(NotADirectory));
    assert_eq!(
        fs.setattr(id, resize(0)).await.unwrap_err(),
        InvalidArgument
    );
    assert_eq!(fs.readlink(root).await, Err(InvalidArgument));
    assert_eq!(fs.symlink(root, "empty", "").await, Err(InvalidArgument));
    assert_eq!(fs.symlink(root, "nul", "a\0b").await, Err(InvalidArgument));
    assert_eq!(
        fs.symlink(root, "long", &"a".repeat(4097)).await,
        Err(NameTooLong)
    );
    fs.link(id, root, "alias").await?;
    fs.remove(root, "symlink").await?;
    assert_eq!(fs.readlink(fs.lookup(root, "alias").await?).await?, target);
    Ok(())
}

#[tokio::test]
async fn named_attributes_and_xattrs_share_storage_and_lifetime() -> VfsResult<()> {
    let fs = MemFs::new();
    let root = fs.root_id();
    let initial = fs.statfs().await?;
    let file = fs.create_file(root, "file", 0o600).await?;
    let owner = fs.getattr(file).await?;
    const KEY: &str = "com.apple.ResourceFork";
    assert!(fs.listxattr(file).await?.is_empty());
    assert_eq!(fs.openattr(file, false).await, Err(NotFound));
    assert_eq!(fs.getxattr(file, KEY).await, Err(NotFound));
    assert_eq!(fs.removexattr(file, KEY).await, Err(NotFound));
    fs.setxattr(file, KEY, b"a\0bc").await?;
    let changed = fs.getattr(file).await?;
    assert!(changed.change_id > owner.change_id);
    assert_eq!((changed.size, changed.mtime), (0, owner.mtime));
    let dir = fs.openattr(file, false).await?;
    assert_eq!(fs.openattr(file, true).await?, dir);
    let stream = fs.lookup(dir, KEY).await?;
    assert_eq!(fs.parent_of(dir).await?, file);
    assert_eq!(fs.parent_of(stream).await?, dir);
    assert_eq!(fs.getattr(dir).await?.file_type, FileType::AttrDirectory);
    assert_eq!(fs.getattr(stream).await?.file_type, FileType::NamedAttr);
    assert_eq!(fs.openattr(dir, true).await, Err(Unsupported));
    assert_eq!(fs.openattr(stream, true).await, Err(Unsupported));
    assert_eq!(fs.create_dir(dir, "sub", 0).await, Err(Unsupported));
    assert_eq!(fs.symlink(dir, "link", "x").await, Err(Unsupported));
    assert_eq!(fs.link(file, dir, "bad").await, Err(Unsupported));
    assert_eq!(fs.link(stream, root, "bad").await, Err(Unsupported));
    assert_eq!(fs.rename(dir, KEY, root, "bad").await, Err(InvalidArgument));
    assert_eq!(
        fs.rename(root, "file", dir, "bad").await,
        Err(InvalidArgument)
    );
    assert_eq!(fs.read(stream, 0, 4).await?.0, b"a\0bc");
    fs.write(stream, 6, b"xy").await?;
    assert_eq!(fs.getxattr(file, KEY).await?, b"a\0bc\0\0xy");
    assert!(change(&fs, file).await > changed.change_id);
    fs.setxattr(file, KEY, b"short").await?;
    assert_eq!(fs.read(stream, 0, 10).await?.0, b"short");
    fs.setattr(stream, resize(2)).await?;
    assert_eq!(fs.getxattr(file, KEY).await?, b"sh");
    let second = fs.create_file(dir, "another", 0o600).await?;
    assert_eq!(fs.getxattr(file, "another").await?, b"");
    assert_eq!(fs.listxattr(file).await?, ["another", KEY]);
    fs.removexattr(file, "another").await?;
    assert_eq!(fs.getattr(second).await.unwrap_err(), NotFound);
    fs.link(file, root, "alias").await?;
    fs.remove(root, "file").await?;
    assert_eq!(
        fs.getxattr(fs.lookup(root, "alias").await?, KEY).await?,
        b"sh"
    );
    fs.open(stream, true).await?;
    fs.remove(root, "alias").await?;
    assert_eq!(fs.getattr(dir).await.unwrap_err(), NotFound);
    assert_eq!(fs.getattr(stream).await?.nlink, 0);
    fs.write(stream, 1, b"t").await?;
    assert_eq!(fs.read(stream, 0, 3).await?.0, b"st");
    fs.close(stream).await?;
    assert_eq!(fs.statfs().await?, initial);
    Ok(())
}

#[tokio::test]
async fn overwriting_and_recreating_streams_prevents_handle_reuse() -> VfsResult<()> {
    let fs = MemFs::new();
    let root = fs.root_id();
    let dir = fs.openattr(root, true).await?;
    let stream = fs.create_file(dir, "key", 0o600).await?;
    fs.open(stream, true).await?;
    let data = vec![7; MAX_IO + 1];
    fs.setxattr(root, "key", &data).await?;
    assert_eq!(fs.getxattr(root, "key").await?, data);
    assert_eq!(
        fs.write(stream, 16 * 1024 * 1024, b"x").await,
        Err(FileTooBig)
    );
    assert_eq!(
        fs.setattr(stream, resize(u64::MAX)).await.unwrap_err(),
        FileTooBig
    );
    fs.remove(dir, "key").await?;
    assert_eq!(fs.getxattr(root, "key").await, Err(NotFound));
    fs.setxattr(root, "key", b"replacement").await?;
    assert_ne!(fs.lookup(dir, "key").await?, stream);
    assert_eq!(fs.read(stream, MAX_IO as u64, 9).await?.0, vec![7]);
    fs.close(stream).await?;
    assert_eq!(fs.getattr(stream).await.unwrap_err(), NotFound);
    assert_eq!(fs.getxattr(root, "key").await?, b"replacement");
    Ok(())
}

#[tokio::test]
async fn xattr_names_stay_listable_at_capacity() -> VfsResult<()> {
    let fs = MemFs::new();
    let root = fs.root_id();
    let dir = fs.openattr(root, true).await?;
    let suffix = "界".repeat(251);
    let name = |i| format!("{i:04}{suffix}");
    let cost = name(0).len() + 1;
    let count = MAX_IO / cost;
    for i in 0..count {
        fs.setxattr(root, &name(i), &[]).await?;
    }
    let before = fs.statfs().await?;
    assert_eq!(fs.setxattr(root, &name(count), b"x").await, Err(NoSpace));
    assert_eq!(fs.create_file(dir, &name(count), 0o600).await, Err(NoSpace));
    assert_eq!(fs.statfs().await?, before);
    assert_eq!(fs.listxattr(root).await?.len(), count);
    assert_eq!(fs.getattr(dir).await?.size, (count * cost) as u64);
    fs.rename(dir, &name(0), dir, "K").await?;
    assert_eq!(fs.lookup(dir, "K").await?, fs.lookup(dir, "K").await?);
    assert!(fs.listxattr(root).await?.iter().any(|name| name == "K"));
    fs.removexattr(root, "K").await?;
    fs.setxattr(root, &name(count), b"x").await?;
    assert_eq!(fs.getattr(dir).await?.size, (count * cost) as u64);
    Ok(())
}
