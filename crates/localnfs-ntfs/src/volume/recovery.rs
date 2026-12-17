//! A root data stream records *intent*, never a replay command. Only the
//! worker that created it owns the in-memory token used for live cleanup.
//! Offline resolution has its own preflight and only runs on a new image.
mod offline;
use super::*;
pub(crate) use offline::recover_copy;
pub use offline::{RecoveryAction, RecoveryOutcome};

const PREFIX: &str = "LocalNFS.intent.";
const MAGIC: &[u8; 8] = b"RN4INT\0\x01";
// Three UTF-8 components of <= 255 UTF-16 code units, plus fixed header.
const MAX_RECORD: usize = 2400;
const MAX_REPORTS: usize = 1024;

/// One exact-spelling lookup. IDs include the NTFS sequence number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryEntry {
    pub parent: FileId,
    pub name: String,
    /// None also covers a deleted parent, e.g. after open-unlink.
    pub observed: Option<FileId>,
}

/// Unauthenticated on-disk evidence. Never sufficient to authorize writes.
/// A later operation may have reused either user-visible name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Named data stream on the root directory.
    pub stream: String,
    pub source: FileId,
    pub replaced: Option<FileId>,
    pub original: RecoveryEntry,
    /// None for a deletion, including open-unlink.
    pub destination: Option<RecoveryEntry>,
    /// Spelling of the replaced entry before the rename.
    pub previous: Option<RecoveryEntry>,
    /// Expected to refer to `replaced` on replace, or `source` on unlink.
    pub backup: Option<RecoveryEntry>,
}

// Distinct from RecoveryReport. Never constructed by parsing disk contents.
pub(super) struct OwnedIntent {
    stream: String,
    bytes: Vec<u8>,
    pub(super) backup: Option<String>,
}

fn corrupt() -> VfsError {
    VfsError::Io("invalid or inconsistent NTFS namespace intent".into())
}

// CRC-32/ISO-HDLC detects torn/accidental edits. It is not a signature.
fn checksum(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

fn backup_name(nonce: u128) -> String {
    format!(".localnfs-rename-{nonce:032x}")
}

fn stream_name(nonce: u128) -> String {
    format!("{PREFIX}{nonce:032x}")
}

fn reference(id: u64) -> bool {
    id >> 48 != 0 && id & 0xffff_ffff_ffff >= 16
}

impl Volume {
    pub(super) fn intent_streams(&self) -> VfsResult<Vec<String>> {
        let mut names = Vec::new();
        self.visit(self.root, true, |name, _, _, _| {
            if name
                .get(..PREFIX.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(PREFIX))
            {
                if names.len() == MAX_REPORTS {
                    return Err(corrupt());
                }
                names.push(name.to_owned());
            }
            Ok(false)
        })?;
        names.sort_unstable();
        if names.windows(2).any(|w| w[0] == w[1]) {
            return Err(corrupt());
        }
        Ok(names)
    }

    pub(super) fn verify_link(&self, id: FileId, parent: FileId, name: &str) -> VfsResult<()> {
        let name = Name::new(name)?;
        check(unsafe { rn_verify_link(self.raw, id, parent, &name) })
    }

    fn observe(&self, parent: FileId, name: &str) -> VfsResult<RecoveryEntry> {
        validate_name(name).map_err(|_| corrupt())?;
        if parent != self.root && !reference(parent) {
            return Err(corrupt());
        }
        let observed = match self.exact(parent, name) {
            Ok(id) => {
                self.verify_link(id, parent, name)?;
                Some(id)
            }
            Err(VfsError::NotFound) => None,
            Err(VfsError::Stale) if parent != self.root => None,
            Err(e) => return Err(e),
        };
        Ok(RecoveryEntry {
            parent,
            name: name.to_owned(),
            observed,
        })
    }

    fn read_intent(&self, stream: &str) -> VfsResult<Vec<u8>> {
        let mut name = Name::new(stream)?;
        let mut bytes = vec![0; MAX_RECORD];
        let mut len = 0;
        check(unsafe {
            rn_get_stream(
                self.raw,
                self.root,
                &mut name,
                bytes.as_mut_ptr(),
                MAX_RECORD as u32,
                &mut len,
            )
        })?;
        bytes.truncate(len as usize);
        Ok(bytes)
    }

    pub(crate) fn recovery_report(&self) -> VfsResult<Vec<RecoveryReport>> {
        self.intent_streams()?
            .into_iter()
            .map(|stream| {
                let bytes = self.read_intent(&stream)?;
                self.parse_intent(stream, &bytes)
            })
            .collect()
    }

    fn parse_intent(&self, stream: String, bytes: &[u8]) -> VfsResult<RecoveryReport> {
        if bytes.len() < 72 + 4 {
            return Err(corrupt());
        }
        let (record, crc) = bytes.split_at(bytes.len() - 4);
        if crc != checksum(record).to_le_bytes() || &record[..8] != MAGIC {
            return Err(corrupt());
        }
        // Fixed header bounds checked above.
        let field =
            |offset: usize| u64::from_le_bytes(record[offset..offset + 8].try_into().unwrap());
        let nonce = u128::from_le_bytes(record[24..40].try_into().unwrap());
        let (source, from, to, dst) = (field(40), field(48), field(56), field(64));
        let [old, new, previous] = std::str::from_utf8(&record[72..])
            .map_err(|_| corrupt())?
            .split('\0')
            .collect::<Vec<_>>()
            .try_into()
            .map_err(|_| corrupt())?;
        if field(8) != self.caps.fsid
            || field(16) != self.root
            || stream != stream_name(nonce)
            || !reference(source)
            || source == dst
            || source == from
            || source == to
            || (from == to && old == new)
            || (dst != 0 && (!reference(dst) || dst == to || self.key(previous) != self.key(new)))
            || (to == 0) != new.is_empty()
            || (dst == 0) != previous.is_empty()
            || (to == 0 && dst != 0)
            || (to != 0 && destination(new).is_err())
        {
            return Err(corrupt());
        }
        let backup = if to == 0 || dst != 0 {
            let entry = self.observe(self.root, &backup_name(nonce))?;
            if entry
                .observed
                .is_some_and(|id| id != if to == 0 { source } else { dst })
            {
                return Err(corrupt());
            }
            Some(entry)
        } else {
            None
        };
        Ok(RecoveryReport {
            stream,
            source,
            replaced: (dst != 0).then_some(dst),
            original: self.observe(from, old)?,
            destination: (to != 0).then(|| self.observe(to, new)).transpose()?,
            previous: (dst != 0).then(|| self.observe(to, previous)).transpose()?,
            backup,
        })
    }

    pub(super) fn begin(
        &mut self,
        source: u64,
        from: u64,
        old: &str,
        to: u64,
        new: &str,
        replaced: Option<&(u64, String)>,
    ) -> VfsResult<OwnedIntent> {
        if self.open_files.len() >= MAX_REPORTS
            && self
                .open_files
                .values()
                .filter(|f| f.retained.is_some())
                .count()
                >= MAX_REPORTS
        {
            return Err(VfsError::Busy);
        }
        let mut random = [0; 16];
        unsafe { libc::arc4random_buf(random.as_mut_ptr().cast(), random.len()) };
        let nonce = u128::from_le_bytes(random);
        let stream = stream_name(nonce);
        let backup = (to == 0 || replaced.is_some()).then(|| backup_name(nonce));
        if let Some(name) = &backup {
            self.vacant(self.root, name)?;
        }
        let (dst, previous) = replaced.map_or((0, ""), |(id, name)| (*id, name.as_str()));
        let mut bytes = Vec::from(*MAGIC);
        bytes.extend(self.caps.fsid.to_le_bytes());
        bytes.extend(self.root.to_le_bytes());
        bytes.extend(random);
        for id in [source, from, to, dst] {
            bytes.extend(id.to_le_bytes());
        }
        bytes.extend([old, new, previous].join("\0").as_bytes());
        bytes.extend(checksum(&bytes).to_le_bytes());
        let mut name = Name::new(&stream)?;
        // Until this job has explicitly committed or rolled back, no error
        // path (including panic/drop) may clean a marker or another backup.
        self.failed = true;
        check(unsafe {
            rn_create_intent(
                self.raw,
                self.root,
                &mut name,
                bytes.as_ptr(),
                bytes.len() as u32,
            )
        })?;
        self.barrier("intent")?;
        let owned = OwnedIntent {
            stream,
            bytes,
            backup,
        };
        self.verify_intent(&owned)?;
        Ok(owned)
    }

    pub(super) fn verify_intent(&self, owned: &OwnedIntent) -> VfsResult<()> {
        if self.read_intent(&owned.stream)? != owned.bytes {
            return Err(corrupt());
        }
        Ok(())
    }

    pub(super) fn complete(&mut self, owned: OwnedIntent) -> VfsResult<()> {
        self.remove_verified_intent(&owned.stream, &owned.bytes)?;
        self.failed = false;
        Ok(())
    }

    fn remove_verified_intent(&self, stream: &str, bytes: &[u8]) -> VfsResult<()> {
        if self.read_intent(stream)? != bytes {
            return Err(corrupt());
        }
        let mut name = Name::new(stream)?;
        check(unsafe { rn_remove_intent(self.raw, self.root, &mut name) })?;
        // Every earlier step is already ordered on the device. Losing only
        // this removal leaves the previous step's recoverable intent.
        self.trailing_barrier("complete")?;
        if self.read_intent(stream) != Err(VfsError::NotFound) {
            return Err(corrupt());
        }
        Ok(())
    }

    pub(super) fn trailing_barrier(&self, _step: &'static str) -> VfsResult<()> {
        #[cfg(test)]
        crate::crash::before_sync(_step)?;
        self.sync_writeback(None)?;
        #[cfg(test)]
        crate::crash::after_sync(_step);
        Ok(())
    }

    pub(super) fn barrier(&self, _step: &'static str) -> VfsResult<()> {
        #[cfg(test)]
        crate::crash::before_sync(_step)?;
        // Each step only needs to reach the media after the previous one.
        self.sync_step(None)?;
        #[cfg(test)]
        crate::crash::after_sync(_step);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        crash::common::{run, tool, Image},
        NtfsVfs,
    };

    #[tokio::test]
    async fn valid_record_on_a_clean_image_cannot_enable_recovery() {
        let img = Image::new();
        let fs = img.mount();
        let root = fs.root_id();
        let id = fs.create_file(root, "source", 0o644).await.unwrap();
        let serial = fs.capabilities().fsid;
        fs.unmount().await.unwrap();
        let mut data = Vec::from(*MAGIC);
        data.extend(serial.to_le_bytes());
        data.extend(root.to_le_bytes());
        data.extend(42u128.to_le_bytes());
        for field in [id, root, root, 0] {
            data.extend(field.to_le_bytes());
        }
        data.extend(b"source\0destination\0");
        data.extend(checksum(&data).to_le_bytes());
        let input = img.dir.join("record");
        std::fs::write(&input, data).unwrap();
        run(tool("ntfscp")
            .args(["-i", "-N", &stream_name(42)])
            .arg(&img.path)
            .arg(input)
            .arg("5"));
        let before = std::fs::read(&img.path).unwrap();
        let ro = img.ro();
        assert_eq!(ro.recovery_report().await.unwrap().len(), 1);
        ro.unmount().await.unwrap();
        let output = img.dir.join("out");
        assert_eq!(
            NtfsVfs::recover_copy(&img.path, &output)
                .unwrap_err()
                .code(),
            "DIRTY"
        );
        assert!(!output.exists());
        assert!(before == std::fs::read(&img.path).unwrap());
    }

    #[tokio::test]
    async fn missing_required_replacement_backup_is_never_guessed() {
        let img = Image::new();
        let fs = img.mount();
        let root = fs.root_id();
        let src = fs.create_file(root, "old", 0o644).await.unwrap();
        let dst = fs.create_file(root, "new", 0o644).await.unwrap();
        fs.link(dst, root, "survivor").await.unwrap();
        fs.call(move |v| {
            // Simulate a lost backup even though an unrelated link to the
            // same inode happens to survive. It must not authorize a restore.
            let owned = v.begin(
                src,
                root,
                "old",
                root,
                "new",
                Some(&(dst, "new".to_owned())),
            )?;
            v.backup(dst, &owned)?;
            v.unlink(dst, root, "new")?;
            v.unlink(dst, root, owned.backup.as_deref().unwrap())?;
            v.sync(None)
        })
        .await
        .unwrap();
        assert!(fs.unmount().await.is_err());
        let before = std::fs::read(&img.path).unwrap();
        let output = img.dir.join("out");
        assert_eq!(
            NtfsVfs::recover_copy(&img.path, &output)
                .unwrap_err()
                .code(),
            "RECOVERY"
        );
        assert!(!output.exists());
        assert!(before == std::fs::read(&img.path).unwrap());
    }

    #[tokio::test]
    async fn close_refuses_substituted_link_or_altered_intent() {
        for tamper in ["link", "checksum", "serial", "nonce"] {
            let img = Image::new();
            let fs = img.mount();
            let root = fs.root_id();
            let id = fs.create_file(root, "original", 0o644).await.unwrap();
            fs.write(id, 0, b"original").await.unwrap();
            fs.link(id, root, "keep").await.unwrap();
            let other = fs.create_file(root, "other", 0o644).await.unwrap();
            fs.write(other, 0, b"other").await.unwrap();
            fs.open(id, false).await.unwrap();
            fs.remove(root, "original").await.unwrap();
            // Simulate unexpected edits only on this private disposable image.
            let backup = fs
                .call(move |v| {
                    let report = v.recovery_report()?.pop().unwrap();
                    let backup = report.backup.unwrap().name;
                    if tamper == "link" {
                        v.unlink(id, root, &backup)?;
                        v.add_link(other, root, &backup)?;
                    } else {
                        let mut data = v.read_intent(&report.stream)?;
                        let end = data.len() - 4;
                        if tamper == "checksum" {
                            data[end] ^= 1;
                        } else {
                            data[if tamper == "nonce" { 24 } else { 8 }] ^= 1;
                            let crc = checksum(&data[..end]);
                            data[end..].copy_from_slice(&crc.to_le_bytes());
                        }
                        v.set(root, Name::new(&report.stream)?, Some(&data))?;
                    }
                    v.sync(None)?;
                    Ok(backup)
                })
                .await
                .unwrap();
            assert!(matches!(fs.close(id).await, Err(VfsError::Io(_))));
            assert!(matches!(fs.unmount().await, Err(VfsError::Io(_))));
            let before = std::fs::read(&img.path).unwrap();
            assert_eq!(
                NtfsVfs::mount(&img.path, Default::default())
                    .unwrap_err()
                    .code(),
                "DIRTY"
            );
            let ro = img.ro();
            assert!(matches!(ro.recovery_report().await, Err(VfsError::Io(_))));
            ro.unmount().await.unwrap();
            let output = img.dir.join("unsafe.raw");
            assert_eq!(
                NtfsVfs::recover_copy(&img.path, &output)
                    .unwrap_err()
                    .code(),
                "RECOVERY"
            );
            assert!(!output.exists());
            let cat = |entry: &str| {
                run(tool("ntfscat")
                    .arg("-f")
                    .arg(&img.path)
                    .arg(format!("/{entry}")))
            };
            assert_eq!(cat("keep"), b"original");
            assert_eq!(cat("other"), b"other");
            assert_eq!(
                cat(&backup),
                if tamper == "link" {
                    &b"other"[..]
                } else {
                    b"original"
                }
            );
            assert!(before == std::fs::read(&img.path).unwrap());
        }
    }
}
