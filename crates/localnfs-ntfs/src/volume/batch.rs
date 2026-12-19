// SPDX-License-Identifier: GPL-2.0-or-later
//! A batch is a single admitted serial operation. There is no success reply
//! for an individual file before the durable directory publication.
use super::*;
use std::collections::HashSet;

impl Volume {
    pub(crate) fn publish(
        &mut self,
        parent: FileId,
        name: &str,
        files: &[(String, Vec<u8>)],
    ) -> VfsResult<FileId> {
        let mut keys = HashSet::with_capacity(files.len());
        for (component, _) in files {
            if !keys.insert(self.key(component)) {
                return Err(VfsError::AlreadyExists);
            }
        }
        let check_dest = |candidate: &str| -> VfsResult<()> {
            self.vacant(parent, candidate)?;
            let companion = format!("._{candidate}");
            if validate_name(&companion).is_ok() {
                self.vacant(parent, &companion)?;
            }
            Ok(())
        };
        check_dest(name)?;
        let mut random = [0u8; 16];
        // SAFETY: arc4random_buf initializes exactly this live stack buffer.
        unsafe { libc::arc4random_buf(random.as_mut_ptr().cast(), random.len()) };
        let stage = format!(".localnfs-batch-{:032x}", u128::from_ne_bytes(random));
        check_dest(&stage)?;
        let dir = self.create(parent, &stage, true, 0o700, "", None)?;
        for (component, data) in files {
            let id = self.create(dir, component, false, 0o600, "", None)?;
            if !data.is_empty() && self.write(id, 0, data)? as usize != data.len() {
                return Err(VfsError::Io("short batch write".into()));
            }
            let (readback, eof) = self.read(id, 0, data.len() as u32 + 1)?;
            if !eof || readback != *data {
                return Err(VfsError::Io("batch readback failed".into()));
            }
        }
        self.sync(None)?;
        check_dest(name)?;
        self.verify_link(dir, parent, &stage)?;
        self.rename(parent, &stage, parent, name)?;
        self.verify_link(dir, parent, name)?;
        Ok(dir)
    }
}
