// SPDX-License-Identifier: GPL-2.0-or-later
//! Open only a fixed, private host file. No device path or log directory
//! capability crosses the privilege boundary.
use super::{macos, Options, Result};
use crate::Source;
use std::{
    fs::{DirBuilder, File},
    io,
    os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt},
    path::PathBuf,
    process::Command,
};

fn key(uuid: &str) -> Option<String> {
    let compact = uuid.replace('-', "");
    (compact.len() == 32 && compact.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| compact.to_ascii_lowercase())
}

pub(crate) fn open(o: &Options, src: &File) -> Result<Option<File>> {
    let Source::Device(path) = &o.source else {
        return Ok(None);
    };
    let uid = unsafe { libc::geteuid() };
    let parent = if uid == 0 {
        PathBuf::from("/private/var/db")
    } else {
        PathBuf::from(std::env::var_os("HOME").ok_or_else(|| io::Error::other("missing home"))?)
    };
    let dir = parent.join(".localnfs-deletes");
    let out = Command::new("/usr/sbin/diskutil")
        .args(["info", "-plist"])
        .arg(path)
        .output()?;
    if !out.status.success()
        || std::path::Path::new(&macos::info_field(&out.stdout, "DeviceNode")?) != path
    {
        return Err(io::Error::other("lost partition identity").into());
    }
    let name = match macos::info_field(&out.stdout, "DiskUUID")
        .ok()
        .and_then(|id| key(&id))
    {
        Some(k) => k,
        None => {
            // MBR partitions lack a GPT UUID. Use the fixed-width NTFS serial.
            let mut boot = [0; 4096];
            src.read_exact_at(&mut boot, 0)?;
            format!(
                "mbr-{:016x}",
                u64::from_le_bytes(boot[72..80].try_into().unwrap())
            )
        }
    };
    if !o.read_only {
        match DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => File::open(&parent)?.sync_all()?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
    }
    let meta = match dir.symlink_metadata() {
        Err(e) if o.read_only && e.kind() == io::ErrorKind::NotFound => return Ok(None),
        r => r?,
    };
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other("unsafe delete log directory").into());
    }
    let log = match File::options()
        .read(true)
        .write(!o.read_only)
        .create(!o.read_only)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(format!("{name}.wal")))
    {
        Err(e) if o.read_only && e.kind() == io::ErrorKind::NotFound => return Ok(None),
        r => r?,
    };
    let m = log.metadata()?;
    if !m.is_file() || m.uid() != uid || m.nlink() != 1 || m.mode() & 0o077 != 0 {
        return Err(io::Error::other("unsafe delete log file").into());
    }
    if !o.read_only {
        if m.len() != 0 {
            return Err(crate::Failure::new(
                "DELETE_RECOVERY",
                "pending delete journal requires read-only recovery",
            ));
        }
        File::open(dir)?.sync_all()?;
    }
    Ok(Some(log))
}
