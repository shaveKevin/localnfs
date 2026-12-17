// SPDX-License-Identifier: GPL-2.0-or-later
//! A replacement helper must not infer a clean NTFS shutdown just because
//! the mount disappeared. Only the inherited, still locked session file can
//! receive an acknowledgement. A path from argv is never opened for writing.
use super::{Options, Source};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

const DIRECTORY: &str = "/var/run/purentfs.sessions";

pub fn acknowledge(o: &Options) -> io::Result<()> {
    let (Source::Device(device), Some(id), Some(mount)) = (&o.source, o.media_id, &o.mount) else {
        return Ok(());
    };
    if !o.json || o.no_mount || unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }
    // Normal command-line use may have a terminal, /dev/null or a redirected
    // file on stdin. None grants permission to write to it.
    let fd = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let Some(bsd) = device.file_name().and_then(|n| n.to_str()) else {
        return Ok(());
    };
    let Some(mount) = mount.to_str() else {
        return Ok(());
    };
    let expected = Session {
        bsd,
        id,
        uid: o.uid,
        gid: o.gid,
        mount,
    };
    confirm(&fd, Path::new(DIRECTORY), &expected, 0, 0)
}

struct Session<'a> {
    bsd: &'a str,
    id: u64,
    uid: u32,
    gid: u32,
    mount: &'a str,
}

impl Session<'_> {
    fn accepts(&self, bytes: &[u8]) -> bool {
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) else {
            return false;
        };
        bytes.ends_with(b"}")
            && v["id"]["bsdName"] == self.bsd
            && v["id"]["mediaID"] == self.id
            && v["mount"] == self.mount
            && v["uid"] == self.uid
            && v["gid"] == self.gid
            && v["boot"].is_string()
            && v["instance"].is_string()
    }
}

fn confirm(fd: &File, dir: &Path, expected: &Session<'_>, uid: u32, gid: u32) -> io::Result<()> {
    let file = fd.metadata()?;
    let trusted =
        |m: &std::fs::Metadata, mode| m.uid() == uid && m.gid() == gid && m.mode() & 0o7777 == mode;
    if !file.is_file()
        || !trusted(&file, 0o600)
        || file.nlink() != 1
        || !(2..4096).contains(&file.len())
    {
        return Ok(());
    }
    let Ok(parent) = dir.symlink_metadata() else {
        return Ok(());
    };
    if !parent.is_dir() || !trusted(&parent, 0o700) {
        return Ok(());
    }
    let path = dir.join(format!("{}-{}", expected.bsd, expected.id));
    let matches = |m: &std::fs::Metadata| {
        m.is_file()
            && m.dev() == file.dev()
            && m.ino() == file.ino()
            && m.nlink() == 1
            && trusted(m, 0o600)
            && m.len() == file.len()
    };
    if !path.symlink_metadata().is_ok_and(|m| matches(&m)) {
        return Ok(());
    }
    // SAFETY: F_GETFL reads the status flags on a live descriptor.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 || flags & (libc::O_ACCMODE | libc::O_APPEND) != libc::O_RDWR {
        return Ok(());
    }
    // Prove exclusivity was inherited. A new open must conflict even on
    // shared access, while a duplicate of the original must retain LOCK_EX.
    let probe = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(&path)?;
    if !matches(&probe.metadata()?) {
        return Ok(());
    }
    match probe.try_lock_shared() {
        Ok(()) => {
            // A concurrent spawn may briefly hold a duplicate until exec.
            // Release only this probe's lock, never the inherited lock.
            probe.unlock()?;
            return Ok(());
        }
        Err(std::fs::TryLockError::WouldBlock) => (),
        Err(std::fs::TryLockError::Error(e)) => return Err(e),
    }
    if fd.try_lock().is_err() {
        return Ok(());
    }
    let mut bytes = vec![0u8; file.len() as usize];
    fd.read_exact_at(&mut bytes, 0)?;
    if !expected.accepts(&bytes) {
        return Ok(());
    }
    if !matches(&path.symlink_metadata()?) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "session marker changed",
        ));
    }
    fd.write_all_at(b"C", file.len())?;
    fd.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    #[test]
    fn ack_requires_private_matching_locked_inode_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!(
            "rnfs4-marker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let name = "disk9s1-12345";
        let path = dir.join(name);
        let file = File::options()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        let expected = Session {
            bsd: "disk9s1",
            id: 12345,
            mount: "/Volumes/A",
            uid: 501,
            gid: 20,
        };
        let record = br#"{"boot":"abc","gid":20,"id":{"bsdName":"disk9s1","mediaID":12345},"instance":"xyz","mount":"/Volumes/A","uid":501}"#;
        file.write_all_at(record, 0).unwrap();
        let meta = file.metadata().unwrap();
        let attempt = |f: &File| confirm(f, &dir, &expected, meta.uid(), meta.gid()).unwrap();
        attempt(&file);
        let other = File::options().read(true).write(true).open(&path).unwrap();
        other.try_lock().unwrap();
        attempt(&file);
        // Model an unrelated spawn still holding a pre-exec duplicate.
        let _duplicate = other.try_clone().unwrap();
        other.unlock().unwrap();
        drop(other);
        file.try_lock().unwrap();
        let inherited = file.try_clone().unwrap();
        drop(file);
        let wrong_owner = Session {
            uid: 502,
            ..expected
        };
        confirm(&inherited, &dir, &wrong_owner, meta.uid(), meta.gid()).unwrap();
        let wrong_mount = Session {
            mount: "/Volumes/B",
            ..expected
        };
        confirm(&inherited, &dir, &wrong_mount, meta.uid(), meta.gid()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        attempt(&inherited);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let alias = dir.join("other");
        fs::hard_link(&path, &alias).unwrap();
        attempt(&inherited);
        fs::remove_file(&alias).unwrap();
        fs::rename(&path, &alias).unwrap();
        std::os::unix::fs::symlink(&alias, &path).unwrap();
        attempt(&inherited);
        fs::remove_file(&path).unwrap();
        fs::rename(&alias, &path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), record);
        attempt(&inherited);
        attempt(&inherited);
        assert_eq!(fs::read(&path).unwrap(), [record.as_slice(), b"C"].concat());
        fs::remove_file(&path).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
