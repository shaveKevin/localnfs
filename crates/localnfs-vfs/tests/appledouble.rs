//! Fixtures from a Darwin FUSE-T volume, with the 11-byte machine-specific
//! provenance replaced by 00..0a. Independent of the Rust encoder.
use localnfs_vfs::*;
use std::{sync::Arc, time::Duration};

const ALL: &[u8] = include_bytes!("fixtures/fuset-all.bin");
const CUSTOM: &[u8] = include_bytes!("fixtures/fuset-custom.bin");
const FINDER: &str = "com.apple.FinderInfo";
const FORK: &str = "com.apple.ResourceFork";
const EXTRA: &str = "com.purentfs.test";
const PROVENANCE: &str = "com.apple.provenance";
const DOC: &str = "Résumé.txt";
const SIDE: &str = "._Résumé.txt";
const VALUE: &[u8] = b"abc\0xyz";

fn enabled(fs: &Arc<MemFs>) -> ExportFs<MemFs> {
    ExportFs::new(fs.clone(), false, false, Duration::from_secs(1)).with_legacy_appledouble(true)
}

async fn pair(input: &[u8]) -> VfsResult<(Arc<MemFs>, FileId, FileId)> {
    let fs = Arc::new(MemFs::new());
    let root = fs.root_id();
    let id = fs.create_file(root, DOC, 0o640).await?;
    fs.write(id, 0, b"document").await?;
    let side = fs.create_file(root, SIDE, 0o600).await?;
    for (i, part) in input.chunks(MAX_IO).enumerate() {
        fs.write(side, (i * MAX_IO) as u64, part).await?;
    }
    Ok((fs, id, side))
}

fn resize(n: u64) -> SetAttr {
    SetAttr {
        size: Some(n),
        ..Default::default()
    }
}

#[tokio::test]
async fn darwin_fixture_read_only_hidden_and_named_handles() -> VfsResult<()> {
    let (inner, owner, side) = pair(ALL).await?;
    let fs = ExportFs::new(inner.clone(), true, true, Duration::ZERO).with_legacy_appledouble(true);
    let root = fs.root_id();
    assert_eq!(fs.lookup(root, SIDE).await, Err(VfsError::NotFound));
    assert!(fs
        .readdir(root, 0, 20)
        .await?
        .0
        .iter()
        .all(|e| e.id != side));
    assert_eq!(fs.lookup(root, "Re\u{301}sume\u{301}.txt").await?, owner);
    assert!(fs.has_xattrs(owner).await?);
    let keys = [FINDER, FORK, PROVENANCE, EXTRA];
    assert_eq!(fs.listxattr(owner).await?, keys);
    assert_eq!(fs.getxattr(owner, FINDER).await?, &ALL[50..82]);
    assert_eq!(fs.getxattr(owner, FORK).await?, &ALL[3810..]);
    assert_eq!(fs.getxattr(owner, EXTRA).await?, VALUE);
    assert_eq!(fs.getxattr(owner, PROVENANCE).await?, &ALL[184..195]);
    let dir = fs.openattr(owner, false).await?;
    let (page, eof) = fs.readdir(dir, 0, 10).await?;
    assert!(eof);
    assert_eq!(
        page.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        keys
    );
    let fork = fs.lookup(dir, FORK).await?;
    assert_eq!(fs.getattr(fork).await?.size, 3072);
    fs.open(fork, false).await?;
    assert_eq!(fs.read(fork, 1, 4).await?, (vec![1, 2, 3, 4], false));
    assert_eq!(fs.read(fork, 3071, 4).await?, (vec![255], true));
    assert_eq!(fs.read(fork, u64::MAX, 9).await?, (vec![], true));
    fs.fsync(fork, false).await?;
    fs.close(fork).await?;
    assert_eq!(fs.write(fork, 0, b"bad").await, Err(VfsError::ReadOnly));
    assert_eq!(
        fs.import_appledouble(root, DOC).await,
        Err(VfsError::ReadOnly)
    );
    assert_eq!(
        fs.export_appledouble(root, DOC).await,
        Err(VfsError::ReadOnly)
    );
    assert!(inner.listxattr(owner).await?.is_empty());
    assert_eq!(inner.read(side, 0, 10000).await?.0, ALL);
    Ok(())
}

#[tokio::test]
async fn placeholder_is_not_a_fork_and_zero_finder_is_absent() -> VfsResult<()> {
    let (inner, owner, _) = pair(CUSTOM).await?;
    let fs = enabled(&inner);
    assert_eq!(fs.listxattr(owner).await?, [PROVENANCE, EXTRA]);
    assert_eq!(fs.getxattr(owner, FORK).await, Err(VfsError::NotFound));
    assert_eq!(fs.getxattr(owner, FINDER).await, Err(VfsError::NotFound));
    let mut special = CUSTOM.to_vec();
    special[3826] ^= 1;
    let (inner, id, _) = pair(&special).await?;
    assert_eq!(enabled(&inner).getxattr(id, FORK).await?, &special[3810..]);
    Ok(())
}

#[tokio::test]
async fn conversion_is_reversible_and_repeatable_with_open_handles() -> VfsResult<()> {
    for fixture in [ALL, CUSTOM] {
        let (inner, owner, _) = pair(fixture).await?;
        let fs = enabled(&inner);
        let root = fs.root_id();
        let keys = fs.listxattr(owner).await?;
        let dir = fs.openattr(owner, false).await?;
        let attr = fs.lookup(dir, EXTRA).await?;
        fs.open(attr, false).await?;
        assert_eq!(fs.import_appledouble(root, DOC).await?, keys.len());
        assert_eq!(inner.lookup(root, SIDE).await, Err(VfsError::NotFound));
        assert_eq!(inner.listxattr(owner).await?, keys);
        assert_eq!(inner.getxattr(owner, EXTRA).await?, VALUE);
        assert_eq!(fs.import_appledouble(root, DOC).await?, 0);
        assert_eq!(fs.export_appledouble(root, DOC).await?, keys.len());
        assert_eq!(fs.export_appledouble(root, DOC).await?, 0);
        assert!(inner.listxattr(owner).await?.is_empty());
        let side = inner.lookup(root, SIDE).await?;
        assert_eq!(inner.read(side, 0, 10000).await?.0, fixture);
        assert_eq!(fs.lookup(dir, EXTRA).await?, attr);
        assert_eq!(fs.read(attr, 0, 100).await?.0, VALUE);
        fs.close(attr).await?;
        assert_eq!(fs.read(owner, 0, 100).await?.0, b"document");
        assert_eq!(fs.getattr(owner).await?.mode, 0o640);
        assert_eq!(
            enabled(&inner).import_appledouble(root, DOC).await?,
            keys.len()
        );
        assert_eq!(inner.listxattr(owner).await?, keys);
    }
    Ok(())
}

#[tokio::test]
async fn successful_mutations_auto_import_all_streams() -> VfsResult<()> {
    for op in 0..7 {
        let (inner, owner, _) = pair(ALL).await?;
        let fs = enabled(&inner);
        let dir = fs.openattr(owner, false).await?;
        let id = fs.lookup(dir, EXTRA).await?;
        match op {
            0 => {
                fs.write(id, 1, b"Z").await?;
                assert_eq!(fs.getxattr(owner, EXTRA).await?, b"aZc\0xyz");
            }
            1 => {
                fs.setattr(id, resize(3)).await?;
                assert_eq!(fs.getxattr(owner, EXTRA).await?, b"abc");
            }
            2 => {
                fs.rename(dir, EXTRA, dir, "new").await?;
                assert_eq!(fs.lookup(dir, "new").await?, id);
            }
            3 => {
                fs.remove(dir, EXTRA).await?;
                assert_eq!(fs.read(id, 0, 1).await, Err(VfsError::Stale));
            }
            4 => {
                fs.setxattr(owner, "new", b"new").await?;
                assert_eq!(inner.getxattr(owner, "new").await?, b"new");
            }
            5 => {
                fs.removexattr(owner, EXTRA).await?;
                assert_eq!(fs.getattr(id).await, Err(VfsError::Stale));
            }
            _ => {
                fs.create_file(dir, "new", 0o600).await?;
                assert_eq!(inner.getxattr(owner, "new").await?, b"");
            }
        }
        assert_eq!(
            inner.lookup(fs.root_id(), SIDE).await,
            Err(VfsError::NotFound)
        );
        assert_eq!(inner.getxattr(owner, FORK).await?, &ALL[3810..]);
        assert_eq!(inner.getxattr(owner, FINDER).await?, &ALL[50..82]);
    }
    Ok(())
}

#[tokio::test]
async fn paired_rename_moves_original_and_open_unlink_retains_attributes() -> VfsResult<()> {
    let (inner, owner, side) = pair(ALL).await?;
    let fs = enabled(&inner);
    let root = fs.root_id();
    let to = fs.create_dir(root, "to", 0o755).await?;
    let attr = fs.lookup(fs.openattr(owner, false).await?, EXTRA).await?;
    assert_eq!(fs.lookup(root, SIDE).await?, side);
    fs.rename(root, DOC, to, "资料").await?;
    assert_eq!(fs.lookup(root, DOC).await, Err(VfsError::NotFound));
    assert_eq!(fs.lookup(root, SIDE).await, Err(VfsError::NotFound));
    assert_eq!(fs.lookup(to, "资料").await?, owner);
    assert_eq!(fs.lookup(to, "._资料").await?, side);
    assert_eq!(inner.read(side, 0, 10000).await?.0, ALL);
    assert_eq!(fs.read(attr, 0, 9).await?.0, VALUE);
    fs.open(owner, true).await?;
    fs.remove(to, "资料").await?;
    assert_eq!(inner.lookup(to, "._资料").await, Err(VfsError::NotFound));
    assert_eq!(fs.read(attr, 0, 9).await?.0, VALUE);
    assert_eq!(fs.getxattr(owner, EXTRA).await?, VALUE);
    let fresh = fs.create_file(to, "资料", 0o600).await?;
    assert!(!fs.has_xattrs(fresh).await?);
    fs.close(owner).await?;
    assert_eq!(fs.read(attr, 0, 9).await, Err(VfsError::Stale));
    Ok(())
}

#[tokio::test]
async fn direct_sidecar_damage_and_pair_overwrites_are_rejected() -> VfsResult<()> {
    let (inner, owner, side) = pair(ALL).await?;
    let fs = enabled(&inner);
    let root = fs.root_id();
    let other = fs.create_file(root, "other", 0o600).await?;
    assert!(fs.open(side, true).await.is_err());
    assert!(fs.write(side, 0, b"bad").await.is_err());
    assert!(fs.setattr(side, resize(0)).await.is_err());
    assert!(fs
        .setattr_with_birthtime(side, resize(0), Timestamp::now())
        .await
        .is_err());
    assert!(fs.setxattr(side, "extra", b"bad").await.is_err());
    assert!(fs.link(owner, root, "dup").await.is_err());
    assert!(fs.link(side, root, "dup").await.is_err());
    assert!(fs.rename(root, SIDE, root, "side-escape").await.is_err());
    for (source, target) in [
        (DOC, "other"),
        ("other", DOC),
        ("other", SIDE),
        (DOC, "._new"),
    ] {
        assert!(fs.rename(root, source, root, target).await.is_err());
    }
    let occupied = fs.create_file(root, "._occupied", 0o600).await?;
    fs.write(occupied, 0, b"user").await?;
    assert!(fs.rename(root, DOC, root, "occupied").await.is_err());
    assert_eq!(fs.lookup(root, DOC).await?, owner);
    assert_eq!(fs.lookup(root, "other").await?, other);
    assert_eq!(inner.read(side, 0, 10000).await?.0, ALL);
    assert_eq!(inner.read(occupied, 0, 9).await?.0, b"user");
    Ok(())
}

#[tokio::test]
async fn deleting_a_companion_moves_its_metadata_to_the_owner() -> VfsResult<()> {
    // rm -rf lists "._X" before "X": the delete must succeed and keep X's
    // metadata, which now lives in native streams.
    let (inner, owner, _) = pair(ALL).await?;
    let fs = enabled(&inner);
    let root = fs.root_id();
    let before = fs.listxattr(owner).await?;
    assert!(before.iter().any(|n| n == EXTRA));
    assert!(inner.listxattr(owner).await?.is_empty());
    fs.remove(root, SIDE).await?;
    assert_eq!(inner.lookup(root, SIDE).await, Err(VfsError::NotFound));
    assert_eq!(inner.getxattr(owner, EXTRA).await?, VALUE);
    assert_eq!(fs.listxattr(owner).await?, before);
    assert_eq!(fs.lookup(root, DOC).await?, owner);
    fs.remove(root, DOC).await?;
    assert_eq!(inner.lookup(root, DOC).await, Err(VfsError::NotFound));

    // A companion that cannot be paired safely (owner with a second name)
    // is still refused and left untouched.
    let (inner, owner, side) = pair(ALL).await?;
    inner.link(owner, root, "second").await?;
    let fs = enabled(&inner);
    assert!(fs.remove(root, SIDE).await.is_err());
    assert_eq!(inner.read(side, 0, 10000).await?.0, ALL);
    assert!(inner.listxattr(owner).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn non_appledouble_user_files_are_neither_adopted_nor_moved() -> VfsResult<()> {
    let (inner, owner, side) = pair(b"my private file").await?;
    let fs = enabled(&inner);
    let root = fs.root_id();
    assert!(fs.listxattr(owner).await?.is_empty());
    fs.write(side, 0, b"MY").await?;
    assert_eq!(
        fs.write(side, 0, &ALL[..4]).await,
        Err(VfsError::PermissionDenied)
    );
    fs.setxattr(owner, "key", b"value").await?;
    assert_eq!(
        fs.export_appledouble(root, DOC).await,
        Err(VfsError::AlreadyExists)
    );
    fs.rename(root, DOC, root, "next").await?;
    assert_eq!(fs.lookup(root, SIDE).await?, side);
    assert_eq!(fs.read(side, 0, 20).await?.0, b"MY private file");
    assert_eq!(fs.getxattr(owner, "key").await?, b"value");
    fs.remove(root, SIDE).await?;
    // Temporary archive staging remains possible without an owner.
    let raw = fs.create_file(root, "._staging", 0o600).await?;
    fs.write(raw, 0, ALL).await?;
    assert!(fs.create_file(root, "staging", 0o600).await.is_err());
    assert!(fs.create_dir(root, "staging", 0o755).await.is_err());
    assert!(fs.rename(root, "next", root, "staging").await.is_err());
    assert!(fs.link(owner, root, "staging").await.is_err());
    fs.remove(root, "._staging").await?;
    Ok(())
}

#[tokio::test]
async fn contradictory_native_values_never_get_overwritten_or_retired() -> VfsResult<()> {
    let (inner, owner, side) = pair(ALL).await?;
    inner.setxattr(owner, EXTRA, b"native").await?;
    let fs = enabled(&inner);
    let root = fs.root_id();
    assert_eq!(fs.listxattr(owner).await, Err(VfsError::AlreadyExists));
    assert_eq!(
        fs.getxattr(owner, EXTRA).await,
        Err(VfsError::AlreadyExists)
    );
    assert_eq!(
        fs.import_appledouble(root, DOC).await,
        Err(VfsError::AlreadyExists)
    );
    assert_eq!(
        fs.export_appledouble(root, DOC).await,
        Err(VfsError::AlreadyExists)
    );
    assert!(fs.setxattr(owner, "other", b"changed").await.is_err());
    assert!(fs.remove(root, DOC).await.is_err());
    assert!(fs.rename(root, DOC, root, "renamed").await.is_err());
    assert_eq!(inner.getxattr(owner, EXTRA).await?, b"native");
    assert_eq!(inner.read(side, 0, 10000).await?.0, ALL);
    assert_eq!(fs.read(owner, 0, 100).await?.0, b"document");
    Ok(())
}

#[tokio::test]
async fn equal_duplicates_merge_but_unrelated_attributes_survive() -> VfsResult<()> {
    let (inner, owner, _) = pair(CUSTOM).await?;
    inner.setxattr(owner, EXTRA, VALUE).await?;
    inner.setxattr(owner, "other", b"preserve").await?;
    let fs = enabled(&inner);
    assert_eq!(fs.listxattr(owner).await?, [PROVENANCE, EXTRA, "other"]);
    assert_eq!(
        fs.export_appledouble(fs.root_id(), DOC).await,
        Err(VfsError::AlreadyExists)
    );
    assert_eq!(fs.import_appledouble(fs.root_id(), DOC).await?, 2);
    assert_eq!(inner.getxattr(owner, "other").await?, b"preserve");
    Ok(())
}

#[tokio::test]
async fn multi_link_and_foreign_stream_data_survive() -> VfsResult<()> {
    for op in 0..3 {
        let (inner, owner, side) = pair(ALL).await?;
        let root = inner.root_id();
        match op {
            0 => inner.link(owner, root, "second").await?,
            1 => inner.link(side, root, "second").await?,
            _ => inner.setxattr(side, "foreign", b"preserve").await?,
        }
        let fs = enabled(&inner);
        assert!(fs.import_appledouble(root, DOC).await.is_err());
        assert!(fs.setxattr(owner, "other", b"bad").await.is_err());
        assert!(fs.remove(root, DOC).await.is_err());
        assert!(inner.listxattr(owner).await?.is_empty());
        assert_eq!(inner.read(side, 0, 10000).await?.0, ALL);
    }
    Ok(())
}

#[tokio::test]
async fn malformed_bounds_truncation_names_and_trailing_bytes_fail_closed() -> VfsResult<()> {
    let mut cases = Vec::new();
    for i in [
        4, 25, 29, 33, 37, 41, 45, 49, 83, 87, 91, 95, 99, 103, 117, 119, 123, 127, 129, 130, 131,
        151, 155, 159, 161, 162, 180, 181, 205,
    ] {
        let mut bytes = ALL.to_vec();
        bytes[i] = 0xff;
        cases.push(bytes);
    }
    for n in [4, 24, 49, 50, 81, 84, 120, 184, 3809, 3810, ALL.len() - 1] {
        cases.push(ALL[..n].to_vec());
    }
    for value in [0, b'/', b':', b'\\'] {
        let mut bytes = ALL.to_vec();
        bytes[164] = value;
        cases.push(bytes);
    }
    let mut duplicate = ALL.to_vec();
    // Use the existing second name and its length in both 32-byte slots.
    duplicate[130..152].copy_from_slice(&ALL[162..184]);
    cases.push(duplicate);
    let mut trailing = ALL.to_vec();
    trailing.push(1);
    cases.push(trailing);
    for (i, input) in cases.iter().enumerate() {
        let (inner, owner, side) = pair(input).await?;
        let fs = enabled(&inner);
        let root = fs.root_id();
        assert!(fs.listxattr(owner).await.is_err(), "malformed case {i}");
        assert!(fs.import_appledouble(root, DOC).await.is_err());
        assert!(fs.rename(root, DOC, root, "renamed").await.is_err());
        assert!(fs.remove(root, DOC).await.is_err());
        assert!(fs.remove(root, SIDE).await.is_err());
        assert_eq!(fs.read(owner, 0, 100).await?.0, b"document");
        assert_eq!(inner.read(side, 0, 10000).await?.0, *input);
        assert!(inner.listxattr(owner).await?.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn sparse_over_limit_fork_and_unrepresentable_exports_preserve_source() -> VfsResult<()> {
    let (inner, owner, side) = pair(ALL).await?;
    let root = inner.root_id();
    inner
        .setattr(side, resize(3810 + MAX_XATTR_SIZE + 1))
        .await?;
    inner
        .write(side, 46, &((MAX_XATTR_SIZE + 1) as u32).to_be_bytes())
        .await?;
    let fs = enabled(&inner);
    assert_eq!(
        fs.import_appledouble(root, DOC).await,
        Err(VfsError::FileTooBig)
    );
    assert_eq!(fs.listxattr(owner).await, Err(VfsError::FileTooBig));
    assert_eq!(inner.getattr(side).await?.size, 3810 + MAX_XATTR_SIZE + 1);

    for (key, value) in [
        (FINDER, vec![1; 31]),
        (FINDER, vec![0; 32]),
        (FORK, vec![]),
        (FORK, CUSTOM[3810..].to_vec()),
        (EXTRA, vec![2; 65536]),
        ("name:bad", vec![3]),
    ] {
        let inner = Arc::new(MemFs::new());
        let root = inner.root_id();
        let id = inner.create_file(root, DOC, 0o600).await?;
        inner.setxattr(id, key, &value).await?;
        let fs = enabled(&inner);
        assert!(fs.export_appledouble(root, DOC).await.is_err());
        assert_eq!(inner.lookup(root, SIDE).await, Err(VfsError::NotFound));
        assert_eq!(inner.getxattr(id, key).await?, value);
        assert_eq!(inner.readdir(root, 0, 20).await?.0.len(), 2);
    }
    Ok(())
}

#[tokio::test]
async fn large_fork_crosses_io_boundaries_and_arbitrary_values_survive() -> VfsResult<()> {
    let inner = Arc::new(MemFs::new());
    let root = inner.root_id();
    let owner = inner.create_file(root, DOC, 0o600).await?;
    let data: Vec<_> = (0u8..=255).cycle().take(2 * MAX_IO + 13).collect();
    inner.setxattr(owner, FORK, &data).await?;
    inner.setxattr(owner, "empty", b"").await?;
    inner.setxattr(owner, "应用.属性", &vec![3; 5000]).await?;
    let fs = enabled(&inner);
    assert_eq!(fs.export_appledouble(root, DOC).await?, 3);
    let dir = fs.openattr(owner, false).await?;
    let fork = fs.lookup(dir, FORK).await?;
    assert_eq!(fs.read(fork, 0, u32::MAX).await?.0.len(), MAX_IO);
    assert_eq!(
        fs.read(fork, (MAX_IO - 2) as u64, 4).await?.0,
        [254, 255, 0, 1]
    );
    assert_eq!(fs.getxattr(owner, "empty").await?, b"");
    assert_eq!(fs.getxattr(owner, "应用.属性").await?, vec![3; 5000]);
    assert_eq!(fs.import_appledouble(root, DOC).await?, 3);
    assert_eq!(inner.getxattr(owner, FORK).await?, data);
    Ok(())
}

#[tokio::test]
async fn directory_owner_and_plain_finder_only_format() -> VfsResult<()> {
    let mut bytes = ALL[..82].to_vec();
    bytes[34..38].copy_from_slice(&32u32.to_be_bytes());
    bytes[42..46].copy_from_slice(&82u32.to_be_bytes());
    bytes[46..50].fill(0);
    let inner = Arc::new(MemFs::new());
    let root = inner.root_id();
    let dir = inner.create_dir(root, DOC, 0o755).await?;
    let side = inner.create_file(root, SIDE, 0o600).await?;
    inner.write(side, 0, &bytes).await?;
    let fs = enabled(&inner);
    assert_eq!(fs.listxattr(dir).await?, [FINDER]);
    fs.rename(root, DOC, root, "folder").await?;
    assert_eq!(fs.getxattr(dir, FINDER).await?, &ALL[50..82]);
    assert_eq!(fs.import_appledouble(root, "folder").await?, 1);
    assert_eq!(fs.export_appledouble(root, "folder").await?, 1);
    assert_eq!(fs.getxattr(dir, FINDER).await?, &ALL[50..82]);
    Ok(())
}

#[tokio::test]
async fn invalid_and_noop_attribute_requests_do_not_retire_the_companion() -> VfsResult<()> {
    let (inner, owner, side) = pair(ALL).await?;
    let fs = enabled(&inner);
    let dir = fs.openattr(owner, true).await?;
    let attr = fs.lookup(dir, EXTRA).await?;
    assert_eq!(fs.write(attr, 0, b"").await?, 0);
    assert_eq!(
        fs.write(attr, MAX_XATTR_SIZE, b"bad").await,
        Err(VfsError::FileTooBig)
    );
    assert!(fs.setattr(attr, resize(MAX_XATTR_SIZE + 1)).await.is_err());
    assert!(fs
        .setattr(
            attr,
            SetAttr {
                mode: Some(0o777),
                ..resize(0)
            }
        )
        .await
        .is_err());
    fs.setattr(attr, resize(VALUE.len() as u64)).await?;
    assert_eq!(fs.remove(dir, "missing").await, Err(VfsError::NotFound));
    assert_eq!(
        fs.removexattr(owner, "missing").await,
        Err(VfsError::NotFound)
    );
    assert_eq!(
        fs.create_file(dir, EXTRA, 0o600).await,
        Err(VfsError::AlreadyExists)
    );
    assert_eq!(
        fs.rename(dir, "missing", dir, EXTRA).await,
        Err(VfsError::NotFound)
    );
    fs.rename(dir, EXTRA, dir, EXTRA).await?;
    assert_eq!(inner.lookup(fs.root_id(), SIDE).await?, side);
    assert!(inner.listxattr(owner).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn raw_filter_does_not_change_automatic_conversion_or_ordinary_user_policy() -> VfsResult<()>
{
    let (inner, owner, _) = pair(ALL).await?;
    let root = inner.root_id();
    let disabled = ExportFs::new(inner.clone(), true, false, Duration::ZERO);
    assert!(!disabled.has_xattrs(owner).await?);
    assert_eq!(
        disabled.import_appledouble(root, DOC).await,
        Err(VfsError::Unsupported)
    );
    let fs = disabled.with_legacy_appledouble(true);
    assert_eq!(fs.lookup(root, SIDE).await, Err(VfsError::NotFound));
    assert_eq!(
        fs.create_file(root, "._new", 0o600).await,
        Err(VfsError::PermissionDenied)
    );
    assert_eq!(fs.remove(root, SIDE).await, Err(VfsError::PermissionDenied));
    let dir = fs.openattr(owner, true).await?;
    let attr = fs.lookup(dir, FORK).await?;
    fs.write(attr, 0, b"new").await?;
    assert_eq!(inner.lookup(root, SIDE).await, Err(VfsError::NotFound));
    assert_eq!(fs.xattr_size(owner, FORK).await?, 3072);
    assert_eq!(
        fs.readxattr(owner, FORK, 0, 3).await?,
        (b"new".to_vec(), false)
    );
    assert_eq!(fs.export_appledouble(root, DOC).await?, 4);
    assert_eq!(fs.lookup(root, SIDE).await, Err(VfsError::NotFound));
    assert_eq!(
        fs.readxattr(owner, FORK, 0, 4).await?,
        (b"new\x03".to_vec(), false)
    );
    assert_eq!(fs.read(attr, 0, 4).await?.0, b"new\x03");
    Ok(())
}

#[tokio::test]
async fn alias_exceeding_companion_name_limit_cannot_bypass_pairing() -> VfsResult<()> {
    let inner = Arc::new(MemFs::new());
    let root = inner.root_id();
    let name = "é".repeat(127);
    let alias = "e\u{301}".repeat(127);
    let owner = inner.create_file(root, &name, 0o600).await?;
    let side = inner.create_file(root, &format!("._{name}"), 0o600).await?;
    inner.write(side, 0, ALL).await?;
    let fs = enabled(&inner);
    assert_eq!(fs.lookup(root, &alias).await?, owner);
    assert_eq!(fs.getxattr(owner, EXTRA).await?, VALUE);
    fs.rename(root, &alias, root, "renamed").await?;
    assert_eq!(fs.lookup(root, "._renamed").await?, side);
    assert_eq!(fs.getxattr(owner, EXTRA).await?, VALUE);
    Ok(())
}

#[tokio::test]
async fn negative_directory_hints_are_invalidated_before_new_companions() -> VfsResult<()> {
    let inner = Arc::new(MemFs::new());
    let root = inner.root_id();
    let fs = enabled(&inner);
    let id = fs.create_file(root, DOC, 0o600).await?;
    assert!(!fs.has_xattrs(id).await?);
    fs.setxattr(id, EXTRA, VALUE).await?;
    fs.export_appledouble(root, DOC).await?;
    assert!(fs.has_xattrs(id).await?);
    assert_eq!(fs.getxattr(id, EXTRA).await?, VALUE);
    let dir = fs.create_dir(root, "new", 0o755).await?;
    fs.create_file(dir, "ordinary", 0o644).await?;
    fs.rename(root, DOC, dir, DOC).await?;
    assert_eq!(fs.getxattr(id, EXTRA).await?, VALUE);
    assert!(fs.lookup(dir, SIDE).await.is_ok());
    Ok(())
}

#[tokio::test]
async fn nonempty_directory_removal_preserves_original_companion() -> VfsResult<()> {
    let inner = Arc::new(MemFs::new());
    let root = inner.root_id();
    let dir = inner.create_dir(root, DOC, 0o755).await?;
    inner.create_file(dir, "child", 0o600).await?;
    let side = inner.create_file(root, SIDE, 0o600).await?;
    inner.write(side, 0, ALL).await?;
    let fs = enabled(&inner);
    assert_eq!(fs.remove(root, DOC).await, Err(VfsError::NotEmpty));
    assert_eq!(inner.lookup(root, SIDE).await?, side);
    assert_eq!(inner.read(side, 0, 10000).await?.0, ALL);
    assert!(inner.listxattr(dir).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn hardlink_alias_cannot_redirect_an_inode_wide_attribute_mutation() -> VfsResult<()> {
    let (inner, owner, side) = pair(ALL).await?;
    let root = inner.root_id();
    inner.link(owner, root, "alias").await?;
    let fs = enabled(&inner);
    assert_eq!(fs.lookup(root, "alias").await?, owner);
    assert!(fs.setxattr(owner, EXTRA, b"wrong").await.is_err());
    assert!(inner.listxattr(owner).await?.is_empty());
    assert_eq!(inner.read(side, 0, 10000).await?.0, ALL);
    let ordinary = fs.create_file(root, "ordinary", 0o600).await?;
    fs.link(ordinary, root, "same-dir").await?;
    fs.setxattr(ordinary, EXTRA, VALUE).await?;
    assert_eq!(fs.getxattr(ordinary, EXTRA).await?, VALUE);
    let other = fs.create_dir(root, "other", 0o755).await?;
    fs.link(ordinary, other, "external").await?;
    assert_eq!(
        fs.setxattr(ordinary, EXTRA, b"bad").await,
        Err(VfsError::Unsupported)
    );
    assert_eq!(inner.getxattr(ordinary, EXTRA).await?, VALUE);
    Ok(())
}

#[tokio::test]
async fn direct_range_mutations_share_named_handles_and_convert_only_for_a_change() -> VfsResult<()>
{
    let (inner, id, side) = pair(ALL).await?;
    let fs = enabled(&inner);
    let attr = fs.lookup(fs.openattr(id, false).await?, EXTRA).await?;
    fs.writexattr(id, EXTRA, 0, b"").await?;
    fs.truncatexattr(id, EXTRA, 7).await?;
    assert_eq!(
        fs.writexattr(id, EXTRA, u64::MAX, b"x").await,
        Err(VfsError::FileTooBig)
    );
    assert_eq!(
        fs.truncatexattr(id, "missing", 1).await,
        Err(VfsError::NotFound)
    );
    assert_eq!(inner.lookup(fs.root_id(), SIDE).await?, side);
    fs.writexattr(id, EXTRA, 1, b"Z").await?;
    assert_eq!(fs.read(attr, 0, 10).await?.0, b"aZc\0xyz");
    assert_eq!(
        inner.lookup(fs.root_id(), SIDE).await,
        Err(VfsError::NotFound)
    );
    fs.export_appledouble(fs.root_id(), DOC).await?;
    fs.truncatexattr(id, EXTRA, 3).await?;
    assert_eq!(fs.read(attr, 0, 10).await?.0, b"aZc");
    assert_eq!(inner.getxattr(id, EXTRA).await?, b"aZc");
    Ok(())
}

#[tokio::test]
async fn filtered_ditto_stage_only_allows_readback_and_cleanup() -> VfsResult<()> {
    let inner = Arc::new(MemFs::new());
    let fs = ExportFs::new(inner.clone(), true, false, Duration::from_secs(1))
        .with_legacy_appledouble(true);
    let root = fs.root_id();
    let staging = fs.create_dir(root, "__MACOSX", 0o700).await?;
    let dir = fs.create_dir(staging, "子目录", 0o700).await?;
    let name = "._Résumé.txt__";
    let temp = ".BC.T_abc123";
    let id = fs.create_file(dir, temp, 0o600).await?;
    fs.write(id, 0, ALL).await?;
    assert!(fs.rename(dir, temp, dir, SIDE).await.is_err());
    assert!(fs.rename(dir, temp, staging, name).await.is_err());
    fs.rename(dir, temp, dir, name).await?;
    assert_eq!(fs.lookup(dir, name).await?, id);
    assert_eq!(fs.read(id, 0, 16384).await?.0, ALL);
    assert!(fs.readdir(dir, 0, 8).await?.0.is_empty());
    assert!(fs.create_file(dir, name, 0o600).await.is_err());
    assert!(fs.create_file(dir, "Résumé.txt__", 0o600).await.is_err());
    assert!(fs.write(id, 0, b"new").await.is_err());
    assert!(fs.setattr(id, resize(0)).await.is_err());
    assert!(fs.link(id, dir, "alias").await.is_err());
    assert!(fs.rename(dir, name, root, "alias").await.is_err());
    fs.remove(dir, name).await?;
    assert_eq!(inner.lookup(dir, name).await, Err(VfsError::NotFound));
    assert_eq!(fs.lookup(dir, name).await, Err(VfsError::NotFound));
    fs.remove(staging, "子目录").await?;
    fs.remove(root, "__MACOSX").await
}

#[tokio::test]
async fn archive_filter_preserves_existing_files_and_rejects_impostors() -> VfsResult<()> {
    let inner = Arc::new(MemFs::new());
    let root = inner.root_id();
    let dir = inner.create_dir(root, "__MACOSX", 0o700).await?;
    let old = inner.create_file(dir, "._old__", 0o600).await?;
    inner.write(old, 0, CUSTOM).await?;
    let fs =
        ExportFs::new(inner.clone(), true, false, Duration::ZERO).with_legacy_appledouble(true);
    for (parent, source, target, data) in [
        (root, ".BC.T_root", "._outside__", ALL),
        (dir, ".BC.T_bad", "._broken__", &ALL[..100]),
        (dir, ".BC.T_text", "._text__", b"ordinary file"),
        (dir, "notes", "._notes__", ALL),
        (dir, ".BC.T_old", "._old__", ALL),
    ] {
        let id = fs.create_file(parent, source, 0o600).await?;
        fs.write(id, 0, data).await?;
        assert!(fs.rename(parent, source, parent, target).await.is_err());
        assert_eq!(fs.lookup(parent, source).await?, id);
        assert_eq!(fs.lookup(parent, target).await, Err(VfsError::NotFound));
        assert!(fs.remove(parent, target).await.is_err());
    }
    assert_eq!(inner.read(old, 0, 16384).await?.0, CUSTOM);
    fs.rename(dir, ".BC.T_old", dir, "._fresh__").await?;
    drop(fs);
    let remount =
        ExportFs::new(inner.clone(), true, false, Duration::ZERO).with_legacy_appledouble(true);
    assert_eq!(
        remount.lookup(dir, "._fresh__").await,
        Err(VfsError::NotFound)
    );
    assert!(remount.remove(dir, "._fresh__").await.is_err());
    let saved = inner.lookup(dir, "._fresh__").await?;
    assert_eq!(inner.read(saved, 0, 16384).await?.0, ALL);
    Ok(())
}
