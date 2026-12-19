//! Group commit only for requests that have already been admitted. No
//! timer, read ahead of client intent, or reply before the common fence.
use super::*;
use std::time::Instant;

// At most one already-admitted queue. Never delay a single client to
// gather a second request or cross a flush/unmount job.
const LIMIT: usize = 16;

pub(super) struct Request {
    parent: FileId,
    name: String,
    reply: oneshot::Sender<VfsResult<RemoveScope>>,
    queued: Option<Instant>,
}

impl Request {
    pub(super) fn new(
        parent: FileId,
        name: &str,
    ) -> (Self, oneshot::Receiver<VfsResult<RemoveScope>>) {
        let (reply, rx) = oneshot::channel();
        let queued =
            tracing::enabled!(target: "localnfs_perf", tracing::Level::TRACE).then(Instant::now);
        (
            Self {
                parent,
                name: name.into(),
                reply,
                queued,
            },
            rx,
        )
    }
}

// Never cross a parent change, another job (including flush/unmount),
// or the recovery protocol. A lookahead job stays first in line.
pub(super) fn run(
    first: Request,
    v: &mut Volume,
    rx: &mut mpsc::Receiver<Job>,
    hot: &hot::Hot,
) -> Option<Job> {
    let sample = first
        .queued
        .map(|t| (t.elapsed(), v.stats(), Instant::now()));
    let parent = first.parent;
    let mut next = None;
    let mut done = Vec::with_capacity(if rx.is_empty() { 1 } else { LIMIT });
    let mut direct = 0;
    let mut current = first;
    loop {
        let result = if v.failed {
            Err(VfsError::Io(
                "previous volume failure, close and inspect read-only".into(),
            ))
        } else if done.is_empty() && rx.is_empty() {
            Ok(None)
        } else {
            v.try_group_remove(parent, &current.name)
        };
        match result {
            Ok(Some(scope)) => {
                direct += 1;
                done.push((current, Ok(scope)));
                #[cfg(test)]
                crate::crash::after_sync("delete_unfenced");
            }
            Ok(None) if !done.is_empty() => {
                next = Some(Job::Remove(current));
                break;
            }
            other => {
                let result = match other {
                    Ok(_) => v.remove(parent, &current.name),
                    Err(e) => Err(e),
                };
                if matches!(result, Err(VfsError::Io(_))) {
                    v.failed = true;
                }
                done.push((current, result));
                break;
            }
        }
        if done.len() == LIMIT {
            break;
        }
        match rx.try_recv() {
            Ok(Job::Remove(request)) if request.parent == parent => current = request,
            job => {
                next = job.ok();
                break;
            }
        }
    }
    // A slow-path operation already performed its own barriers. Direct
    // removes have no writeback pending in user space, but the device
    // must still see the ordered writes before *any* success is sent.
    if direct > 0 && !v.failed && fence(v, direct).is_err() {
        v.failed = true;
    }
    if v.failed {
        hot.disable();
    }
    if let Some((wait, before, began)) = sample {
        let after = v.stats();
        tracing::trace!(target: "localnfs_perf",
            queue_us = wait.as_micros() as u64,
            worker_us = began.elapsed().as_micros() as u64,
            read_bytes = after.read_bytes.wrapping_sub(before.read_bytes),
            write_bytes = after.write_bytes.wrapping_sub(before.write_bytes),
            barriers = after.barriers.wrapping_sub(before.barriers),
            barrier_us = after.barrier_ns.wrapping_sub(before.barrier_ns) / 1000,
            removes = done.len(), "worker");
    }
    for (req, mut result) in done {
        if v.failed && result.is_ok() {
            result = Err(VfsError::Io(
                "delete commit failed; inspect volume read-only".into(),
            ));
        }
        hot.finish();
        let _ = req.reply.send(result);
    }
    next
}

fn fence(v: &Volume, count: usize) -> VfsResult<()> {
    #[cfg(test)]
    crate::crash::before_sync("delete_commit")?;
    #[cfg(test)]
    crate::crash::after_sync("delete_before_flush");
    if count > 1 {
        // Coalesced groups also flush the drive cache before acknowledgement.
        v.sync(None)?;
    } else {
        v.sync_ordered(None)?;
    }
    #[cfg(test)]
    crate::crash::after_sync("delete_commit");
    Ok(())
}
