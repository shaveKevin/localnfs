// SPDX-License-Identifier: GPL-2.0-or-later
//! The optional NFS restart journal lives on a trusted host filesystem.
//! The NTFS report is separate: it describes untrusted on-volume evidence.
use super::{Failure, Options, Result, Source};
use localnfs_ntfs::{NtfsVfs, RecoveryEntry};
use localnfs_vfs::Vfs;
use serde_json::{json, Value};
use std::{
    fs::File,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

pub struct Session {
    pub dir: PathBuf,
    pub identity: Vec<u8>,
}

impl Session {
    pub fn prepare(o: &Options, file: &File, dir: &Path) -> Result<Self> {
        let meta = dir.symlink_metadata()?;
        if !meta.is_dir()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o777 != 0o700
        {
            return Err(Failure::new(
                "PERMISSION",
                "recovery directory must be a private, owned 0700 directory",
            ));
        }
        let dir = dir.canonicalize()?;
        let socket = dir.join("localnfs.rpc");
        // Commas are mount option separators. Whitespace and angle brackets
        // have special meaning in the Darwin local NFS source syntax.
        if socket.as_os_str().len() >= 104
            || !socket
                .as_os_str()
                .as_encoded_bytes()
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(b))
        {
            return Err(Failure::new(
                "INVALID",
                "use a short, simple local recovery directory path",
            ));
        }
        let st = file.metadata()?;
        let volume = match &o.source {
            Source::Image(_) => {
                let birth = st
                    .created()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(|_| Failure::new("INVALID", "missing image creation time"))?;
                format!(
                    "image/{}/{}/{}/{}",
                    st.dev(),
                    st.ino(),
                    birth.as_nanos(),
                    st.len()
                )
            }
            Source::Device(_) => format!(
                "media/{}/{}",
                o.media_id
                    .ok_or_else(|| Failure::new("INVALID", "--media-id required"))?,
                st.rdev()
            ),
            Source::Memory => {
                return Err(Failure::new("INVALID", "memory volume cannot be resumed"))
            }
        };
        let identity = format!(
            "v1/{volume}/{}/{}/{}/{}/{}",
            meta.dev(),
            meta.ino(),
            o.uid,
            o.gid,
            o.no_appledouble
        )
        .into_bytes();
        Ok(Self { dir, identity })
    }
}

fn entry(e: &RecoveryEntry) -> Value {
    // Strings preserve the 64-bit MFT reference even in JSON clients using doubles.
    json!({"parent":e.parent.to_string(), "name":e.name, "observed":e.observed.map(|n|n.to_string())})
}

pub async fn inspect(fs: NtfsVfs) -> Result<Value> {
    let result = async {
        let reports = fs.recovery_report().await?;
        let stats = fs.statfs().await?;
        let items: Vec<_> = reports
            .iter()
            .map(|r| {
                json!({
                    "intent": r.stream,
                    "source": r.source.to_string(),
                    "replaced": r.replaced.map(|n|n.to_string()),
                    "original": entry(&r.original),
                    "destination": r.destination.as_ref().map(entry),
                    "previous": r.previous.as_ref().map(entry),
                    "backup": r.backup.as_ref().map(entry)
                })
            })
            .collect();
        Ok::<_, Failure>(
            json!({"event":"recovery-report","version":1,"readOnly":true,
            "fsid":fs.capabilities().fsid.to_string(),"bytes":stats.total,
            "available":stats.available,"intents":items}),
        )
    }
    .await;
    // Never claim successful inspection before the read-only descriptor is closed.
    fs.unmount().await?;
    result
}

/// Explicit offline operations are limited to regular images and cannot be
/// combined with mount or supervisor arguments. Never follow a path on the
/// host or a symlink inside the image while resolving a metadata owner.
pub async fn offline(source: Source, operation: super::options::Offline) -> Result<()> {
    use super::options::Offline;
    use localnfs_ntfs::{MountOptions, RecoveryAction};
    use localnfs_vfs::{ExportFs, FileType};
    use std::{sync::Arc, time::Duration};
    let Source::Image(image) = source else {
        return Err(Failure::new("INVALID", "expected an image"));
    };
    let (export, path) = match operation {
        Offline::Deletes(log, out) => {
            let output = tokio::task::spawn_blocking(move || {
                match log {
                    Some(log) => NtfsVfs::recover_delete_copy_with_guard(
                        &image,
                        &log,
                        &out,
                        super::worker::confine_copy,
                    ),
                    None => NtfsVfs::recover_portable_copy_with_guard(
                        &image,
                        &out,
                        super::worker::confine_copy,
                    ),
                }
                .map(|()| out)
            })
            .await?
            .map_err(|e| Failure::new(e.code(), e.to_string()))?;
            super::emit(
                true,
                json!({"event":"delete-recovery-copy","output":output,"dirty":true}),
            )?;
            return Ok(());
        }
        Offline::Recover(out) => {
            let (out, outcomes) = tokio::task::spawn_blocking(move || {
                NtfsVfs::recover_copy_with_guard(&image, &out, super::worker::confine_copy)
                    .map(|res| (out, res))
            })
            .await?
            .map_err(|e| Failure::new(e.code(), e.to_string()))?;
            let items:Vec<_> = outcomes.iter().map(|outcome| json!({
                "intent":outcome.stream,
                "action":match outcome.action {RecoveryAction::RolledBack => "rolled-back",RecoveryAction::Completed => "completed"},
                "preserved":outcome.preserved.as_ref().map(entry)
            })).collect();
            super::emit(
                true,
                json!({"event":"recovery-copy","output":out,"dirty":true,"intents":items}),
            )?;
            return Ok(());
        }
        Offline::Import(path) => (false, path),
        Offline::Export(path) => (true, path),
    };
    let volume = tokio::task::spawn_blocking(move || {
        let file = super::macos::open_source(&Source::Image(image), false, None)?;
        super::worker::confine_offline()?;
        NtfsVfs::mount_file(file, MountOptions::default())
            .map_err(|e| Failure::new(e.code(), e.to_string()))
    })
    .await??;
    let fs =
        ExportFs::new(Arc::new(volume), true, false, Duration::ZERO).with_legacy_appledouble(true);
    let result = async {
        let mut parent = fs.root_id();
        let mut components = path.split('/');
        let name = components
            .next_back()
            .ok_or_else(|| Failure::new("INVALID", "missing owner"))?;
        for component in components {
            parent = fs.lookup(parent, component).await?;
            if fs.getattr(parent).await?.file_type != FileType::Directory {
                return Err(Failure::new(
                    "INVALID",
                    "expected a directory inside the image",
                ));
            }
        }
        let id = fs.lookup(parent, name).await?;
        if !matches!(
            fs.getattr(id).await?.file_type,
            FileType::Regular | FileType::Directory
        ) {
            return Err(Failure::new("UNSUPPORTED", "unsupported metadata owner"));
        }
        let count = if export {
            fs.export_appledouble(parent, name).await
        } else {
            fs.import_appledouble(parent, name).await
        }
        .map_err(|e| match e {
            localnfs_vfs::VfsError::AlreadyExists => Failure::new(
                "CONFLICT",
                "different metadata already exists, preserve both versions",
            ),
            _ => e.into(),
        })?;
        Ok::<_, Failure>(count)
    }
    .await;
    let synced = fs.sync_volume().await;
    let closed = fs.unmount().await;
    synced?;
    closed?;
    let count = result?;
    super::emit(
        true,
        json!({"event":"appledouble","path":path,"operation":if export {"export"} else {"import"},"count":count}),
    )?;
    Ok(())
}
