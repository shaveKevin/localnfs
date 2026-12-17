//! Exercise recovery through the wire codec, with independent server
//! lifetimes and real local, owner-only atomic snapshot files.
use super::*;
use std::{
    fs, io,
    os::unix::fs::{symlink, DirBuilderExt, PermissionsExt},
    path::PathBuf,
};

pub(super) struct Directory(pub(super) PathBuf);
impl Directory {
    pub(super) fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("rust-nfs4-{:016x}", getrandom::u64().unwrap()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
    fn start(&self, fs: &Arc<MemFs>) -> Server {
        Server::with_recovery(fs.clone(), 501, &self.0, b"local-session").unwrap()
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn previous(cid: u64, seq: u32, owner: &str, access: u32, deny: u32, delegation: u32) -> Arg {
    (
        OP_OPEN,
        bytes(|w| {
            w.write_u32(seq);
            w.write_u32(access);
            w.write_u32(deny);
            w.write_u64(cid);
            w.write_string(owner);
            w.write_u32(0);
            w.write_u32(1);
            w.write_u32(delegation);
        }),
    )
}

fn reclaim(cid: u64, id: &[u8], seq: u32, lock_seq: u32, start: u64, len: u64) -> Arg {
    let mut request = lock(cid, id, seq, lock_seq, start, len);
    request.1[7] = 1;
    request
}

fn more(id: &[u8], lock_seq: u32, start: u64, len: u64) -> Arg {
    (
        OP_LOCK,
        bytes(|w| {
            w.write_u32(2);
            w.write_bool(true);
            w.write_u64(start);
            w.write_u64(len);
            w.write_bool(false);
            w.write_fixed_opaque(id);
            w.write_u32(lock_seq);
        }),
    )
}

#[tokio::test]
async fn exclusive_storage_binding_and_corruption() {
    let d = Directory::new();
    let fs = Arc::new(MemFs::new());
    let s = d.start(&fs);
    let start = |uid, identity: &[u8]| Server::with_recovery(fs.clone(), uid, &d.0, identity);
    assert!(
        matches!(start(501, b"local-session"), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
    );
    drop(s);
    for (owner, name) in [
        (501, &b"elsewhere"[..]),
        (502, b"local-session"),
        (501, b""),
    ] {
        assert!(start(owner, name).is_err());
    }
    assert!(Server::with_recovery(Arc::new(MemFs::new()), 501, &d.0, b"local-session").is_err());
    let current = d.0.join("nfs4.state");
    let other = Directory::new();
    fs::copy(&current, other.0.join("nfs4.state")).unwrap();
    assert!(Server::with_recovery(fs.clone(), 501, &other.0, b"local-session").is_err());
    let mut bytes = fs::read(&current).unwrap();
    assert_eq!(
        fs::metadata(&current).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let last = bytes.last_mut().unwrap();
    *last ^= 1;
    fs::write(&current, &bytes).unwrap();
    assert!(
        matches!(start(501, b"local-session"), Err(e) if e.kind() == io::ErrorKind::InvalidData)
    );
    fs::write(&current, []).unwrap();
    assert!(start(501, b"local-session").is_err());
    fs::remove_file(&current).unwrap();
    let target = d.0.join("unrelated");
    fs::write(&target, b"unrelated").unwrap();
    symlink(&target, &current).unwrap();
    assert!(start(501, b"local-session").is_err());
    assert_eq!(fs::read(&target).unwrap(), b"unrelated");
    fs::remove_file(&current).unwrap();
    fs::set_permissions(&d.0, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        matches!(start(501, b"local-session"), Err(e) if e.kind() == io::ErrorKind::PermissionDenied)
    );
}

#[tokio::test]
async fn prior_handles_reclaim_once_with_exact_identity_and_rights() {
    let d = Directory::new();
    let fs = Arc::new(MemFs::new());
    fs.create_file(fs.root_id(), "other", 0o600).await.unwrap();
    let s = d.start(&fs);
    let root = opaque(&ok(&s, &[ROOT, GETFH]).await);
    let fh = handle(&s, "README.txt").await;
    let other = handle(&s, "other").await;
    let commit = (OP_COMMIT, words(&[0, 0, 0]));
    let verf = ok(&s, &[put(&fh), commit.clone()]).await;
    let old = client(&s, "client").await;
    let state = opened(&s, old, &fh, 3).await;
    ok(&s, &[put(&fh), lock(old, &state, 2, 0, 10, 20)]).await;
    drop(s);

    let s = d.start(&fs);
    assert_eq!(opaque(&ok(&s, &[put(&root), GETFH]).await), root);
    assert_eq!(handle(&s, "README.txt").await, fh);
    assert_ne!(ok(&s, &[put(&fh), commit]).await, verf);
    call(&s, &[put(&other)], NFS4ERR_FHEXPIRED).await;
    let mut forged = fh.clone();
    forged[35] ^= 1;
    call(&s, &[put(&forged)], NFS4ERR_FHEXPIRED).await;
    call(
        &s,
        &[(OP_RENEW, old.to_be_bytes().to_vec())],
        NFS4ERR_STALE_CLIENTID,
    )
    .await;
    for op in [
        read(&ONES, 0, 1),
        write(&ZERO, 0, 2, b"x"),
        set(&ZERO, &[16], &[0; 8]),
    ] {
        call(&s, &[put(&fh), op], NFS4ERR_GRACE).await;
    }
    call(&s, &[ROOT, name(OP_REMOVE, "README.txt")], NFS4ERR_GRACE).await;
    let foreign = client(&s, "foreign").await;
    call(
        &s,
        &[ROOT, open(foreign, 0, 3, 0, "README.txt", &[])],
        NFS4ERR_GRACE,
    )
    .await;
    call(&s, &[put(&fh), lock_test(foreign, 2, 10, 1)], NFS4ERR_GRACE).await;
    call(
        &s,
        &[put(&fh), previous(foreign, 1, "open", 3, 0, 0)],
        NFS4ERR_RECLAIM_BAD,
    )
    .await;

    let cid = client(&s, "client").await;
    assert_ne!(cid, old);
    call(
        &s,
        &[put(&fh), previous(cid, 0, "other-owner", 3, 0, 0)],
        NFS4ERR_RECLAIM_BAD,
    )
    .await;
    call(
        &s,
        &[ROOT, lookup("other"), previous(cid, 0, "open", 3, 0, 0)],
        NFS4ERR_RECLAIM_BAD,
    )
    .await;
    for (seq, access, deny, delegation) in [(1, 1, 0, 0), (2, 3, 1, 0), (3, 3, 0, 1)] {
        call(
            &s,
            &[
                put(&fh),
                previous(cid, seq, "open", access, deny, delegation),
            ],
            NFS4ERR_RECLAIM_BAD,
        )
        .await;
    }
    let request = [put(&fh), previous(cid, 4, "open", 3, 0, 0)];
    let result = ok(&s, &request).await;
    assert_eq!(result, ok(&s, &request).await);
    assert_eq!(&result[36..], words(&[4, 0, 0]));
    let sid = array(&result);
    assert_ne!(sid, state);
    call(
        &s,
        &[put(&fh), previous(cid, 5, "open", 3, 0, 0)],
        NFS4ERR_RECLAIM_BAD,
    )
    .await;
    call(
        &s,
        &[put(&fh), lock(cid, &sid, 6, 0, 10, 20)],
        NFS4ERR_GRACE,
    )
    .await;
    call(
        &s,
        &[put(&fh), reclaim(cid, &sid, 7, 1, 9, 21)],
        NFS4ERR_RECLAIM_BAD,
    )
    .await;
    let mut wrong_owner = reclaim(cid, &sid, 8, 0, 10, 20);
    let i = wrong_owner.1.len() - 4;
    wrong_owner.1[i] ^= 1;
    call(&s, &[put(&fh), wrong_owner], NFS4ERR_RECLAIM_BAD).await;
    let mut wrong_mode = reclaim(cid, &sid, 9, 2, 10, 20);
    wrong_mode.1[3] = 1;
    call(&s, &[put(&fh), wrong_mode], NFS4ERR_RECLAIM_BAD).await;
    let request = [put(&fh), reclaim(cid, &sid, 10, 3, 10, 20)];
    let locked = ok(&s, &request).await;
    assert_eq!(locked, ok(&s, &request).await);
    call(
        &s,
        &[put(&fh), more(&locked, 4, 10, 20)],
        NFS4ERR_RECLAIM_BAD,
    )
    .await;
    call(&s, &[put(&fh), close(&sid, 11)], NFS4ERR_LOCKS_HELD).await;
    ok(&s, &[put(&fh), unlock(&locked, 5, 0, u64::MAX)]).await;
    ok(&s, &[put(&fh), close(&sid, 12)]).await;
    drop(s);

    let s = d.start(&fs);
    let cid = client(&s, "client").await;
    call(
        &s,
        &[
            ROOT,
            lookup("README.txt"),
            previous(cid, 0, "open", 3, 0, 0),
        ],
        NFS4ERR_NO_GRACE,
    )
    .await;
    ok(&s, &[ROOT, open(cid, 1, 3, 0, "README.txt", &[])]).await;
}

#[tokio::test]
async fn crash_during_grace_preserves_pending_ranges_and_forgets_unlocks() {
    let d = Directory::new();
    let fs = Arc::new(MemFs::new());
    let s = d.start(&fs);
    let fh = handle(&s, "README.txt").await;
    let cid = client(&s, "client").await;
    let sid = opened(&s, cid, &fh, 3).await;
    ok(&s, &[put(&fh), lock(cid, &sid, 2, 0, 10, u64::MAX)]).await;
    drop(s);

    let s = d.start(&fs);
    let cid = client(&s, "client").await;
    let sid = array(&ok(&s, &[put(&fh), previous(cid, 0, "open", 3, 0, 0)]).await);
    let active = ok(&s, &[put(&fh), reclaim(cid, &sid, 1, 0, 20, 10)]).await;
    ok(&s, &[put(&fh), unlock(&active, 1, 21, 8)]).await;
    drop(s);

    let s = d.start(&fs);
    let cid = client(&s, "client").await;
    let sid = array(&ok(&s, &[put(&fh), previous(cid, 0, "open", 3, 0, 0)]).await);
    call(
        &s,
        &[put(&fh), reclaim(cid, &sid, 1, 0, 20, 10)],
        NFS4ERR_RECLAIM_BAD,
    )
    .await;
    let first = ok(&s, &[put(&fh), reclaim(cid, &sid, 2, 1, 10, 11)]).await;
    ok(&s, &[put(&fh), more(&first, 2, 29, u64::MAX)]).await;
    s.shutdown().await.unwrap();
    call(&s, &[ROOT], NFS4ERR_IO).await;
    let s = d.start(&fs);
    call(&s, &[put(&fh)], NFS4ERR_FHEXPIRED).await;
    ok(&s, &[ROOT, lookup("README.txt"), read(&ZERO, 0, 1)]).await;
}

#[tokio::test]
async fn no_grace_for_provisional_opens_and_no_revival_after_client_reboot() {
    let d = Directory::new();
    let fs = Arc::new(MemFs::new());
    let s = d.start(&fs);
    let cid = client(&s, "client").await;
    ok(&s, &[ROOT, open(cid, 0, 3, 0, "README.txt", &[])]).await;
    drop(s);
    let s = d.start(&fs);
    let cid = client(&s, "client").await;
    let fh = handle(&s, "README.txt").await;
    let sid = opened(&s, cid, &fh, 3).await;
    call(
        &s,
        &[put(&fh), reclaim(cid, &sid, 2, 0, 0, 1)],
        NFS4ERR_NO_GRACE,
    )
    .await;
    drop(s);

    let s = d.start(&fs);
    let (next, v) = pending(&s, "client", 2).await;
    ok(&s, &[confirm_client(next, v)]).await;
    call(
        &s,
        &[put(&fh), previous(next, 0, "open", 3, 0, 0)],
        NFS4ERR_RECLAIM_BAD,
    )
    .await;
    let old = client(&s, "client").await;
    call(
        &s,
        &[put(&fh), previous(old, 0, "open", 3, 0, 0)],
        NFS4ERR_RECLAIM_BAD,
    )
    .await;
    drop(s);
    let s = d.start(&fs);
    let old = client(&s, "client").await;
    call(
        &s,
        &[
            ROOT,
            lookup("README.txt"),
            previous(old, 0, "open", 3, 0, 0),
        ],
        NFS4ERR_NO_GRACE,
    )
    .await;
}

#[tokio::test]
async fn failed_snapshot_never_acknowledges_state_or_continues_serving() {
    let d = Directory::new();
    let fs = Arc::new(MemFs::new());
    let s = d.start(&fs);
    let cid = client(&s, "client").await;
    let fh = handle(&s, "README.txt").await;
    let block = d.0.join("nfs4.state.next");
    fs::create_dir(&block).unwrap();
    // A provisional open has no grant to publish. The first required
    // snapshot is the one acknowledging OPEN_CONFIRM.
    let provisional = array(&ok(&s, &[ROOT, open(cid, 0, 3, 0, "README.txt", &[])]).await);
    call(&s, &[put(&fh), confirm(&provisional, 1)], NFS4ERR_IO).await;
    fs::remove_dir(&block).unwrap();
    call(&s, &[ROOT], NFS4ERR_IO).await;
    assert!(s.shutdown().await.is_err());
    drop(s);
    let s = d.start(&fs);
    call(&s, &[put(&fh)], NFS4ERR_FHEXPIRED).await;
    ok(&s, &[ROOT, lookup("README.txt"), read(&ZERO, 0, 1)]).await;
}

#[test]
fn cancelled_confirmation_keeps_the_directory_locked_until_publication_finishes() {
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Waker},
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let d = Directory::new();
        let fs = Arc::new(MemFs::new());
        let s = d.start(&fs);
        let cid = client(&s, "client").await;
        let fh = handle(&s, "README.txt").await;
        let provisional = array(&ok(&s, &[ROOT, open(cid, 0, 3, 0, "README.txt", &[])]).await);
        // Occupy the only blocking slot. The checkpoint can be submitted
        // but cannot complete before its waiting compound is cancelled.
        let (begun, started) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            begun.send(()).unwrap();
            let _ = wait.recv();
        });
        started.await.unwrap();
        {
            let args = [put(&fh), confirm(&provisional, 1)];
            let mut confirmation = pin!(raw(&s, 0, 2, &args));
            assert!(confirmation
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending());
        }
        call(&s, &[ROOT], NFS4ERR_IO).await;
        assert!(s.shutdown().await.is_err());
        drop(s);
        assert!(matches!(
            Server::with_recovery(fs.clone(), 501, &d.0, b"local-session"),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock
        ));
        release.send(()).unwrap();
        blocker.await.unwrap();
        // A second queued job is a barrier for the first.
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        let s = d.start(&fs);
        call(&s, &[put(&fh), read(&ZERO, 0, 1)], NFS4ERR_GRACE).await;
        s.shutdown().await.unwrap();
    });
}

#[tokio::test]
async fn losing_the_stop_sender_does_not_retire_grants() {
    use localnfs_server::{Listener, Nfs4Server};
    use tokio::{net::TcpListener, sync::watch};
    let d = Directory::new();
    let fs = Arc::new(MemFs::new());
    let s = d.start(&fs);
    let fh = handle(&s, "README.txt").await;
    let cid = client(&s, "client").await;
    opened(&s, cid, &fh, 3).await;
    drop(s);
    let server =
        Nfs4Server::for_owner_with_recovery(fs.clone(), 501, &d.0, b"local-session").unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let (tx, rx) = watch::channel(false);
    drop(tx);
    let result = server
        .serve_until(
            Listener::Loopback {
                listener,
                reserved: false,
            },
            rx,
        )
        .await;
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    let s = d.start(&fs);
    let cid = client(&s, "client").await;
    ok(&s, &[put(&fh), previous(cid, 0, "open", 3, 0, 0)]).await;
    s.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_replacement_at_the_same_name_is_not_the_original_open() {
    let d = Directory::new();
    let fs = Arc::new(MemFs::new());
    let s = d.start(&fs);
    let old = handle(&s, "README.txt").await;
    let cid = client(&s, "client").await;
    opened(&s, cid, &old, 3).await;
    drop(s);
    fs.remove(fs.root_id(), "README.txt").await.unwrap();
    fs.create_file(fs.root_id(), "README.txt", 0o600)
        .await
        .unwrap();

    let s = d.start(&fs);
    let cid = client(&s, "client").await;
    let new = handle(&s, "README.txt").await;
    assert_ne!(old, new);
    call(
        &s,
        &[put(&new), previous(cid, 0, "open", 3, 0, 0)],
        NFS4ERR_RECLAIM_BAD,
    )
    .await;
    // The in-memory backend still retains the original unlinked inode.
    // Reclaim must reject a link count of zero, even with its real handle.
    call(
        &s,
        &[put(&old), previous(cid, 1, "open", 3, 0, 0)],
        NFS4ERR_RECLAIM_BAD,
    )
    .await;
}

#[tokio::test]
async fn synthetic_named_file_handles_cannot_start_grace() {
    let d = Directory::new();
    let fs = Arc::new(MemFs::new());
    let start = || {
        Nfs4State::with_recovery(
            Arc::new(ExportFs::new(fs.clone(), false, false, Duration::ZERO)),
            501,
            &d.0,
            b"named",
        )
        .unwrap()
    };
    let s = start();
    let cid = client(&s, "client").await;
    let dir = opaque(
        &ok(
            &s,
            &[
                ROOT,
                lookup("README.txt"),
                (OP_OPENATTR, words(&[1])),
                GETFH,
            ],
        )
        .await,
    );
    let request = open(cid, 0, 3, 0, "meta", &create(0, &[], &[]));
    let provisional = array(&ok(&s, &[put(&dir), request]).await);
    let fh = opaque(&ok(&s, &[put(&dir), lookup("meta"), GETFH]).await);
    ok(&s, &[put(&fh), confirm(&provisional, 1)]).await;
    drop(s);
    let s = start();
    call(&s, &[put(&fh)], NFS4ERR_FHEXPIRED).await;
    let cid = client(&s, "client").await;
    ok(&s, &[ROOT, open(cid, 0, 3, 0, "README.txt", &[])]).await;
}
