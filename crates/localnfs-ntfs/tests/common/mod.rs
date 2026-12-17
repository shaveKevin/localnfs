//! Only newly created files in private directories. No input image paths.
use super::{MountOptions, NtfsVfs};
use localnfs_vfs::Timestamp;
use std::{
    fs::{self, File},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

pub fn tool(name: &str) -> Command {
    let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor/ntfs-3g/bin");
    let mut cmd = Command::new(bin.join(name));
    cmd.env("LC_ALL", "en_US.UTF-8");
    cmd
}
pub fn run(cmd: &mut Command) -> Vec<u8> {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

pub struct Image {
    pub dir: PathBuf,
    pub path: PathBuf,
}

impl Image {
    pub fn new() -> Self {
        Self::with_sector(512)
    }
    pub fn with_sector(sector: u32) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "localnfs-ntfs-{}-{}-{}",
            std::process::id(),
            Timestamp::now().nsecs,
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let path = dir.join("test.img");
        let file = File::create_new(&path).unwrap();
        assert!(file.metadata().unwrap().is_file());
        file.set_len(64 * 1024 * 1024).unwrap();
        drop(file);
        run(tool("mkntfs")
            .args(["-F", "-Q", "-q", "-L", "Test"])
            .arg("-s")
            .arg(sector.to_string())
            .arg(&path));
        Self { path, dir }
    }
    pub fn mount(&self) -> NtfsVfs {
        NtfsVfs::mount(
            &self.path,
            MountOptions {
                uid: 501,
                gid: 20,
                ..Default::default()
            },
        )
        .unwrap()
    }
    pub fn ro(&self) -> NtfsVfs {
        NtfsVfs::mount(
            &self.path,
            MountOptions {
                read_only: true,
                ..Default::default()
            },
        )
        .unwrap()
    }
    pub fn from_child(stdout: &str) -> Self {
        let dir = PathBuf::from(
            stdout
                .lines()
                .find_map(|s| s.strip_prefix("CRASH_IMAGE="))
                .unwrap(),
        );
        assert_eq!(dir.parent(), Some(std::env::temp_dir().as_path()));
        assert!(dir
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("localnfs-ntfs-"));
        assert!(dir.symlink_metadata().unwrap().is_dir());
        let path = dir.join("test.img");
        assert!(path.symlink_metadata().unwrap().is_file());
        Self { dir, path }
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
