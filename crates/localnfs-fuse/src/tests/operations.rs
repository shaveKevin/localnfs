//! High-level operations exercised through the actual C callback table.
use super::*;

#[cfg(all(target_os = "macos", feature = "mount"))]
#[tokio::test]
async fn writable_mount_omits_time_create() -> Result<(), Box<dyn std::error::Error>> {
    use localnfs_server::{
        nfs4::{Nfs4State, NFS4_OK, OP_GETATTR, OP_PUTROOTFH},
        xdr::{XdrReader, XdrWriter},
    };
    use std::sync::Arc;

    for read_only in [false, true] {
        let fixture = Fixture::new(29, 0, read_only);
        let raw = fixture.fs.unwrap();
        let birth = raw.getattr_with_birthtime(ROOT).await?.1.unwrap();
        let fs = Arc::new(raw.into_mount_export(false));
        let expected = read_only.then_some(birth);
        assert_eq!(fs.getattr_with_birthtime(ROOT).await?.1, expected);
        let file = fs.lookup(ROOT, "hello.txt").await?;
        let rows = fs.readdir_attrs(&[file], true).await?.unwrap();
        let entry = rows[0].as_ref().unwrap();
        assert_eq!(entry.birthtime.is_some(), read_only);
        assert_eq!(entry.birthtime, fs.getattr_with_birthtime(file).await?.1);

        // Darwin decides which attributes to send with mkdir from the root's
        // FATTR4_SUPPORTED_ATTRS. Exercise the real encoder without a socket.
        let server = Nfs4State::new(fs);
        let mut request = XdrWriter::new();
        request.write_string("");
        request.write_u32(0);
        request.write_u32(2);
        request.write_u32(OP_PUTROOTFH);
        request.write_u32(OP_GETATTR);
        request.write_bitmap(&[1]); // FATTR4_SUPPORTED_ATTRS
        let mut reply = XdrWriter::new();
        server
            .handle_compound(&mut XdrReader::new(request.as_slice()), &mut reply)
            .await?;
        let mut result = XdrReader::new(reply.as_slice());
        assert_eq!(result.read_u32()?, NFS4_OK);
        assert_eq!(result.read_string()?, "");
        assert_eq!(result.read_u32()?, 2);
        for op in [OP_PUTROOTFH, OP_GETATTR] {
            assert_eq!(result.read_u32()?, op);
            assert_eq!(result.read_u32()?, NFS4_OK);
        }
        assert_eq!(result.read_bitmap()?, [1]);
        let supported = XdrReader::new(result.read_opaque()?).read_bitmap()?;
        const TIME_CREATE: u32 = 1 << (50 - 32);
        assert_eq!(supported[1] & TIME_CREATE != 0, read_only);
    }
    Ok(())
}

#[tokio::test]
async fn aliases_share_open_data_attributes_and_subtree_renames() -> VfsResult<()> {
    for version in [29, 31, 312] {
        let fixture = Fixture::new(version, 0, false);
        let fs = fixture.fs();
        assert!(fs.capabilities().hardlinks);
        let file = fs.lookup(ROOT, "hello.txt").await?;
        let dir = fs.create_dir(ROOT, "dir", 0o755).await?;
        let before = fs.getattr(file).await?;
        let parent = fs.getattr(dir).await?;
        fs.open(file, true).await?;
        fs.link(file, dir, "alias").await?;
        let alias = fs.lookup(dir, "alias").await?;
        assert_eq!(alias, file);
        assert_eq!(fs.getattr(alias).await?.nlink, 2);
        assert_ne!(fs.getattr(alias).await?.change_id, before.change_id);
        assert_ne!(fs.getattr(dir).await?.change_id, parent.change_id);
        fs.sync_volume().await?;
        fs.open(alias, false).await?;
        assert_eq!(fs.write(file, 0, b"HELLO").await?, 5);
        assert_eq!(fs.read(alias, 0, 5).await?.0, b"HELLO");
        fs.setxattr(alias, "key", b"value").await?;
        assert_eq!(fs.getxattr(file, "key").await?, b"value");

        // Source and destination already identify the same object. Both
        // names and the link count survive POSIX rename, even while open.
        fs.rename(ROOT, "hello.txt", dir, "alias").await?;
        assert_eq!(fs.lookup(ROOT, "hello.txt").await?, file);
        assert_eq!(fs.lookup(dir, "alias").await?, file);
        fs.rename(ROOT, "dir", ROOT, "moved").await?;
        assert_eq!(fs.readdir(dir, 0, 4).await?.0[0].id, file);
        fs.rename(dir, "alias", dir, "renamed").await?;
        assert_eq!(fs.lookup(dir, "alias").await, Err(VfsError::NotFound));
        assert_eq!(fs.lookup(dir, "renamed").await?, file);
        fs.remove(ROOT, "hello.txt").await?;
        assert_eq!(fs.parent_of(file).await?, dir);
        assert_eq!(fs.getattr(file).await?.nlink, 1);
        assert_eq!(fs.read(file, 0, 5).await?.0, b"HELLO");
        assert_eq!(fs.remove(dir, "renamed").await, Err(VfsError::Busy));
        fs.close(alias).await?;
        assert_eq!(fs.remove(dir, "renamed").await, Err(VfsError::Busy));
        fs.close(file).await?;
        fs.remove(dir, "renamed").await?;
        assert_eq!(fs.getattr(file).await, Err(VfsError::Stale));
        assert_ne!(fs.create_file(dir, "renamed", 0o600).await?, file);
        fs.unmount().await?;
        let counts = fixture.finish();
        assert_eq!((counts.links, counts.mknods), (1, 0));
        assert_eq!((counts.open, counts.release), (1, 2)); // one create
        assert_eq!(counts.sync, 2);
        assert_eq!(counts.opendir, counts.releasedir);
        assert_eq!(counts.destroy, 1);
    }
    Ok(())
}

#[tokio::test]
async fn overwriting_an_open_alias_preserves_other_names_and_dirty_data() -> VfsResult<()> {
    for version in [29, 312] {
        let fixture = Fixture::new(version, PRELINKED, false);
        let fs = fixture.fs();
        let (entries, eof) = fs.readdir(ROOT, 0, 8).await?;
        assert!(eof);
        assert_eq!(entries.len(), 2);
        let original = entries[0].id;
        assert_eq!(entries[1].id, original);
        assert_eq!(fs.lookup(ROOT, "already").await?, original);
        fs.open(original, true).await?;
        fs.write(original, 0, b"saved").await?;
        let replacement = fs.create_file(ROOT, "new", 0o600).await?;
        fs.rename(ROOT, "new", ROOT, "already").await?;
        assert_eq!(fs.lookup(ROOT, "already").await?, replacement);
        assert_eq!(fs.lookup(ROOT, "hello.txt").await?, original);
        assert_eq!(fs.getattr(original).await?.nlink, 1);
        assert_eq!(fs.read(original, 0, 5).await?.0, b"saved");
        assert_eq!(fs.read(replacement, 0, 5).await?.0, b"");
        fs.close(original).await?;
        fs.remove(ROOT, "hello.txt").await?;
        assert_eq!(fs.getattr(original).await, Err(VfsError::Stale));
        let counts = fixture.finish();
        assert_eq!((counts.sync, counts.links), (1, 0));
    }
    Ok(())
}

#[tokio::test]
async fn missing_and_mismatched_aliases_never_redirect_io() -> VfsResult<()> {
    let fixture = Fixture::new(31, 0, false);
    let fs = fixture.fs();
    let file = fs.lookup(ROOT, "hello.txt").await?;
    assert_eq!(
        fs.link(ROOT, ROOT, "dir").await,
        Err(VfsError::PermissionDenied)
    );
    assert_eq!(
        fs.link(file, ROOT, "hello.txt").await,
        Err(VfsError::AlreadyExists)
    );
    assert_eq!(
        fs.link(file, ROOT, "../escape").await,
        Err(VfsError::InvalidArgument)
    );
    assert_eq!(
        fs.link(file, file, "alias").await,
        Err(VfsError::NotADirectory)
    );
    assert_eq!(
        fs.link(file, ROOT, "link-error").await,
        Err(VfsError::NoSpace)
    );
    assert_eq!(fs.lookup(ROOT, "link-error").await, Err(VfsError::NotFound));
    assert!(matches!(
        fs.link(file, ROOT, "bad-link").await,
        Err(VfsError::Io(_))
    ));
    assert_ne!(fs.lookup(ROOT, "bad-link").await?, file);
    fs.open(file, true).await?;
    fs.link(file, ROOT, "abandoned").await?;
    // The callback externally replaced the first alias between calls.
    assert_eq!(fs.getattr(file).await?.nlink, 1);
    let new = fs.lookup(ROOT, "abandoned").await?;
    assert_ne!(new, file);
    fs.write(file, 0, b"safe").await?;
    assert_eq!(fs.read(new, 0, 1).await?.0, b"");
    fs.close(file).await?;
    assert_eq!(fixture.finish().links, 3);
    Ok(())
}

#[tokio::test]
async fn zero_inode_links_and_symlinks_use_the_requested_name() -> VfsResult<()> {
    let fixture = Fixture::new(29, 0, false);
    let fs = fixture.fs();
    let a = fs.create_file(ROOT, "no-inode-a", 0o600).await?;
    let b = fs.create_file(ROOT, "no-inode-b", 0o600).await?;
    assert_ne!(a, b);
    fs.link(a, ROOT, "no-inode-z").await?;
    fs.remove(ROOT, "no-inode-z").await?;
    assert_eq!(fs.lookup(ROOT, "no-inode-a").await?, a);
    assert_eq!(fs.lookup(ROOT, "no-inode-z").await, Err(VfsError::NotFound));
    let link = fs.symlink(ROOT, "link", "hello.txt").await?;
    fs.link(link, ROOT, "other").await?;
    fs.remove(ROOT, "link").await?;
    assert_eq!(fs.lookup(ROOT, "other").await?, link);
    assert_eq!(fs.readlink(link).await?, "hello.txt");
    Ok(())
}

#[tokio::test]
async fn mknod_only_creates_regular_files_without_a_spurious_release() -> VfsResult<()> {
    for version in [29, 31, 312] {
        let fixture = Fixture::new(version, MKNOD_ONLY, false);
        let fs = fixture.fs();
        let id = fs.create_file(ROOT, "ok", 0o10640).await?;
        let attr = fs.getattr(id).await?;
        assert_eq!((attr.file_type, attr.mode), (FileType::Regular, 0o640));
        assert_eq!(
            fs.create_file(ROOT, "ok", 0o600).await,
            Err(VfsError::AlreadyExists)
        );
        assert_eq!(
            fs.create_file(ROOT, "full", 0o600).await,
            Err(VfsError::NoSpace)
        );
        assert_eq!(fs.lookup(ROOT, "full").await, Err(VfsError::NotFound));
        fs.open(id, true).await?;
        fs.write(id, 0, b"test").await?;
        fs.close(id).await?;
        fs.unmount().await?;
        let counts = fixture.finish();
        assert_eq!((counts.mknods, counts.open, counts.release), (2, 1, 1));
        assert_eq!(counts.syncdir, 1);
    }
    Ok(())
}

#[tokio::test]
async fn metadata_on_open_files_uses_the_handle_after_path_validation() -> VfsResult<()> {
    for version in [29, 31, 312] {
        let fixture = Fixture::new(version, 0, false);
        let fs = fixture.fs();
        let id = fs.lookup(ROOT, "hello.txt").await?;
        let (attr, birth) = fs.getattr_with_birthtime(id).await?;
        #[cfg(target_os = "macos")]
        assert!(birth.is_some());
        #[cfg(not(target_os = "macos"))]
        assert_eq!(birth, None);
        fs.open(id, true).await?;
        let changed = fs
            .setattr(
                id,
                SetAttr {
                    mode: Some(0o640),
                    size: Some(7),
                    atime: Some(SetTime::Now),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!((changed.mode, changed.size), (0o640, 7));
        let rows = fs.readdir_attrs(&[id], false).await?.unwrap();
        assert_eq!(rows[0].as_ref().unwrap().birthtime, birth);
        assert_eq!(fs.getattr_with_birthtime(id).await?, (changed, birth));
        assert_eq!(
            fs.validate_birthtime(attr.ctime),
            Err(VfsError::Unsupported)
        );
        fs.close(id).await?;
        for name in ["no-birth", "bad-birth"] {
            let file = fs.create_file(ROOT, name, 0o600).await?;
            assert_eq!(fs.getattr_with_birthtime(file).await?.1, None);
        }
        let counts = fixture.finish();
        assert!(counts.fstats > 0);
        assert_eq!(counts.ftruncates, 1);
        let expected = i32::from(version != 29);
        assert_eq!((counts.fchmods, counts.ftimes), (expected, expected));
    }
    Ok(())
}

#[tokio::test]
async fn ftruncate_only_uses_a_temporary_writer_and_releases_it_on_error() -> VfsResult<()> {
    let fixture = Fixture::new(29, HANDLE_ONLY, false);
    let fs = fixture.fs();
    let file = fs.lookup(ROOT, "hello.txt").await?;
    fs.open(file, false).await?;
    let mut changes = SetAttr {
        size: Some(3),
        ..Default::default()
    };
    fs.validate_setattr(changes)?;
    assert_eq!(fs.setattr(file, changes).await?.size, 3);
    changes.size = Some(MAX_IO as u64 + 1);
    assert_eq!(fs.setattr(file, changes).await, Err(VfsError::FileTooBig));
    assert_eq!(fs.read(file, 0, 20).await?.0, b"Hel");
    fs.close(file).await?;
    fs.unmount().await?;
    let counts = fixture.finish();
    assert_eq!(counts.ftruncates, 2);
    assert_eq!((counts.open, counts.release, counts.sync), (3, 3, 1));
    Ok(())
}

#[tokio::test]
async fn bad_handle_metadata_does_not_authorize_io_and_cleanup_still_runs() -> VfsResult<()> {
    for version in [29, 31] {
        let fixture = Fixture::new(version, 0, false);
        let fs = fixture.fs();
        let id = fs.create_file(ROOT, "bad-handle", 0o600).await?;
        fs.open(id, true).await?;
        assert_eq!(fs.write(id, 0, b"wrong").await, Err(VfsError::Stale));
        assert_eq!(fs.read(id, 0, 8).await, Err(VfsError::Stale));
        assert_eq!(fs.unmount().await, Err(VfsError::Stale));
        let counts = fixture.finish();
        assert_eq!((counts.open, counts.release, counts.destroy), (1, 2, 1));
    }
    Ok(())
}

#[tokio::test]
async fn native_read_and_name_bounds_and_malformed_readlinks() -> VfsResult<()> {
    for version in [29, 31] {
        for (mode, error) in [
            (LONG_ENTRY, VfsError::NameTooLong),
            (NULL_ENTRY, VfsError::InvalidArgument),
        ] {
            let fixture = Fixture::new(version, mode, false);
            assert_eq!(fixture.fs().readdir(ROOT, 0, 1).await.unwrap_err(), error);
            let counts = fixture.finish();
            assert_eq!((counts.opendir, counts.releasedir), (1, 1));
        }
    }
    let fixture = Fixture::new(31, 0, false);
    let fs = fixture.fs();
    let id = fs.lookup(ROOT, "hello.txt").await?;
    for offset in [i64::MAX as u64 - 1, i64::MAX as u64] {
        assert_eq!(fs.read(id, offset, 4096).await?, (vec![], true));
    }
    assert_eq!(fs.read(id, u64::MAX, 1).await, Err(VfsError::FileTooBig));
    for (path, error) in [
        ("unterminated", VfsError::NameTooLong),
        ("truncated", VfsError::NameTooLong),
        ("empty", VfsError::InvalidArgument),
        ("invalid", VfsError::InvalidArgument),
    ] {
        let link = fs.symlink(ROOT, path, "target").await?;
        assert_eq!(fs.readlink(link).await, Err(error));
    }
    let max = "a".repeat(MAX_IO);
    let link = fs.symlink(ROOT, "max", &max).await?;
    assert_eq!(fs.readlink(link).await?, max);
    assert_eq!(
        fs.symlink(ROOT, "large", &"a".repeat(MAX_IO + 1)).await,
        Err(VfsError::NameTooLong)
    );
    Ok(())
}

#[tokio::test]
async fn cancelled_open_releases_only_successful_unclaimed_references() -> VfsResult<()> {
    use std::task::{Context, Poll, Waker};
    let fixture = Fixture::new(31, 0, false);
    let fs = fixture.fs();
    let file = fs.lookup(ROOT, "hello.txt").await?;

    // Pause the worker so a single poll deterministically dispatches the
    // open without consuming its response.
    let dispatch = |id| {
        let (resume, paused) = std::sync::mpsc::channel();
        fs.jobs
            .as_ref()
            .unwrap()
            .try_send(Job::Call(Box::new(move |_| {
                let _ = paused.recv();
            })))
            .unwrap();
        let mut pending = fs.open(id, false);
        assert!(matches!(
            pending
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop())),
            Poll::Pending
        ));
        (pending, resume)
    };
    let (pending, resume) = dispatch(file);
    drop(pending); // cancelled before the worker runs
    resume.send(()).unwrap();
    fs.getattr(ROOT).await?; // drain queued cleanup
    assert_eq!(fs.close(file).await, Err(VfsError::Stale));

    fs.open(file, false).await?;
    let (pending, resume) = dispatch(file);
    resume.send(()).unwrap();
    fs.getattr(ROOT).await?;
    drop(pending); // cancelled after successful reply, before consumption
    assert_eq!(fs.remove(ROOT, "hello.txt").await, Err(VfsError::Busy));
    fs.close(file).await?;
    fs.remove(ROOT, "hello.txt").await?;

    let (pending, resume) = dispatch(file); // stale ID
    drop(pending);
    resume.send(()).unwrap();
    let bad = fs.create_file(ROOT, "flush-error", 0o600).await?;
    let (pending, resume) = dispatch(bad);
    drop(pending);
    resume.send(()).unwrap();
    fs.remove(ROOT, "flush-error").await?;
    assert!(matches!(fs.unmount().await, Err(VfsError::Io(_))));
    let counts = fixture.finish();
    assert_eq!((counts.open, counts.release), (3, 4)); // one create
    Ok(())
}

#[tokio::test]
async fn a_replaced_secondary_name_cannot_justify_unlinking_the_last_open_name() -> VfsResult<()> {
    let fixture = Fixture::new(29, 0, false);
    let fs = fixture.fs();
    let file = fs.create_file(ROOT, "aaa", 0o600).await?;
    fs.open(file, true).await?;
    fs.link(file, ROOT, "abandoned").await?;
    assert_eq!(fs.remove(ROOT, "aaa").await, Err(VfsError::Busy));
    assert_ne!(fs.lookup(ROOT, "abandoned").await?, file);
    assert_eq!(fs.lookup(ROOT, "aaa").await?, file);
    fs.close(file).await?;
    fs.remove(ROOT, "aaa").await?;
    assert_eq!(fs.getattr(file).await, Err(VfsError::Stale));
    Ok(())
}
