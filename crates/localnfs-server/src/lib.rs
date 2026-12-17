//! Single-volume NFSv4 service. Listeners are local only. Stopping intake
//! does not cancel a request already changing the underlying volume.
pub mod nfs4;
mod replay;
pub mod rpc;
pub mod xdr;

use crate::nfs4::Nfs4State;
use crate::replay::{Attempt, Replies, Scope};
use crate::rpc::*;
use crate::xdr::{XdrReader, XdrWriter};
use bytes::Bytes;
use localnfs_vfs::Vfs;
use std::{io, net::SocketAddr, os::unix::fs::MetadataExt, sync::Arc, time::Duration};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tracing::{debug, warn};

const MAX_CONNECTIONS: usize = 16;
const RECORD_TIMEOUT: Duration = Duration::from_secs(120);
const INITIAL_BACKOFF: Duration = Duration::from_millis(50);
const MAX_BACKOFF: Duration = Duration::from_secs(2);

/// Use a protected UNIX socket for private mounts. Reserved TCP source
/// ports are an additional check for the privileged loopback fallback.
pub enum Listener {
    /// Dedicate a private socket in a service- or root-owned 0700 directory to one
    /// trusted kernel mount. Use a new server for every independent mount.
    /// Exact mutation retries may replay across reconnects by the same OS
    /// peer for up to 120 seconds, subject to bounded FIFO eviction.
    Local(UnixListener),
    Loopback {
        listener: TcpListener,
        reserved: bool,
    },
}

pub struct Nfs4Server<F: Vfs> {
    state: Arc<Nfs4State<F>>,
    owner: u32,
}

impl<F: Vfs> Nfs4Server<F> {
    pub fn new(fs: Arc<F>) -> Self {
        // SAFETY: geteuid takes no pointers and cannot fail.
        Self::for_owner(fs, unsafe { libc::geteuid() })
    }

    pub fn for_owner(fs: Arc<F>, owner: u32) -> Self {
        Self {
            state: Arc::new(Nfs4State::new(fs)),
            owner,
        }
    }

    /// Enable crash recovery for one local export. See
    /// [Nfs4State::with_recovery] for the storage and identity requirements.
    /// A successful, requested shutdown retires the recovery records.
    pub fn for_owner_with_recovery(
        fs: Arc<F>,
        owner: u32,
        directory: impl AsRef<std::path::Path>,
        identity: &[u8],
    ) -> io::Result<Self> {
        Ok(Self {
            state: Arc::new(Nfs4State::with_recovery(fs, owner, directory, identity)?),
            owner,
        })
    }

    pub async fn bind(addr: SocketAddr) -> io::Result<TcpListener> {
        if !addr.ip().is_loopback() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        TcpListener::bind(addr).await
    }

    pub async fn serve(self, listener: TcpListener) -> io::Result<()> {
        let (_sender, receiver) = watch::channel(false);
        self.serve_until(
            Listener::Loopback {
                listener,
                reserved: true,
            },
            receiver,
        )
        .await
    }

    /// Send `true` and await the result for an orderly shutdown. Closing the
    /// channel without a stop request drains connections but retains durable
    /// recovery grants. Cancellation cannot report the outcome of a drain.
    pub async fn serve_until(
        self,
        listener: Listener,
        stop: watch::Receiver<bool>,
    ) -> io::Result<()> {
        self.serve_with(listener, stop, accept).await
    }

    async fn serve_with(
        self,
        listener: Listener,
        mut stop: watch::Receiver<bool>,
        mut next: impl AsyncFnMut(&Listener, bool, u64) -> Accepted,
    ) -> io::Result<()> {
        let mut connections = Connections(JoinSet::new());
        let tasks = &mut connections.0;
        let (drain, rx) = watch::channel(false);
        // Never persist this across server incarnations, including recovery.
        let replies = Arc::new(Replies::default());
        let private = matches!(&listener, Listener::Local(socket) if private_socket(socket));
        let mut connection = 0u64;
        let mut delay = INITIAL_BACKOFF;
        let mut result = Ok(());
        loop {
            if *stop.borrow() {
                break;
            }
            let accepted = tokio::select! {
                biased;
                _ = stop.wait_for(|requested| *requested) => break,
                Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                    if let Err(e) = joined {
                        warn!(%e, "NFS request task failed");
                        result = Err(io::Error::other(e));
                        break;
                    }
                    continue;
                }
                accepted = next(&listener, private, connection), if tasks.len() < MAX_CONNECTIONS => accepted,
            };
            let accepted = match accepted {
                Ok(accepted) => accepted,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::ConnectionReset
                    ) =>
                {
                    continue
                }
                Err(e) if resource_pressure(&e) => {
                    warn!(%e, ?delay, "NFS accept delayed; keeping active connections");
                    if !backoff(&mut stop, &mut delay).await {
                        break;
                    }
                    continue;
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            };
            delay = INITIAL_BACKOFF;
            let Some((stream, scope)) = accepted else {
                continue;
            };
            connection += 1;
            let state = self.state.clone();
            let replies = replies.clone();
            let owner = self.owner;
            let rx = rx.clone();
            tasks.spawn(async move {
                if let Err(e) = handle_connection(stream, state, owner, rx, replies, scope).await {
                    debug!(%e, "RPC connection ended");
                }
            });
        }
        drop(listener);
        drain.send_replace(true);
        while let Some(joined) = tasks.join_next().await {
            if let Err(e) = joined {
                result = Err(io::Error::other(e));
            }
        }
        result?;
        if !*stop.borrow() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "NFS stop channel closed without a shutdown request",
            ));
        }
        self.state.shutdown().await
    }
}

// Dropping serve_until closes the drain sender too. Let connections at
// socket I/O exit and admitted compounds finish (including sync and replay
// publication). JoinSet's normal Drop would abort them mid-mutation.
// Only an explicit, completed drain retires durable recovery state.
struct Connections(JoinSet<()>);
impl Drop for Connections {
    fn drop(&mut self) {
        self.0.detach_all();
    }
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
type Accepted = io::Result<Option<(Box<dyn Stream>, Scope)>>;

fn resource_pressure(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::OutOfMemory | io::ErrorKind::WouldBlock
    ) || matches!(
        e.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
    )
}

async fn backoff(stop: &mut watch::Receiver<bool>, delay: &mut Duration) -> bool {
    tokio::select! {
        biased;
        _ = stop.wait_for(|requested| *requested) => false,
        _ = tokio::time::sleep(*delay) => {
            *delay = (*delay * 2).min(MAX_BACKOFF);
            true
        }
    }
}

fn private_socket(socket: &UnixListener) -> bool {
    // This is an extra check for sharing replies, not access control.
    let Ok(addr) = socket.local_addr() else {
        return false;
    };
    let Some(dir) = addr.as_pathname().and_then(|path| path.parent()) else {
        return false;
    };
    let dir = if dir.as_os_str().is_empty() {
        std::path::Path::new(".")
    } else {
        dir
    };
    // SAFETY: geteuid takes no pointers and cannot fail.
    let uid = unsafe { libc::geteuid() };
    dir.symlink_metadata()
        .is_ok_and(|m| m.is_dir() && private_directory(m.uid(), m.mode(), uid))
}

fn private_directory(owner: u32, mode: u32, uid: u32) -> bool {
    // A privileged supervisor may bind the socket before passing the
    // listener to a worker running under a different effective UID.
    (owner == uid || owner == 0) && mode & 0o777 == 0o700
}

async fn accept(listener: &Listener, private: bool, connection: u64) -> Accepted {
    let isolated = Scope::Connection(connection);
    match listener {
        Listener::Local(socket) => {
            let (stream, _) = socket.accept().await?;
            let peer = if private {
                stream.peer_cred().ok().and_then(|cred| {
                    Some(Scope::Local {
                        uid: cred.uid(),
                        gid: cred.gid(),
                        // PID zero is the kernel. Negative/unknown PIDs cannot
                        // identify a peer across connections.
                        pid: cred.pid().filter(|pid| *pid >= 0)?,
                    })
                })
            } else {
                None
            };
            if peer.is_none() {
                debug!("using connection-only RPC replay for UNIX peer");
            }
            Ok(Some((Box::new(stream), peer.unwrap_or(isolated))))
        }
        Listener::Loopback { listener, reserved } => {
            let (stream, peer) = listener.accept().await?;
            if !peer.ip().is_loopback() || (*reserved && peer.port() >= 1024) {
                return Ok(None);
            }
            stream.set_nodelay(true)?;
            Ok(Some((Box::new(stream), isolated)))
        }
    }
}

async fn dispatch<F: Vfs>(
    record: Bytes,
    state: &Nfs4State<F>,
    owner: u32,
    replies: &Replies,
    scope: Scope,
) -> io::Result<Bytes> {
    let mut r = XdrReader::new(&record);
    let mut w = XdrWriter::new();
    let call = match decode_rpc_call(&mut r) {
        Ok(call) => call,
        Err(e) => {
            e.reject(&mut w)?;
            return Ok(w.into_bytes().freeze());
        }
    };
    if call.prog != NFS_PROGRAM {
        write_rpc_reply_header(&mut w, call.xid, ACCEPT_PROG_UNAVAIL);
    } else if call.vers != NFS_V4 {
        write_rpc_reply_header(&mut w, call.xid, ACCEPT_PROG_MISMATCH);
        w.write_u32(NFS_V4);
        w.write_u32(NFS_V4);
    } else if call.proc_num == 0 {
        let status = if r.remaining() == 0 {
            ACCEPT_SUCCESS
        } else {
            ACCEPT_GARBAGE_ARGS
        };
        write_rpc_reply_header(&mut w, call.xid, status);
    } else if call.uid != Some(owner) && call.uid != Some(0) {
        write_auth_denied(&mut w, call.xid);
    } else if call.proc_num == 1 {
        // Authenticate first. A denied call cannot retrieve or displace a
        // valid reply. An offline service must not replay an old success.
        let reservation = match replies
            .begin(scope, call.uid.unwrap(), call.xid, &record)
            .await?
        {
            Attempt::Replay(reply) if state.online().await => return Ok(reply),
            Attempt::Replay(_) => None,
            Attempt::Execute(reservation) => Some(reservation),
        };
        write_rpc_reply_header(&mut w, call.xid, ACCEPT_SUCCESS);
        let mutated = match state.compound(&mut r, &mut w).await {
            Ok(mutated) => mutated,
            Err(e) => {
                debug!(%e, "invalid NFS compound");
                w = XdrWriter::new();
                write_rpc_reply_header(&mut w, call.xid, ACCEPT_GARBAGE_ARGS);
                false
            }
        };
        let reply = w.into_bytes();
        if let Some(reservation) = reservation {
            if mutated {
                // Charge the exact retained allocation. A small reply can
                // otherwise pin an over-allocated XDR buffer.
                let reply = Bytes::from(Vec::from(reply).into_boxed_slice());
                reservation.finish(Some(reply.clone()));
                return Ok(reply);
            }
            reservation.finish(None);
        }
        return Ok(reply.freeze());
    } else {
        write_rpc_reply_header(&mut w, call.xid, ACCEPT_PROC_UNAVAIL);
    }
    Ok(w.into_bytes().freeze())
}

// Pipeline one connection in three stages: read the next record, execute
// records strictly in arrival order, write replies in that same order.
// Socket transfer of a large WRITE or READ overlaps the neighbouring
// requests' VFS work, while execution, the replay window and the
// one-pending-call-per-connection budget stay exactly serial. Per
// connection at most PIPELINE records are buffered ahead of execution and
// PIPELINE replies behind it, besides the one being read, run and written.
const PIPELINE: usize = 1;

async fn handle_connection<F: Vfs>(
    stream: impl Stream,
    state: Arc<Nfs4State<F>>,
    owner: u32,
    drain: watch::Receiver<bool>,
    replies: Arc<Replies>,
    scope: Scope,
) -> io::Result<()> {
    let (mut input, mut output) = tokio::io::split(stream);
    let (record_tx, mut record_rx) = mpsc::channel::<Bytes>(PIPELINE);
    let (reply_tx, mut reply_rx) = mpsc::channel::<Bytes>(PIPELINE);
    let mut reader_drain = drain.clone();
    let mut writer_drain = drain.clone();
    let mut drain = drain;
    let reader = async move {
        loop {
            let record = tokio::select! {
                biased;
                _ = reader_drain.changed() => break,
                // Execution or reply delivery stopped: stop reading too.
                _ = record_tx.closed() => break,
                r = timeout(RECORD_TIMEOUT, read_rpc_record(&mut input)) => match r?? {
                    Some(record) => record,
                    None => break,
                }
            };
            // Move the input into the cache on mutation, including large WRITEs.
            if record_tx
                .send(Bytes::from(record.into_boxed_slice()))
                .await
                .is_err()
            {
                break;
            }
        }
        io::Result::Ok(())
    };
    let executor = async move {
        loop {
            // Never race a VFS operation against shutdown. Records already
            // read but not started are dropped; the client retransmits.
            let record = tokio::select! {
                biased;
                _ = drain.changed() => break,
                record = record_rx.recv() => match record {
                    Some(record) => record,
                    None => break,
                },
            };
            if *drain.borrow() {
                break;
            }
            let reply = dispatch(record, &state, owner, &replies, scope).await?;
            if reply_tx.send(reply).await.is_err() {
                break;
            }
        }
        io::Result::Ok(())
    };
    let writer = async move {
        while let Some(reply) = reply_rx.recv().await {
            // The response can be abandoned once the kernel has already
            // detached this mount.
            tokio::select! {
                biased;
                _ = writer_drain.changed() => break,
                r = timeout(RECORD_TIMEOUT, write_rpc_record(&mut output, &reply)) => r??,
            }
        }
        io::Result::Ok(())
    };
    // Each stage ends when a neighbour drops its channel end, so a failed
    // stage stops the others without cancelling an admitted compound.
    let (read, run, write) = tokio::join!(reader, executor, writer);
    run.and(write).and(read)
}

#[cfg(test)]
mod transport_tests;
