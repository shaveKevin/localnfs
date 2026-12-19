//! Faults are compiled only into this unit-test executable. The worker is
//! armed via its private queue after formatting a brand-new private image.
use super::*;
use std::{cell::RefCell, fs, process::Command};

#[path = "../tests/common/mod.rs"]
pub(crate) mod common;
use common::{run, tool, Image};

#[derive(Default)]
struct Fault {
    exit_after: String,
    fail_sync: &'static str,
    no_space: bool,
}

thread_local! {
    static FAULT: RefCell<Fault> = RefCell::default();
    static BASELINE: RefCell<Option<(std::path::PathBuf, std::path::PathBuf)>> =
        const { RefCell::new(None) };
}

// Simulate a volatile cache loss only since the last successful barrier.
// The device can checkpoint between sequential requests even when they
// run in a single worker job (the log has its own age limit).
pub(crate) fn checkpoint_completed() -> std::io::Result<()> {
    BASELINE.with_borrow(|paths| {
        if let Some((image, stable)) = paths {
            fs::copy(image, stable)?;
        }
        Ok(())
    })
}

async fn arm(fs: &NtfsVfs, fault: Fault) {
    fs.call(|_| {
        FAULT.set(fault);
        Ok(())
    })
    .await
    .unwrap();
}

pub fn after_sync(step: &str) {
    if FAULT.with_borrow(|fault| fault.exit_after == step) {
        std::process::exit(73); // terminate the whole process, skip Drop
    }
}

pub fn before_sync(step: &str) -> VfsResult<()> {
    if FAULT.with_borrow(|fault| fault.fail_sync == step) {
        return Err(VfsError::Io(format!("injected barrier failure ({step})")));
    }
    Ok(())
}

pub fn before_publish() -> VfsResult<()> {
    if FAULT.with_borrow(|fault| fault.no_space) {
        return Err(VfsError::NoSpace);
    }
    Ok(())
}

const SOURCE: &[u8] = &[0xa6; 8193];
const TARGET: &[u8] = &[0xb7; 16385];

async fn populate(fs: &NtfsVfs, replace: bool) -> (u64, u64, Option<u64>) {
    let root = fs.root_id();
    let dir = fs.create_dir(root, "dir", 0o755).await.unwrap();
    let src = fs.create_file(dir, "source", 0o644).await.unwrap();
    fs.write(src, 0, SOURCE).await.unwrap();
    let target = if replace {
        let target = fs.create_file(root, "target", 0o644).await.unwrap();
        fs.write(target, 0, TARGET).await.unwrap();
        Some(target)
    } else {
        None
    };
    (dir, src, target)
}

async fn child(case: &str) {
    let (operation, boundary) = case.split_once('.').unwrap();
    let img = Image::new();
    // Ordered deletes a closed single-name file and moves one to a free name
    // directly. Full keeps the recovery protocol these boundaries exercise.
    let fs = if matches!(operation, "delete" | "move") {
        NtfsVfs::mount(
            &img.path,
            MountOptions {
                uid: 501,
                gid: 20,
                durability: crate::Durability::Full,
                ..Default::default()
            },
        )
        .unwrap()
    } else {
        img.mount()
    };
    let root = fs.root_id();
    let (dir, src, target) =
        populate(&fs, !matches!(operation, "delete" | "unlink" | "move")).await;
    println!("CRASH_IMAGE={}", img.dir.display());
    arm(
        &fs,
        Fault {
            exit_after: boundary.to_owned(),
            no_space: operation == "rollback",
            ..Default::default()
        },
    )
    .await;
    if operation == "delete" {
        fs.remove(dir, "source").await.unwrap();
    } else if operation == "unlink" {
        fs.open(src, false).await.unwrap();
        fs.remove(dir, "source").await.unwrap();
        fs.close(src).await.unwrap();
    } else {
        if operation == "open" {
            fs.open(target.unwrap(), false).await.unwrap();
        }
        let result = fs.rename(dir, "source", root, "Target").await;
        if operation == "rollback" {
            assert_eq!(result, Err(VfsError::NoSpace));
        } else {
            result.unwrap();
        }
        if operation == "open" {
            // Between requests, after a successful replacement and before close.
            if boundary == "retained" {
                std::process::exit(73);
            }
            fs.close(target.unwrap()).await.unwrap();
        }
    }
    panic!("boundary not reached in {case}");
}

// Both vendored readers always set NTFS_MNT_RDONLY. -f permits reading
// a dirty test image. Also compare the entire image after their runs.
fn native_names(img: &Image, directory: &str) -> Vec<String> {
    let output = run(tool("ntfsls")
        .arg("-f")
        .args(["-a", "-p", directory])
        .arg(&img.path));
    String::from_utf8(output)
        .unwrap()
        .lines()
        .filter(|s| !matches!(*s, "." | ".."))
        .map(str::to_owned)
        .collect()
}

fn cat(img: &Image, name: &str) -> Vec<u8> {
    run(tool("ntfscat").arg("-f").arg(&img.path).arg(name))
}

async fn check_crash(img: Image, case: &str) {
    let (operation, step) = case.split_once('.').unwrap();
    let unlink = matches!(operation, "unlink" | "delete");
    let replace = !unlink && operation != "move";
    let rollback = operation == "rollback";
    let released = matches!(step, "released" | "complete");
    let old_src = rollback || !matches!(step, "removed" | "retained" | "released" | "complete");
    let old_dst = replace
        && (matches!(step, "intent" | "backup") || rollback && (step == "restored" || released));
    let new_dst = !unlink
        && !rollback
        && matches!(
            step,
            "linked" | "removed" | "retained" | "released" | "complete"
        );
    let backup = (replace || unlink) && step != "intent" && !released;

    let before = fs::read(&img.path).unwrap();
    assert_eq!(
        NtfsVfs::mount(&img.path, MountOptions::default())
            .unwrap_err()
            .code(),
        "DIRTY"
    );
    let ro = img.ro();
    let reports = ro.recovery_report().await.unwrap();
    assert_eq!(reports.len(), usize::from(step != "complete"), "{case}");
    ro.unmount().await.unwrap();

    // An independent executable walks the directory indexes and reads each
    // payload. Its results must agree with the exact-spelling observations.
    let names = native_names(&img, "/");
    assert_eq!(
        names.iter().any(|n| n == "target"),
        old_dst,
        "{case} {names:?}"
    );
    assert_eq!(
        names.iter().any(|n| n == "Target"),
        new_dst,
        "{case} {names:?}"
    );
    assert_eq!(
        names.len(),
        1 + usize::from(old_dst || new_dst) + usize::from(backup),
        "{case} {names:?}"
    );
    let original = native_names(&img, "/dir");
    assert_eq!(original.len(), usize::from(old_src), "{case} {original:?}");
    if old_src {
        assert!(cat(&img, "/dir/source") == SOURCE);
    }
    if old_dst {
        assert!(cat(&img, "/target") == TARGET);
    }
    if new_dst {
        assert!(cat(&img, "/Target") == SOURCE);
    }
    if let Some(r) = reports.first() {
        assert_eq!(r.original.observed, old_src.then_some(r.source));
        assert_eq!(r.replaced.is_some(), replace);
        assert_eq!(r.destination.is_some(), !unlink);
        assert_eq!(r.previous.is_some(), replace);
        assert_eq!(r.backup.is_some(), replace || unlink);
        if let Some(entry) = &r.destination {
            assert_eq!(entry.observed, new_dst.then_some(r.source));
        }
        if let Some(entry) = &r.previous {
            assert_eq!(entry.observed, old_dst.then(|| r.replaced.unwrap()));
        }
        if let Some(entry) = &r.backup {
            assert_eq!(
                entry.observed,
                backup.then_some(r.replaced.unwrap_or(r.source))
            );
            if backup {
                assert!(names.contains(&entry.name));
                assert!(
                    cat(&img, &format!("/{}", entry.name)) == if unlink { SOURCE } else { TARGET }
                );
            }
        }
        let raw = run(tool("ntfscat")
            .arg("-f")
            .args(["-n", &r.stream, "-i", "5"])
            .arg(&img.path));
        assert!(raw.starts_with(b"RN4INT\0\x01"));
    }
    assert!(
        before == fs::read(&img.path).unwrap(),
        "{case} modified image"
    );
    let dir = img.dir.join("verified");
    fs::create_dir(&dir).unwrap();
    let out = Image {
        path: dir.join("result.raw"),
        dir,
    };
    let result = NtfsVfs::recover_copy(&img.path, &out.path);
    assert!(
        before == fs::read(&img.path).unwrap(),
        "{case} changed source"
    );
    if step == "complete" {
        assert_eq!(result.unwrap_err().code(), "NO_INTENT");
        assert!(!out.path.exists());
        return;
    }
    let outcomes = result.unwrap_or_else(|e| panic!("{case}: {e}"));
    assert_eq!(outcomes.len(), 1);
    let outcome = &outcomes[0];
    let report = &reports[0];
    assert_eq!(outcome.stream, report.stream);
    assert_eq!(
        outcome.action,
        if old_src {
            RecoveryAction::RolledBack
        } else {
            RecoveryAction::Completed
        },
        "{case}"
    );
    assert_eq!(
        NtfsVfs::mount(&out.path, MountOptions::default())
            .unwrap_err()
            .code(),
        "DIRTY",
        "{case}"
    );
    let ro = out.ro();
    assert!(ro.recovery_report().await.unwrap().is_empty());
    let preserved = !old_src && backup;
    assert_eq!(outcome.preserved.is_some(), preserved, "{case}");
    if let Some(entry) = &outcome.preserved {
        assert_eq!(entry.parent, ro.root_id());
        assert_eq!(
            entry.observed,
            Some(report.replaced.unwrap_or(report.source))
        );
        assert_eq!(
            ro.lookup(entry.parent, &entry.name).await.unwrap(),
            entry.observed.unwrap()
        );
    }
    if old_src {
        assert_eq!(
            ro.lookup(report.original.parent, "source").await.unwrap(),
            report.source
        );
        if let Some(id) = report.replaced {
            assert_eq!(ro.lookup(ro.root_id(), "target").await.unwrap(), id);
        }
    } else if !unlink {
        assert_eq!(
            ro.lookup(ro.root_id(), "Target").await.unwrap(),
            report.source
        );
    }
    ro.unmount().await.unwrap();
    let names = native_names(&out, "/");
    assert_eq!(native_names(&out, "/dir").len(), usize::from(old_src));
    assert_eq!(
        names.len(),
        1 + usize::from(replace || (!unlink && !old_src)) + usize::from(preserved),
        "{case} {names:?}"
    );
    if old_src {
        assert!(cat(&out, "/dir/source") == SOURCE);
        if replace {
            assert!(names.iter().any(|n| n == "target"));
            assert!(cat(&out, "/target") == TARGET);
        }
    } else if !unlink {
        assert!(names.iter().any(|n| n == "Target"));
        assert!(cat(&out, "/Target") == SOURCE);
    }
    if let Some(entry) = &outcome.preserved {
        assert!(entry.name.starts_with("LocalNFS-recovered-"));
        assert!(names.contains(&entry.name));
        assert!(cat(&out, &format!("/{}", entry.name)) == if unlink { SOURCE } else { TARGET });
    }
}

#[tokio::test]
async fn namespace_crash_boundaries() {
    const CHILD: &str = "LOCALNFS_NTFS_UNIT_CRASH_CASE";
    if let Ok(case) = std::env::var(CHILD) {
        child(&case).await;
        unreachable!()
    }
    for case in [
        "replace.intent",
        "replace.backup",
        "replace.vacated",
        "replace.linked",
        "replace.removed",
        "replace.released",
        "replace.complete",
        "unlink.intent",
        "unlink.backup",
        "unlink.removed",
        "unlink.released",
        "unlink.complete",
        "delete.intent",
        "delete.backup",
        "delete.removed",
        "delete.released",
        "delete.complete",
        "move.intent",
        "move.linked",
        "move.removed",
        "move.complete",
        "open.retained",
        "open.released",
        "rollback.failed_link",
        "rollback.restored",
        "rollback.released",
        "rollback.complete",
    ] {
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "crash::namespace_crash_boundaries",
                "--nocapture",
            ])
            .env(CHILD, case)
            .output()
            .unwrap();
        assert_eq!(child.status.code(), Some(73), "{case} {child:?}");
        let img = Image::from_child(&String::from_utf8(child.stdout).unwrap());
        check_crash(img, case).await;
    }
}

#[tokio::test]
async fn failed_barrier_preserves_evidence_and_stops_worker_writes() {
    for boundary in [
        "intent", "backup", "vacated", "linked", "removed", "released", "complete",
    ] {
        let img = Image::new();
        let fs = img.mount();
        let root = fs.root_id();
        let (dir, _, _) = populate(&fs, true).await;
        arm(
            &fs,
            Fault {
                fail_sync: boundary,
                ..Default::default()
            },
        )
        .await;
        assert!(matches!(
            fs.rename(dir, "source", root, "Target").await,
            Err(VfsError::Io(_))
        ));
        assert!(matches!(
            fs.create_file(root, "forbidden", 0o644).await,
            Err(VfsError::Io(_))
        ));
        assert!(matches!(fs.unmount().await, Err(VfsError::Io(_))));
        check_crash(img, &format!("replace.{boundary}")).await;
    }
}

#[tokio::test]
async fn rollback_after_destination_removal_is_durable() {
    let img = Image::new();
    let fs = img.mount();
    let (dir, _, _) = populate(&fs, true).await;
    arm(
        &fs,
        Fault {
            no_space: true,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        fs.rename(dir, "source", fs.root_id(), "Target").await,
        Err(VfsError::NoSpace)
    );
    fs.unmount().await.unwrap();
    assert!(cat(&img, "/dir/source") == SOURCE);
    assert!(cat(&img, "/target") == TARGET);
    assert_eq!(native_names(&img, "/").len(), 2);
    img.mount().unmount().await.unwrap();
    run(tool("ntfsfix").arg("--no-action").arg(&img.path));
}

// Model sudden loss of live retention tokens without simulating a successful
// close. The ordinary worker must never rediscover those tokens on disk.
async fn abandon(fs: &NtfsVfs) {
    fs.call(|v| {
        v.failed = true;
        Ok(())
    })
    .await
    .unwrap();
    assert!(matches!(fs.unmount().await, Err(VfsError::Io(_))));
}

async fn interrupt_replacement() -> Image {
    let img = Image::new();
    let fs = img.mount();
    let (dir, _, _) = populate(&fs, true).await;
    arm(
        &fs,
        Fault {
            fail_sync: "vacated",
            ..Default::default()
        },
    )
    .await;
    assert!(matches!(
        fs.rename(dir, "source", fs.root_id(), "Target").await,
        Err(VfsError::Io(_))
    ));
    assert!(matches!(fs.unmount().await, Err(VfsError::Io(_))));
    img
}

#[tokio::test]
async fn interrupted_recovery_never_publishes_and_can_restart_from_source() {
    const CHILD: &str = "LOCALNFS_NTFS_UNIT_RECOVERY_BOUNDARY";
    if let Ok(step) = std::env::var(CHILD) {
        let img = interrupt_replacement().await;
        println!("CRASH_IMAGE={}", img.dir.display());
        FAULT.set(Fault {
            exit_after: step,
            ..Default::default()
        });
        let _ = NtfsVfs::recover_copy(&img.path, &img.dir.join("out.raw"));
        panic!("did not exit in recovery");
    }
    for step in ["recover_link", "recover_unlink", "complete"] {
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "crash::interrupted_recovery_never_publishes_and_can_restart_from_source",
                "--nocapture",
            ])
            .env(CHILD, step)
            .output()
            .unwrap();
        assert_eq!(child.status.code(), Some(73), "{step} {child:?}");
        let img = Image::from_child(&String::from_utf8(child.stdout).unwrap());
        let output = img.dir.join("out.raw");
        assert!(!output.exists());
        let before = fs::read(&img.path).unwrap();
        FAULT.set(Fault {
            fail_sync: step,
            ..Default::default()
        });
        let result = NtfsVfs::recover_copy(&img.path, &output);
        FAULT.set(Fault::default());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("injected barrier failure"));
        assert!(!output.exists());
        assert!(before == fs::read(&img.path).unwrap());
        check_crash(img, "replace.vacated").await;
    }
}

#[tokio::test]
async fn exclusive_new_regular_output_and_read_only_source_are_required() {
    use std::os::unix::fs::{symlink, MetadataExt};
    let img = interrupt_replacement().await;
    let before = fs::read(&img.path).unwrap();
    let output = img.dir.join("out.raw");
    let existing = img.dir.join("existing");
    fs::write(&existing, b"untouched").unwrap();
    let link = img.dir.join("alias");
    symlink(&img.path, &link).unwrap();
    let hard_link = img.dir.join("hard");
    fs::hard_link(&img.path, &hard_link).unwrap();
    for bad in [&img.path, &img.dir, &existing, &link, &hard_link] {
        assert!(NtfsVfs::recover_copy(&img.path, bad).is_err());
    }
    for bad in [&link, &img.dir] {
        assert_eq!(
            NtfsVfs::recover_copy(bad, &output).unwrap_err().code(),
            "INVALID"
        );
    }
    let ro = img.ro();
    assert_eq!(
        NtfsVfs::recover_copy(&hard_link, &output)
            .unwrap_err()
            .code(),
        "BUSY"
    );
    ro.unmount().await.unwrap();
    assert!(!output.exists());
    NtfsVfs::recover_copy(&img.path, &output).unwrap();
    let metadata = output.metadata().unwrap();
    assert_ne!(metadata.ino(), img.path.metadata().unwrap().ino());
    assert_eq!(metadata.mode() & 0o777, 0o600);
    assert_eq!(metadata.nlink(), 1);
    assert_eq!(fs::read(&existing).unwrap(), b"untouched");
    assert!(before == fs::read(&img.path).unwrap());
    assert_eq!(
        NtfsVfs::recover_copy(&output, &img.dir.join("again"))
            .unwrap_err()
            .code(),
        "NO_INTENT"
    );
    let clean = Image::new();
    assert!(NtfsVfs::recover_copy(&clean.path, &clean.dir.join("no-op")).is_err());
}

#[tokio::test]
async fn reused_names_missing_parents_and_overlapping_intents_refuse_the_entire_batch() {
    for conflict in [
        "exact",
        "alias",
        "missing",
        "salvage",
        "overlap",
        "hibernated",
    ] {
        let img = Image::new();
        let fs = img.mount();
        let root = fs.root_id();
        let dir = fs.create_dir(root, "folder", 0o755).await.unwrap();
        let original = "café";
        let id = fs.create_file(dir, original, 0o600).await.unwrap();
        fs.open(id, true).await.unwrap();
        fs.remove(dir, original).await.unwrap();
        match conflict {
            "exact" | "alias" | "overlap" => {
                let name = if conflict == "alias" {
                    "CAFE\u{301}"
                } else {
                    original
                };
                let new = fs.create_file(dir, name, 0o644).await.unwrap();
                fs.write(new, 0, b"unrelated").await.unwrap();
                if conflict == "overlap" {
                    fs.open(new, true).await.unwrap();
                    fs.remove(dir, name).await.unwrap();
                }
            }
            "missing" => fs.remove(root, "folder").await.unwrap(),
            "salvage" => {
                let stream = fs
                    .call(|v| Ok(v.recovery_report()?.pop().unwrap().stream))
                    .await
                    .unwrap();
                let nonce = stream.strip_prefix("LocalNFS.intent.").unwrap();
                fs.create_file(root, &format!("LocalNFS-recovered-{nonce}"), 0o600)
                    .await
                    .unwrap();
            }
            "hibernated" => {
                let hiber = fs.create_file(root, "HiberFil.Sys", 0o644).await.unwrap();
                let mut data = vec![0; 4096];
                data[..4].copy_from_slice(b"HIBR");
                fs.write(hiber, 0, &data).await.unwrap();
            }
            _ => unreachable!(),
        }
        abandon(&fs).await;
        let before = fs::read(&img.path).unwrap();
        let output = img.dir.join("out.raw");
        let result = NtfsVfs::recover_copy(&img.path, &output);
        assert_eq!(
            result.unwrap_err().code(),
            if conflict == "hibernated" {
                "HIBERNATED"
            } else {
                "RECOVERY"
            },
            "{conflict}"
        );
        assert!(!output.exists());
        assert_eq!(fs::read_dir(&img.dir).unwrap().count(), 1);
        assert!(before == fs::read(&img.path).unwrap());
    }
}

#[tokio::test]
async fn multiple_independent_retained_files_keep_their_ids_streams_and_data() {
    let img = Image::with_sector(4096);
    let fs = img.mount();
    let root = fs.root_id();
    let decoy = ".localnfs-rename-0123456789abcdef0123456789abcdef";
    let unrelated = fs.create_file(root, decoy, 0o600).await.unwrap();
    let mut ids = Vec::new();
    for n in 0u8..4 {
        let name = format!("{}-{n}", "源".repeat(250));
        let id = fs.create_file(root, &name, 0o644).await.unwrap();
        fs.open(id, true).await.unwrap();
        fs.remove(root, &name).await.unwrap();
        fs.write(id, 0, &[n; 8193]).await.unwrap();
        fs.setxattr(id, "tag", &[n]).await.unwrap();
        ids.push(id);
    }
    abandon(&fs).await;
    let before = fs::read(&img.path).unwrap();
    let output = img.dir.join("recovered.raw");
    let results = NtfsVfs::recover_copy(&img.path, &output).unwrap();
    assert_eq!(results.len(), ids.len());
    assert!(results
        .windows(2)
        .all(|pair| pair[0].stream < pair[1].stream));
    let ro = NtfsVfs::mount(
        &output,
        MountOptions {
            read_only: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(ro.lookup(root, decoy).await.unwrap(), unrelated);
    assert_eq!(
        ro.readdir(root, 0, 32).await.unwrap().0.len(),
        ids.len() + 1
    );
    for result in results {
        let kept = result.preserved.unwrap();
        let id = ro.lookup(root, &kept.name).await.unwrap();
        let n = ids.iter().position(|&i| i == id).unwrap() as u8;
        assert_eq!(kept.observed, Some(id));
        assert_eq!(ro.getxattr(id, "tag").await.unwrap(), [n]);
        assert!(ro.read(id, 0, 9000).await.unwrap().0 == [n; 8193]);
    }
    ro.unmount().await.unwrap();
    assert!(before == fs::read(&img.path).unwrap());
}

#[tokio::test]
async fn exact_spelling_and_directory_recovery_use_the_observed_commit_point() {
    for kind in ["case", "same", "dir", "rmdir"] {
        for step in ["linked", "removed"] {
            if kind == "rmdir" && step == "linked" {
                continue;
            }
            let img = Image::new();
            // Full: Ordered moves a file to a free name and removes an empty
            // directory directly, without the recovery protocol under test.
            let fs = NtfsVfs::mount(
                &img.path,
                MountOptions {
                    uid: 501,
                    gid: 20,
                    durability: crate::Durability::Full,
                    ..Default::default()
                },
            )
            .unwrap();
            let root = fs.root_id();
            let from = "café";
            let to = if kind == "case" {
                "CAFE\u{301}"
            } else {
                "target"
            };
            let src = if matches!(kind, "dir" | "rmdir") {
                fs.create_dir(root, from, 0o755).await.unwrap()
            } else {
                fs.create_file(root, from, 0o644).await.unwrap()
            };
            let dst = match kind {
                "dir" => {
                    let child = fs.create_file(src, "child", 0o644).await.unwrap();
                    fs.write(child, 0, SOURCE).await.unwrap();
                    Some(fs.create_dir(root, to, 0o755).await.unwrap())
                }
                "same" => Some(fs.create_file(root, to, 0o644).await.unwrap()),
                _ => None,
            };
            arm(
                &fs,
                Fault {
                    fail_sync: step,
                    ..Default::default()
                },
            )
            .await;
            let failed = if kind == "rmdir" {
                fs.remove(root, from).await
            } else {
                fs.rename(root, from, root, to).await
            };
            assert!(matches!(failed, Err(VfsError::Io(_))));
            assert!(fs.unmount().await.is_err());
            let before = fs::read(&img.path).unwrap();
            let output = img.dir.join("out.raw");
            let outcome = NtfsVfs::recover_copy(&img.path, &output)
                .unwrap_or_else(|e| panic!("{kind} {step}: {e}"))
                .remove(0);
            let ro = NtfsVfs::mount(
                &output,
                MountOptions {
                    read_only: true,
                    ..Default::default()
                },
            )
            .unwrap();
            let entries = ro.readdir(root, 0, 16).await.unwrap().0;
            let committed = step == "removed";
            assert_eq!(entries.len(), 1 + usize::from(dst.is_some()));
            if kind != "rmdir" {
                let name = if committed { to } else { from };
                assert!(entries.iter().any(|e| e.name == name && e.id == src));
            }
            if committed && (kind == "rmdir" || dst.is_some()) {
                let kept = outcome.preserved.unwrap();
                assert_eq!(
                    ro.lookup(root, &kept.name).await.unwrap(),
                    dst.unwrap_or(src)
                );
            } else if let Some(id) = dst {
                assert_eq!(ro.lookup(root, to).await.unwrap(), id);
            }
            if kind == "dir" {
                let child = ro.lookup(src, "child").await.unwrap();
                assert!(ro.read(child, 0, 9000).await.unwrap().0 == SOURCE);
            }
            ro.unmount().await.unwrap();
            assert!(before == fs::read(&img.path).unwrap());
        }
    }
}

#[path = "delete_crash.rs"]
mod delete_crash;
