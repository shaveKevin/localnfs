//! Ordered syncs hand writes to the device without a drive cache flush and
//! leave a marker; a full sync, the background flusher or close clears it.
use crate::{crash::common::Image, Durability, MountOptions, NtfsVfs, FLUSH_INTERVAL};
use localnfs_vfs::Vfs;

async fn write_and_commit(fs: &NtfsVfs, name: &str) -> (bool, u64) {
    let file = fs.create_file(fs.root_id(), name, 0o644).await.unwrap();
    fs.write(file, 0, b"payload").await.unwrap();
    // One job: the flusher cannot interleave between the sync and the probe.
    fs.call(move |v| {
        let before = v.stats().barriers;
        v.sync_ordered(Some(file))?;
        Ok((v.has_unflushed(), v.stats().barriers - before))
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn ordered_commit_defers_only_the_cache_flush() {
    let image = Image::new();
    let fs = image.mount();
    let (pending, barriers) = write_and_commit(&fs, "a").await;
    assert!(pending, "ordered sync must record a deferred cache flush");
    assert_eq!(barriers, 1, "ordered sync still issues one device barrier");
    let flushed = fs
        .call(|v| {
            let before = v.stats().barriers;
            v.flush_unflushed()?;
            let after = v.stats().barriers;
            // Nothing left: a second request performs no media operation.
            v.flush_unflushed()?;
            Ok((
                v.has_unflushed(),
                after - before,
                v.stats().barriers - after,
            ))
        })
        .await
        .unwrap();
    assert_eq!(flushed, (false, 1, 0));
    fs.unmount().await.unwrap();
}

#[tokio::test]
async fn background_flusher_completes_the_deferred_flush() {
    let image = Image::new();
    let fs = image.mount();
    assert!(write_and_commit(&fs, "b").await.0);
    let deadline = std::time::Instant::now() + 20 * FLUSH_INTERVAL;
    loop {
        tokio::time::sleep(FLUSH_INTERVAL / 4).await;
        if !fs.call(|v| Ok(v.has_unflushed())).await.unwrap() {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "flusher never ran");
    }
    fs.unmount().await.unwrap();
    let ro = image.ro();
    let file = ro.lookup(ro.root_id(), "b").await.unwrap();
    assert_eq!(ro.read(file, 0, 64).await.unwrap().0, b"payload");
}

#[tokio::test]
async fn full_durability_flushes_every_sync() {
    let image = Image::new();
    let fs = NtfsVfs::mount(
        &image.path,
        MountOptions {
            durability: Durability::Full,
            ..Default::default()
        },
    )
    .unwrap();
    let (pending, barriers) = write_and_commit(&fs, "c").await;
    assert!(!pending);
    assert_eq!(barriers, 1);
    fs.unmount().await.unwrap();
}

#[test]
fn durability_names_round_trip() {
    for mode in [Durability::Ordered, Durability::Full] {
        assert_eq!(mode.to_string().parse::<Durability>(), Ok(mode));
    }
    assert!("fast".parse::<Durability>().is_err());
    assert_eq!(Durability::default(), Durability::Ordered);
}

// Barriers spent by one remove, and whether it left a recovery record.
async fn remove_cost(fs: &NtfsVfs, parent: u64, name: &'static str) -> (u64, usize) {
    fs.call(move |v| {
        let before = v.stats().barriers;
        v.remove(parent, name)?;
        Ok((v.stats().barriers - before, v.recovery_report()?.len()))
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn ordered_delete_of_a_closed_file_skips_the_recovery_record() {
    let image = Image::new();
    let fs = image.mount();
    let root = fs.root_id();
    let file = fs.create_file(root, "plain", 0o644).await.unwrap();
    fs.write(file, 0, b"gone").await.unwrap();
    let linked = fs.create_file(root, "linked", 0o644).await.unwrap();
    fs.link(linked, root, "alias").await.unwrap();
    let held = fs.create_file(root, "held", 0o644).await.unwrap();
    fs.sync_volume().await.unwrap();

    // One ordered barrier, no intent stream, no backup link.
    assert_eq!(remove_cost(&fs, root, "plain").await, (1, 0));
    assert!(fs.lookup(root, "plain").await.is_err());
    // A second name and an open file keep the full protocol.
    assert!(remove_cost(&fs, root, "alias").await.0 >= 4);
    fs.open(held, false).await.unwrap();
    let (barriers, records) = remove_cost(&fs, root, "held").await;
    assert!(barriers >= 3 && records == 1, "{barriers} {records}");
    fs.close(held).await.unwrap();
    // An empty directory goes directly too. A non-empty one is refused.
    fs.create_dir(root, "dir", 0o755).await.unwrap();
    assert_eq!(remove_cost(&fs, root, "dir").await, (1, 0));
    let full = fs.create_dir(root, "full", 0o755).await.unwrap();
    fs.create_file(full, "child", 0o644).await.unwrap();
    assert!(fs.remove(root, "full").await.is_err());
    fs.unmount().await.unwrap();

    let ro = image.ro();
    for name in ["plain", "alias", "held", "dir"] {
        assert!(ro.lookup(ro.root_id(), name).await.is_err(), "{name}");
    }
    assert!(ro.lookup(ro.root_id(), "linked").await.is_ok());
    assert!(ro.lookup(ro.root_id(), "full").await.is_ok());
    assert!(ro.call(|v| v.recovery_report()).await.unwrap().is_empty());
}

// Barriers spent by one rename, and whether it left a recovery record.
async fn rename_cost(
    fs: &NtfsVfs,
    from: u64,
    old: &'static str,
    to: u64,
    new: &'static str,
) -> (u64, usize) {
    fs.call(move |v| {
        let before = v.stats().barriers;
        v.rename(from, old, to, new)?;
        Ok((v.stats().barriers - before, v.recovery_report()?.len()))
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn ordered_move_of_a_file_to_a_free_name_skips_the_recovery_record() {
    let image = Image::new();
    let fs = image.mount();
    let root = fs.root_id();
    let dir = fs.create_dir(root, "dir", 0o755).await.unwrap();
    let file = fs.create_file(root, "plain", 0o644).await.unwrap();
    fs.write(file, 0, b"moved").await.unwrap();
    let open = fs.create_file(root, "open", 0o644).await.unwrap();
    fs.create_file(root, "victim", 0o644).await.unwrap();
    let linked = fs.create_file(root, "linked", 0o644).await.unwrap();
    fs.link(linked, root, "alias").await.unwrap();
    fs.create_dir(root, "sub", 0o755).await.unwrap();
    fs.sync_volume().await.unwrap();

    // Same directory, another directory, and a case-only change: one
    // ordered barrier each, no intent stream, no backup link.
    assert_eq!(
        rename_cost(&fs, root, "plain", root, "renamed").await,
        (1, 0)
    );
    assert_eq!(
        rename_cost(&fs, root, "renamed", dir, "inside").await,
        (1, 0)
    );
    assert_eq!(rename_cost(&fs, dir, "inside", dir, "INSIDE").await, (1, 0));
    // An open file is moved directly as well: nothing is unlinked for good.
    fs.open(open, false).await.unwrap();
    assert_eq!(rename_cost(&fs, root, "open", dir, "open").await, (1, 0));
    fs.close(open).await.unwrap();
    // A replaced destination, a second name and a directory keep the protocol.
    assert!(rename_cost(&fs, dir, "open", root, "victim").await.0 >= 4);
    assert!(rename_cost(&fs, root, "alias", root, "alias2").await.0 >= 3);
    assert!(rename_cost(&fs, root, "sub", dir, "sub").await.0 >= 3);
    fs.unmount().await.unwrap();

    let ro = image.ro();
    let root = ro.root_id();
    let dir = ro.lookup(root, "dir").await.unwrap();
    let moved = ro.lookup(dir, "INSIDE").await.unwrap();
    assert_eq!(moved, file);
    assert_eq!(ro.read(moved, 0, 64).await.unwrap().0, b"moved");
    let names: Vec<_> = ro.readdir(dir, 0, 16).await.unwrap().0;
    let names: Vec<_> = names.into_iter().map(|e| e.name).collect();
    assert!(names.contains(&"INSIDE".to_owned()) && !names.contains(&"inside".to_owned()));
    assert_eq!(ro.lookup(root, "victim").await.unwrap(), open);
    assert_eq!(ro.lookup(root, "alias2").await.unwrap(), linked);
    assert!(ro.lookup(dir, "sub").await.is_ok());
    for name in ["plain", "renamed", "open", "alias", "sub"] {
        assert!(ro.lookup(root, name).await.is_err(), "{name}");
    }
    assert!(ro.call(|v| v.recovery_report()).await.unwrap().is_empty());
}

#[tokio::test]
async fn full_durability_keeps_the_recovery_protocol_for_every_namespace_change() {
    let image = Image::new();
    let fs = NtfsVfs::mount(
        &image.path,
        MountOptions {
            durability: Durability::Full,
            ..Default::default()
        },
    )
    .unwrap();
    let root = fs.root_id();
    fs.create_file(root, "plain", 0o644).await.unwrap();
    fs.sync_volume().await.unwrap();
    let (barriers, records) = remove_cost(&fs, root, "plain").await;
    assert!(barriers >= 4 && records == 0, "{barriers} {records}");
    fs.create_file(root, "a", 0o644).await.unwrap();
    fs.create_dir(root, "d", 0o755).await.unwrap();
    let (barriers, records) = rename_cost(&fs, root, "a", root, "b").await;
    assert!(barriers >= 3 && records == 0, "{barriers} {records}");
    let (barriers, records) = remove_cost(&fs, root, "d").await;
    assert!(barriers >= 4 && records == 0, "{barriers} {records}");
    fs.unmount().await.unwrap();
}
