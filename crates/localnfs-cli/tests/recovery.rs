// SPDX-License-Identifier: GPL-2.0-or-later
//! End-to-end diagnostic contract. Only the child creates a fresh image and
//! exits with an open file. No test hook or fault flag in the shipped CLI.
use localnfs_ntfs::{MountOptions, NtfsVfs};
use localnfs_vfs::Vfs;
use std::{fs, process::Command};

#[path = "../../localnfs-ntfs/tests/common/mod.rs"]
mod common;

#[tokio::test]
async fn report_retained_file_after_abrupt_exit() {
    if std::env::var_os("RNFS_TEST_EXIT_WITH_OPEN_FILE").is_some() {
        let img = common::Image::new();
        let volume = img.mount();
        let root = volume.root_id();
        let id = volume.create_file(root, "未保存.txt", 0o600).await.unwrap();
        volume.open(id, true).await.unwrap();
        volume.write(id, 0, b"survives").await.unwrap();
        volume.remove(root, "未保存.txt").await.unwrap();
        println!("CRASH_IMAGE={}", img.dir.display());
        std::process::exit(73);
    }
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "report_retained_file_after_abrupt_exit",
            "--nocapture",
        ])
        .env("RNFS_TEST_EXIT_WITH_OPEN_FILE", "1")
        .output()
        .unwrap();
    assert_eq!(child.status.code(), Some(73), "{child:?}");
    let img = common::Image::from_child(&String::from_utf8(child.stdout).unwrap());
    let before = fs::read(&img.path).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_localnfs"));
    cmd.arg("--image").arg(&img.path).arg("--json");
    let denied = NtfsVfs::mount(&img.path, MountOptions::default()).unwrap_err();
    assert_eq!(denied.code(), "DIRTY");
    let json = common::run(cmd.arg("--recovery-report"));
    let report: serde_json::Value = serde_json::from_slice(&json).unwrap();
    assert_eq!(report["event"], "recovery-report");
    assert_eq!(report["version"], 1);
    assert_eq!(report["readOnly"], true);
    assert_eq!(report["intents"].as_array().unwrap().len(), 1);
    let intent = &report["intents"][0];
    assert_eq!(intent["original"]["name"], "未保存.txt");
    assert!(intent["original"]["observed"].is_null());
    assert!(intent["destination"].is_null());
    assert!(intent["source"].as_str().unwrap().parse::<u64>().is_ok());
    assert_eq!(intent["backup"]["observed"], intent["source"]);
    let ro = img.ro();
    let id = intent["source"].as_str().unwrap().parse::<u64>().unwrap();
    assert_eq!(ro.read(id, 0, 8).await.unwrap().0, b"survives");
    ro.unmount().await.unwrap();
    let output = img.dir.join("恢复 (local) \"copy\".img");
    let guarded = img.dir.join("denied.img");
    let failed = NtfsVfs::recover_copy_with_guard(&img.path, &guarded, |stage, dest| {
        assert!(stage.is_file());
        assert_eq!(dest.file_name(), guarded.file_name());
        Err(std::io::Error::other("simulated sandbox failure"))
    })
    .unwrap_err();
    assert_eq!(failed.code(), "ISOLATION");
    assert!(!guarded.exists());
    let mut recover = Command::new(env!("CARGO_BIN_EXE_localnfs"));
    recover
        .arg("--image")
        .arg(&img.path)
        .arg("--recover-copy")
        .arg(&output);
    let copy: serde_json::Value = serde_json::from_slice(&common::run(&mut recover)).unwrap();
    assert_eq!(copy["event"], "recovery-copy");
    assert_eq!(copy["dirty"], true);
    let outcome = &copy["intents"][0];
    assert_eq!(outcome["action"], "completed");
    assert_eq!(outcome["preserved"]["observed"], intent["source"]);
    let name = outcome["preserved"]["name"].as_str().unwrap();
    assert!(name.starts_with("LocalNFS-recovered-"));
    assert_eq!(
        NtfsVfs::mount(&output, MountOptions::default())
            .unwrap_err()
            .code(),
        "DIRTY"
    );
    let recovered = NtfsVfs::mount(
        &output,
        MountOptions {
            read_only: true,
            ..MountOptions::default()
        },
    )
    .unwrap();
    let recovered_id = recovered.lookup(recovered.root_id(), name).await.unwrap();
    assert_eq!(
        recovered.read(recovered_id, 0, 16).await.unwrap().0,
        b"survives"
    );
    assert!(recovered.recovery_report().await.unwrap().is_empty());
    recovered.unmount().await.unwrap();
    assert!(fs::read_dir(&img.dir).unwrap().all(|e| !e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".localnfs-recovery-")));
    let snapshot = fs::read(&output).unwrap();
    assert!(!recover.output().unwrap().status.success());
    assert!(snapshot == fs::read(&output).unwrap());
    assert!(before == fs::read(&img.path).unwrap());
}
