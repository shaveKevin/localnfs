//! Faults after a committed VFS change and before RPC publication.
use super::*;
use localnfs_server::{
    rpc::{read_rpc_record, write_rpc_record, NFS_PROGRAM},
    Listener, Nfs4Server,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{watch, Semaphore},
    task::JoinHandle,
    time::timeout,
};

type Worker = JoinHandle<std::io::Result<()>>;
const LIMIT: Duration = Duration::from_secs(3);

async fn connect(fs: &Arc<Failing>) -> (TcpStream, watch::Sender<bool>, Worker) {
    let server = Nfs4Server::for_owner(fs.clone(), 501);
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(server.serve_until(
        Listener::Loopback {
            listener,
            reserved: false,
        },
        rx,
    ));
    (TcpStream::connect(addr).await.unwrap(), stop, task)
}

fn request(ops: &[Arg]) -> Vec<u8> {
    bytes(|w| {
        for n in [123, 0, 2, NFS_PROGRAM, 4, 1, 1] {
            w.write_u32(n);
        }
        w.write_opaque(&words(&[0, 0, 501, 0, 0]));
        w.write_fixed_opaque(&words(&[0, 0, 0, 0, ops.len() as u32]));
        for (op, args) in ops {
            w.write_u32(*op);
            w.write_fixed_opaque(args);
        }
    })
}

async fn rpc(stream: &mut TcpStream, request: &[u8], status: u32) -> Vec<u8> {
    write_rpc_record(stream, request).await.unwrap();
    let reply = timeout(LIMIT, read_rpc_record(stream))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(reply[24..28], status.to_be_bytes());
    reply
}

#[tokio::test]
async fn late_rename_error_is_fenced_and_replayed_without_moving_a_replacement() {
    let fs = Arc::new(Failing {
        fail_getattr: Some(2),
        ..Default::default()
    });
    let (mut stream, stop, worker) = connect(&fs).await;
    let rename = (
        OP_RENAME,
        bytes(|w| {
            w.write_string("README.txt");
            w.write_string("moved");
        }),
    );
    let call = request(&[ROOT, (OP_SAVEFH, vec![]), rename]);
    let original = fs.lookup(fs.root_id(), "README.txt").await.unwrap();
    let result = rpc(&mut stream, &call, NFS4ERR_STALE).await;
    assert_eq!(fs.metadata_syncs.load(Ordering::SeqCst), 1);
    let replacement = fs
        .create_file(fs.root_id(), "README.txt", 0o600)
        .await
        .unwrap();
    assert_eq!(rpc(&mut stream, &call, NFS4ERR_STALE).await, result);
    assert_eq!(
        fs.lookup(fs.root_id(), "README.txt").await.unwrap(),
        replacement
    );
    assert_eq!(fs.lookup(fs.root_id(), "moved").await.unwrap(), original);
    assert_eq!(fs.metadata_reads.load(Ordering::SeqCst), 2);
    stop.send(true).unwrap();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn stable_write_with_late_enospc_does_not_overwrite_newer_data_on_retry() {
    let fs = Arc::new(Failing {
        no_space_on_sync: true,
        ..Default::default()
    });
    let (mut stream, stop, worker) = connect(&fs).await;
    let call = request(&[ROOT, lookup("README.txt"), write(&ZERO, 0, 2, b"old")]);
    let id = fs.lookup(fs.root_id(), "README.txt").await.unwrap();
    let result = rpc(&mut stream, &call, NFS4ERR_NOSPC).await;
    assert_eq!(fs.read(id, 0, 3).await.unwrap().0, b"old");
    fs.write(id, 0, b"new").await.unwrap();
    assert_eq!(rpc(&mut stream, &call, NFS4ERR_NOSPC).await, result);
    assert_eq!(fs.read(id, 0, 3).await.unwrap().0, b"new");
    assert_eq!(*fs.syncs.lock().unwrap(), [false]);
    stop.send(true).unwrap();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn stopping_or_cancelling_the_listener_finishes_only_the_admitted_mutation() {
    for cancel in [true, false] {
        let fs = Arc::new(Failing {
            pause_sync: Some((Semaphore::new(0), Semaphore::new(0))),
            ..Default::default()
        });
        let (entered, release) = fs.pause_sync.as_ref().unwrap();
        let (mut stream, stop, worker) = connect(&fs).await;
        let mut idle = TcpStream::connect(stream.peer_addr().unwrap())
            .await
            .unwrap();
        rpc(&mut idle, &request(&[ROOT]), NFS4_OK).await;
        let next = fs.create_file(fs.root_id(), "second", 0o600).await.unwrap();
        for n in ["README.txt", "second"] {
            write_rpc_record(&mut stream, &request(&[ROOT, name(OP_REMOVE, n)]))
                .await
                .unwrap();
        }
        timeout(LIMIT, entered.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        assert!(fs.lookup(fs.root_id(), "README.txt").await.is_err());
        if cancel {
            worker.abort();
            assert!(worker.await.unwrap_err().is_cancelled());
            release.add_permits(1);
        } else {
            stop.send(true).unwrap();
            // EOF on a second, idle stream proves drain has started.
            assert!(timeout(LIMIT, read_rpc_record(&mut idle))
                .await
                .unwrap()
                .unwrap()
                .is_none());
            assert!(!worker.is_finished());
            release.add_permits(1);
            timeout(LIMIT, worker).await.unwrap().unwrap().unwrap();
        }
        // An unread pipelined request can cause EOF or a connection reset.
        let end = timeout(LIMIT, read_rpc_record(&mut stream)).await.unwrap();
        assert!(!matches!(end, Ok(Some(_))));
        assert_eq!(fs.metadata_syncs.load(Ordering::SeqCst), 1);
        assert_eq!(fs.lookup(fs.root_id(), "second").await.unwrap(), next);
    }
}

#[tokio::test]
async fn a_failed_shutdown_preserves_the_last_confirmed_snapshot() {
    let dir = recovery::Directory::new();
    let fs = Arc::new(Failing {
        fail_close: true,
        ..Default::default()
    });
    let start = || Nfs4State::with_recovery(fs.clone(), 501, &dir.0, b"close-fault").unwrap();
    let s = start();
    let cid = client(&s, "client").await;
    let fh = handle(&s, "README.txt").await;
    let snapshot = || std::fs::read(dir.0.join("nfs4.state")).unwrap();
    let empty = snapshot();
    let provisional = array(&ok(&s, &[ROOT, open(cid, 0, 3, 0, "README.txt", &[])]).await);
    assert_eq!(empty, snapshot());
    ok(&s, &[put(&fh), confirm(&provisional, 1)]).await;
    let active = snapshot();
    assert_ne!(empty, active);
    for _ in 0..2 {
        assert!(s.shutdown().await.is_err());
        call(&s, &[ROOT], NFS4ERR_IO).await;
        assert_eq!(snapshot(), active);
    }
    drop(s);
    let s = start();
    call(&s, &[put(&fh), read(&ZERO, 0, 1)], NFS4ERR_GRACE).await;
}

#[tokio::test]
async fn putfh_reuses_one_validated_row_and_refreshes_after_a_write() {
    let s = Nfs4State::new(Arc::new(Failing::default()));
    let fh = handle(&s, "README.txt").await;
    let calls = &s.fs.metadata_reads;
    calls.store(0, Ordering::SeqCst);
    ok(&s, &[put(&fh), attr(&[16])]).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let reply = raw(
        &s,
        0,
        3,
        &[put(&fh), write(&ZERO, 500, 0, b"!"), attr(&[16])],
    )
    .await;
    assert!(reply.ends_with(&501u64.to_be_bytes()));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let root = raw(&s, 0, 3, &[put(&fh), ROOT, attr(&[2])]).await;
    assert!(root.ends_with(&2u32.to_be_bytes()));
    assert_eq!(calls.load(Ordering::SeqCst), 5);
}
