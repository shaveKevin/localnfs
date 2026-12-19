//! Recovery never reconstructs an OwnedIntent. A CRC-valid record is only a
//! hypothesis. Validate every affected slot and its aliases before any edit,
//! and never unlink an object without a second verified name for that object.
use super::*;
use std::{
    collections::HashSet,
    fs,
    io::{Read, Seek, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const MAX_SCANNED_ENTRIES: usize = 4_194_304;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryAction {
    /// The original name survived. Restore the original spelling and target.
    RolledBack,
    /// The original name disappeared and the new state was verified.
    Completed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryOutcome {
    pub stream: String,
    pub action: RecoveryAction,
    /// A visible root link to the replaced or deleted object, if still available.
    pub preserved: Option<RecoveryEntry>,
}

// At most five slots per record, including the optional salvage name.
struct Slot {
    before: RecoveryEntry,
    after: Option<FileId>,
}

struct Plan {
    report: RecoveryReport,
    bytes: Vec<u8>,
    outcome: RecoveryOutcome,
    slots: Vec<Slot>,
}

impl Volume {
    fn plan(&self, stream: String) -> VfsResult<Plan> {
        let bytes = self.read_intent(&stream)?;
        let r = self.parse_intent(stream, &bytes)?;
        let old = r.original.observed == Some(r.source);
        let dest = r.destination.as_ref();
        let prev = r.previous.as_ref();
        let new = dest.and_then(|e| e.observed);
        let previous = prev.and_then(|e| e.observed);
        let saved = r.backup.as_ref().and_then(|e| e.observed);
        let same = prev.zip(dest).is_some_and(|(a, b)| a.name == b.name);
        let published = new == Some(r.source);
        let intact = previous.is_some() && previous == r.replaced;

        // With identical spellings the old and new lookups see the same slot.
        // A different spelling, even if equivalent under $UpCase, is distinct.
        if (!old && r.original.observed.is_some())
            || (new.is_some() && !published && !(same && intact))
            || (previous.is_some() && !intact && !(same && published))
            || (intact && published)
            || (!old && dest.is_some() && !published)
            || (old && prev.is_some() && !intact && saved.is_none())
        {
            return Err(corrupt());
        }

        // The two names of a case-only move may share a folded key. An
        // independent replacement, private link or salvage name may not.
        let mut keys = HashSet::new();
        keys.insert((r.original.parent, self.key(&r.original.name)));
        if let Some(e) = dest {
            if !keys.insert((e.parent, self.key(&e.name))) && prev.is_some() {
                return Err(corrupt());
            }
        }
        if let Some(e) = &r.backup {
            if !keys.insert((e.parent, self.key(&e.name))) {
                return Err(corrupt());
            }
        }

        // A released object may no longer have an MFT record. Every object
        // we will touch must have a verified, live reference.
        let source_dir = if old || published || (dest.is_none() && saved.is_some()) {
            let dir = self.stat(r.source)?.file_type == FileType::Directory;
            if dir && dest.is_none() {
                check(unsafe { rn_check_empty(self.raw, r.source) })?;
            }
            dir
        } else {
            false
        };
        if let Some(id) = r.replaced.filter(|_| intact || saved.is_some()) {
            let dir = self.stat(id)?.file_type == FileType::Directory;
            if dir != source_dir {
                return Err(corrupt());
            }
            if dir {
                check(unsafe { rn_check_empty(self.raw, id) })?;
            }
        }

        let mut slots = vec![Slot {
            before: r.original.clone(),
            after: r.original.observed,
        }];
        if let Some(e) = dest {
            slots.push(Slot {
                before: e.clone(),
                after: if !old {
                    Some(r.source)
                } else if same {
                    r.replaced
                } else {
                    None
                },
            });
        }
        if let Some(e) = prev.filter(|_| !same) {
            slots.push(Slot {
                before: e.clone(),
                after: r.replaced.filter(|_| old),
            });
        }
        if let Some(e) = &r.backup {
            slots.push(Slot {
                before: e.clone(),
                after: None,
            });
        }
        let preserved = if !old && saved.is_some() {
            let name = format!("LocalNFS-recovered-{}", &r.stream[PREFIX.len()..]);
            if !keys.insert((self.root, self.key(&name))) {
                return Err(corrupt());
            }
            let mut entry = self.observe(self.root, &name)?;
            if entry.observed.is_some() {
                return Err(corrupt());
            }
            slots.push(Slot {
                before: entry.clone(),
                after: saved,
            });
            entry.observed = saved;
            Some(entry)
        } else {
            None
        };
        let outcome = RecoveryOutcome {
            stream: r.stream.clone(),
            action: if old {
                RecoveryAction::RolledBack
            } else {
                RecoveryAction::Completed
            },
            preserved,
        };
        Ok(Plan {
            report: r,
            bytes,
            outcome,
            slots,
        })
    }

    // Check exact lookups in both directions and independently enumerate each
    // affected directory once. Refuse deleted parents, overlapping operations,
    // unexpected equivalent names, DOS aliases and duplicate index entries.
    fn verify_namespace(&self, plans: &[Plan], finished: bool) -> VfsResult<()> {
        let mut records = HashSet::new();
        let mut directories = HashMap::<_, HashMap<_, (usize, Vec<_>)>>::new();
        let mft = |id: FileId| id & 0xffff_ffff_ffff;
        for (ordinal, plan) in plans.iter().enumerate() {
            for id in [Some(plan.report.source), plan.report.replaced]
                .into_iter()
                .flatten()
            {
                if !records.insert(mft(id)) {
                    return Err(corrupt());
                }
            }
            for slot in &plan.slots {
                let entry = &slot.before;
                let expected = if finished { slot.after } else { entry.observed };
                if self.observe(entry.parent, &entry.name)?.observed != expected {
                    return Err(corrupt());
                }
                let key = self.key(&entry.name);
                let names = directories.entry(entry.parent).or_default();
                let (owner, live) = names.entry(key).or_insert((ordinal, Vec::new()));
                if *owner != ordinal {
                    return Err(corrupt());
                }
                if let Some(id) = expected {
                    live.push((entry.name.as_str(), id));
                }
            }
        }
        let mut remaining = MAX_SCANNED_ENTRIES;
        for (parent, mut names) in directories {
            if records.contains(&mft(parent)) {
                return Err(corrupt());
            }
            self.visit(parent, false, |name, id, _, dos| {
                remaining = remaining.checked_sub(1).ok_or(VfsError::Unsupported)?;
                if dos && records.contains(&mft(id)) {
                    return Err(corrupt());
                }
                if let Some((_, live)) = names.get_mut(&self.key(name)) {
                    let idx = live
                        .iter()
                        .position(|pair| *pair == (name, id))
                        .ok_or_else(corrupt)?;
                    live.swap_remove(idx);
                }
                Ok(false)
            })?;
            if names.values().any(|(_, live)| !live.is_empty()) {
                return Err(corrupt());
            }
        }
        Ok(())
    }

    fn drop_duplicate(
        &self,
        id: FileId,
        remove: &RecoveryEntry,
        keep: &RecoveryEntry,
    ) -> VfsResult<()> {
        self.verify_link(id, keep.parent, &keep.name)?;
        self.unlink(id, remove.parent, &remove.name)?;
        self.barrier("recover_unlink")?;
        self.verify_link(id, keep.parent, &keep.name)
    }

    fn apply_plan(&self, plan: &Plan) -> VfsResult<()> {
        let r = &plan.report;
        if self.read_intent(&r.stream)? != plan.bytes {
            return Err(corrupt());
        }
        let rollback = plan.outcome.action == RecoveryAction::RolledBack;
        if let Some(new) = r
            .destination
            .as_ref()
            .filter(|e| rollback && e.observed == Some(r.source))
        {
            self.drop_duplicate(r.source, new, &r.original)?;
        }
        if let Some(backup) = r.backup.as_ref().filter(|b| b.observed.is_some()) {
            let id = r.replaced.unwrap_or(r.source);
            let keep = if rollback {
                r.previous.as_ref().unwrap_or(&r.original)
            } else {
                plan.outcome.preserved.as_ref().ok_or_else(corrupt)?
            };
            if !rollback || keep.observed != Some(id) {
                self.verify_link(id, backup.parent, &backup.name)?;
                // The bounded preflight ruled out folded aliases and other
                // plans touching this key. Recheck the exact slot after any
                // removal above without building a second directory index.
                if self.exact(keep.parent, &keep.name) != Err(VfsError::NotFound) {
                    return Err(corrupt());
                }
                self.add_link(id, keep.parent, &keep.name)?;
                self.barrier("recover_link")?;
            }
            self.drop_duplicate(id, backup, keep)?;
        }
        for slot in &plan.slots {
            if self
                .observe(slot.before.parent, &slot.before.name)?
                .observed
                != slot.after
            {
                return Err(corrupt());
            }
        }
        self.remove_verified_intent(&r.stream, &plan.bytes)
    }
}

fn recovery_error(error: VfsError) -> MountError {
    MountError(
        "RECOVERY",
        format!("cannot verify or resolve namespace intents ({error})"),
    )
}

// Work on a random sibling. A failed or interrupted recovery must never
// publish a partial result at the requested output name. Avoid reopening a
// path for writes, including when switching the NTFS parser to read-only.
struct Staging {
    path: PathBuf,
    file: File,
}

impl Staging {
    fn new(output: &Path) -> Result<Self, MountError> {
        if output.file_name().is_none()
            || !matches!(output.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
        {
            return Err(MountError(
                "INVALID",
                "expected a new recovery output path".into(),
            ));
        }
        let mut nonce = [0u8; 16];
        unsafe { libc::arc4random_buf(nonce.as_mut_ptr().cast(), nonce.len()) };
        let path = output.with_file_name(format!(
            ".localnfs-recovery-{:032x}.tmp",
            u128::from_le_bytes(nonce)
        ));
        let file = File::options()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?;
        let stage = Self { path, file };
        stage.check_identity().map_err(|error| {
            MountError("IO", format!("cannot verify staging identity: {error}"))
        })?;
        Ok(stage)
    }

    fn check_identity(&self) -> io::Result<()> {
        let opened = self.file.metadata()?;
        let current = self.path.symlink_metadata()?;
        if !opened.is_file()
            || opened.nlink() != 1
            || opened.mode() & 0o777 != 0o600
            || (opened.dev(), opened.ino()) != (current.dev(), current.ino())
        {
            return Err(io::Error::other("recovery staging file changed"));
        }
        Ok(())
    }

    fn copy(&mut self, source: &mut File) -> io::Result<()> {
        let initial = source.metadata()?;
        let mut remaining = initial.len();
        let mut buffer = vec![0; 1024 * 1024];
        while remaining > 0 {
            let n = remaining.min(buffer.len() as u64) as usize;
            let bytes = &mut buffer[..n];
            source.read_exact(bytes)?;
            // Preserve long zero runs in sparse images without allocating
            // their full logical length on the host filesystem.
            if bytes.iter().all(|&b| b == 0) {
                self.file.seek_relative(n as i64)?;
            } else {
                self.file.write_all(bytes)?;
            }
            remaining -= n as u64;
        }
        let after = source.metadata()?;
        if initial.len() != after.len()
            || initial.modified()? != after.modified()?
            || (initial.ctime(), initial.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
        {
            return Err(io::Error::other("source changed during recovery copy"));
        }
        self.file.set_len(initial.len())?;
        self.file.sync_all()?;
        self.check_identity()
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if let (Ok(opened), Ok(current)) = (self.file.metadata(), self.path.symlink_metadata()) {
            if (opened.dev(), opened.ino()) == (current.dev(), current.ino()) {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

pub(crate) fn recover_copy(
    source: &Path,
    delete_log: Option<&Path>,
    portable: bool,
    output: &Path,
    guard: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> Result<Vec<RecoveryOutcome>, MountError> {
    let original = source.symlink_metadata()?;
    if !original.is_file() {
        return Err(MountError(
            "INVALID",
            "expected a regular source image".into(),
        ));
    }
    let input = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(source)?;
    let opened = input.metadata()?;
    if !opened.is_file() || (original.dev(), original.ino()) != (opened.dev(), opened.ino()) {
        return Err(MountError(
            "INVALID",
            "source image identity changed".into(),
        ));
    }
    if unsafe { libc::flock(input.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut input = VolumeLock(input);
    let log = delete_log
        .map(|path| -> io::Result<File> {
            let meta = path.symlink_metadata()?;
            if !meta.is_file()
                || meta.uid() != unsafe { libc::geteuid() }
                || meta.len() == 0
                || meta.mode() & 0o077 != 0
                || meta.nlink() != 1
                || (meta.dev(), meta.ino()) == (opened.dev(), opened.ino())
            {
                return Err(io::Error::other("expected a private nonempty log file"));
            }
            let f = File::options()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
                .open(path)?;
            let actual = f.metadata()?;
            if (meta.dev(), meta.ino()) != (actual.dev(), actual.ino()) {
                return Err(io::Error::other("journal identity changed"));
            }
            Ok(f)
        })
        .transpose()?;
    // Use the same resolved parent for every subsequent metadata check and
    // publication. A confined caller may disallow resolving /var or /tmp.
    let leaf = output
        .file_name()
        .ok_or_else(|| MountError("INVALID", "missing recovery output name".into()))?;
    if !output
        .as_os_str()
        .as_encoded_bytes()
        .ends_with(leaf.as_encoded_bytes())
    {
        return Err(MountError("INVALID", "expected a file name".into()));
    }
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let resolved = parent.join(leaf);
    let output = resolved.as_path();
    let mut stage = Staging::new(output)?;
    stage.copy(&mut input.0)?;
    guard(&stage.path, output).map_err(|error| MountError("ISOLATION", error.to_string()))?;
    stage
        .check_identity()
        .map_err(|error| MountError("IO", format!("cannot verify staging identity: {error}")))?;

    let outcomes = if portable || log.is_some() {
        recover_deletes(&stage, log)?;
        Vec::new()
    } else {
        recover_intents(&stage)?
    };
    stage
        .check_identity()
        .map_err(|error| MountError("IO", format!("cannot verify staging identity: {error}")))?;
    // Atomic no-replace publication on the same filesystem. Drop removes only
    // our staging name. A concurrent creator wins without being overwritten.
    fs::hard_link(&stage.path, output).map_err(|error| {
        let e = MountError::from(error);
        MountError(
            e.0,
            format!("cannot publish verified recovery copy: {}", e.1),
        )
    })?;
    Ok(outcomes)
}

// Never follow a symlink, repair the original, or publish a recovery
// result based solely on host log checksums. Verify the dirty NTFS view
// first, then verify the staged image again with no log attached.
fn recover_deletes(stage: &Staging, log: Option<File>) -> Result<(), MountError> {
    let options = MountOptions {
        read_only: true,
        ..Default::default()
    };
    let mut protected = match log {
        Some(log) => Volume::with_log(stage.file.try_clone()?, options, log)?,
        None => Volume::managed(stage.file.try_clone()?, options, None, false)?,
    };
    let root = protected.root;
    let fsid = protected.caps.fsid;
    if !protected
        .intent_streams()
        .map_err(recovery_error)?
        .is_empty()
    {
        return Err(recovery_error(corrupt()));
    }
    protected.shutdown().map_err(recovery_error)?;
    let handle = protected
        ._journal
        .take()
        .ok_or_else(|| recovery_error(corrupt()))?;
    drop(protected);
    stage.check_identity()?;
    handle.materialize(&stage.file)?;
    let mut raw = Volume::mount(stage.file.try_clone()?, options)?;
    if raw.root != root
        || raw.caps.fsid != fsid
        || !raw.intent_streams().map_err(recovery_error)?.is_empty()
    {
        return Err(recovery_error(corrupt()));
    }
    check_tree(&raw).map_err(recovery_error)?;
    raw.shutdown().map_err(recovery_error)
}

fn check_tree(vol: &Volume) -> VfsResult<()> {
    let mut todo = vec![vol.root];
    let mut seen = HashSet::new();
    let mut budget = MAX_SCANNED_ENTRIES;
    while let Some(parent) = todo.pop() {
        if !seen.insert(parent) {
            return Err(corrupt());
        }
        let mut children = Vec::new();
        vol.visit(parent, false, |_, id, _, dos| {
            budget = budget.checked_sub(1).ok_or(VfsError::Unsupported)?;
            if !dos {
                children.push(id);
            }
            Ok(false)
        })?;
        for child in children {
            if vol.stat(child)?.file_type == FileType::Directory {
                todo.push(child);
            }
        }
    }
    Ok(())
}

fn recover_intents(stage: &Staging) -> Result<Vec<RecoveryOutcome>, MountError> {
    let mut copy = Volume::mount_inner(stage.file.try_clone()?, MountOptions::default(), true)?;
    let streams = copy.intent_streams().map_err(recovery_error)?;
    if streams.is_empty() {
        return Err(MountError(
            "NO_INTENT",
            "no interrupted namespace operation to recover".into(),
        ));
    }
    let plans = streams
        .into_iter()
        .map(|name| copy.plan(name))
        .collect::<VfsResult<Vec<_>>>()
        .map_err(recovery_error)?;
    copy.verify_namespace(&plans, false)
        .map_err(recovery_error)?;
    for plan in &plans {
        copy.apply_plan(plan).map_err(recovery_error)?;
    }
    copy.shutdown().map_err(recovery_error)?;
    stage.file.sync_all()?;

    let mut verify = Volume::mount(
        stage.file.try_clone()?,
        MountOptions {
            read_only: true,
            ..Default::default()
        },
    )?;
    if verify.root != copy.root
        || verify.caps.fsid != copy.caps.fsid
        || !verify.intent_streams().map_err(recovery_error)?.is_empty()
    {
        return Err(recovery_error(corrupt()));
    }
    verify
        .verify_namespace(&plans, true)
        .map_err(recovery_error)?;
    verify.shutdown().map_err(recovery_error)?;
    Ok(plans.into_iter().map(|p| p.outcome).collect())
}
