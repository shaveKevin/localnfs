use super::*;
use crate::nfs4::{
    NFS4ERR_IO, NFS4ERR_NOENT, NFS4_OK, OP_LOOKUP, OP_PUTROOTFH, OP_REMOVE, OP_WRITE,
};
use localnfs_vfs::{MemFs, MAX_IO};
use std::{fs, os::unix::fs::DirBuilderExt, path::PathBuf};
use tokio::net::{TcpStream, UnixStream};

fn request(xid: u32, uid: u32, stamp: u32, op: u32, name: &str) -> Bytes {
    let mut w = XdrWriter::new();
    for n in [xid, MSG_CALL, RPC_VERSION, NFS_PROGRAM, NFS_V4, 1, 1] {
        w.write_u32(n);
    }
    let mut auth = XdrWriter::new();
    for n in [stamp, 0, uid, 0, 0] {
        auth.write_u32(n);
    }
    w.write_opaque(auth.as_slice());
    for n in [0, 0, 0, 0, 3, OP_PUTROOTFH] {
        w.write_u32(n);
    }
    if op == OP_REMOVE {
        w.write_u32(OP_REMOVE);
        w.write_string(name);
        // The REMOVE succeeded, even though the overall COMPOUND failed.
        w.write_u32(OP_LOOKUP);
        w.write_string("missing");
    } else {
        w.write_u32(OP_LOOKUP);
        w.write_string(name);
        w.write_u32(OP_WRITE);
        w.write_fixed_opaque(&[0; 16]);
        w.write_u64(0);
        w.write_u32(0);
        w.write_opaque(&vec![xid as u8; MAX_IO]);
    }
    w.into_bytes().freeze()
}

fn remove() -> Bytes {
    request(123, 501, 0, OP_REMOVE, "README.txt")
}

#[tokio::test]
async fn malformed_rpc_records_never_displace_a_mutation_on_the_same_stream() {
    let fs = Arc::new(MemFs::new());
    let (mut client, server) = UnixStream::pair().unwrap();
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(handle_connection(
        server,
        Arc::new(Nfs4State::new(fs.clone())),
        501,
        rx,
        Arc::new(Replies::default()),
        Scope::Connection(0),
    ));
    let initial = exchange(&mut client, &remove()).await;
    let replacement = fs
        .create_file(fs.root_id(), "README.txt", 0o600)
        .await
        .unwrap();
    for (index, value, expected) in [
        (2, 1, vec![123, MSG_REPLY, 1, 0, 2, 2]),     // RPC mismatch
        (7, 401, vec![123, MSG_REPLY, 1, 1, 1]),      // oversize credential
        (9, u32::MAX, vec![123, MSG_REPLY, 1, 1, 1]), // host length
        (12, 1, vec![123, MSG_REPLY, 1, 1, 1]),       // missing group
        (12, 17, vec![123, MSG_REPLY, 1, 1, 1]),      // too many groups
        (13, 9, vec![123, MSG_REPLY, 1, 1, 3]),       // verifier flavor
        (14, 4, vec![123, MSG_REPLY, 1, 1, 3]),       // nonempty verifier
        (5, 0, vec![123, MSG_REPLY, 0, 0, 0, ACCEPT_GARBAGE_ARGS]),
    ] {
        let mut malformed = remove().to_vec();
        malformed[4 * index..4 * index + 4].copy_from_slice(&u32::to_be_bytes(value));
        let reply = exchange(&mut client, &Bytes::from(malformed)).await;
        assert_eq!(
            reply,
            expected
                .into_iter()
                .flat_map(u32::to_be_bytes)
                .collect::<Vec<_>>()
        );
    }
    assert_eq!(exchange(&mut client, &remove()).await, initial);
    assert_eq!(
        fs.lookup(fs.root_id(), "README.txt").await.unwrap(),
        replacement
    );
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn saturated_connection_pool_resumes_after_a_partial_record_peer_leaves() {
    let fs = Arc::new(MemFs::new());
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, rx) = watch::channel(false);
    let server = Nfs4Server::for_owner(fs.clone(), 501);
    let task = tokio::spawn(server.serve_until(
        Listener::Loopback {
            listener,
            reserved: false,
        },
        rx,
    ));
    let mut streams = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        let mut client = TcpStream::connect(addr).await.unwrap();
        let reply = exchange(&mut client, &request(1, 502, 0, OP_REMOVE, "README.txt")).await;
        assert_eq!(&reply[8..12], &1u32.to_be_bytes());
        tokio::io::AsyncWriteExt::write_all(&mut client, &[0x80, 0])
            .await
            .unwrap();
        streams.push(client);
    }
    let mut extra = TcpStream::connect(addr).await.unwrap();
    write_rpc_record(&mut extra, &remove()).await.unwrap();
    assert!(timeout(Duration::from_millis(20), extra.readable())
        .await
        .is_err());
    assert!(fs.lookup(fs.root_id(), "README.txt").await.is_ok());
    drop(streams.pop());
    let reply = timeout(Duration::from_secs(3), read_rpc_record(&mut extra))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(&reply[24..28], &NFS4ERR_NOENT.to_be_bytes());
    assert!(fs.lookup(fs.root_id(), "README.txt").await.is_err());
    stop.send(true).unwrap();
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn pipelined_records_execute_and_reply_in_arrival_order() {
    let fs = Arc::new(MemFs::new());
    let root = fs.root_id();
    let big = fs.create_file(root, "big", 0o600).await.unwrap();
    for n in 0..8 {
        fs.create_file(root, &format!("f{n}"), 0o600).await.unwrap();
    }
    let (mut client, server) = UnixStream::pair().unwrap();
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(handle_connection(
        server,
        Arc::new(Nfs4State::new(fs.clone())),
        501,
        rx,
        Arc::new(Replies::default()),
        Scope::Connection(0),
    ));
    // Queue every call before reading any reply, with a maximum-size WRITE
    // in the middle so a large record overlaps the small ones around it.
    let mut xids = Vec::new();
    timeout(Duration::from_secs(5), async {
        for n in 0..8u32 {
            if n == 4 {
                write_rpc_record(&mut client, &request(300, 501, 0, OP_WRITE, "big"))
                    .await
                    .unwrap();
                xids.push(300);
            }
            let call = request(200 + n, 501, 0, OP_REMOVE, &format!("f{n}"));
            write_rpc_record(&mut client, &call).await.unwrap();
            xids.push(200 + n);
        }
        for xid in &xids {
            let reply = read_rpc_record(&mut client).await.unwrap().unwrap();
            assert_eq!(reply[..4], xid.to_be_bytes());
        }
    })
    .await
    .unwrap();
    for n in 0..8 {
        assert!(fs.lookup(root, &format!("f{n}")).await.is_err());
    }
    assert_eq!(fs.getattr(big).await.unwrap().size, MAX_IO as u64);
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn duplicate_remove_does_not_delete_a_replacement() {
    let fs = Arc::new(MemFs::new());
    let state = Nfs4State::new(fs.clone());
    let replies = Replies::default();
    let scope = Scope::Connection(0);
    let run = |call| dispatch(call, &state, 501, &replies, scope);
    let reply = run(remove()).await.unwrap();
    assert_eq!(reply[24..28], NFS4ERR_NOENT.to_be_bytes());
    let root = fs.root_id();
    let id = fs.create_file(root, "README.txt", 0o600).await.unwrap();
    let denied = run(request(123, 502, 0, OP_REMOVE, "README.txt"))
        .await
        .unwrap();
    assert_eq!(denied[8..12], 1u32.to_be_bytes());
    assert_eq!(reply, run(remove()).await.unwrap());
    assert_eq!(fs.lookup(root, "README.txt").await.unwrap(), id);
    run(request(124, 501, 0, OP_REMOVE, "README.txt"))
        .await
        .unwrap();
    assert!(fs.lookup(root, "README.txt").await.is_err());
}

#[tokio::test]
async fn remove_retry_waits_for_publication_and_never_replays_after_shutdown() {
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Waker},
    };

    let fs = Arc::new(MemFs::new());
    let state = Nfs4State::new(fs.clone());
    let cache = Replies::default();
    let peer = Scope::Local {
        uid: 501,
        gid: 20,
        pid: 0,
    };
    // Pause the first RPC after the filesystem changed but before the reply
    // is published. Run a second dispatch during precisely this interval.
    let record = remove();
    let mut r = XdrReader::new(&record);
    let xid = parse_rpc_call(&mut r).unwrap().xid;
    let Attempt::Execute(first) = cache.begin(peer, 501, xid, &record).await.unwrap() else {
        panic!("unexpected replay")
    };
    let mut w = XdrWriter::new();
    write_rpc_reply_header(&mut w, xid, ACCEPT_SUCCESS);
    assert!(state.compound(&mut r, &mut w).await.unwrap());
    let id = fs
        .create_file(fs.root_id(), "README.txt", 0o600)
        .await
        .unwrap();
    let mut duplicate = pin!(dispatch(remove(), &state, 501, &cache, peer));
    assert!(duplicate
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_pending());
    let reply = w.into_bytes().freeze();
    first.finish(Some(reply.clone()));
    assert_eq!(duplicate.await.unwrap(), reply);
    assert_eq!(fs.lookup(fs.root_id(), "README.txt").await.unwrap(), id);
    state.shutdown().await.unwrap();
    let offline = dispatch(remove(), &state, 501, &cache, peer).await.unwrap();
    assert_eq!(offline[24..28], NFS4ERR_IO.to_be_bytes());
}

#[tokio::test]
async fn xid_collisions_require_identical_credentials_arguments_and_local_peer() {
    let fs = Arc::new(MemFs::new());
    let root = fs.root_id();
    let state = Nfs4State::new(fs.clone());
    let replies = Replies::default();
    let peer = |pid| Scope::Local {
        uid: 501,
        gid: 20,
        pid,
    };
    let run = |pid, call| dispatch(call, &state, 501, &replies, peer(pid));
    run(1, remove()).await.unwrap();
    fs.create_file(root, "README.txt", 0o600).await.unwrap();
    run(2, remove()).await.unwrap();
    assert!(fs.lookup(root, "README.txt").await.is_err());

    fs.create_file(root, "README.txt", 0o600).await.unwrap();
    run(1, request(123, 501, 9, OP_REMOVE, "README.txt"))
        .await
        .unwrap();
    assert!(fs.lookup(root, "README.txt").await.is_err());

    fs.create_file(root, "other", 0o600).await.unwrap();
    run(1, request(123, 501, 9, OP_REMOVE, "other"))
        .await
        .unwrap();
    assert!(fs.lookup(root, "other").await.is_err());
}

struct Socket(PathBuf);

impl Socket {
    fn private() -> Self {
        let dir = PathBuf::from(format!(".rpc-{:016x}", getrandom::u64().unwrap()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Self(dir.join("rpc"))
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        let _ = fs::remove_dir(self.0.parent().unwrap());
    }
}

async fn exchange(stream: &mut impl Stream, request: &Bytes) -> Vec<u8> {
    timeout(Duration::from_secs(5), async {
        write_rpc_record(stream, request).await.unwrap();
        read_rpc_record(stream).await.unwrap().unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn unix_reconnect_preserves_remove_across_bulk_writes_but_not_server_restart() {
    let fs = Arc::new(MemFs::new());
    let socket = Socket::private();
    let listener = UnixListener::bind(&socket.0).unwrap();
    let (stop, rx) = watch::channel(false);
    let server = Nfs4Server::for_owner(fs.clone(), 501);
    let task = tokio::spawn(server.serve_until(Listener::Local(listener), rx));
    let mut first = UnixStream::connect(&socket.0).await.unwrap();
    // Lose the first reply. Make the replacement before retransmitting the
    // exact same RPC on a new connection.
    write_rpc_record(&mut first, &remove()).await.unwrap();
    let root = fs.root_id();
    timeout(Duration::from_secs(5), async {
        while fs.lookup(root, "README.txt").await.is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(first);
    let id = fs.create_file(root, "README.txt", 0o600).await.unwrap();

    let mut second = UnixStream::connect(&socket.0).await.unwrap();
    // Exceed the bulk cache with real 1 MiB WRITEs, then replay an older
    // but still retained WRITE and verify it did not clobber the last one.
    for xid in (1..=10).chain([9]) {
        let write = request(xid, 501, 0, OP_WRITE, "README.txt");
        let written = exchange(&mut second, &write).await;
        assert_eq!(written[24..28], NFS4_OK.to_be_bytes());
    }
    assert_eq!(fs.read(id, 0, 1).await.unwrap().0, vec![10]);
    let replay = exchange(&mut second, &remove()).await;
    assert_eq!(replay[24..28], NFS4ERR_NOENT.to_be_bytes());
    assert_eq!(fs.lookup(root, "README.txt").await.unwrap(), id);
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();

    fs::remove_file(&socket.0).unwrap();
    let listener = UnixListener::bind(&socket.0).unwrap();
    let server = Nfs4Server::for_owner(fs.clone(), 501);
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(server.serve_until(Listener::Local(listener), rx));
    let mut third = UnixStream::connect(&socket.0).await.unwrap();
    exchange(&mut third, &remove()).await;
    assert!(fs.lookup(root, "README.txt").await.is_err());
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn independent_loopback_clients_do_not_share_replies() {
    let fs = Arc::new(MemFs::new());
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, rx) = watch::channel(false);
    let server = Nfs4Server::for_owner(fs.clone(), 501);
    let task = tokio::spawn(server.serve_until(
        Listener::Loopback {
            listener,
            reserved: false,
        },
        rx,
    ));
    let mut a = TcpStream::connect(addr).await.unwrap();
    let mut b = TcpStream::connect(addr).await.unwrap();
    let reply = exchange(&mut a, &remove()).await;
    let root = fs.root_id();
    let id = fs.create_file(root, "README.txt", 0o600).await.unwrap();
    assert_eq!(reply, exchange(&mut a, &remove()).await);
    assert_eq!(fs.lookup(root, "README.txt").await.unwrap(), id);
    exchange(&mut b, &remove()).await;
    assert!(fs.lookup(root, "README.txt").await.is_err());
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn accept_resource_backoff_is_interruptible() {
    for errno in [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM] {
        assert!(resource_pressure(&io::Error::from_raw_os_error(errno)));
    }
    assert!(!resource_pressure(&io::Error::from_raw_os_error(
        libc::EBADF
    )));
    let (stop, mut rx) = watch::channel(false);
    let mut delay = Duration::from_millis(1);
    assert!(backoff(&mut rx, &mut delay).await);
    assert_eq!(delay, Duration::from_millis(2));
    delay = MAX_BACKOFF;
    stop.send(true).unwrap();
    assert!(
        !timeout(Duration::from_millis(100), backoff(&mut rx, &mut delay))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn unix_socket_in_shared_directory_keeps_connection_scoping() {
    use std::os::unix::fs::PermissionsExt;
    let socket = Socket::private();
    let listener = UnixListener::bind(&socket.0).unwrap();
    assert!(private_socket(&listener));
    let dir = socket.0.parent().unwrap();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o750)).unwrap();
    assert!(!private_socket(&listener));
    let listener = Listener::Local(listener);
    let _client = UnixStream::connect(&socket.0).await.unwrap();
    let (_, scope) = accept(&listener, false, 7).await.unwrap().unwrap();
    assert_eq!(scope, Scope::Connection(7));
}

#[test]
fn inherited_private_socket_trusts_only_root_or_the_worker() {
    for owner in [0, 501] {
        assert!(private_directory(owner, 0o40700, 501));
        for mode in [0o40750, 0o40701, 0o40777] {
            assert!(!private_directory(owner, mode, 501));
        }
    }
    assert!(!private_directory(502, 0o40700, 501));
    assert!(!private_directory(501, 0o40700, 0));
}

#[tokio::test]
async fn exhausted_accept_keeps_existing_writer_alive_then_accepts_again() {
    let fs = Arc::new(MemFs::new());
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let listener = Listener::Loopback {
        listener,
        reserved: false,
    };
    let server = Nfs4Server::for_owner(fs.clone(), 501);
    let (stop, rx) = watch::channel(false);
    let (injected, mut observed) = watch::channel(false);
    // Inject exactly one EMFILE without changing process resource limits.
    let next = async move |listener: &Listener, private, connection| {
        if connection == 1 && !injected.send_replace(true) {
            return Err(io::Error::from_raw_os_error(libc::EMFILE));
        }
        accept(listener, private, connection).await
    };
    let task = tokio::spawn(server.serve_with(listener, rx, next));
    let mut active = TcpStream::connect(addr).await.unwrap();
    timeout(Duration::from_secs(2), observed.changed())
        .await
        .unwrap()
        .unwrap();
    let write = request(11, 501, 0, OP_WRITE, "README.txt");
    assert_eq!(
        exchange(&mut active, &write).await[24..28],
        NFS4_OK.to_be_bytes()
    );
    let id = fs.lookup(fs.root_id(), "README.txt").await.unwrap();
    assert_eq!(fs.read(id, 0, 1).await.unwrap().0, vec![11]);
    let mut new = TcpStream::connect(addr).await.unwrap();
    exchange(&mut new, &remove()).await;
    assert!(fs.lookup(fs.root_id(), "README.txt").await.is_err());
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
}
