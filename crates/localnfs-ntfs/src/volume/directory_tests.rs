//! Tests in this module can read worker-local counters without exposing a
//! diagnostic interface in release builds. No kernel mount is involved.
use crate::{
    crash::common::{run, tool, Image},
    NtfsVfs,
};
use localnfs_vfs::{Vfs, VfsError};
use std::{cell::Cell, fs::File, time::Instant};

thread_local! {
    pub(super) static SCANS: Cell<usize> = const { Cell::new(0) };
}

async fn scans(fs: &NtfsVfs) -> usize {
    fs.call(|_| Ok(SCANS.get())).await.unwrap()
}

fn spelling(n: usize) -> String {
    format!("Cafe\u{301}-{n:07}.dat")
}

fn alias(n: usize) -> String {
    format!("CAFÉ-{n:07}.DAT")
}

async fn sample(fs: &NtfsVfs, dir: u64, count: usize) {
    for n in [1, count / 2, count] {
        let expected = fs.lookup(dir, &spelling(n)).await.unwrap();
        assert_eq!(fs.lookup(dir, &alias(n)).await, Ok(expected));
    }
    assert_eq!(
        fs.lookup(dir, &alias(count + 1)).await,
        Err(VfsError::NotFound)
    );
}

// cargo test --locked --release -p localnfs-ntfs --lib large_directory_scan_rate -- --ignored --nocapture
// Set LOCALNFS_DIRECTORY_COUNT=1000000 for a 1M-name run (~2 GiB sparse image).
#[tokio::test]
#[ignore = "200k to 1M names on a new temporary regular NTFS image"]
async fn large_directory_scan_rate() {
    let count =
        std::env::var("LOCALNFS_DIRECTORY_COUNT").map_or(200_000, |s| s.parse::<usize>().unwrap());
    assert!((200_000..=1_000_000).contains(&count));
    let image = Image::new();
    let file = File::options().write(true).open(&image.path).unwrap();
    file.set_len((count as u64 * 2048 + (64 << 20)).next_multiple_of(1 << 20))
        .unwrap();
    drop(file);
    run(tool("mkntfs").args(["-F", "-Q", "-q"]).arg(&image.path));

    let fs = image.mount();
    let dir = fs.create_dir(fs.root_id(), "目录", 0o755).await.unwrap();
    let baseline = scans(&fs).await;
    let start = Instant::now();
    for n in 1..=count {
        fs.create_file(dir, &spelling(n), 0o644).await.unwrap();
        if matches!(n, 131_071..=131_073) || n % 100_000 == 0 || n == count {
            sample(&fs, dir, n).await;
            let full_scans = scans(&fs).await - baseline;
            eprintln!(
                "names={n} elapsed={:.3?} full_scans={full_scans}",
                start.elapsed()
            );
            assert_eq!(full_scans, 1, "unexpected rescan at {n}");
        }
    }
    let churn = Instant::now();
    for n in 1..=256 {
        fs.remove(dir, &alias(n)).await.unwrap();
        assert_eq!(fs.lookup(dir, &spelling(n)).await, Err(VfsError::NotFound));
        let id = fs.create_file(dir, &spelling(n), 0o644).await.unwrap();
        assert_eq!(fs.lookup(dir, &alias(n)).await, Ok(id));
    }
    assert_eq!(scans(&fs).await - baseline, 1);
    eprintln!("churn=256 elapsed={:.3?} extra_scans=0", churn.elapsed());
    fs.sync_volume().await.unwrap();
    fs.unmount().await.unwrap();
    drop(fs);

    let ro = image.ro();
    let cold = Instant::now();
    sample(&ro, dir, count).await;
    let elapsed = cold.elapsed();
    for n in (1..=count).step_by(997) {
        let exact = ro.lookup(dir, &spelling(n)).await.unwrap();
        assert_eq!(ro.lookup(dir, &alias(n)).await, Ok(exact));
    }
    assert_eq!(scans(&ro).await, 1);
    eprintln!("reopen_names={count} cold_sample={elapsed:.3?} full_scans=1");
    ro.unmount().await.unwrap();
    run(tool("ntfsfix").arg("--no-action").arg(&image.path));
}

#[tokio::test]
async fn interleaved_directories_and_unicode_churn() {
    let image = Image::new();
    let fs = image.mount();
    let mut dirs = Vec::new();
    for n in 0..12 {
        dirs.push(
            fs.create_dir(fs.root_id(), &format!("dir{n}"), 0o755)
                .await
                .unwrap(),
        );
    }
    let baseline = scans(&fs).await;
    for n in 1..=24 {
        for &dir in &dirs {
            let id = fs.create_file(dir, &spelling(n), 0o644).await.unwrap();
            assert_eq!(fs.lookup(dir, &alias(n)).await, Ok(id));
            fs.link(id, dir, "Re\u{301}utiliser").await.unwrap();
            assert_eq!(fs.lookup(dir, "RÉUTILISER").await, Ok(id));
            fs.remove(dir, "RÉUTILISER").await.unwrap();
            assert_eq!(fs.lookup(dir, "réutiliser").await, Err(VfsError::NotFound));
        }
    }
    assert_eq!(scans(&fs).await - baseline, dirs.len());
    fs.unmount().await.unwrap();
}

#[tokio::test]
async fn case_changes_collisions_and_retained_aliases() {
    let image = Image::new();
    let fs = image.mount();
    let root = fs.root_id();
    let original = fs.create_file(root, &spelling(1), 0o644).await.unwrap();
    let other = fs.create_file(root, "other", 0o644).await.unwrap();
    let baseline = scans(&fs).await;
    for _ in 0..3 {
        fs.rename(root, &spelling(1), root, &alias(1))
            .await
            .unwrap();
        assert_eq!(fs.lookup(root, &spelling(1)).await, Ok(original));
        fs.rename(root, &alias(1), root, &spelling(1))
            .await
            .unwrap();
        assert_eq!(fs.lookup(root, &alias(1)).await, Ok(original));
    }
    assert_eq!(scans(&fs).await, baseline);

    // Construct a POSIX directory that contains two NFC-equivalent spellings
    // through the native link operation, bypassing the normal vacancy check.
    fs.call(move |v| v.add_link(other, root, &alias(1)))
        .await
        .unwrap();
    let third = alias(1).to_lowercase();
    assert_eq!(fs.lookup(root, &third).await, Err(VfsError::AlreadyExists));
    assert_eq!(fs.lookup(root, &spelling(1)).await, Ok(original));
    assert_eq!(fs.lookup(root, &alias(1)).await, Ok(other));
    fs.call(move |v| {
        v.names.borrow_mut().forget(root);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(fs.remove(root, &third).await, Err(VfsError::AlreadyExists));
    // The aborted scan must not publish a partial directory.
    fs.call(move |v| {
        assert_eq!(v.names.borrow_mut().token(root), None);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(fs.lookup(root, "absent").await, Err(VfsError::NotFound));
    fs.remove(root, &alias(1)).await.unwrap();
    assert_eq!(fs.lookup(root, &alias(1)).await, Ok(original));

    fs.open(original, false).await.unwrap();
    fs.remove(root, &alias(1)).await.unwrap();
    let hidden = fs
        .call(move |v| Ok(v.retained(original).unwrap().to_owned()))
        .await
        .unwrap();
    let upper = hidden.to_ascii_uppercase();
    for name in [&hidden, &upper] {
        assert_eq!(fs.lookup(root, name).await, Err(VfsError::PermissionDenied));
        assert_eq!(
            fs.create_file(root, name, 0o644).await,
            Err(VfsError::PermissionDenied)
        );
    }
    fs.close(original).await.unwrap();
    assert_eq!(fs.lookup(root, &upper).await, Err(VfsError::NotFound));
    fs.unmount().await.unwrap();
}

#[tokio::test]
async fn uncertain_insertion_rechecks_and_repairs_only_its_bucket() {
    let image = Image::new();
    let fs = image.mount();
    let root = fs.root_id();
    let id = fs.create_file(root, &spelling(1), 0o644).await.unwrap();
    let baseline = scans(&fs).await;
    // A native failure can arrive either before or after the entry appeared.
    for n in 1..=2 {
        assert_eq!(
            fs.call(move |v| v.inserted(root, &spelling(n), Err(VfsError::NoSpace)))
                .await,
            Err(VfsError::NoSpace)
        );
    }
    for _ in 0..4 {
        assert_eq!(fs.lookup(root, &alias(1)).await, Ok(id));
        assert_eq!(fs.lookup(root, &alias(2)).await, Err(VfsError::NotFound));
        assert_eq!(fs.lookup(root, &alias(3)).await, Err(VfsError::NotFound));
    }
    assert_eq!(scans(&fs).await - baseline, 2);
    fs.unmount().await.unwrap();
}

#[tokio::test]
async fn dos_alias_blocks_creation_until_its_long_name_is_removed() {
    use std::os::unix::fs::FileExt;
    const LONG: &str = "LongNameHere.txt";
    const SHORT: &str = "LONGNA~1.TXT";
    let image = Image::new();
    let fs = image.mount();
    let parent = fs.create_dir(fs.root_id(), "dos", 0o755).await.unwrap();
    let id = fs.create_file(parent, LONG, 0o644).await.unwrap();
    fs.link(id, parent, SHORT).await.unwrap();
    fs.unmount().await.unwrap();

    // The writer creates only POSIX names. In these two freshly generated,
    // resident records, mark the same pair WIN32/DOS in both FILE_NAME and
    // the parent index. Only touch the verified type byte in a closed image.
    let file = File::options()
        .read(true)
        .write(true)
        .open(&image.path)
        .unwrap();
    let mut boot = [0; 512];
    file.read_exact_at(&mut boot, 0).unwrap();
    let cluster = u16::from_le_bytes(boot[11..13].try_into().unwrap()) as u64 * boot[13] as u64;
    let mft = u64::from_le_bytes(boot[48..56].try_into().unwrap()) * cluster;
    let record_size = 1usize << -(boot[64] as i8);
    for entry in [parent, id] {
        let offset = mft + (entry & 0xffff_ffff_ffff) * record_size as u64;
        let mut record = vec![0; record_size];
        file.read_exact_at(&mut record, offset).unwrap();
        assert_eq!(&record[..4], b"FILE");
        for (name, kind) in [(LONG, 1), (SHORT, 2)] {
            let bytes: Vec<_> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let at = record
                .windows(bytes.len())
                .position(|w| w == bytes)
                .unwrap();
            assert_eq!(&record[at - 66..at - 58], &parent.to_le_bytes());
            assert_eq!(&record[at - 2..at], &[name.len() as u8, 0]);
            file.write_all_at(&[kind], offset + at as u64 - 1).unwrap();
        }
    }
    drop(file);

    let fs = image.mount();
    assert_eq!(fs.lookup(parent, "other").await, Err(VfsError::NotFound));
    let entries = fs.readdir(parent, 0, 10).await.unwrap().0;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, LONG);
    let lower = SHORT.to_ascii_lowercase();
    // Even an ordinary deletion now reserves a recovery link in the root.
    // Warm that independent directory before counting DOS alias rescans.
    assert_eq!(
        fs.lookup(fs.root_id(), "other").await,
        Err(VfsError::NotFound)
    );
    let baseline = scans(&fs).await;
    assert_eq!(fs.lookup(parent, SHORT).await, Ok(id));
    assert_eq!(
        fs.create_file(parent, &lower, 0o644).await,
        Err(VfsError::AlreadyExists)
    );
    assert_eq!(fs.remove(parent, SHORT).await, Err(VfsError::Unsupported));
    fs.remove(parent, &LONG.to_lowercase()).await.unwrap();
    assert_eq!(scans(&fs).await, baseline);
    assert_eq!(fs.lookup(parent, &lower).await, Err(VfsError::NotFound));
    let replacement = fs.create_file(parent, &lower, 0o644).await.unwrap();
    assert_ne!(replacement, id);
    assert_eq!(fs.lookup(parent, SHORT).await, Ok(replacement));
    assert_eq!(scans(&fs).await, baseline + 1);
    fs.unmount().await.unwrap();
}

/// A failed removal must not publish its read window. After a successful
/// removal both the postcondition and a new lookup must see the new index.
#[tokio::test]
async fn unlink_window_is_private_and_each_direct_delete_is_ordered() {
    for sector in [512, 4096] {
        let image = Image::with_sector(sector);
        let fs = image
            .mount()
            .with_metadata_cache(std::time::Duration::from_millis(25));
        let root = fs.root_id();
        let dir = fs.create_dir(root, "keep", 0o755).await.unwrap();
        let guard = fs.create_file(dir, "guard", 0o600).await.unwrap();
        fs.write(guard, 0, b"unchanged").await.unwrap();
        fs.call(move |v| {
            assert_eq!(v.remove(root, "keep"), Err(VfsError::NotEmpty));
            assert_eq!(v.remove(dir, "missing"), Err(VfsError::NotFound));
            for _ in 0..2 {
                let start = v.stats().read_bytes;
                v.stat(dir)?;
                assert!(v.stats().read_bytes > start);
            }
            Ok(())
        })
        .await
        .unwrap();
        for i in 0..48 {
            fs.create_file(dir, &spelling(i), 0o600).await.unwrap();
        }
        for i in 0..48 {
            let id = fs.lookup(dir, &spelling(i)).await.unwrap();
            fs.call(move |v| {
                let start = v.stats();
                let removed = v.remove(dir, &spelling(i))?;
                let end = v.stats();
                assert_eq!(
                    removed,
                    localnfs_vfs::RemoveScope::Single {
                        id,
                        name: spelling(i)
                    }
                );
                assert!(end.read_bytes > start.read_bytes);
                assert!(end.write_bytes > start.write_bytes);
                assert!(end.barriers > start.barriers);
                assert_eq!(v.exact(dir, &spelling(i)), Err(VfsError::NotFound));
                assert!(v.stats().read_bytes > end.read_bytes);
                Ok(())
            })
            .await
            .unwrap();
            let next = fs.create_file(dir, &spelling(i), 0o600).await.unwrap();
            assert_ne!(id, next);
            fs.remove(dir, &alias(i)).await.unwrap();
        }
        fs.unmount().await.unwrap();
        let ro = image.ro();
        assert_eq!(ro.read(guard, 0, 16).await.unwrap().0, b"unchanged");
        assert_eq!(ro.readdir(dir, 0, 128).await.unwrap().0.len(), 1);
        ro.unmount().await.unwrap();
    }
}

#[tokio::test]
async fn portable_collision_never_overwrites() {
    let img = Image::new();
    let fs = img.mount();
    fs.call(|v| {
        let mut n = crate::ffi::Name::new("LocalNFS.Delete.v23")?;
        let bytes = b"foreign";
        assert_eq!(
            unsafe {
                crate::ffi::rn_create_intent(
                    v.raw,
                    v.root,
                    &mut n,
                    bytes.as_ptr(),
                    bytes.len() as u32,
                )
            },
            0
        );
        Ok(())
    })
    .await
    .unwrap();
    fs.unmount().await.unwrap();
    let before = std::fs::read(&img.path).unwrap();
    let src = File::options()
        .read(true)
        .write(true)
        .open(&img.path)
        .unwrap();
    use std::os::unix::fs::OpenOptionsExt;
    let log = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(img.dir.join("log"))
        .unwrap();
    assert!(NtfsVfs::mount_with_portable_log(src, Default::default(), log).is_err());
    assert!(before == std::fs::read(&img.path).unwrap());
}

#[tokio::test]
async fn copy_stages_are_temporary_and_never_hide_other_files() {
    let img = Image::new();
    let fs = img.mount();
    let root = fs.root_id();
    let name = ".BC.T_aB019x";
    let id = fs.create_file(root, name, 0o600).await.unwrap();
    let user = fs
        .create_file(root, ".BC.T_notes.txt", 0o600)
        .await
        .unwrap();
    assert_eq!(fs.lookup(root, name).await.unwrap(), id);
    let page = fs.readdir(root, 0, 512).await.unwrap().0;
    assert!(page.iter().any(|e| e.id == user));
    assert!(!page.iter().any(|e| e.id == id));
    fs.call(|v| {
        v.copy_stages.front_mut().unwrap().3 -= std::time::Duration::from_secs(1);
        Ok(())
    })
    .await
    .unwrap();
    assert!(fs
        .readdir(root, 0, 512)
        .await
        .unwrap()
        .0
        .iter()
        .any(|e| e.id == id));
    fs.unmount().await.unwrap();
    let fs = img.ro();
    assert!(fs
        .readdir(root, 0, 512)
        .await
        .unwrap()
        .0
        .iter()
        .any(|e| e.id == id));
}
