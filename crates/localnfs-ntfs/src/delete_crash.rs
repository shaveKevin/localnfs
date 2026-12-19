//! Real worker and NTFS images only. Stop the worker while enqueuing a
//! burst so the scheduler cannot accidentally turn this into serial calls.
use super::*;
use std::os::unix::fs::FileExt;
use std::time::Duration;

fn burst(
    fs: &NtfsVfs,
    dir: FileId,
    names: &[&str],
) -> Vec<oneshot::Receiver<VfsResult<RemoveScope>>> {
    let tx = fs.tx.as_ref().unwrap();
    let (release, proceed) = startup::channel();
    let (armed, admitted) = startup::channel();
    tx.try_send(Job::Run(Box::new(move |_| {
        armed.send(()).unwrap();
        proceed.recv_timeout(Duration::from_secs(15)).unwrap();
    })))
    .unwrap();
    admitted.recv_timeout(Duration::from_secs(15)).unwrap();
    let mut replies = vec![];
    for name in names {
        let (req, reply) = delete_queue::Request::new(dir, name);
        fs.hot.begin();
        tx.try_send(Job::Remove(req)).unwrap();
        replies.push(reply);
    }
    release.send(()).unwrap();
    replies
}

const NAMES: [&str; 8] = ["a", "b", "c", "d", "e", "f", "g", "h"];

async fn seed(fs: &NtfsVfs) -> FileId {
    let root = fs.root_id();
    let guard = fs.create_file(root, "unrelated", 0o600).await.unwrap();
    fs.write(guard, 0, TARGET).await.unwrap();
    let dir = fs.create_dir(root, "batch", 0o700).await.unwrap();
    for name in NAMES.into_iter().chain(["keep"]) {
        let id = fs.create_file(dir, name, 0o600).await.unwrap();
        fs.write(id, 0, SOURCE).await.unwrap();
    }
    fs.call(|v| v.sync(None)).await.unwrap();
    dir
}

#[tokio::test]
async fn one_flush_covers_eight_replies_and_failure_poisons_every_success() {
    for sector in [512, 4096] {
        for fail in [false, true] {
            let img = Image::with_sector(sector);
            let fs = img.mount().with_metadata_cache(Duration::from_millis(20));
            let dir = seed(&fs).await;
            if fail {
                arm(
                    &fs,
                    Fault {
                        fail_sync: "delete_commit",
                        ..Default::default()
                    },
                )
                .await;
            }
            let before = fs.observe(|v| Ok(v.stats().barriers)).await.unwrap();
            let mut replies = burst(&fs, dir, &NAMES);
            drop(replies.remove(2)); // cancelled after admission
            for reply in replies {
                let result = reply.await.unwrap();
                if fail {
                    assert!(matches!(result, Err(VfsError::Io(_))));
                } else {
                    assert!(matches!(result, Ok(RemoveScope::Single { .. })));
                }
            }
            if fail {
                assert!(fs.namespace_revision().is_none());
                assert!(matches!(fs.remove(dir, "keep").await, Err(VfsError::Io(_))));
                assert!(fs.unmount().await.is_err());
                assert_eq!(
                    NtfsVfs::mount(&img.path, MountOptions::default())
                        .unwrap_err()
                        .code(),
                    "DIRTY"
                );
            } else {
                assert!(fs.namespace_revision().is_some());
                assert_eq!(
                    fs.observe(move |v| Ok((v.stats().barriers - before, v.has_unflushed())))
                        .await
                        .unwrap(),
                    (1, false)
                );
                fs.unmount().await.unwrap();
            }
            assert_eq!(native_names(&img, "/batch"), ["keep"]);
            assert_eq!(cat(&img, "/batch/keep"), SOURCE);
            assert_eq!(cat(&img, "/unrelated"), TARGET);
        }
    }
}

#[tokio::test]
async fn boundaries_preserve_alias_errors_retention_and_full_mode() {
    for durability in [Durability::Ordered, Durability::Full] {
        let img = Image::new();
        let fs = NtfsVfs::mount(
            &img.path,
            MountOptions {
                durability,
                ..Default::default()
            },
        )
        .unwrap();
        let dir = seed(&fs).await;
        let held = fs.lookup(dir, "d").await.unwrap();
        fs.open(held, false).await.unwrap();
        let linked = fs.lookup(dir, "g").await.unwrap();
        fs.link(linked, dir, "alias").await.unwrap();
        fs.create_dir(dir, "empty", 0o700).await.unwrap();
        let before = fs.observe(|v| Ok(v.stats().barriers)).await.unwrap();
        let replies = burst(
            &fs,
            dir,
            &["a", "b", "A", "c", "d", "e", "empty", "f", "g", "h"],
        );
        for (i, r) in replies.into_iter().enumerate() {
            let result = r.await.unwrap();
            if i == 2 {
                assert_eq!(result, Err(VfsError::NotFound));
            } else if durability == Durability::Full || [4, 8].contains(&i) {
                assert_eq!(result, Ok(RemoveScope::MayTouchRoot));
            } else {
                result.unwrap();
            }
        }
        assert_eq!(fs.read(held, 0, 10000).await.unwrap().0, SOURCE);
        fs.close(held).await.unwrap();
        assert_eq!(fs.lookup(dir, "alias").await.unwrap(), linked);
        if durability == Durability::Full {
            assert!(
                fs.observe(move |v| Ok(v.stats().barriers - before))
                    .await
                    .unwrap()
                    >= 9 * 4
            );
        }
        fs.unmount().await.unwrap();
        assert_eq!(cat(&img, "/batch/keep"), SOURCE);
        assert_eq!(cat(&img, "/batch/alias"), SOURCE);
        assert_eq!(native_names(&img, "/batch").len(), 2);
    }
}

#[tokio::test]
async fn interrupted_group_and_device_cache_loss() {
    const KEY: &str = "LOCALNFS_TEST_DELETE_POWER";
    if let Ok(case) = std::env::var(KEY) {
        let (sector, point) = case.split_once('.').unwrap();
        let img = Image::with_sector(sector.parse().unwrap());
        let fs = img.mount();
        let dir = seed(&fs).await;
        fs::copy(&img.path, img.dir.join("stable")).unwrap();
        println!("CRASH_IMAGE={}", img.dir.display());
        arm(
            &fs,
            Fault {
                exit_after: point.to_owned(),
                ..Default::default()
            },
        )
        .await;
        for r in burst(&fs, dir, &NAMES) {
            r.await.unwrap().unwrap();
        }
        assert_eq!(point, "ack");
        std::process::exit(73);
    }
    for sector in [512, 4096] {
        for point in [
            "delete_unfenced",
            "delete_before_flush",
            "delete_commit",
            "ack",
        ] {
            eprintln!("{sector} {point}");
            let child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "crash::delete_crash::interrupted_group_and_device_cache_loss",
                    "--nocapture",
                ])
                .env(KEY, format!("{sector}.{point}"))
                .output()
                .unwrap();
            assert_eq!(child.status.code(), Some(73), "{point} {child:?}");
            let img = Image::from_child(&String::from_utf8(child.stdout).unwrap());
            let end = fs::read(&img.path).unwrap();
            assert_eq!(
                native_names(&img, "/batch").len(),
                if point == "delete_unfenced" { 8 } else { 1 }
            );
            assert_eq!(cat(&img, "/batch/keep"), SOURCE);
            assert_eq!(cat(&img, "/unrelated"), TARGET);
            refuse_dirty(&img);
            assert!(end == fs::read(&img.path).unwrap());
            if point != "delete_before_flush" {
                continue;
            }
            // Model loss of all pending blocks, then replay an incomplete
            // subset in reverse order, with and without half-sector tears.
            let stable = fs::read(img.dir.join("stable")).unwrap();
            let changed: Vec<_> = stable
                .chunks_exact(sector)
                .zip(end.chunks_exact(sector))
                .enumerate()
                .filter(|(_, (a, b))| a != b)
                .map(|(i, _)| i * sector)
                .collect();
            assert!(changed.len() >= 3);
            fs::write(&img.path, &stable).unwrap();
            refuse_dirty(&img);
            assert_eq!(native_names(&img, "/batch").len(), 9);
            for name in NAMES {
                assert_eq!(cat(&img, &format!("/batch/{name}")), SOURCE);
            }
            for torn in [false, true] {
                fs::write(&img.path, &stable).unwrap();
                let out = File::options().write(true).open(&img.path).unwrap();
                for &offset in changed.iter().rev().step_by(2) {
                    let len = if torn { sector / 2 } else { sector };
                    out.write_all_at(&end[offset..offset + len], offset as u64)
                        .unwrap();
                }
                drop(out);
                let partial = fs::read(&img.path).unwrap();
                assert!(partial != stable && partial != end);
                // Deliberately corrupt metadata. No automatic repair, no
                // silent writable mount and no false data returned. A torn
                // parent index can prevent path access, even read-only.
                let e = NtfsVfs::mount(&img.path, MountOptions::default()).unwrap_err();
                assert!(matches!(e.code(), "DIRTY" | "IO"));
                for (file, payload) in [("/unrelated", TARGET), ("/batch/keep", SOURCE)] {
                    let r = tool("ntfscat")
                        .arg("-f")
                        .arg(&img.path)
                        .arg(file)
                        .output()
                        .unwrap();
                    eprintln!(
                        "sector={sector} torn={torn} mount={} path={file} readable={}",
                        e.code(),
                        r.status.success()
                    );
                    if r.status.success() {
                        assert_eq!(r.stdout, payload);
                    } else {
                        assert!(r.stdout.is_empty() && !r.stderr.is_empty());
                    }
                }
                // Offline recovery experiment only. Restore the changed sectors
                // from a trusted, test-only before-image into a new file. The
                // production driver has no such undo log and must refuse RW.
                let copy = img.dir.join(format!("undo-{torn}"));
                fs::copy(&img.path, &copy).unwrap();
                let dst = File::options().write(true).open(&copy).unwrap();
                for &offset in &changed {
                    dst.write_all_at(&stable[offset..offset + sector], offset as u64)
                        .unwrap();
                }
                dst.sync_all().unwrap();
                drop(dst);
                assert!(fs::read(&copy).unwrap() == stable);
                for (file, payload) in [("/unrelated", TARGET), ("/batch/keep", SOURCE)] {
                    assert_eq!(run(tool("ntfscat").arg("-f").arg(&copy).arg(file)), payload);
                }
                assert!(partial == fs::read(&img.path).unwrap());
            }
        }
    }
}

fn refuse_dirty(img: &Image) {
    assert_eq!(
        NtfsVfs::mount(&img.path, MountOptions::default())
            .unwrap_err()
            .code(),
        "DIRTY"
    );
    let ro = img.ro();
    drop(ro);
}

fn logged(img: &Image, ro: bool) -> Result<NtfsVfs, MountError> {
    journal_mount(img, ro, false)
}

fn journal_mount(img: &Image, ro: bool, portable: bool) -> Result<NtfsVfs, MountError> {
    use std::os::unix::fs::OpenOptionsExt;
    let log = File::options()
        .read(true)
        .write(!ro)
        .create(!ro)
        .mode(0o600)
        .open(img.dir.join("host.log"))
        .unwrap();
    let src = File::options()
        .read(true)
        .write(!ro)
        .open(&img.path)
        .unwrap();
    let mount = if portable {
        NtfsVfs::mount_with_portable_log
    } else {
        NtfsVfs::mount_with_delete_log
    };
    mount(
        src,
        MountOptions {
            read_only: ro,
            ..Default::default()
        },
        log,
    )
}

async fn recovered(img: &Image) -> Vec<Vec<u8>> {
    let mut results = Vec::new();
    assert_eq!(logged(img, false).unwrap_err().code(), "DIRTY");
    let ro = logged(img, true).unwrap();
    let root = ro.root_id();
    let batch = ro.lookup(root, "batch").await.unwrap();
    for (dir, name, bytes) in [(root, "unrelated", TARGET), (batch, "keep", SOURCE)] {
        let id = ro.lookup(dir, name).await.unwrap();
        let result = ro.read(id, 0, 65536).await.unwrap().0;
        assert_eq!(result, bytes);
        results.push(result.to_vec());
    }
    for name in NAMES {
        assert_eq!(ro.lookup(batch, name).await, Err(VfsError::NotFound));
    }
    assert!(ro.remove(batch, "keep").await.is_err());
    ro.unmount().await.unwrap();
    results
}

#[test]
fn interrupted_recovery_does_not_publish() {
    const KEY: &str = "LOCALNFS_TEST_COPY_POWER";
    if let Ok(sector) = std::env::var(KEY) {
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "crash::delete_crash::logged_power_loss",
                "--nocapture",
            ])
            .env_remove(KEY)
            .env("LOCALNFS_TEST_REDO", format!("{sector}.redo_first_write"))
            .output()
            .unwrap();
        assert_eq!(child.status.code(), Some(73));
        let img = Image::from_child(&String::from_utf8(child.stdout).unwrap());
        let log = img.dir.join("host.log");
        fs::copy(&img.path, img.dir.join("original")).unwrap();
        fs::copy(&log, img.dir.join("original-log")).unwrap();
        println!("CRASH_IMAGE={}", img.dir.display());
        FAULT.with_borrow_mut(|f| f.exit_after = "delete_copy_write".into());
        let _ = NtfsVfs::recover_delete_copy_with_guard(
            &img.path,
            &log,
            &img.dir.join("copy"),
            |_, _| Ok(()),
        );
        panic!("missed interruption");
    }
    for sector in ["512", "4096"] {
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "crash::delete_crash::interrupted_recovery_does_not_publish",
                "--nocapture",
            ])
            .env(KEY, sector)
            .output()
            .unwrap();
        assert_eq!(child.status.code(), Some(73), "{child:?}");
        let img = Image::from_child(&String::from_utf8(child.stdout).unwrap());
        let log = img.dir.join("host.log");
        let copy = img.dir.join("copy");
        assert!(!copy.try_exists().unwrap());
        assert!(fs::read(&img.path).unwrap() == fs::read(img.dir.join("original")).unwrap());
        assert!(fs::read(&log).unwrap() == fs::read(img.dir.join("original-log")).unwrap());
        NtfsVfs::recover_delete_copy_with_guard(&img.path, &log, &copy, |_, _| Ok(())).unwrap();
        assert_eq!(
            run(tool("ntfscat").arg("-f").arg(&copy).arg("/batch/keep")),
            SOURCE
        );
    }
}

#[tokio::test]
async fn logged_power_loss() {
    const KEY: &str = "LOCALNFS_TEST_REDO";
    if let Ok(case) = std::env::var(KEY) {
        let (sector, point) = case.split_once('.').unwrap();
        let img = Image::with_sector(sector.parse().unwrap());
        let portable = point.starts_with("media-");
        let point = point.strip_prefix("media-").unwrap_or(point);
        let fs = journal_mount(&img, false, portable).unwrap();
        let dir = seed(&fs).await;
        fs::copy(&img.path, img.dir.join("stable")).unwrap();
        println!("CRASH_IMAGE={}", img.dir.display());
        if matches!(point, "serial" | "checkpoint" | "timed") {
            let source = img.path.clone();
            let stable = img.dir.join("stable");
            let split = point == "checkpoint";
            let timed = point == "timed";
            // Keep eight distinct ordered commits on the same worker. A
            // periodic flush job must not change the fixture's baseline
            // between requests. Also exercise a real full checkpoint with
            // fault injection restricted to the transaction after it.
            fs.call::<()>(move |v| {
                BASELINE.set(Some((source, stable.clone())));
                let initial = timed.then(|| fs::read(&stable).unwrap());
                for (index, name) in NAMES.iter().enumerate() {
                    if split && index == 4 {
                        v.sync(None)?;
                    }
                    if timed && index == 4 {
                        std::thread::sleep(Duration::from_millis(650));
                    }
                    v.remove(dir, name)?;
                }
                if let Some(before) = initial {
                    assert!(
                        fs::read(stable).unwrap() != before,
                        "missing timed checkpoint"
                    );
                }
                if portable {
                    FAULT.with_borrow_mut(|f| f.exit_after = "redo_applied".into());
                    v.sync(None)?;
                    panic!("missed portable checkpoint");
                }
                std::process::exit(73)
            })
            .await
            .unwrap();
            unreachable!();
        }
        arm(
            &fs,
            Fault {
                exit_after: point.to_owned(),
                ..Default::default()
            },
        )
        .await;
        for r in burst(&fs, dir, &NAMES) {
            r.await.unwrap().unwrap();
        }
        panic!("missed fault");
    }
    for sector in [512, 4096] {
        for point in [
            "redo_durable",
            "redo_first_write",
            "redo_applied",
            "serial",
            "checkpoint",
        ] {
            eprintln!("{sector} {point}");
            let child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "crash::delete_crash::logged_power_loss",
                    "--nocapture",
                ])
                .env(KEY, format!("{sector}.{point}"))
                .output()
                .unwrap();
            assert_eq!(child.status.code(), Some(73), "{point} {child:?}");
            let img = Image::from_child(&String::from_utf8(child.stdout).unwrap());
            let log = img.dir.join("host.log");
            let pair = fs::read(&log).unwrap();
            assert!(!pair.is_empty());
            let end = fs::read(&img.path).unwrap();
            recovered(&img).await;
            assert!(fs::read(&img.path).unwrap() == end);
            if point == "redo_first_write" {
                continue;
            }
            let stable = fs::read(img.dir.join("stable")).unwrap();
            if point == "redo_durable" {
                assert!(stable == end);
                continue;
            }
            let changed: Vec<_> = stable
                .chunks_exact(sector)
                .zip(end.chunks_exact(sector))
                .enumerate()
                .filter(|(_, (a, b))| a != b)
                .map(|(i, _)| i * sector)
                .collect();
            assert!(changed.len() >= 3);
            let inject = |indices: &[usize], width: usize| {
                let f = File::options().write(true).open(&img.path).unwrap();
                for &i in &changed {
                    f.write_all_at(&stable[i..i + sector], i as u64).unwrap();
                }
                for &i in indices {
                    f.write_all_at(&end[i..i + width], i as u64).unwrap();
                }
            };
            for torn in [false, true] {
                inject(
                    &changed.iter().rev().step_by(2).copied().collect::<Vec<_>>(),
                    if torn { sector / 2 } else { sector },
                );
                let partial = fs::read(&img.path).unwrap();
                assert!(partial != stable && partial != end);
                let actual = recovered(&img).await;
                assert_eq!(recovered(&img).await, actual);
                assert!(partial == fs::read(&img.path).unwrap() && fs::read(&log).unwrap() == pair);
                let copy = img.dir.join(format!("recovered-{torn}"));
                NtfsVfs::recover_delete_copy_with_guard(&img.path, &log, &copy, |_, _| Ok(()))
                    .unwrap();
                assert!(fs::read(&copy).unwrap() == end);
                for (file, payload) in [("/unrelated", TARGET), ("/batch/keep", SOURCE)] {
                    assert_eq!(run(tool("ntfscat").arg("-f").arg(&copy).arg(file)), payload);
                }
                assert!(NtfsVfs::recover_delete_copy_with_guard(
                    &img.path,
                    &log,
                    &copy,
                    |_, _| Ok(())
                )
                .is_err());
                assert!(fs::read(&img.path).unwrap() == partial && fs::read(&log).unwrap() == pair);
                if point == "redo_applied" {
                    for ((file, payload), observed) in
                        [("/unrelated", TARGET), ("/batch/keep", SOURCE)]
                            .into_iter()
                            .zip(actual)
                    {
                        let r = tool("ntfscat")
                            .arg("-f")
                            .arg(&img.path)
                            .arg(file)
                            .output()
                            .unwrap();
                        eprintln!(
                            "raw sector={sector} torn={torn} path={file} readable={}",
                            r.status.success() && r.stdout == payload
                        );
                        if r.status.success() {
                            assert_eq!(r.stdout, payload);
                        }
                        assert!(file != "/unrelated" || r.status.success());
                        eprintln!("recovered sector={sector} torn={torn} mount=DIRTY path={file} readable={}",observed==payload);
                    }
                }
            }
            for offset in [0, 1] {
                let selection = changed
                    .iter()
                    .rev()
                    .skip(offset)
                    .step_by(2)
                    .copied()
                    .collect::<Vec<_>>();
                for width in [sector, sector / 2] {
                    inject(&selection, width);
                    recovered(&img).await;
                    for name in ["/unrelated", "/batch/keep"] {
                        let result = tool("ntfscat")
                            .arg("-f")
                            .arg(&img.path)
                            .arg(name)
                            .output()
                            .unwrap();
                        let expected = if name == "/unrelated" { TARGET } else { SOURCE };
                        let intact = result.status.success() && result.stdout == expected;
                        if name == "/unrelated" {
                            assert!(intact);
                        }
                        eprintln!("parity sector={sector} case={point} offset={offset} width={width} file={name} intact={intact}");
                    }
                }
            }
            for n in 0..=changed.len() {
                for width in [sector, sector / 2] {
                    inject(&changed[..n], width);
                    recovered(&img).await;
                    inject(&changed[n..], width);
                    recovered(&img).await;
                }
            }
            eprintln!("prefix/suffix probes={}", 4 * (1 + changed.len()));
            let mut damaged = pair.clone();
            damaged[8] ^= 1;
            fs::write(&log, &damaged).unwrap();
            recovered(&img).await;
            let mirror = usize::from_le_bytes(pair[8..16].try_into().unwrap());
            damaged[mirror + 8] ^= 1;
            fs::write(&log, &damaged).unwrap();
            assert!(logged(&img, true).is_err());
            let blocked = img.dir.join("invalid");
            assert!(
                NtfsVfs::recover_delete_copy_with_guard(&img.path, &log, &blocked, |_, _| Ok(()))
                    .is_err()
            );
            assert!(!blocked.exists());
            fs::write(&log, &pair[..pair.len() - 1]).unwrap();
            assert!(logged(&img, true).is_err());
            fs::write(&log, &pair).unwrap();
            let i = changed[0];
            let mut unknown = stable[i].wrapping_add(1);
            if unknown == end[i] {
                unknown = unknown.wrapping_add(1);
            }
            File::options()
                .write(true)
                .open(&img.path)
                .unwrap()
                .write_all_at(&[unknown], i as u64)
                .unwrap();
            assert!(logged(&img, true).is_err());
        }
    }
}

#[tokio::test]
async fn logged_delete_failure_and_checkpoint() {
    for sector in [512, 4096] {
        for failure in ["redo_write", "redo_flush", "delete_commit", ""] {
            let img = Image::with_sector(sector);
            let fs = logged(&img, false).unwrap();
            let dir = seed(&fs).await;
            let log = img.dir.join("host.log");
            if failure.is_empty() {
                fs.remove(dir, "a").await.unwrap();
                fs.call(|v| v.sync(None)).await.unwrap();
                assert_eq!(fs::metadata(&log).unwrap().len(), 0);
                for r in burst(&fs, dir, &NAMES[1..]) {
                    r.await.unwrap().unwrap();
                }
                assert_eq!(fs::metadata(&log).unwrap().len(), 0);
                fs.remove(dir, "keep").await.unwrap();
                fs.remove(fs.root_id(), "batch").await.unwrap();
                fs.unmount().await.unwrap();
                assert_eq!(fs::metadata(&log).unwrap().len(), 0);
                assert_eq!(cat(&img, "/unrelated"), TARGET);
            } else {
                let prior = fs::read(&img.path).unwrap();
                arm(
                    &fs,
                    Fault {
                        fail_sync: failure,
                        ..Default::default()
                    },
                )
                .await;
                for r in burst(&fs, dir, &NAMES) {
                    assert!(r.await.unwrap().is_err());
                }
                assert!(fs.remove(dir, "keep").await.is_err());
                assert!(fs.unmount().await.is_err());
                assert!(prior == fs::read(&img.path).unwrap());
                assert_eq!(native_names(&img, "/batch").len(), 9);
            }
        }
    }
}

#[tokio::test]
async fn logged_sixteen_requests_share_two_ordered_phases() {
    for sector in [512, 4096] {
        let img = Image::with_sector(sector);
        let fs = logged(&img, false).unwrap();
        let parent = seed(&fs).await;
        let mut all = NAMES.to_vec();
        for name in ["i", "j", "k", "l", "m", "n", "o", "p"] {
            fs.create_file(parent, name, 0o600).await.unwrap();
            all.push(name);
        }
        fs.call(|v| v.sync(None)).await.unwrap();
        let before = fs.observe(|v| Ok(v.stats().barriers)).await.unwrap();
        for r in burst(&fs, parent, &all) {
            r.await.unwrap().unwrap();
        }
        let after = fs.observe(|v| Ok(v.stats().barriers)).await.unwrap();
        assert_eq!(after - before, 2);
        fs.unmount().await.unwrap();
        assert_eq!(native_names(&img, "/batch"), ["keep"]);
        assert_eq!(cat(&img, "/batch/keep"), SOURCE);
        assert_eq!(cat(&img, "/unrelated"), TARGET);
    }
}

// Reopen through a different owner, with no host file. Neither the old
// worker nor a pre-existing open descriptor survives the helper process.
async fn foreign(img: &Image, deleted: bool) {
    let ro = NtfsVfs::mount(
        &img.path,
        MountOptions {
            read_only: true,
            uid: unsafe { libc::getuid() } + 100,
            ..Default::default()
        },
    )
    .unwrap();
    let root = ro.root_id();
    let dir = ro.lookup(root, "batch").await.unwrap();
    for (parent, name, data) in [(root, "unrelated", TARGET), (dir, "keep", SOURCE)] {
        let id = ro.lookup(parent, name).await.unwrap();
        assert_eq!(ro.read(id, 0, 65536).await.unwrap().0, data);
    }
    for name in NAMES {
        if deleted {
            assert_eq!(ro.lookup(dir, name).await, Err(VfsError::NotFound));
        } else {
            assert!(ro.lookup(dir, name).await.is_ok());
        }
    }
    assert!(ro.remove(dir, "keep").await.is_err());
    ro.unmount().await.unwrap();
}

#[tokio::test]
async fn portable_power_loss() {
    portable_matrix(false).await;
}

#[tokio::test]
async fn portable_timed_checkpoint() {
    portable_matrix(true).await;
}

async fn portable_matrix(timed: bool) {
    let mut probes = 0;
    let mut raw_misses = 0;
    for sector in [512, 4096] {
        for point in [
            "portable_payload",
            "portable_durable",
            "redo_first_write",
            "redo_applied",
            "serial",
            "checkpoint",
            "timed",
        ] {
            if (point == "timed") != timed {
                continue;
            }
            eprintln!("media {sector} {point}");
            let child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "crash::delete_crash::logged_power_loss",
                    "--nocapture",
                ])
                .env("LOCALNFS_TEST_REDO", format!("{sector}.media-{point}"))
                .output()
                .unwrap();
            assert_eq!(child.status.code(), Some(73), "{child:?}");
            let img = Image::from_child(&String::from_utf8(child.stdout).unwrap());
            let path = img.dir.join("host.log");
            let log = fs::read(&path).unwrap();
            fs::remove_file(path).unwrap();
            let end = fs::read(&img.path).unwrap();
            assert!(NtfsVfs::mount(&img.path, MountOptions::default()).is_err());
            foreign(&img, point != "portable_payload").await;
            assert!(fs::read(&img.path).unwrap() == end);
            if !matches!(point, "redo_applied" | "serial" | "checkpoint" | "timed") {
                continue;
            }
            let stable = fs::read(img.dir.join("stable")).unwrap();
            // Use only home offsets from the original writer to inject
            // faults. The already durable on-disk journal is not rewound.
            let mut changes = std::collections::BTreeSet::new();
            let mut at = 0;
            while at < log.len() {
                let num = |off: usize| {
                    usize::from_le_bytes(log[at + off..at + off + 8].try_into().unwrap())
                };
                for k in 0..num(80) {
                    let p = num(88 + k * (8 + 2 * sector));
                    if stable[p..p + sector] != end[p..p + sector] {
                        changes.insert(p);
                    }
                }
                at += 2 * num(8);
            }
            assert_eq!(at, log.len());
            assert!(changes.len() > 2);
            for odd in [0, 1] {
                for width in [sector, sector / 2] {
                    let f = File::options().write(true).open(&img.path).unwrap();
                    for (i, &off) in changes.iter().rev().enumerate() {
                        let mut bytes = stable[off..off + sector].to_vec();
                        if i % 2 == odd {
                            bytes[..width].copy_from_slice(&end[off..off + width]);
                        }
                        f.write_all_at(&bytes, off as u64).unwrap();
                    }
                    drop(f);
                    let damaged = fs::read(&img.path).unwrap();
                    assert!(damaged != end);
                    for (file, payload) in [("/batch/keep", SOURCE), ("/unrelated", TARGET)] {
                        let raw = tool("ntfscat")
                            .arg("-f")
                            .arg(&img.path)
                            .arg(file)
                            .output()
                            .unwrap();
                        if raw.status.success() {
                            assert_eq!(raw.stdout, payload);
                        } else {
                            raw_misses += 1;
                            eprintln!("native unreadable {sector} {point} parity={odd} width={width} {file}");
                        }
                    }
                    foreign(&img, true).await;
                    let restored = img.dir.join("foreign-copy");
                    NtfsVfs::recover_portable_copy_with_guard(&img.path, &restored, |_, _| Ok(()))
                        .unwrap();
                    assert!(fs::read(&restored).unwrap() == end);
                    for (file, payload) in [("/batch/keep", SOURCE), ("/unrelated", TARGET)] {
                        assert_eq!(
                            run(tool("ntfscat").arg("-f").arg(&restored).arg(file)),
                            payload
                        );
                    }
                    fs::remove_file(restored).unwrap();
                    assert!(damaged == fs::read(&img.path).unwrap());
                    probes += 2;
                }
            }
        }
    }
    let total = if timed { 16 } else { 48 };
    assert_eq!(probes, total);
    eprintln!(
        "portable recovery {probes}/{total} paths without host log; raw unreadable={raw_misses}"
    );
}

#[tokio::test]
async fn portable_cleanup_and_sync_failure() {
    for sector in [512, 4096] {
        let img = Image::with_sector(sector);
        let fs = journal_mount(&img, false, true).unwrap();
        let dir = seed(&fs).await;
        fs.remove(dir, "a").await.unwrap();
        fs.unmount().await.unwrap();
        let fs = journal_mount(&img, false, true).unwrap();
        fs.unmount().await.unwrap();
        assert_eq!(cat(&img, "/batch/keep"), SOURCE);
        let fs = journal_mount(&img, false, true).unwrap();
        arm(
            &fs,
            Fault {
                fail_sync: "portable_flush",
                ..Default::default()
            },
        )
        .await;
        let dir = fs.lookup(fs.root_id(), "batch").await.unwrap();
        assert!(fs.remove(dir, "b").await.is_err());
        assert!(fs.remove(dir, "c").await.is_err());
        assert!(fs.unmount().await.is_err());
        assert_eq!(cat(&img, "/batch/b"), SOURCE);
        assert_eq!(cat(&img, "/batch/c"), SOURCE);
    }
}

// At the new persistence boundary, a native reader must see the final
// directory. The eight retired FILE records and both allocation maps
// must still be byte-identical to the last stable image.
#[tokio::test]
async fn namespace_precedes_reclamation() {
    for sector in [512, 4096] {
        for portable in [false, true] {
            let prefix = if portable { "media-" } else { "" };
            let child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "crash::delete_crash::logged_power_loss",
                    "--nocapture",
                ])
                .env(
                    "LOCALNFS_TEST_REDO",
                    format!("{sector}.{prefix}namespace_durable"),
                )
                .output()
                .unwrap();
            assert_eq!(child.status.code(), Some(73), "{child:?}");
            let img = Image::from_child(&String::from_utf8(child.stdout).unwrap());
            let old = fs::read(img.dir.join("stable")).unwrap();
            let state = fs::read(&img.path).unwrap();
            assert_eq!(native_names(&img, "/batch"), ["keep"]);
            assert_eq!(cat(&img, "/batch/keep"), SOURCE);
            assert_eq!(cat(&img, "/unrelated"), TARGET);
            // Only the directory's own FILE and its optional INDX are
            // allowed to differ among the logged home writes.
            let log = fs::read(img.dir.join("host.log")).unwrap();
            let num = |i| usize::from_le_bytes(log[i..i + 8].try_into().unwrap());
            assert_eq!(num(8) * 2, log.len());
            let mut files = 0;
            let mut held = 0;
            let mut indexes = 0;
            let mut end = 0;
            for i in 0..num(80) {
                let row = 88 + i * (8 + 2 * sector);
                let pos = num(row);
                let target = &log[row + 8 + sector..row + 8 + 2 * sector];
                if &old[pos..pos + 4] == b"FILE" {
                    if target[22] & 1 == 0 {
                        held += 1;
                    } else {
                        assert_ne!(target[22] & 2, 0);
                        files += 1;
                        end = pos + sector.max(1024);
                    }
                }
                if &old[pos..pos + 4] == b"INDX" {
                    indexes += 1;
                    end = pos + 4096;
                }
                if pos < end {
                    assert_eq!(&state[pos..pos + sector], target);
                } else {
                    assert_eq!(&state[pos..pos + sector], &old[pos..pos + sector]);
                }
            }
            assert_eq!((files, held, indexes), (1, 8, usize::from(sector == 512)));
            if portable {
                fs::remove_file(img.dir.join("host.log")).unwrap();
                foreign(&img, true).await;
            } else {
                recovered(&img).await;
            }
            assert!(fs::read(&img.path).unwrap() == state);
        }
    }
}

#[tokio::test]
async fn failed_namespace_fence_never_acknowledges_a_group() {
    for sector in [512, 4096] {
        for failure in ["namespace_flush", "namespace_readback"] {
            let img = Image::with_sector(sector);
            let fs = journal_mount(&img, false, true).unwrap();
            let dir = seed(&fs).await;
            arm(
                &fs,
                Fault {
                    fail_sync: failure,
                    ..Default::default()
                },
            )
            .await;
            for r in burst(&fs, dir, &NAMES) {
                assert!(r.await.unwrap().is_err());
            }
            assert!(fs.remove(dir, "keep").await.is_err());
            assert!(fs.unmount().await.is_err());
            let path = img.dir.join("host.log");
            assert!(fs::metadata(&path).unwrap().len() > 0);
            fs::remove_file(path).unwrap();
            foreign(&img, true).await;
        }
    }
}
