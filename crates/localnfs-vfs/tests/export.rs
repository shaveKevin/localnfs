use localnfs_vfs::*;
use std::{sync::Arc, time::Duration};

fn export(inner: Arc<MemFs>) -> ExportFs<MemFs> {
    ExportFs::new(inner, false, false, Duration::from_secs(10))
}

#[tokio::test]
async fn filters_root_and_appledouble_without_consuming_data_or_cookies() -> VfsResult<()> {
    let inner = Arc::new(MemFs::new());
    let root = inner.root_id();
    inner.remove(root, "README.txt").await?;
    let hidden = [
        "$mFt",
        "$eXtEnD",
        "$MFTMirr",
        "$rECYcle.Bin",
        "sYstem volume InFormation",
        "._data",
    ];
    for name in hidden {
        inner.create_file(root, name, 0o600).await?;
    }
    let apple = inner.lookup(root, "._data").await?;
    inner.write(apple, 0, b"resource").await?;
    let data = inner.create_file(root, "data", 0o600).await?;
    inner.create_file(root, "._trailing", 0o600).await?;
    let fs = ExportFs::new(inner.clone(), true, false, Duration::ZERO);
    for name in hidden {
        assert_eq!(fs.lookup(root, name).await, Err(VfsError::NotFound));
        assert_eq!(
            fs.create_file(root, name, 0o600).await,
            Err(VfsError::PermissionDenied)
        );
        assert_eq!(fs.remove(root, name).await, Err(VfsError::PermissionDenied));
        assert_eq!(
            fs.rename(root, name, root, "new").await,
            Err(VfsError::PermissionDenied)
        );
        assert_eq!(
            fs.rename(root, "data", root, name).await,
            Err(VfsError::PermissionDenied)
        );
        assert_eq!(
            fs.link(data, root, name).await,
            Err(VfsError::PermissionDenied)
        );
        assert_eq!(
            fs.symlink(root, name, "data").await,
            Err(VfsError::PermissionDenied)
        );
    }
    let (entries, eof) = fs.readdir(root, 0, 1).await?;
    assert!(!eof);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, data);
    let raw = inner.readdir(root, 0, 100).await?.0;
    assert_eq!(
        entries[0].cookie,
        raw.iter().find(|e| e.id == data).unwrap().cookie
    );
    let (entries, eof) = fs.readdir(root, entries[0].cookie, 1).await?;
    assert!(entries.is_empty() && eof);
    fs.remove(root, "data").await?;
    let (entries, eof) = fs.readdir(root, 0, 1).await?;
    assert!(entries.is_empty() && eof);
    assert_eq!(
        fs.readdir(root, 1, 1).await.unwrap_err(),
        VfsError::BadCookie
    );
    let dir = fs.create_dir(root, "$work", 0o700).await?;
    for name in ["$Recycle.Bin", "System Volume Information", ".DS_Store"] {
        fs.create_file(dir, name, 0o600).await?;
    }
    assert_eq!(fs.readdir(dir, 0, 10).await?.0.len(), 3);
    assert_eq!(
        fs.create_dir(dir, "._hidden", 0o700).await,
        Err(VfsError::PermissionDenied)
    );
    let normal = export(inner);
    assert_eq!(normal.lookup(root, "._data").await?, apple);
    assert_eq!(normal.read(apple, 0, 20).await?.0, b"resource");
    Ok(())
}

#[tokio::test]
async fn validates_components_and_preserves_unicode_links_and_aliases() -> VfsResult<()> {
    let fs = export(Arc::new(MemFs::with_owner(23, 45)));
    let root = fs.root_id();
    for invalid in ["", ".", "..", "dir/file", "nul\0byte"] {
        assert_eq!(
            fs.lookup(root, invalid).await,
            Err(VfsError::InvalidArgument)
        );
        assert_eq!(
            fs.create_dir(root, invalid, 0o700).await,
            Err(VfsError::InvalidArgument)
        );
        assert_eq!(
            fs.remove(root, invalid).await,
            Err(VfsError::InvalidArgument)
        );
        assert_eq!(
            fs.rename(root, "README.txt", root, invalid).await,
            Err(VfsError::InvalidArgument)
        );
        assert_eq!(
            fs.setxattr(root, invalid, b"").await,
            Err(VfsError::InvalidArgument)
        );
    }
    assert_eq!(
        fs.lookup(root, &"📁".repeat(128)).await,
        Err(VfsError::NameTooLong)
    );
    let id = fs.create_file(root, "cafe\u{301}", 0o640).await?;
    assert_eq!(fs.lookup(root, "café").await?, id);
    let attr = fs.getattr(id).await?;
    assert_eq!((attr.uid, attr.gid), (23, 45));
    let symlink = fs.symlink(root, "alias", "../café").await?;
    assert_eq!(fs.readlink(symlink).await?, "../café");
    fs.link(id, root, "hard").await?;
    assert_eq!(fs.getattr(id).await?.nlink, 2);
    fs.rename(root, "cafe\u{301}", root, "new").await?;
    assert_eq!(fs.lookup(root, "café").await, Err(VfsError::NotFound));
    assert_eq!(fs.lookup(root, "new").await?, id);
    fs.write(id, 0, b"123").await?;
    assert_eq!(fs.getattr(id).await?.size, 3);
    fs.setattr(
        id,
        SetAttr {
            size: Some(1),
            ..SetAttr::default()
        },
    )
    .await?;
    assert_eq!(fs.getattr(id).await?.size, 1);
    fs.remove(root, "new").await?;
    assert_eq!(fs.lookup(root, "hard").await?, id);
    assert_eq!(fs.getattr(id).await?.nlink, 1);
    Ok(())
}

#[tokio::test]
async fn readonly_covers_namespace_attributes_and_open() -> VfsResult<()> {
    let inner = Arc::new(MemFs::new());
    let root = inner.root_id();
    let file = inner.lookup(root, "README.txt").await?;
    inner.setxattr(file, "key", b"original").await?;
    let fs = ExportFs::new(inner, false, true, Duration::ZERO);
    assert!(fs.capabilities().read_only);
    let dir = fs.openattr(file, false).await?;
    let stream = fs.lookup(dir, "key").await?;
    for id in [file, stream] {
        fs.open(id, false).await?;
        fs.close(id).await?;
        assert_eq!(fs.open(id, true).await, Err(VfsError::ReadOnly));
        assert_eq!(fs.write(id, 0, b"x").await, Err(VfsError::ReadOnly));
        assert_eq!(
            fs.setattr(id, SetAttr::default()).await.unwrap_err(),
            VfsError::ReadOnly
        );
    }
    for parent in [root, dir] {
        assert_eq!(
            fs.create_file(parent, "x", 0o600).await,
            Err(VfsError::ReadOnly)
        );
        assert_eq!(fs.remove(parent, "key").await, Err(VfsError::ReadOnly));
    }
    assert_eq!(
        fs.create_dir(root, "x", 0o700).await,
        Err(VfsError::ReadOnly)
    );
    assert_eq!(fs.link(file, root, "x").await, Err(VfsError::ReadOnly));
    assert_eq!(fs.symlink(root, "x", "file").await, Err(VfsError::ReadOnly));
    assert_eq!(
        fs.rename(root, "README.txt", root, "x").await,
        Err(VfsError::ReadOnly)
    );
    assert_eq!(
        fs.setxattr(file, "key", b"x").await,
        Err(VfsError::ReadOnly)
    );
    assert_eq!(fs.removexattr(file, "key").await, Err(VfsError::ReadOnly));
    assert_eq!(fs.openattr(file, true).await, Err(VfsError::ReadOnly));
    assert_eq!(
        fs.rename(dir, "key", dir, "other").await,
        Err(VfsError::ReadOnly)
    );
    assert_eq!(fs.read(stream, 0, 8).await?.0, b"original");
    Ok(())
}

#[tokio::test]
async fn named_attributes_are_the_same_data_as_xattrs() -> VfsResult<()> {
    let inner = Arc::new(MemFs::new());
    let fs = export(inner.clone());
    let owner = fs.create_file(fs.root_id(), "file", 0o640).await?;
    assert_eq!(fs.openattr(owner, false).await, Err(VfsError::NotFound));
    let dir = fs.openattr(owner, true).await?;
    assert_eq!(fs.openattr(owner, false).await?, dir);
    assert_eq!(fs.parent_of(dir).await?, owner);
    assert_eq!(fs.getattr(dir).await?.file_type, FileType::AttrDirectory);
    assert_eq!(fs.read(dir, 0, 1).await, Err(VfsError::IsADirectory));
    assert_eq!(fs.openattr(dir, true).await, Err(VfsError::Unsupported));
    const KEY: &str = "com.apple.ResourceFork";
    let stream = fs.create_file(dir, KEY, 0o600).await?;
    assert_eq!(
        fs.create_file(dir, KEY, 0o600).await,
        Err(VfsError::AlreadyExists)
    );
    assert_eq!(fs.parent_of(stream).await?, dir);
    assert_eq!(fs.lookup(dir, KEY).await?, stream);
    assert_eq!(fs.getattr(stream).await?.file_type, FileType::NamedAttr);
    fs.open(stream, true).await?;
    fs.write(stream, 4, b"hi").await?;
    fs.write(stream, 1, b"ab").await?;
    assert_eq!(inner.getxattr(owner, KEY).await?, b"\0ab\0hi");
    assert_eq!(fs.read(stream, 1, 2).await?, (b"ab".to_vec(), false));
    assert_eq!(fs.read(stream, u64::MAX, 5).await?, (vec![], true));
    assert_eq!(
        fs.write(stream, u64::MAX, b"x").await,
        Err(VfsError::FileTooBig)
    );
    fs.setattr(
        stream,
        SetAttr {
            size: Some(3),
            ..SetAttr::default()
        },
    )
    .await?;
    assert_eq!(fs.getxattr(owner, KEY).await?, b"\0ab");
    fs.flush(stream).await?;
    fs.fsync(stream, true).await?;
    fs.close(stream).await?;
    fs.setxattr(owner, KEY, b"new data").await?;
    assert_eq!(fs.getattr(stream).await?.size, 8);
    assert_eq!(fs.read(stream, 4, 8).await?, (b"data".to_vec(), true));
    fs.setxattr(owner, "com.apple.FinderInfo", b"another")
        .await?;
    assert_eq!(fs.listxattr(owner).await?.len(), 2);
    let (first, eof) = fs.readdir(dir, 0, 1).await?;
    assert!(!eof);
    assert_eq!(first[0].name, "com.apple.FinderInfo");
    let (second, eof) = fs.readdir(dir, first[0].cookie, 1).await?;
    assert!(eof);
    assert_eq!(second[0].id, stream);
    assert_eq!(
        fs.readdir(dir, u64::MAX, 1).await.unwrap_err(),
        VfsError::BadCookie
    );
    fs.rename(dir, KEY, dir, "renamed").await?;
    assert_eq!(fs.lookup(dir, "renamed").await?, stream);
    assert_eq!(fs.getxattr(owner, "renamed").await?, b"new data");
    assert_eq!(fs.getxattr(owner, KEY).await, Err(VfsError::NotFound));
    Ok(())
}

#[tokio::test]
async fn removing_and_recreating_never_revives_the_old_handle() -> VfsResult<()> {
    let fs = export(Arc::new(MemFs::new()));
    let root = fs.root_id();
    let owner = fs.create_file(root, "owner", 0o600).await?;
    let dir = fs.openattr(owner, true).await?;
    let old = fs.create_file(dir, "key", 0o600).await?;
    fs.rename(root, "owner", root, "renamed").await?;
    fs.write(old, 0, b"one").await?;
    fs.removexattr(owner, "key").await?;
    fs.setxattr(owner, "key", b"two").await?;
    let new = fs.lookup(dir, "key").await?;
    assert_ne!(new, old);
    assert_eq!(fs.write(old, 0, b"bad").await, Err(VfsError::Stale));
    assert_eq!(fs.getattr(old).await.unwrap_err(), VfsError::Stale);
    assert_eq!(fs.read(new, 0, 9).await?.0, b"two");
    fs.remove(dir, "key").await?;
    assert_eq!(fs.getxattr(owner, "key").await, Err(VfsError::NotFound));
    let third = fs.create_file(dir, "key", 0o600).await?;
    assert_eq!(fs.read(new, 0, 1).await, Err(VfsError::Stale));
    fs.remove(root, "renamed").await?;
    assert_eq!(fs.read(third, 0, 1).await, Err(VfsError::Stale));
    assert_eq!(fs.getattr(dir).await.unwrap_err(), VfsError::Stale);
    assert_eq!(fs.lookup(dir, "key").await, Err(VfsError::Stale));
    Ok(())
}

#[tokio::test]
async fn canonically_equivalent_xattr_aliases_have_one_lifetime() -> VfsResult<()> {
    let fs = export(Arc::new(MemFs::new()));
    let owner = fs.root_id();
    let dir = fs.openattr(owner, true).await?;
    let name = "cafe\u{301}";
    let old = fs.create_file(dir, name, 0o600).await?;
    assert_eq!(fs.lookup(dir, "café").await?, old);
    assert_eq!(fs.readdir(dir, 0, 1).await?.0[0].id, old);
    fs.removexattr(owner, name).await?;
    fs.setxattr(owner, "café", b"replacement").await?;
    assert_eq!(fs.write(old, 0, b"bad").await, Err(VfsError::Stale));
    assert_eq!(fs.getxattr(owner, name).await?, b"replacement");
    Ok(())
}

#[tokio::test]
async fn replacement_moves_the_open_source_and_only_allows_closing_displaced_handles(
) -> VfsResult<()> {
    let fs = export(Arc::new(MemFs::new()));
    let owner = fs.create_file(fs.root_id(), "owner", 0o640).await?;
    let dir = fs.openattr(owner, true).await?;
    let target = "com.apple.FinderInfo";
    let temp = "temp.FinderInfo";
    let bytes: Vec<u8> = (0..32).collect();
    fs.setxattr(owner, temp, &bytes).await?;
    fs.setxattr(owner, target, &[255; 32]).await?;
    let source = fs.lookup(dir, temp).await?;
    let displaced = fs.lookup(dir, target).await?;
    fs.open(source, true).await?;
    fs.open(displaced, true).await?;
    fs.open(displaced, false).await?;
    let before = fs.getattr(owner).await?;
    fs.rename(dir, temp, dir, target).await?;
    let after = fs.getattr(owner).await?;
    assert_ne!(before.change_id, after.change_id);
    assert_eq!((after.size, after.mtime), (before.size, before.mtime));
    assert_eq!(fs.lookup(dir, temp).await, Err(VfsError::NotFound));
    assert_eq!(fs.lookup(dir, target).await?, source);
    assert_eq!(fs.readdir(dir, 0, 1).await?.0[0].id, source);
    assert_eq!(fs.parent_of(source).await?, dir);
    assert_eq!(fs.getxattr(owner, target).await?, bytes);
    assert_eq!(fs.getattr(displaced).await?.nlink, 0);
    assert_eq!(fs.open(displaced, false).await, Err(VfsError::Stale));
    assert_eq!(fs.read(displaced, 0, 1).await, Err(VfsError::Stale));
    assert_eq!(fs.write(displaced, 0, b"x").await, Err(VfsError::Stale));
    assert_eq!(fs.fsync(displaced, true).await, Err(VfsError::Stale));
    assert_eq!(
        fs.setattr(displaced, SetAttr::default()).await.unwrap_err(),
        VfsError::Stale
    );
    fs.close(displaced).await?;
    assert_eq!(fs.getattr(displaced).await?.nlink, 0);
    fs.close(displaced).await?;
    assert_eq!(fs.getattr(displaced).await.unwrap_err(), VfsError::Stale);
    assert_eq!(fs.close(displaced).await, Err(VfsError::Stale));
    let recreated = fs.create_file(dir, temp, 0o600).await?;
    assert_ne!(source, recreated);
    fs.write(source, 0, b"abcd").await?;
    assert_eq!(&fs.getxattr(owner, target).await?[..4], b"abcd");
    assert!(fs.read(recreated, 0, 1).await?.0.is_empty());
    fs.close(source).await?;
    fs.remove(dir, target).await?;
    assert_eq!(fs.write(source, 0, b"stale").await, Err(VfsError::Stale));
    Ok(())
}

#[tokio::test]
async fn rename_handles_aliases_missing_sources_and_invalid_boundaries() -> VfsResult<()> {
    let fs = export(Arc::new(MemFs::new()));
    let root = fs.root_id();
    let owner = fs.create_file(root, "owner", 0o600).await?;
    let dir = fs.openattr(owner, true).await?;
    let other = fs.openattr(root, true).await?;
    let key = "cafe\u{301}";
    let source = fs.create_file(dir, key, 0o600).await?;
    fs.write(source, 0, b"value").await?;
    let before = fs.getattr(owner).await?.change_id;
    fs.rename(dir, key, dir, "café").await?;
    fs.rename(dir, "café", dir, key).await?;
    assert_eq!(fs.getattr(owner).await?.change_id, before);
    assert_eq!(
        fs.rename(dir, "none", dir, "none").await,
        Err(VfsError::NotFound)
    );
    assert_eq!(
        fs.rename(dir, "none", dir, key).await,
        Err(VfsError::NotFound)
    );
    assert_eq!(
        fs.rename(dir, key, other, key).await,
        Err(VfsError::Unsupported)
    );
    assert_eq!(
        fs.rename(dir, key, root, key).await,
        Err(VfsError::Unsupported)
    );
    assert_eq!(
        fs.rename(root, "owner", dir, key).await,
        Err(VfsError::Unsupported)
    );
    for invalid in ["", "..", "a/b", "x\0y"] {
        assert_eq!(
            fs.rename(dir, invalid, dir, key).await,
            Err(VfsError::InvalidArgument)
        );
        assert_eq!(
            fs.rename(dir, key, dir, invalid).await,
            Err(VfsError::InvalidArgument)
        );
    }
    fs.rename(dir, key, dir, "re\u{301}sume\u{301}").await?;
    assert_eq!(fs.lookup(dir, "résumé").await?, source);
    let old = fs.create_file(dir, "K", 0o600).await?;
    fs.rename(dir, "résumé", dir, "K").await?;
    assert_eq!(fs.lookup(dir, "K").await?, source);
    assert_eq!(fs.lookup(dir, "K").await?, source);
    assert_eq!(fs.write(old, 0, b"x").await, Err(VfsError::Stale));
    fs.removexattr(owner, "K").await?;
    fs.setxattr(owner, "K", b"new").await?;
    assert_eq!(fs.write(source, 0, b"x").await, Err(VfsError::Stale));
    assert_eq!(fs.getxattr(owner, "K").await?, b"new");
    Ok(())
}

#[tokio::test]
async fn resource_fork_resize_checks_inherited_attributes_before_writing() -> VfsResult<()> {
    let fs = export(Arc::new(MemFs::new()));
    let owner = fs.create_file(fs.root_id(), "data", 0o751).await?;
    fs.write(owner, 0, b"file data").await?;
    let dir = fs.openattr(owner, true).await?;
    let fork = fs.create_file(dir, "com.apple.ResourceFork", 0o640).await?;
    let block = vec![0x95; MAX_IO];
    fs.write(fork, 0, &block).await?;
    fs.write(fork, MAX_IO as u64, b"resource").await?;
    let before = fs.getattr(owner).await?;
    let attr = fs.getattr(fork).await?;
    assert_eq!(attr.mode, 0o640);
    let resize = SetAttr {
        size: Some(MAX_IO as u64 + 3),
        mode: Some(attr.mode),
        atime: Some(SetTime::Exact(attr.atime)),
        mtime: Some(SetTime::Exact(attr.mtime)),
    };
    for bad in [
        SetAttr {
            mode: Some(0o777),
            ..resize
        },
        SetAttr {
            atime: Some(SetTime::Now),
            ..resize
        },
        SetAttr {
            mtime: Some(SetTime::Exact(Timestamp { secs: 0, nsecs: 0 })),
            ..resize
        },
    ] {
        assert_eq!(
            fs.setattr(fork, bad).await.unwrap_err(),
            VfsError::Unsupported
        );
    }
    assert_eq!(fs.getattr(owner).await?.change_id, before.change_id);
    assert_eq!(fs.read(fork, MAX_IO as u64, 8).await?.0, b"resource");
    let updated = fs.setattr(fork, resize).await?;
    assert_eq!(updated.size, MAX_IO as u64 + 3);
    assert_eq!(
        fs.read(fork, MAX_IO as u64 - 1, 8).await?,
        (vec![0x95, b'r', b'e', b's'], true)
    );
    let after = fs.getattr(owner).await?;
    assert_eq!(
        (after.mode, after.atime, after.mtime),
        (before.mode, before.atime, before.mtime)
    );
    fs.setattr(fork, resize).await?;
    assert_eq!(fs.getattr(owner).await?.change_id, after.change_id);
    assert_eq!(fs.read(owner, 0, 9).await?.0, b"file data");
    Ok(())
}

#[tokio::test]
async fn reads_invalidate_cached_access_times_for_files_directories_and_links() -> VfsResult<()> {
    let fs = export(Arc::new(MemFs::new()));
    let root = fs.root_id();
    let file = fs.lookup(root, "README.txt").await?;
    let link = fs.symlink(root, "link", "README.txt").await?;
    let old = Timestamp { secs: 1, nsecs: 0 };
    for id in [file, root, link] {
        fs.setattr(
            id,
            SetAttr {
                atime: Some(SetTime::Exact(old)),
                ..SetAttr::default()
            },
        )
        .await?;
        assert_eq!(fs.getattr(id).await?.atime, old);
        if id == file {
            fs.read(file, 0, 1).await?;
        } else if id == root {
            fs.readdir(root, 0, 1).await?;
        } else {
            fs.readlink(link).await?;
        }
        assert_ne!(fs.getattr(id).await?.atime, old);
    }
    Ok(())
}

#[tokio::test]
async fn direct_set_after_a_missing_stream_does_not_resurrect_an_open_alias() -> VfsResult<()> {
    let inner = Arc::new(MemFs::new());
    let fs = export(inner.clone());
    let owner = fs.root_id();
    let dir = fs.openattr(owner, true).await?;
    let old = fs.create_file(dir, "cafe\u{301}", 0o600).await?;
    fs.open(old, true).await?;
    inner.removexattr(owner, "café").await?;
    fs.setxattr(owner, "cafe\u{301}", b"fresh").await?;
    let new = fs.lookup(dir, "café").await?;
    assert_ne!(new, old);
    assert_eq!(fs.write(old, 0, b"bad").await, Err(VfsError::Stale));
    fs.close(old).await?;
    assert_eq!(fs.read(new, 0, 10).await?.0, b"fresh");
    Ok(())
}
