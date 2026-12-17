//! Duplicate suppression for one running export. NFSv4.0 REMOVE and other
//! unsequenced calls carry no clientid. A private UNIX endpoint is dedicated
//! to one kernel mount for its lifetime. Also match the OS peer identity:
//! separate processes using the endpoint must not inherit each other's XIDs.
//! A remount or server reboot requires a fresh service, even with recovery.
//! TCP and unidentified peers get a new scope on every connection.
//!
//! This is a bounded retry window, not durable exactly-once execution. Compare
//! the complete original record (including AUTH_SYS, verifier and padding).
//! Never replay on a hash match alone. As on a single stream, a client must
//! not reuse an XID for an identical new call within the retry window.

use crate::{rpc::MAX_RECORD, MAX_CONNECTIONS, RECORD_TIMEOUT};
use bytes::Bytes;
use std::{
    collections::{HashMap, VecDeque},
    io,
    sync::Mutex,
    time::Instant,
};
use tokio::sync::oneshot;
use tracing::debug;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Scope {
    Local {
        uid: u32,
        gid: u32,
        pid: libc::pid_t,
    },
    Connection(u64),
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Key {
    scope: Scope,
    uid: u32,
    xid: u32,
}

struct Reply {
    call: Bytes,
    response: Bytes,
}

#[derive(Default)]
struct Bucket<const BYTES: usize, const ENTRIES: usize> {
    replies: HashMap<Key, Reply>,
    order: VecDeque<(Key, Instant)>,
    bytes: usize,
}

impl<const BYTES: usize, const ENTRIES: usize> Bucket<BYTES, ENTRIES> {
    fn remove(&mut self, key: Key) {
        let old = self.replies.remove(&key).unwrap();
        self.bytes -= old.call.len() + old.response.len();
    }

    fn evict_oldest(&mut self) {
        let (oldest, _) = self.order.pop_front().unwrap();
        self.remove(oldest);
    }

    fn expire(&mut self, now: Instant) {
        while self
            .order
            .front()
            .is_some_and(|(_, when)| now.duration_since(*when) >= RECORD_TIMEOUT)
        {
            self.evict_oldest();
        }
    }

    fn lookup(&mut self, key: Key, call: &[u8]) -> Option<Bytes> {
        let reply = self.replies.get(&key)?;
        if reply.call == call {
            return Some(reply.response.clone());
        }
        // A different call reusing this XID retires the old result, even
        // when the new call is read-only or belongs in the other bucket.
        self.order.retain(|(k, _)| *k != key);
        self.remove(key);
        None
    }

    fn insert(&mut self, key: Key, call: Bytes, response: Bytes) {
        let size = call.len() + response.len();
        if size > BYTES {
            return;
        }
        while self.order.len() >= ENTRIES || self.bytes + size > BYTES {
            self.evict_oldest();
        }
        self.bytes += size;
        self.order.push_back((key, Instant::now()));
        self.replies.insert(key, Reply { call, response });
    }
}

// Keep typical namespace operations in a separate FIFO from large WRITEs.
// Use the combined wire size so a mixed COMPOUND with a large READ also
// goes to the bulk FIFO. Even a maximum-size call and reply fit there.
const SMALL: usize = 16 * 1024;
#[derive(Default)]
struct Cache {
    small: Bucket<{ 2 * 1024 * 1024 }, 2048>,
    bulk: Bucket<{ 2 * MAX_RECORD }, 128>,
    pending: HashMap<Key, Pending>,
}

// At most MAX_CONNECTIONS records are being dispatched, one per connection.
// Share the input buffer with dispatch; allocate channels only on contention.
struct Pending {
    call: Bytes,
    waiters: Vec<oneshot::Sender<Option<Bytes>>>,
}

#[derive(Default)]
pub(crate) struct Replies(Mutex<Cache>);

pub(crate) enum Attempt<'a> {
    Replay(Bytes),
    Execute(Reservation<'a>),
}

impl Replies {
    // Register a miss atomically with lookup, but never hold the cache lock
    // across VFS work, the NFS state lock or socket I/O.
    pub(crate) async fn begin(
        &self,
        scope: Scope,
        uid: u32,
        xid: u32,
        call: &Bytes,
    ) -> io::Result<Attempt<'_>> {
        let key = Key { scope, uid, xid };
        loop {
            let (identical, rx) = {
                let mut cache = self.0.lock().unwrap();
                let now = Instant::now();
                cache.small.expire(now);
                cache.bulk.expire(now);
                if let Some(pending) = cache.pending.get_mut(&key) {
                    // A cancelled waiter can free a connection slot before
                    // the original call finishes. Reclaim its sender too.
                    pending.waiters.retain(|tx| !tx.is_closed());
                    if pending.waiters.len() >= MAX_CONNECTIONS - 1 {
                        return Err(io::ErrorKind::WouldBlock.into());
                    }
                    let (tx, rx) = oneshot::channel();
                    pending.waiters.push(tx);
                    (pending.call == *call, rx)
                } else if let Some(reply) = cache
                    .small
                    .lookup(key, call)
                    .or_else(|| cache.bulk.lookup(key, call))
                {
                    drop(cache);
                    debug!(xid, "replaying cached RPC mutation");
                    return Ok(Attempt::Replay(reply));
                } else {
                    if cache.pending.len() >= MAX_CONNECTIONS {
                        return Err(io::ErrorKind::WouldBlock.into());
                    }
                    cache.pending.insert(
                        key,
                        Pending {
                            call: call.clone(),
                            waiters: Vec::new(),
                        },
                    );
                    return Ok(Attempt::Execute(Reservation {
                        owner: Some(self),
                        key,
                    }));
                }
            };
            let reply = rx.await.map_err(|_| io::ErrorKind::ConnectionAborted)?;
            if let (true, Some(reply)) = (identical, reply) {
                debug!(xid, "replaying concurrent RPC mutation");
                return Ok(Attempt::Replay(reply));
            }
            // A collision or an uncacheable result needs its own execution.
        }
    }
}

pub(crate) struct Reservation<'a> {
    owner: Option<&'a Replies>,
    key: Key,
}

impl Reservation<'_> {
    pub(crate) fn finish(mut self, response: Option<Bytes>) {
        let waiters = {
            let mut cache = self.owner.take().unwrap().0.lock().unwrap();
            let pending = cache.pending.remove(&self.key).unwrap();
            if let Some(reply) = &response {
                if pending.call.len() + reply.len() <= SMALL {
                    cache.small.insert(self.key, pending.call, reply.clone());
                } else {
                    cache.bulk.insert(self.key, pending.call, reply.clone());
                }
            }
            pending.waiters
        };
        // Deliver to already waiting duplicates even if subsequent traffic
        // evicts this entry before their tasks get to run.
        for waiter in waiters {
            let _ = waiter.send(response.clone());
        }
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        // Cancellation or panic: close the waiters, never synthesize success.
        if let Some(owner) = self.owner.take() {
            owner.0.lock().unwrap().pending.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Waker},
    };

    const PEER: Scope = Scope::Local {
        uid: 501,
        gid: 20,
        pid: 8,
    };
    static REMOVE: Bytes = Bytes::from_static(b"remove");
    static OTHER: Bytes = Bytes::from_static(b"rename");
    const RESULT: Bytes = Bytes::from_static(b"ok");

    fn key(xid: u32) -> Key {
        Key {
            scope: PEER,
            uid: 501,
            xid,
        }
    }

    #[test]
    fn bounded_by_entries_bytes_and_age_with_xid_reuse() {
        let mut bucket = Bucket::<20, 2>::default();
        for xid in 1..=3 {
            bucket.insert(key(xid), REMOVE.clone(), RESULT);
        }
        assert_eq!(bucket.lookup(key(1), &REMOVE), None);
        assert_eq!(bucket.lookup(key(2), &REMOVE), Some(RESULT));
        assert_eq!(bucket.lookup(key(2), &OTHER), None);
        assert_eq!(bucket.lookup(key(2), &REMOVE), None);
        assert_eq!(bucket.bytes, 8);
        let large = Bytes::from(vec![7; 18]);
        bucket.insert(key(4), large.clone(), RESULT);
        assert_eq!(bucket.lookup(key(3), &REMOVE), None);
        assert_eq!(bucket.bytes, 20);
        bucket.insert(key(5), large.clone(), REMOVE.clone());
        assert_eq!(bucket.lookup(key(5), &large), None);
        bucket.expire(Instant::now() + RECORD_TIMEOUT);
        assert_eq!(bucket.lookup(key(4), &large), None);
        assert_eq!(bucket.bytes, 0);
        assert!(bucket.order.is_empty());
    }

    #[tokio::test]
    async fn concurrent_duplicate_keeps_original_reply_despite_xid_collision() {
        let cache = Replies::default();
        let Attempt::Execute(first) = cache.begin(PEER, 501, 1, &REMOVE).await.unwrap() else {
            panic!("first call was skipped")
        };
        let mut duplicate = pin!(cache.begin(PEER, 501, 1, &REMOVE));
        let mut collision = pin!(cache.begin(PEER, 501, 1, &OTHER));
        // Poll both while the original is outstanding. No timing assumptions.
        let mut cx = Context::from_waker(Waker::noop());
        assert!(duplicate.as_mut().poll(&mut cx).is_pending());
        assert!(collision.as_mut().poll(&mut cx).is_pending());
        first.finish(Some(RESULT));
        let Attempt::Execute(next) = collision.await.unwrap() else {
            panic!("different call got the first reply")
        };
        next.finish(Some(Bytes::from_static(b"changed")));
        assert!(matches!(duplicate.await.unwrap(), Attempt::Replay(r) if r == RESULT));
        assert!(matches!(
            cache.begin(PEER, 501, 1, &OTHER).await.unwrap(),
            Attempt::Replay(r) if r == b"changed"[..]
        ));
    }

    #[tokio::test]
    async fn abandoned_leader_releases_waiters_and_nonmutations_are_not_cached() {
        let cache = Replies::default();
        let leader = cache.begin(PEER, 501, 1, &REMOVE).await.unwrap();
        let mut waiter = pin!(cache.begin(PEER, 501, 1, &REMOVE));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(waiter.as_mut().poll(&mut cx).is_pending());
        drop(leader);
        assert!(matches!(waiter.await, Err(e) if e.kind() == io::ErrorKind::ConnectionAborted));

        let Attempt::Execute(first) = cache.begin(PEER, 501, 1, &REMOVE).await.unwrap() else {
            panic!("abandoned reply was cached")
        };
        let mut retry = pin!(cache.begin(PEER, 501, 1, &REMOVE));
        assert!(retry.as_mut().poll(&mut cx).is_pending());
        first.finish(None);
        assert!(matches!(retry.await.unwrap(), Attempt::Execute(_)));
        assert!(cache.0.lock().unwrap().pending.is_empty());
    }

    #[tokio::test]
    async fn cancelled_duplicates_cannot_pin_waiters_or_starve_the_last_slot() {
        let cache = Replies::default();
        let mut leaders = Vec::new();
        for xid in 0..MAX_CONNECTIONS as u32 {
            leaders.push(cache.begin(PEER, 501, xid, &REMOVE).await.unwrap());
        }
        assert!(matches!(cache.begin(PEER, 501, 999, &REMOVE).await,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock));
        leaders.truncate(1);
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..1000 {
            let mut waiter = pin!(cache.begin(PEER, 501, 0, &REMOVE));
            assert!(waiter.as_mut().poll(&mut cx).is_pending());
            assert_eq!(cache.0.lock().unwrap().pending[&key(0)].waiters.len(), 1);
        }
        let mut waiters = Vec::new();
        for _ in 1..MAX_CONNECTIONS {
            let mut waiter = Box::pin(cache.begin(PEER, 501, 0, &REMOVE));
            assert!(waiter.as_mut().poll(&mut cx).is_pending());
            waiters.push(waiter);
        }
        assert!(matches!(cache.begin(PEER, 501, 0, &OTHER).await,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock));
        let Attempt::Execute(leader) = leaders.pop().unwrap() else {
            unreachable!()
        };
        leader.finish(Some(RESULT));
        for waiter in waiters {
            assert!(matches!(waiter.await.unwrap(), Attempt::Replay(r) if r == RESULT));
        }
        assert!(cache.0.lock().unwrap().pending.is_empty());
    }
}
