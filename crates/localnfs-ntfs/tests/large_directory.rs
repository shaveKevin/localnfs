//! Run explicitly via scripts/verify-large-directory.sh. Files are generated
//! via the actual NTFS worker and enumerated after a fresh kernel NFS mount.
//!
//! The separate worker-only stress test lives with the private scan counter.
//! It uses a new regular image and does not require a kernel mount or engine.
//! Run `cargo test --locked --release -p localnfs-ntfs --lib large_directory_scan_rate -- --ignored --nocapture`
//! for 200,000 names, or set `LOCALNFS_DIRECTORY_COUNT=1000000` for one million.
use localnfs_ntfs::{MountOptions, NtfsVfs};
use localnfs_vfs::Vfs;
use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::fs::DirBuilderExt,
    path::Path,
    process::{Command, Stdio},
    time::Instant,
};

#[tokio::test(flavor = "current_thread")]
#[ignore = "large disposable NTFS image and a macOS NFS mount"]
async fn hundred_thousand_entries() {
    let count = std::env::var("LOCALNFS_KERNEL_COUNT")
        .map_or(100_000, |s| s.parse::<usize>().expect("entry count"));
    assert!((100_000..=1_000_000).contains(&count));
    let engine =
        std::env::var_os("LOCALNFS_ENGINE").expect("use scripts/verify-large-directory.sh");
    let base = std::env::temp_dir().join(format!("rust-nfs4-large-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
    let image = base.join("items.raw");
    let mount = base.join("mnt");
    let file = fs::File::create_new(&image).unwrap();
    file.set_len((count as u64 * 2048 + (64 << 20)).next_multiple_of(1 << 20))
        .unwrap();
    drop(file);
    let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor/ntfs-3g/bin");
    assert!(Command::new(bin.join("mkntfs"))
        .args(["-QF", "-q"])
        .arg(&image)
        .status()
        .unwrap()
        .success());
    eprintln!("private test directory {}", base.display());
    let ntfs = NtfsVfs::mount(&image, MountOptions::default()).unwrap();
    let directory = ntfs
        .create_dir(ntfs.root_id(), "目录", 0o755)
        .await
        .unwrap();
    let name = |idx: usize| format!("小文件-{idx:06}.dat");
    let start = Instant::now();
    for n in 0..count {
        let f = ntfs.create_file(directory, &name(n), 0o644).await.unwrap();
        let bytes = (n as u64).to_be_bytes();
        assert_eq!(ntfs.write(f, 0, &bytes).await.unwrap(), 8);
        if (n + 1) % 10_000 == 0 {
            eprintln!("stored {} at {:.2?}", n + 1, start.elapsed());
        }
    }
    ntfs.sync_volume().await.unwrap();
    ntfs.unmount().await.unwrap();
    let written = start.elapsed();
    drop(ntfs);
    let mut child = Command::new(engine)
        .args(["--json", "--read-only", "--nobrowse", "--image"])
        .arg(&image)
        .arg("--mount")
        .arg(&mount)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut events = BufReader::new(child.stdout.take().unwrap()).lines();
    let ready = events.next().unwrap().unwrap();
    assert!(ready.contains("\"event\":\"ready\""), "{ready}");
    let begin = Instant::now();
    // Record the result before asserting to guarantee a normal detach even
    // if the listing is incomplete or contains unexpected entries.
    let result = std::panic::catch_unwind(|| {
        let dir = mount.join("目录");
        let mut seen = vec![false; count];
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let string = path.file_name().unwrap().to_str().unwrap();
            let n = string
                .strip_prefix("小文件-")
                .unwrap()
                .strip_suffix(".dat")
                .unwrap()
                .parse::<usize>()
                .unwrap();
            assert_eq!(string, name(n));
            assert!(!seen[n], "duplicate {n}");
            seen[n] = true;
            if n % 997 == 0 || n == count - 1 {
                assert_eq!(fs::read(&path).unwrap(), (n as u64).to_be_bytes());
            }
        }
        assert_eq!(seen.iter().filter(|x| **x).count(), count);
    });
    let elapsed = begin.elapsed();
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    let event = events.next().unwrap().unwrap();
    assert!(event.contains("\"event\":\"stopped\""), "{event}");
    assert!(child.wait().unwrap().success());
    assert!(!mount.exists());
    if let Err(err) = result {
        std::panic::resume_unwind(err);
    }
    assert!(Command::new(bin.join("ntfsfix"))
        .arg("--no-action")
        .arg(&image)
        .status()
        .unwrap()
        .success());
    eprintln!("files={count} backend_create_sync={written:.3?} kernel_list_sample={elapsed:.3?}");
    fs::remove_file(image).unwrap();
    fs::remove_dir(base).unwrap();
}
