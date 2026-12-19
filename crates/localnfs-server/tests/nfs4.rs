//! Synthetic NFSv4.0 wire tests. All file and client handles come from the
//! server's encoded replies, including those reused across TCP-like calls.
use localnfs_server::{
    nfs4::*,
    rpc::MAX_RECORD,
    xdr::{XdrReader as Reader, XdrWriter as Writer},
};
use localnfs_vfs::{ExportFs, MemFs, Vfs, MAX_IO};
use std::{sync::Arc, time::Duration};

type Server = Nfs4State<MemFs>;
type Arg = (u32, Vec<u8>);
const ROOT: Arg = (OP_PUTROOTFH, Vec::new());
const GETFH: Arg = (OP_GETFH, Vec::new());
const ZERO: [u8; 16] = [0; 16];
const ONES: [u8; 16] = [255; 16];

fn server() -> Server {
    Server::new(Arc::new(MemFs::new()))
}
fn bytes(f: impl FnOnce(&mut Writer)) -> Vec<u8> {
    let mut w = Writer::new();
    f(&mut w);
    w.as_slice().to_vec()
}
fn words(words: &[u32]) -> Vec<u8> {
    bytes(|w| {
        for n in words {
            w.write_u32(*n);
        }
    })
}
fn lookup(name: &str) -> Arg {
    (OP_LOOKUP, bytes(|w| w.write_string(name)))
}
fn put(handle: &[u8]) -> Arg {
    (OP_PUTFH, bytes(|w| w.write_opaque(handle)))
}
fn attr(mask: &[u32]) -> Arg {
    (OP_GETATTR, bytes(|w| w.write_bitmap(mask)))
}
fn opaque(data: &[u8]) -> Vec<u8> {
    Reader::new(data).read_opaque().unwrap().to_vec()
}
fn array(data: &[u8]) -> Vec<u8> {
    Reader::new(data).read_fixed_opaque(16).unwrap().to_vec()
}
fn name(op: u32, n: &str) -> Arg {
    (op, bytes(|w| w.write_string(n)))
}
async fn raw<F: Vfs>(s: &Nfs4State<F>, minor: u32, n: u32, ops: &[Arg]) -> Vec<u8> {
    let call = bytes(|w| {
        w.write_string("test");
        w.write_u32(minor);
        w.write_u32(n);
        for (op, data) in ops {
            w.write_u32(*op);
            w.write_fixed_opaque(data);
        }
    });
    let mut out = Writer::new();
    s.handle_compound(&mut Reader::new(&call), &mut out)
        .await
        .unwrap();
    assert!(out.as_slice().len() <= MAX_RECORD);
    out.as_slice().to_vec()
}

// Prefix operations in call() have void success arms. Return the last arm
// unparsed so tests can check its precise size and field order.
async fn call<F: Vfs>(s: &Nfs4State<F>, ops: &[Arg], status: u32) -> Vec<u8> {
    let reply = raw(s, 0, ops.len() as u32, ops).await;
    let mut r = Reader::new(&reply);
    assert_eq!(
        r.read_u32().unwrap(),
        status,
        "ops {:?}",
        ops.iter().map(|a| a.0).collect::<Vec<_>>()
    );
    assert_eq!(r.read_string().unwrap(), "test");
    assert_eq!(r.read_u32().unwrap(), ops.len() as u32);
    for (i, (op, _)) in ops.iter().enumerate() {
        assert_eq!(
            r.read_u32().unwrap(),
            if (3..=39).contains(op) {
                *op
            } else {
                OP_ILLEGAL
            }
        );
        assert_eq!(
            r.read_u32().unwrap(),
            if i + 1 == ops.len() { status } else { NFS4_OK }
        );
    }
    r.read_fixed_opaque(r.remaining()).unwrap().to_vec()
}
async fn ok<F: Vfs>(s: &Nfs4State<F>, ops: &[Arg]) -> Vec<u8> {
    call(s, ops, 0).await
}
async fn handle<F: Vfs>(s: &Nfs4State<F>, n: &str) -> Vec<u8> {
    opaque(&ok(s, &[ROOT, lookup(n), GETFH]).await)
}

async fn pending<F: Vfs>(s: &Nfs4State<F>, client: &str, verifier: u64) -> (u64, u64) {
    let args = bytes(|w| {
        w.write_u64(verifier);
        w.write_string(client);
        w.write_u32(0);
        w.write_string("tcp");
        w.write_string("127.0.0.1.0.0");
        w.write_u32(0);
    });
    let reply = ok(s, &[(OP_SETCLIENTID, args)]).await;
    let mut r = Reader::new(&reply);
    (r.read_u64().unwrap(), r.read_u64().unwrap())
}
fn confirm_client(cid: u64, verifier: u64) -> Arg {
    (
        OP_SETCLIENTID_CONFIRM,
        bytes(|w| {
            w.write_u64(cid);
            w.write_u64(verifier);
        }),
    )
}
async fn client<F: Vfs>(s: &Nfs4State<F>, n: &str) -> u64 {
    let (cid, v) = pending(s, n, 1).await;
    ok(s, &[confirm_client(cid, v)]).await;
    cid
}

fn open(cid: u64, seq: u32, access: u32, deny: u32, n: &str, how: &[u8]) -> Arg {
    (
        OP_OPEN,
        bytes(|w| {
            w.write_u32(seq);
            w.write_u32(access);
            w.write_u32(deny);
            w.write_u64(cid);
            w.write_string("open");
            w.write_bool(!how.is_empty());
            w.write_fixed_opaque(how);
            w.write_u32(0);
            w.write_string(n);
        }),
    )
}
fn confirm(id: &[u8], seq: u32) -> Arg {
    (
        OP_OPEN_CONFIRM,
        bytes(|w| {
            w.write_fixed_opaque(id);
            w.write_u32(seq);
        }),
    )
}
fn close(id: &[u8], seq: u32) -> Arg {
    (
        OP_CLOSE,
        bytes(|w| {
            w.write_u32(seq);
            w.write_fixed_opaque(id);
        }),
    )
}
fn read(id: &[u8], offset: u64, count: u32) -> Arg {
    (
        OP_READ,
        bytes(|w| {
            w.write_fixed_opaque(id);
            w.write_u64(offset);
            w.write_u32(count);
        }),
    )
}
fn write(id: &[u8], offset: u64, level: u32, data: &[u8]) -> Arg {
    (
        OP_WRITE,
        bytes(|w| {
            w.write_fixed_opaque(id);
            w.write_u64(offset);
            w.write_u32(level);
            w.write_opaque(data);
        }),
    )
}
fn fattr(w: &mut Writer, mask: &[u32], vals: &[u8]) {
    w.write_bitmap(mask);
    w.write_opaque(vals);
}
fn set(id: &[u8], mask: &[u32], vals: &[u8]) -> Arg {
    (
        OP_SETATTR,
        bytes(|w| {
            w.write_fixed_opaque(id);
            fattr(w, mask, vals);
        }),
    )
}
fn create(how: u32, mask: &[u32], vals: &[u8]) -> Vec<u8> {
    bytes(|w| {
        w.write_u32(how);
        fattr(w, mask, vals);
    })
}
fn attrset(reply: &[u8]) -> Vec<u32> {
    let mut r = Reader::new(reply);
    r.read_fixed_opaque(40).unwrap();
    let mask = r.read_bitmap().unwrap();
    assert_eq!(r.read_u32().unwrap(), 0);
    assert_eq!(r.remaining(), 0);
    mask
}

#[tokio::test]
async fn protocol_errors_stop_at_the_failed_operation() {
    let s = server();
    assert_eq!(
        raw(&s, 1, 4, &[]).await,
        bytes(|w| {
            w.write_u32(NFS4ERR_MINOR_VERS_MISMATCH);
            w.write_string("test");
            w.write_u32(0);
        })
    );
    call(&s, &[ROOT, (42, vec![])], NFS4ERR_OP_ILLEGAL).await;
    call(&s, &[(OP_RESTOREFH, vec![])], NFS4ERR_RESTOREFH).await;
    call(&s, &[(OP_DELEGPURGE, vec![0; 8])], NFS4ERR_NOTSUPP).await;
    call(&s, &[ROOT, (OP_OPENATTR, words(&[2]))], NFS4ERR_BADXDR).await;
    call(&s, &[ROOT, (OP_LOOKUP, words(&[16, 0]))], NFS4ERR_BADXDR).await;
    call(&s, &[ROOT, lookup("..")], NFS4ERR_BADNAME).await;
    call(&s, &[ROOT, lookup("a/b")], NFS4ERR_BADCHAR).await;
    call(&s, &[ROOT, lookup(&"n".repeat(256))], NFS4ERR_NAMETOOLONG).await;
    assert_eq!(
        call(&s, &[set(&ZERO, &[], &[])], NFS4ERR_NOFILEHANDLE).await,
        words(&[0])
    );
    assert_eq!(
        raw(&s, 0, 3, &[ROOT, lookup("absent"), GETFH]).await,
        raw(&s, 0, 2, &[ROOT, lookup("absent")]).await
    );
    let excessive = raw(&s, 0, 200, &vec![ROOT; 200]).await;
    assert_eq!(
        Reader::new(&excessive).read_u32().unwrap(),
        NFS4ERR_RESOURCE
    );
    let destructive = raw(&s, 0, u32::MAX, &[ROOT, name(OP_REMOVE, "README.txt")]).await;
    assert_eq!(destructive, excessive);
    assert_eq!(&destructive[12..], &0u32.to_be_bytes());
    ok(&s, &[ROOT, lookup("README.txt")]).await;
}

#[tokio::test]
async fn scoped_handles_security_and_stale_files() {
    let s = server();
    let handle = handle(&s, "README.txt").await;
    assert_eq!(opaque(&ok(&s, &[put(&handle), GETFH]).await), handle);
    let mut bad = handle.clone();
    *bad.last_mut().unwrap() ^= 1;
    call(&s, &[put(&bad)], NFS4ERR_BADHANDLE).await;
    call(&s, &[put(&1u64.to_be_bytes())], NFS4ERR_BADHANDLE).await;
    call(&server(), &[put(&handle)], NFS4ERR_BADHANDLE).await;
    call(
        &Server::new(s.fs.clone()),
        &[put(&handle)],
        NFS4ERR_FHEXPIRED,
    )
    .await;
    assert_eq!(
        ok(&s, &[ROOT, name(OP_SECINFO, "README.txt")]).await,
        words(&[1, 1])
    );
    call(&s, &[ROOT, name(OP_SECINFO, "missing")], NFS4ERR_NOENT).await;
    call(&s, &[ROOT, (OP_LOOKUPP, vec![])], NFS4ERR_NOENT).await;
    ok(&s, &[ROOT, name(OP_REMOVE, "README.txt")]).await;
    call(&s, &[put(&handle)], NFS4ERR_STALE).await;
}

#[tokio::test]
async fn client_reboot_cancels_old_shares_only_after_confirmation() {
    let s = server();
    let fh = handle(&s, "README.txt").await;
    let (cid, v) = pending(&s, "client", 1).await;
    let renew = (OP_RENEW, cid.to_be_bytes().to_vec());
    call(&s, std::slice::from_ref(&renew), NFS4ERR_STALE_CLIENTID).await;
    call(&s, &[confirm_client(cid, !v)], NFS4ERR_STALE_CLIENTID).await;
    ok(&s, &[confirm_client(cid, v), confirm_client(cid, v)]).await;
    let provisional = array(&ok(&s, &[ROOT, open(cid, 0, 1, 2, "README.txt", &[])]).await);
    let state = ok(&s, &[put(&fh), confirm(&provisional, 1)]).await;
    let (same, new_v) = pending(&s, "client", 1).await;
    assert_eq!(cid, same);
    assert_ne!(v, new_v);
    ok(&s, &[confirm_client(same, new_v)]).await;
    let (next, reboot) = pending(&s, "client", 2).await;
    assert_ne!(cid, next);
    call(&s, &[put(&fh), write(&ZERO, 0, 0, b"x")], NFS4ERR_LOCKED).await;
    ok(&s, &[confirm_client(next, reboot)]).await;
    call(&s, &[renew], NFS4ERR_STALE_CLIENTID).await;
    call(&s, &[put(&fh), read(&state, 0, 1)], NFS4ERR_BAD_STATEID).await;
    ok(&s, &[put(&fh), write(&ZERO, 0, 0, b"x")]).await;
}

#[tokio::test]
async fn share_denials_stateids_replay_and_sequence_wrap() {
    let s = server();
    let a = client(&s, "a").await;
    let b = client(&s, "b").await;
    let fh = handle(&s, "README.txt").await;
    let request = [ROOT, open(a, u32::MAX, 1, 3, "README.txt", &[])];
    let first = ok(&s, &request).await;
    let sid = array(&first);
    assert_eq!(first, ok(&s, &request).await);
    assert_eq!(&first[36..40], 6u32.to_be_bytes());
    call(&s, &[put(&fh), read(&sid, 0, 4)], NFS4ERR_BAD_STATEID).await;
    let confirm = [put(&fh), confirm(&sid, 1)];
    let active = ok(&s, &confirm).await;
    assert_eq!(active, ok(&s, &confirm).await);
    call(&s, &[put(&fh), read(&sid, 0, 4)], NFS4ERR_OLD_STATEID).await;
    call(&s, &[put(&fh), read(&ZERO, 0, 4)], NFS4ERR_LOCKED).await;
    call(&s, &[put(&fh), write(&ONES, 0, 0, b"x")], NFS4ERR_LOCKED).await;
    call(
        &s,
        &[put(&fh), write(&active, 0, 0, b"x")],
        NFS4ERR_OPENMODE,
    )
    .await;
    let mut bad = ZERO;
    bad[3] = 1;
    call(&s, &[put(&fh), read(&bad, 0, 4)], NFS4ERR_BAD_STATEID).await;
    assert_eq!(
        ok(&s, &[put(&fh), read(&ONES, 0, 4)]).await,
        ok(&s, &[put(&fh), read(&active, 0, 4)]).await
    );
    call(
        &s,
        &[
            ROOT,
            open(b, 1, 2, 0, "README.txt", &create(0, &[16], &[0; 8])),
        ],
        NFS4ERR_SHARE_DENIED,
    )
    .await;
    assert!(!s
        .fs
        .read(
            s.fs.lookup(s.fs.root_id(), "README.txt").await.unwrap(),
            0,
            8
        )
        .await
        .unwrap()
        .0
        .is_empty());
    call(&s, &[put(&fh), close(&active, 4)], NFS4ERR_BAD_SEQID).await;
    let done = [put(&fh), close(&active, 2)];
    assert_eq!(ok(&s, &done).await, ok(&s, &done).await);
    call(&s, &[put(&fh), read(&active, 0, 1)], NFS4ERR_BAD_STATEID).await;
    ok(&s, &[ROOT, open(b, 2, 2, 0, "README.txt", &[])]).await;
}

#[tokio::test]
async fn guarded_unchecked_and_exclusive_creation() {
    let s = server();
    let a = client(&s, "a").await;
    let b = client(&s, "b").await;
    let attrs = create(1, &[16, 2], &words(&[0, 12, 0o640]));
    let guarded = [ROOT, open(a, 1, 3, 0, "new", &attrs)];
    let reply = ok(&s, &guarded).await;
    assert_eq!(attrset(&reply), vec![16, 2]);
    let id = s.fs.lookup(s.fs.root_id(), "new").await.unwrap();
    let actual = s.fs.getattr(id).await.unwrap();
    assert_eq!((actual.mode, actual.size), (0o640, 12));
    call(&s, &[ROOT, open(b, 1, 3, 0, "new", &attrs)], NFS4ERR_EXIST).await;
    let ignore = create(0, &[16, 2], &words(&[0, 5, 0o111]));
    let reply = ok(&s, &[ROOT, open(b, 2, 3, 0, "new", &ignore)]).await;
    assert!(attrset(&reply).is_empty());
    assert_eq!(s.fs.getattr(id).await.unwrap().size, 12);
    let fh = handle(&s, "new").await;
    ok(&s, &[put(&fh), confirm(&array(&reply), 3)]).await;
    let trunc = [ROOT, open(b, 4, 2, 0, "new", &create(0, &[16], &[0; 8]))];
    assert_eq!(attrset(&ok(&s, &trunc).await), vec![16]);
    assert_eq!(s.fs.getattr(id).await.unwrap().size, 0);
    s.fs.write(id, 0, b"after").await.unwrap();
    ok(&s, &trunc).await;
    assert_eq!(
        s.fs.getattr(id).await.unwrap().size,
        5,
        "replay must not truncate twice"
    );
    let exclusive = words(&[2, 0xf0000001, 0x12345678]);
    let reply = ok(&s, &[ROOT, open(b, 5, 3, 0, "exclusive", &exclusive)]).await;
    assert_eq!(attrset(&reply), vec![0, (1 << 15) | (1 << 21)]);
    let restarted = Server::new(s.fs.clone());
    let c = client(&restarted, "c").await;
    ok(
        &restarted,
        &[ROOT, open(c, 0, 3, 0, "exclusive", &exclusive)],
    )
    .await;
    call(
        &restarted,
        &[ROOT, open(c, 1, 3, 0, "exclusive", &words(&[2, 1, 0]))],
        NFS4ERR_EXIST,
    )
    .await;
}

fn lock(cid: u64, state: &[u8], open_seq: u32, seq: u32, start: u64, len: u64) -> Arg {
    (
        OP_LOCK,
        bytes(|w| {
            w.write_u32(2);
            w.write_bool(false);
            w.write_u64(start);
            w.write_u64(len);
            w.write_bool(true);
            w.write_u32(open_seq);
            w.write_fixed_opaque(state);
            w.write_u32(seq);
            w.write_u64(cid);
            w.write_string("locks");
        }),
    )
}
fn lock_test(cid: u64, kind: u32, start: u64, len: u64) -> Arg {
    (
        OP_LOCKT,
        bytes(|w| {
            w.write_u32(kind);
            w.write_u64(start);
            w.write_u64(len);
            w.write_u64(cid);
            w.write_string("locks");
        }),
    )
}
fn unlock(id: &[u8], seq: u32, start: u64, len: u64) -> Arg {
    (
        OP_LOCKU,
        bytes(|w| {
            w.write_u32(3);
            w.write_u32(seq);
            w.write_fixed_opaque(id);
            w.write_u64(start);
            w.write_u64(len);
        }),
    )
}
fn downgrade(id: &[u8], seq: u32, access: u32) -> Arg {
    (
        OP_OPEN_DOWNGRADE,
        bytes(|w| {
            w.write_fixed_opaque(id);
            w.write_u32(seq);
            w.write_u32(access);
            w.write_u32(0);
        }),
    )
}
async fn opened(s: &Server, cid: u64, fh: &[u8], access: u32) -> Vec<u8> {
    let provisional = array(&ok(s, &[ROOT, open(cid, 0, access, 0, "README.txt", &[])]).await);
    ok(s, &[put(fh), confirm(&provisional, 1)]).await
}

#[tokio::test]
async fn lock_conflict_replay_partial_unlock_and_release() {
    let s = server();
    let fh = handle(&s, "README.txt").await;
    let a = client(&s, "a").await;
    let b = client(&s, "b").await;
    let open_a = opened(&s, a, &fh, 3).await;
    let open_b = opened(&s, b, &fh, 3).await;
    let first = [put(&fh), lock(a, &open_a, 2, 0, 10, 20)];
    let locked = ok(&s, &first).await;
    assert_eq!(locked, ok(&s, &first).await);
    let second = [put(&fh), lock(b, &open_b, 2, 0, 14, 3)];
    let denied = call(&s, &second, NFS4ERR_DENIED).await;
    assert_eq!(
        denied,
        bytes(|w| {
            w.write_u64(10);
            w.write_u64(20);
            w.write_u32(2);
            w.write_u64(a);
            w.write_string("locks");
        })
    );
    assert_eq!(
        call(&s, &[put(&fh), lock_test(b, 3, 24, 2)], NFS4ERR_DENIED).await,
        denied
    );
    ok(&s, &[put(&fh), lock_test(a, 4, 10, u64::MAX)]).await;
    call(&s, &[put(&fh), lock_test(a, 4, u64::MAX, 2)], NFS4ERR_INVAL).await;
    call(&s, &[put(&fh), close(&open_a, 3)], NFS4ERR_LOCKS_HELD).await;
    let release = (
        OP_RELEASE_LOCKOWNER,
        bytes(|w| {
            w.write_u64(a);
            w.write_string("locks");
        }),
    );
    call(&s, std::slice::from_ref(&release), NFS4ERR_LOCKS_HELD).await;
    let split = ok(&s, &[put(&fh), unlock(&locked, 1, 13, 6)]).await;
    assert_eq!(
        call(&s, &second, NFS4ERR_DENIED).await,
        denied,
        "a replayed denial is still a denial"
    );
    ok(&s, &[put(&fh), lock_test(b, 1, 13, 6)]).await;
    call(&s, &[put(&fh), lock_test(b, 1, 12, 2)], NFS4ERR_DENIED).await;
    call(&s, &[put(&fh), lock_test(b, 2, 18, 2)], NFS4ERR_DENIED).await;
    ok(&s, &[put(&fh), lock(b, &open_b, 3, 1, 14, 3)]).await;
    let change = (
        OP_LOCK,
        bytes(|w| {
            w.write_u32(1);
            w.write_bool(false);
            w.write_u64(10);
            w.write_u64(3);
            w.write_bool(false);
            w.write_fixed_opaque(&split);
            w.write_u32(2);
        }),
    );
    let read_lock = ok(&s, &[put(&fh), change]).await;
    ok(&s, &[put(&fh), lock_test(b, 1, 10, 3)]).await;
    call(&s, &[put(&fh), lock_test(b, 2, 10, 3)], NFS4ERR_DENIED).await;
    let released = ok(&s, &[put(&fh), unlock(&read_lock, 3, 0, u64::MAX)]).await;
    ok(&s, &[put(&fh), read(&released, 0, 1)]).await;
    ok(&s, &[release]).await;
    call(&s, &[put(&fh), read(&released, 0, 1)], NFS4ERR_BAD_STATEID).await;
    ok(&s, &[put(&fh), close(&open_a, 4)]).await;
}

#[tokio::test]
async fn upgrade_and_downgrade_track_original_shares() {
    let s = server();
    let a = client(&s, "a").await;
    let fh = handle(&s, "README.txt").await;
    let initial = opened(&s, a, &fh, 1).await;
    let both = array(&ok(&s, &[ROOT, open(a, 2, 2, 0, "README.txt", &[])]).await);
    assert_eq!(&initial[4..], &both[4..]);
    ok(&s, &[put(&fh), write(&both, 0, 2, b"x")]).await;
    let other =
        s.fs.create_file(s.fs.root_id(), "other", 0o600)
            .await
            .unwrap();
    call(
        &s,
        &[ROOT, lookup("other"), read(&both, 0, 1)],
        NFS4ERR_BAD_STATEID,
    )
    .await;
    assert_eq!(s.fs.getattr(other).await.unwrap().size, 0);
    let down = ok(&s, &[put(&fh), downgrade(&both, 3, 1)]).await;
    call(&s, &[put(&fh), downgrade(&down, 4, 2)], NFS4ERR_INVAL).await;
    call(&s, &[put(&fh), write(&down, 0, 0, b"x")], NFS4ERR_OPENMODE).await;
    call(
        &s,
        &[put(&fh), lock(a, &down, 5, 1, 0, 8)],
        NFS4ERR_OPENMODE,
    )
    .await;
    ok(&s, &[ROOT, name(OP_REMOVE, "README.txt")]).await;
    ok(&s, &[put(&fh), read(&down, 0, 1)]).await;
    ok(&s, &[put(&fh), close(&down, 6)]).await;
    call(&s, &[put(&fh)], NFS4ERR_STALE).await;
}

#[tokio::test]
async fn a_share_upgrade_conflicts_only_with_other_open_owners() {
    let s = server();
    let a = client(&s, "a").await;
    let b = client(&s, "b").await;
    let fh = handle(&s, "README.txt").await;
    let provisional = array(&ok(&s, &[ROOT, open(a, 0, 1, 2, "README.txt", &[])]).await);
    let original = ok(&s, &[put(&fh), confirm(&provisional, 1)]).await;
    let upgraded = array(&ok(&s, &[ROOT, open(a, 2, 2, 0, "README.txt", &[])]).await);
    assert_eq!(&original[4..], &upgraded[4..]);
    call(
        &s,
        &[ROOT, open(b, 0, 2, 0, "README.txt", &[])],
        NFS4ERR_SHARE_DENIED,
    )
    .await;
    ok(&s, &[put(&fh), write(&upgraded, 0, 2, b"ours")]).await;
    ok(&s, &[put(&fh), close(&upgraded, 3)]).await;
    ok(&s, &[ROOT, open(b, 1, 2, 0, "README.txt", &[])]).await;
}

#[tokio::test]
async fn competing_blocking_locks_poll_without_holding_the_state_guard() {
    let s = server();
    let fh = handle(&s, "README.txt").await;
    let a = client(&s, "first").await;
    let b = client(&s, "second").await;
    let state_a = opened(&s, a, &fh, 3).await;
    let state_b = opened(&s, b, &fh, 3).await;
    let blocking = |cid, id: &[u8], seq| {
        let mut request = lock(cid, id, seq + 2, seq, 0, u64::MAX);
        request.1[..4].copy_from_slice(&4u32.to_be_bytes());
        [put(&fh), request]
    };
    let first = blocking(a, &state_a, 0);
    let second = blocking(b, &state_b, 0);
    let (left, right) = tokio::join!(raw(&s, 0, 2, &first), raw(&s, 0, 2, &second));
    let (winner, denied, retry, next) = if left[..4] == NFS4_OK.to_be_bytes() {
        (left, right, second, blocking(b, &state_b, 1))
    } else {
        (right, left, first, blocking(a, &state_a, 1))
    };
    assert_eq!(&winner[..4], &NFS4_OK.to_be_bytes());
    assert_eq!(&denied[..4], &NFS4ERR_DENIED.to_be_bytes());
    let id = array(&winner[32..]);
    ok(&s, &[put(&fh), unlock(&id, 1, 0, u64::MAX)]).await;
    assert_eq!(raw(&s, 0, 2, &retry).await, denied);
    ok(&s, &next).await;
}

#[tokio::test]
async fn exact_readdir_byte_limit_and_cookie_verification() {
    let s = server();
    let dir = s.fs.create_dir(s.fs.root_id(), "d", 0o700).await.unwrap();
    s.fs.create_file(dir, "a", 0o600).await.unwrap();
    s.fs.create_file(dir, "b", 0o600).await.unwrap();
    let fh = handle(&s, "d").await;
    let list = |cookie, verifier, dircount, maxcount| {
        [
            put(&fh),
            (
                OP_READDIR,
                bytes(|w| {
                    w.write_u64(cookie);
                    w.write_u64(verifier);
                    w.write_u32(dircount);
                    w.write_u32(maxcount);
                    w.write_bitmap(&[]);
                }),
            ),
        ]
    };
    call(&s, &list(0, 0, 0, 43), NFS4ERR_TOOSMALL).await;
    let page = ok(&s, &list(0, 0, 0, 44)).await;
    assert_eq!(page.len(), 44);
    assert_eq!(ok(&s, &list(0, 0, 16, 4096)).await, page);
    let mut r = Reader::new(&page);
    let v = r.read_u64().unwrap();
    assert!(r.read_bool().unwrap());
    let cookie = r.read_u64().unwrap();
    assert!(cookie >= 3);
    assert_eq!(r.read_string().unwrap(), "a");
    assert!(r.read_bitmap().unwrap().is_empty());
    assert!(r.read_opaque().unwrap().is_empty());
    assert!(!r.read_bool().unwrap());
    assert!(!r.read_bool().unwrap());
    let second = ok(&s, &list(cookie, v, 0, 44)).await;
    assert_eq!(&second[40..], 1u32.to_be_bytes());
    call(&s, &list(2, v, 0, 44), NFS4ERR_BAD_COOKIE).await;
    call(&s, &list(cookie, !v, 0, 44), NFS4ERR_NOT_SAME).await;
    s.fs.create_file(dir, "c", 0o600).await.unwrap();
    call(&s, &list(cookie, v, 0, 44), NFS4ERR_NOT_SAME).await;
}

#[tokio::test]
async fn creation_time_is_independent_and_uses_nfstime4_on_the_wire() {
    let fs = Arc::new(MemFs::new());
    let s = Nfs4State::new(Arc::new(ExportFs::new(
        fs,
        false,
        false,
        Duration::from_secs(1),
    )));
    let file = handle(&s, "README.txt").await;
    let mask = [0, 1 << 18];
    let old_mtime = ok(&s, &[put(&file), attr(&[0, 1 << 21])]).await;
    let raw_birth = words(&[0, 1234567, 765432100]);
    let reply = ok(&s, &[put(&file), set(&ZERO, &mask, &raw_birth)]).await;
    assert_eq!(reply, words(&[2, 0, mask[1]]));
    let expected = bytes(|w| fattr(w, &mask, &raw_birth));
    assert_eq!(ok(&s, &[put(&file), attr(&mask)]).await, expected);
    ok(&s, &[put(&file), (OP_VERIFY, expected.clone())]).await;
    assert_eq!(ok(&s, &[put(&file), attr(&[0, 1 << 21])]).await, old_mtime);
    let original = ok(&s, &[put(&file), attr(&[16])]).await;
    let invalid = set(&ZERO, &[16, mask[1]], &words(&[0, 0, 0, 1, 1_000_000_000]));
    call(&s, &[put(&file), invalid], NFS4ERR_INVAL).await;
    assert_eq!(ok(&s, &[put(&file), attr(&[16])]).await, original);
    let cid = client(&s, "birth-test").await;
    let how = create(1, &mask, &raw_birth);
    let opened = ok(&s, &[ROOT, open(cid, 1, 3, 0, "created", &how)]).await;
    assert_eq!(attrset(&opened), mask);
    assert_eq!(
        ok(&s, &[ROOT, lookup("created"), attr(&mask)]).await,
        expected
    );
    let mkdir = (
        OP_CREATE,
        bytes(|w| {
            w.write_u32(2);
            w.write_string("folder");
            fattr(w, &mask, &raw_birth);
        }),
    );
    ok(&s, &[ROOT, mkdir]).await;
    assert_eq!(
        ok(&s, &[ROOT, lookup("folder"), attr(&mask)]).await,
        expected
    );
}

#[tokio::test]
async fn attributes_permissions_times_statfs_and_verify() {
    let s = server();
    let fh = handle(&s, "README.txt").await;
    let id = s.fs.lookup(s.fs.root_id(), "README.txt").await.unwrap();
    let mask = [16, 2 | (1 << 16) | (1 << 22)];
    let vals = bytes(|w| {
        w.write_u64(5);
        w.write_u32(0o400);
        w.write_u32(1);
        w.write_i64(-9);
        w.write_u32(120);
        w.write_u32(1);
        w.write_i64(123);
        w.write_u32(123_456_789);
    });
    let set_mask = ok(&s, &[put(&fh), set(&ZERO, &mask, &vals)]).await;
    assert_eq!(set_mask, words(&[2, mask[0], mask[1]]));
    let actual = s.fs.getattr(id).await.unwrap();
    assert_eq!((actual.mode, actual.size), (0o400, 5));
    assert_eq!((actual.atime.secs, actual.mtime.nsecs), (-9, 123_456_789));
    assert_eq!(
        ok(&s, &[put(&fh), (OP_ACCESS, words(&[0x3f]))]).await,
        words(&[0x2d, 1])
    );
    call(&s, &[put(&fh), write(&ZERO, 0, 0, b"x")], NFS4ERR_ACCESS).await;
    let wrong = set(&ZERO, &[0, 1 << 22], &words(&[1, 0, 0, 1_000_000_000]));
    assert_eq!(
        call(&s, &[put(&fh), wrong], NFS4ERR_INVAL).await,
        words(&[0])
    );
    call(&s, &[put(&fh), set(&ZERO, &[0, 2], &[])], NFS4ERR_BADXDR).await;
    call(
        &s,
        &[put(&fh), set(&ZERO, &[1 << 12], &[])],
        NFS4ERR_ATTRNOTSUPP,
    )
    .await;
    call(&s, &[put(&fh), attr(&mask)], NFS4ERR_INVAL).await;
    let stat = s.fs.statfs().await.unwrap();
    let mask = [(1 << 19) | (7 << 21), 15 << 10];
    let out = ok(&s, &[put(&fh), attr(&mask)]).await;
    let mut r = Reader::new(&out);
    assert_eq!(r.read_bitmap().unwrap(), mask);
    let mut values = Reader::new(r.read_opaque().unwrap());
    assert_eq!(values.read_opaque().unwrap(), fh);
    for val in [
        stat.files_available,
        stat.files_free,
        stat.files,
        stat.available,
        stat.free,
        stat.total,
        actual.allocated,
    ] {
        assert_eq!(values.read_u64().unwrap(), val);
    }
    assert_eq!(values.remaining(), 0);
    ok(&s, &[put(&fh), (OP_VERIFY, out.clone())]).await;
    call(&s, &[put(&fh), (OP_NVERIFY, out)], NFS4ERR_SAME).await;
}

#[tokio::test]
async fn link_symlink_rename_and_named_attribute_files() {
    let fs = Arc::new(MemFs::new());
    let s = Nfs4State::new(Arc::new(ExportFs::new(
        fs.clone(),
        false,
        false,
        Duration::ZERO,
    )));
    let symlink = (
        OP_CREATE,
        bytes(|w| {
            w.write_u32(5);
            w.write_string("README.txt");
            w.write_string("sym");
            fattr(w, &[0, 2], &words(&[0o777]));
        }),
    );
    let result = ok(&s, &[ROOT, symlink]).await;
    assert_eq!(&result[20..], words(&[2, 0, 2]));
    assert_eq!(
        opaque(&ok(&s, &[ROOT, lookup("sym"), (OP_READLINK, vec![])]).await),
        b"README.txt"
    );
    let orig = handle(&s, "README.txt").await;
    ok(
        &s,
        &[
            put(&orig),
            (OP_SAVEFH, vec![]),
            ROOT,
            name(OP_LINK, "other"),
        ],
    )
    .await;
    assert_eq!(handle(&s, "other").await, orig);
    let rename = (
        OP_RENAME,
        bytes(|w| {
            w.write_string("other");
            w.write_string("renamed");
        }),
    );
    ok(&s, &[ROOT, (OP_SAVEFH, vec![]), rename]).await;
    assert_eq!(handle(&s, "renamed").await, orig);
    let openattr = |create: u32| (OP_OPENATTR, words(&[create]));
    call(&s, &[put(&orig), openattr(0)], NFS4ERR_NOENT).await;
    let dir = opaque(&ok(&s, &[put(&orig), openattr(1), GETFH]).await);
    assert_eq!(ok(&s, &[put(&dir), attr(&[2])]).await, words(&[1, 2, 4, 8]));
    let cid = client(&s, "c").await;
    call(
        &s,
        &[put(&dir), open(cid, 0, 3, 0, "x", &words(&[2, 0, 0]))],
        NFS4ERR_INVAL,
    )
    .await;
    let reply = ok(
        &s,
        &[put(&dir), open(cid, 1, 3, 0, "x", &create(0, &[], &[]))],
    )
    .await;
    let x = opaque(&ok(&s, &[put(&dir), lookup("x"), GETFH]).await);
    let state = ok(&s, &[put(&x), confirm(&array(&reply), 2)]).await;
    ok(&s, &[put(&x), write(&state, 0, 2, b"data")]).await;
    assert_eq!(ok(&s, &[put(&x), attr(&[2])]).await, words(&[1, 2, 4, 9]));
    assert_eq!(
        ok(&s, &[put(&orig), attr(&[128])]).await,
        words(&[1, 128, 4, 1])
    );
    assert_eq!(
        fs.getxattr(fs.lookup(fs.root_id(), "README.txt").await.unwrap(), "x")
            .await
            .unwrap(),
        b"data"
    );
}

#[tokio::test]
async fn write_commit_verifiers_bounds_and_short_read() {
    let s = server();
    let fh = handle(&s, "README.txt").await;
    let commit = (OP_COMMIT, words(&[0, 0, 0]));
    let v = ok(&s, &[put(&fh), commit.clone()]).await;
    assert_eq!(v.len(), 8);
    for level in 0..=2 {
        let reply = ok(&s, &[put(&fh), write(&ZERO, 0, level, b"data")]).await;
        assert_eq!(&reply[..8], words(&[4, level]));
        assert_eq!(&reply[8..], v);
    }
    call(
        &s,
        &[put(&fh), write(&ZERO, u64::MAX, 2, b"x")],
        NFS4ERR_FBIG,
    )
    .await;
    call(&s, &[put(&fh), write(&ZERO, 0, 3, b"x")], NFS4ERR_INVAL).await;
    call(
        &s,
        &[put(&fh), write(&ZERO, 0, 0, &vec![0; MAX_IO + 1])],
        NFS4ERR_INVAL,
    )
    .await;
    call(&s, &[ROOT, commit.clone()], NFS4ERR_ISDIR).await;
    let other = Server::new(s.fs.clone());
    assert_ne!(v, ok(&other, &[ROOT, lookup("README.txt"), commit]).await);
    let id = s.fs.lookup(s.fs.root_id(), "README.txt").await.unwrap();
    s.fs.write(id, MAX_IO as u64, b"!").await.unwrap();
    let single = ok(&s, &[put(&fh), read(&ZERO, 0, u32::MAX)]).await;
    assert_eq!(single.len(), MAX_IO + 8);
    assert_eq!(&single[..8], words(&[0, MAX_IO as u32]));
    let tail = ok(&s, &[put(&fh), read(&ZERO, MAX_IO as u64, u32::MAX)]).await;
    assert_eq!(&tail[..8], words(&[1, 1]));
    assert_eq!(&tail[8..], b"!\0\0\0");
    let beyond = ok(&s, &[put(&fh), read(&ZERO, u64::MAX, u32::MAX)]).await;
    assert_eq!(beyond, words(&[1, 0]));
    let mut many = vec![put(&fh)];
    many.extend(vec![read(&ZERO, 0, u32::MAX); 8]);
    let big = raw(&s, 0, many.len() as u32, &many).await;
    assert_eq!(Reader::new(&big).read_u32().unwrap(), NFS4ERR_RESOURCE);
}

#[tokio::test]
async fn read_only_export_never_grants_writes() {
    let s = Nfs4State::new(Arc::new(ExportFs::new(
        Arc::new(MemFs::new()),
        false,
        true,
        Duration::ZERO,
    )));
    let fh = handle(&s, "README.txt").await;
    assert_eq!(
        ok(&s, &[put(&fh), (OP_ACCESS, words(&[0x3f]))]).await,
        words(&[0x2d, 1])
    );
    call(&s, &[put(&fh), write(&ZERO, 0, 0, b"x")], NFS4ERR_ROFS).await;
    call(&s, &[put(&fh), set(&ZERO, &[16], &[0; 8])], NFS4ERR_ROFS).await;
    call(&s, &[put(&fh), (OP_OPENATTR, words(&[1]))], NFS4ERR_ROFS).await;
    let cid = client(&s, "readonly").await;
    call(
        &s,
        &[ROOT, open(cid, 1, 2, 0, "README.txt", &[])],
        NFS4ERR_ROFS,
    )
    .await;
    call(&s, &[ROOT, name(OP_REMOVE, "README.txt")], NFS4ERR_ROFS).await;
    ok(&s, &[put(&fh), read(&ZERO, 0, 4)]).await;
}

// A small failure-injection backend. Match Vfs's boxed future signatures
// directly, keeping the test independent of the backend's proc macro.
#[path = "faults"]
mod faults {
    use super::*;
    use localnfs_vfs::{DirAttr, DirEntry, FileAttr, SetAttr, StatFs, VfsError, VfsResult};
    use std::{
        future::Future,
        pin::Pin,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Mutex,
        },
    };

    type Reply<'a, T> = Pin<Box<dyn Future<Output = VfsResult<T>> + Send + 'a>>;
    #[derive(Default)]
    struct Failing {
        inner: MemFs,
        syncs: Mutex<Vec<bool>>,
        fail_metadata: bool,
        partial_resize: bool,
        listing: Option<(u64, bool)>,
        pause_getattr: Option<(tokio::sync::Semaphore, tokio::sync::Semaphore)>,
        pause_sync: Option<(tokio::sync::Semaphore, tokio::sync::Semaphore)>,
        metadata_syncs: AtomicUsize,
        metadata_reads: AtomicUsize,
        fail_getattr: Option<usize>,
        no_space_on_sync: bool,
        fail_close: bool,
    }

    macro_rules! forward {
        ($name:ident $(<$($life:lifetime),+>)? ($($arg:ident:$ty:ty),*) -> $ret:ty) => {
            fn $name<'s:'f,$($($life:'f,)+)?'f>(&'s self,$($arg:$ty),*) -> Reply<'f,$ret> where Self:'f{
                self.inner.$name($($arg),*)
            }
        }
    }
    impl Vfs for Failing {
        fn validate_setattr(&self, changes: SetAttr) -> VfsResult<()> {
            if changes.mode.is_some_and(|mode| mode > 0o777) {
                return Err(VfsError::Unsupported);
            }
            self.inner.validate_setattr(changes)
        }
        fn root_id(&self) -> u64 {
            self.inner.root_id()
        }
        fn getattr<'s: 'f, 'f>(&'s self, id: u64) -> Reply<'f, FileAttr>
        where
            Self: 'f,
        {
            Box::pin(async move {
                let call = self.metadata_reads.fetch_add(1, Ordering::SeqCst) + 1;
                if self.fail_getattr == Some(call) {
                    return Err(VfsError::Stale);
                }
                if let Some((entered, release)) = &self.pause_getattr {
                    entered.add_permits(1);
                    release.acquire().await.unwrap().forget();
                }
                self.inner.getattr(id).await
            })
        }
        forward!(lookup<'n>(id:u64,name:&'n str)->u64);
        forward!(parent_of(id: u64) -> u64);
        forward!(readdir(id: u64, cookie: u64, limit: usize) -> (Vec<DirEntry>, bool));
        fn readdir_attrs<'s: 'f, 'a: 'f, 'f>(
            &'s self,
            ids: &'a [u64],
            want_named: bool,
        ) -> Reply<'f, Option<Vec<VfsResult<DirAttr>>>>
        where
            Self: 'f,
        {
            Box::pin(async move {
                let Some((opaque, mismatch)) = self.listing else {
                    return Ok(None);
                };
                assert!(ids.len() <= localnfs_vfs::MAX_DIR_BATCH);
                let mut rows = Vec::new();
                for &id in ids {
                    let (mut attr, birthtime) = self.inner.getattr_with_birthtime(id).await?;
                    if mismatch {
                        attr.id += 1;
                    }
                    if id == opaque {
                        attr.mode = 0;
                    }
                    rows.push(Ok(DirAttr {
                        attr,
                        birthtime,
                        has_named: want_named && id != opaque,
                        opaque: id == opaque,
                    }));
                }
                Ok(Some(rows))
            })
        }
        forward!(read(id: u64, offset: u64, count: u32) -> (Vec<u8>, bool));
        forward!(write<'d>(id:u64,offset:u64,data:&'d [u8])->u32);
        forward!(create_file<'n>(id:u64,name:&'n str,mode:u32)->u64);
        forward!(create_dir<'n>(id:u64,name:&'n str,mode:u32)->u64);
        forward!(remove<'n>(id:u64,name:&'n str)->());
        forward!(rename<'a,'b>(id:u64,old:&'a str,dest:u64,new:&'b str)->());
        fn sync_volume<'s: 'f, 'f>(&'s self) -> Reply<'f, ()>
        where
            Self: 'f,
        {
            Box::pin(async move {
                if let Some((entered, release)) = &self.pause_sync {
                    entered.add_permits(1);
                    release.acquire().await.unwrap().forget();
                }
                self.metadata_syncs.fetch_add(1, Ordering::SeqCst);
                if self.fail_metadata {
                    return Err(VfsError::Io("metadata barrier".into()));
                }
                self.inner.sync_volume().await
            })
        }
        forward!(open(id: u64, write: bool) -> ());
        fn close<'s: 'f, 'f>(&'s self, id: u64) -> Reply<'f, ()>
        where
            Self: 'f,
        {
            if self.fail_close {
                Box::pin(async { Err(VfsError::Io("close".into())) })
            } else {
                self.inner.close(id)
            }
        }
        fn statfs<'s: 'f, 'f>(&'s self) -> Reply<'f, StatFs>
        where
            Self: 'f,
        {
            Box::pin(async { Err(VfsError::Io("statfs".into())) })
        }
        fn fsync<'s: 'f, 'f>(&'s self, _id: u64, data_only: bool) -> Reply<'f, ()>
        where
            Self: 'f,
        {
            self.syncs.lock().unwrap().push(data_only);
            if self.no_space_on_sync {
                return Box::pin(async { Err(VfsError::NoSpace) });
            }
            Box::pin(async { Err(VfsError::Io("sync".into())) })
        }
        fn setattr<'s: 'f, 'f>(&'s self, id: u64, changes: SetAttr) -> Reply<'f, FileAttr>
        where
            Self: 'f,
        {
            Box::pin(async move {
                if self.partial_resize {
                    self.inner
                        .setattr(
                            id,
                            SetAttr {
                                size: changes.size,
                                ..Default::default()
                            },
                        )
                        .await?;
                }
                Err(VfsError::NoSpace)
            })
        }
    }

    mod concurrency;

    #[tokio::test]
    async fn two_metadata_compounds_overlap_but_namespace_mutations_wait() {
        use tokio::{sync::Semaphore, time::timeout};
        let s = Nfs4State::new(Arc::new(Failing {
            pause_getattr: Some((Semaphore::new(0), Semaphore::new(0))),
            ..Default::default()
        }));
        let (entered, release) = s.fs.pause_getattr.as_ref().unwrap();
        let inspect = [ROOT, attr(&[2])];
        let remove = [ROOT, name(OP_REMOVE, "README.txt")];
        let driver = async {
            entered.acquire_many(2).await.unwrap().forget();
            // Poll the writer to the first await. Its metadata access must
            // not start until both prior readers have finished.
            assert!(timeout(Duration::from_millis(20), raw(&s, 0, 2, &remove))
                .await
                .is_err());
            assert_eq!(entered.available_permits(), 0);
            release.add_permits(2);
        };
        let (a, b, _) = timeout(Duration::from_secs(3), async {
            tokio::join!(ok(&s, &inspect), ok(&s, &inspect), driver)
        })
        .await
        .unwrap();
        assert_eq!(a, b);
        release.add_permits(2);
        ok(&s, &remove).await;
    }

    #[tokio::test]
    async fn missing_birthtime_is_neither_fabricated_nor_applied_with_truncate() {
        let s = Nfs4State::new(Arc::new(Failing {
            partial_resize: true,
            ..Default::default()
        }));
        let file = handle(&s, "README.txt").await;
        let mask = [0, 1 << 18];
        let old_size = ok(&s, &[put(&file), attr(&[16])]).await;
        assert_eq!(ok(&s, &[put(&file), attr(&mask)]).await, words(&[0, 0]));
        let expected = bytes(|w| fattr(w, &mask, &words(&[0, 1, 2])));
        call(
            &s,
            &[put(&file), (OP_VERIFY, expected)],
            NFS4ERR_ATTRNOTSUPP,
        )
        .await;
        let both = set(&ZERO, &[16, mask[1]], &words(&[0, 0, 0, 1, 2]));
        call(&s, &[put(&file), both], NFS4ERR_ATTRNOTSUPP).await;
        assert_eq!(ok(&s, &[put(&file), attr(&[16])]).await, old_size);
    }

    #[tokio::test]
    async fn validate_before_truncate_and_sync_late_partial_changes() {
        for fail_metadata in [false, true] {
            let inner = Arc::new(Failing {
                partial_resize: true,
                fail_metadata,
                ..Default::default()
            });
            let s = Nfs4State::new(Arc::new(ExportFs::new(
                inner.clone(),
                false,
                false,
                Duration::from_secs(1),
            )));
            let fh = handle(&s, "README.txt").await;
            let resize = |mode| [put(&fh), set(&ZERO, &[16, 2], &words(&[0, 0, mode]))];
            let id = s.fs.lookup(s.fs.root_id(), "README.txt").await.unwrap();
            let old = s.fs.read(id, 0, 1024).await.unwrap().0;
            assert!(!old.is_empty());
            assert_eq!(
                call(&s, &resize(0o104755), NFS4ERR_ATTRNOTSUPP).await,
                words(&[0])
            );
            assert_eq!(s.fs.read(id, 0, 1024).await.unwrap().0, old);
            let code = if fail_metadata {
                NFS4ERR_IO
            } else {
                NFS4ERR_NOSPC
            };
            assert_eq!(call(&s, &resize(0o600), code).await, words(&[1, 16]));
            assert_eq!(s.fs.getattr(id).await.unwrap().size, 0);
        }
    }

    #[tokio::test]
    async fn namespace_changes_require_a_successful_metadata_barrier() {
        let s = Nfs4State::new(Arc::new(Failing {
            fail_metadata: true,
            ..Default::default()
        }));
        let cid = client(&s, "metadata").await;
        let request = [ROOT, open(cid, 0, 3, 0, "new", &create(1, &[], &[]))];
        call(&s, &request, NFS4ERR_IO).await;
        call(&s, &request, NFS4ERR_IO).await;
        assert_eq!(
            s.fs.lookup(s.fs.root_id(), "new").await,
            Err(VfsError::NotFound)
        );
        let mkdir = (
            OP_CREATE,
            bytes(|w| {
                w.write_u32(2);
                w.write_string("dir");
                fattr(w, &[], &[]);
            }),
        );
        call(&s, &[ROOT, mkdir], NFS4ERR_IO).await;
        assert_eq!(
            s.fs.lookup(s.fs.root_id(), "dir").await,
            Err(VfsError::NotFound)
        );
        call(&s, &[ROOT, name(OP_REMOVE, "README.txt")], NFS4ERR_IO).await;
    }

    #[tokio::test]
    async fn sync_and_truncate_failures_propagate() {
        let s = Nfs4State::new(Arc::new(Failing::default()));
        let fh = handle(&s, "README.txt").await;
        ok(&s, &[put(&fh), write(&ZERO, 0, 0, b"x")]).await;
        assert!(s.fs.syncs.lock().unwrap().is_empty());
        for level in 1..=2 {
            assert!(
                call(&s, &[put(&fh), write(&ZERO, 0, level, b"x")], NFS4ERR_IO)
                    .await
                    .is_empty()
            );
        }
        call(&s, &[put(&fh), (OP_COMMIT, words(&[0, 0, 0]))], NFS4ERR_IO).await;
        assert_eq!(*s.fs.syncs.lock().unwrap(), [true, false, false]);
        let cid = client(&s, "fail").await;
        call(
            &s,
            &[
                ROOT,
                open(cid, 0, 2, 0, "README.txt", &create(0, &[16], &[0; 8])),
            ],
            NFS4ERR_NOSPC,
        )
        .await;
        let id = s.fs.lookup(s.fs.root_id(), "README.txt").await.unwrap();
        assert!(s.fs.getattr(id).await.unwrap().size > 0);
        call(
            &s,
            &[
                ROOT,
                open(cid, 1, 2, 0, "undo", &create(1, &[16], &words(&[0, 1]))),
            ],
            NFS4ERR_NOSPC,
        )
        .await;
        assert_eq!(
            s.fs.lookup(s.fs.root_id(), "undo").await,
            Err(VfsError::NotFound)
        );
        ok(&s, &[ROOT, name(OP_REMOVE, "README.txt")]).await;
        call(&s, &[put(&fh)], NFS4ERR_STALE).await;
    }

    #[tokio::test]
    async fn mixed_batch_readdir_preserves_exact_size_cookies_identity_and_error_masks() {
        let mut fs = Failing::default();
        let root = fs.root_id();
        let dir = fs.create_dir(root, "dir", 0o700).await.unwrap();
        let first = fs.create_file(dir, "a", 0o600).await.unwrap();
        let second = fs.create_file(dir, "b", 0o600).await.unwrap();
        let (_, birth) = fs.inner.getattr_with_birthtime(first).await.unwrap();
        fs.listing = Some((second, false));
        let s = Nfs4State::new(Arc::new(fs));
        let list = |cookie, verifier, max, errors| {
            [
                ROOT,
                lookup("dir"),
                (
                    OP_READDIR,
                    bytes(|w| {
                        w.write_u64(cookie);
                        w.write_u64(verifier);
                        w.write_u32(0);
                        w.write_u32(max);
                        w.write_bitmap(&[errors, 2 | (1 << 18)]);
                    }),
                ),
            ]
        };
        let err = 1 << 11;
        let page = ok(&s, &list(0, 0, 4096, err)).await;
        assert_eq!(page.len(), 16 + 56 + 36);
        let mut r = Reader::new(&page);
        let verifier = r.read_u64().unwrap();
        assert!(r.read_bool().unwrap());
        let cookie = r.read_u64().unwrap();
        assert_eq!(r.read_string().unwrap(), "a");
        assert_eq!(r.read_bitmap().unwrap(), [err, 2 | (1 << 18)]);
        let mut attrs = Reader::new(r.read_opaque().unwrap());
        assert_eq!(attrs.read_u32().unwrap(), NFS4_OK);
        assert_eq!(attrs.read_u32().unwrap(), 0o600);
        assert_eq!(attrs.read_i64().unwrap(), birth.unwrap().secs);
        assert_eq!(attrs.read_u32().unwrap(), birth.unwrap().nsecs);
        assert!(r.read_bool().unwrap());
        r.read_u64().unwrap();
        assert_eq!(r.read_string().unwrap(), "b");
        assert_eq!(r.read_bitmap().unwrap(), [err]);
        assert_eq!(r.read_opaque().unwrap(), words(&[NFS4ERR_NOTSUPP]));
        assert!(!r.read_bool().unwrap());
        assert!(r.read_bool().unwrap());
        call(&s, &list(0, 0, 71, err), NFS4ERR_TOOSMALL).await;
        let a = ok(&s, &list(0, 0, 72, err)).await;
        assert_eq!(a.len(), 72);
        assert_eq!(a, ok(&s, &list(0, 0, 107, err)).await);
        assert_eq!(&a[..64], &page[..64]);
        assert_eq!(&a[64..], words(&[0, 0]));
        let b = ok(&s, &list(cookie, verifier, 52, err)).await;
        assert_eq!(&b[8..], &page[64..]);
        let normal = ok(&s, &list(cookie, verifier, 4096, 0)).await;
        let mut r = Reader::new(&normal[28..]);
        assert_eq!(r.read_bitmap().unwrap(), [0, 2 | (1 << 18)]);
        assert_eq!(&r.read_opaque().unwrap()[..4], words(&[0]));
        let mut fs = Arc::try_unwrap(s.fs).ok().unwrap();
        fs.listing = Some((second, true));
        let bad = Nfs4State::new(Arc::new(fs));
        call(&bad, &list(0, 0, 4096, 0), NFS4ERR_SERVERFAULT).await;
    }

    #[tokio::test]
    async fn readdir_errors_require_explicit_rdattr_error() {
        let s = Nfs4State::new(Arc::new(Failing::default()));
        let list = |extra: u32| {
            (
                OP_READDIR,
                words(&[0, 0, 0, 0, 0, 4096, 1, (1 << 21) | extra]),
            )
        };
        call(&s, &[ROOT, list(0)], NFS4ERR_IO).await;
        let result = ok(&s, &[ROOT, list(1 << 11)]).await;
        let mut r = Reader::new(&result);
        r.read_u64().unwrap();
        assert!(r.read_bool().unwrap());
        r.read_u64().unwrap();
        assert_eq!(r.read_string().unwrap(), "README.txt");
        assert_eq!(r.read_bitmap().unwrap(), [1 << 11]);
        assert_eq!(r.read_opaque().unwrap(), NFS4ERR_IO.to_be_bytes());
        assert!(!r.read_bool().unwrap());
        assert!(r.read_bool().unwrap());
    }
}

#[tokio::test]
async fn concurrent_guarded_creates_return_one_file_and_replay_its_handle() {
    let s = server();
    let a = client(&s, "a").await;
    let b = client(&s, "b").await;
    let request = |id| [ROOT, open(id, 1, 3, 0, "race", &create(1, &[], &[])), GETFH];
    let first = request(a);
    let second = request(b);
    let (left, right) = tokio::join!(raw(&s, 0, 3, &first), raw(&s, 0, 3, &second));
    let (reply, winner, loser) = if left[..4] == 0u32.to_be_bytes() {
        (left, first, right)
    } else {
        (right, second, left)
    };
    assert_eq!(&loser[..4], NFS4ERR_EXIST.to_be_bytes());
    assert_eq!(&reply[..4], 0u32.to_be_bytes());
    assert_eq!(reply, raw(&s, 0, 3, &winner).await);
    let fh = handle(&s, "race").await;
    assert!(reply.ends_with(&bytes(|w| {
        w.write_u32(OP_GETFH);
        w.write_u32(0);
        w.write_opaque(&fh);
    })));
}

#[tokio::test]
async fn create_and_rename_preserve_directory_semantics() {
    let s = server();
    let mkdir = |n: &str| {
        (
            OP_CREATE,
            bytes(|w| {
                w.write_u32(2);
                w.write_string(n);
                fattr(w, &[0, 2], &words(&[0o750]));
            }),
        )
    };
    let made = ok(&s, &[ROOT, mkdir("dir")]).await;
    assert_eq!(&made[20..], words(&[2, 0, 2]));
    let dir = handle(&s, "dir").await;
    assert_eq!(
        ok(&s, &[put(&dir), attr(&[0, 2])]).await,
        words(&[2, 0, 2, 4, 0o750])
    );
    ok(&s, &[put(&dir), mkdir("child")]).await;
    let rename = |from: &str, to: &str| {
        [
            ROOT,
            (OP_SAVEFH, vec![]),
            (
                OP_RENAME,
                bytes(|w| {
                    w.write_string(from);
                    w.write_string(to);
                }),
            ),
        ]
    };
    call(&s, &rename("README.txt", "dir"), NFS4ERR_EXIST).await;
    ok(&s, &[ROOT, mkdir("other")]).await;
    call(&s, &rename("other", "dir"), NFS4ERR_EXIST).await;
    call(&s, &[ROOT, name(OP_REMOVE, "dir")], NFS4ERR_NOTEMPTY).await;
    assert_eq!(
        opaque(&ok(&s, &[put(&dir), (OP_LOOKUPP, vec![]), GETFH]).await),
        opaque(&ok(&s, &[ROOT, GETFH]).await)
    );
}

#[path = "nfs4/recovery.rs"]
mod recovery;

#[tokio::test]
async fn callback_registration_never_grants_a_delegation_or_accepts_its_stateid() {
    let s = server();
    let register = [(
        OP_SETCLIENTID,
        bytes(|w| {
            w.write_u64(135);
            w.write_string("callback-client");
            w.write_u32(0x4000_0000);
            w.write_string("tcp");
            w.write_string("192.0.2.1.7.5");
            w.write_u32(42);
        }),
    )];
    let result = ok(&s, &register).await;
    assert_eq!(ok(&s, &register).await, result);
    let mut r = Reader::new(&result);
    let cid = r.read_u64().unwrap();
    ok(&s, &[confirm_client(cid, r.read_u64().unwrap())]).await;
    let fh = handle(&s, "README.txt").await;
    let opened = ok(&s, &[ROOT, open(cid, 0, 3, 0, "README.txt", &[])]).await;
    assert!(attrset(&opened).is_empty()); // includes OPEN_DELEGATE_NONE
    let id = ok(&s, &[put(&fh), confirm(&array(&opened), 1)]).await;
    call(
        &s,
        &[put(&fh), (OP_DELEGRETURN, id.clone())],
        NFS4ERR_NOTSUPP,
    )
    .await;
    call(
        &s,
        &[(OP_DELEGPURGE, cid.to_be_bytes().to_vec())],
        NFS4ERR_NOTSUPP,
    )
    .await;
    for op in [OP_DELEGRETURN, OP_DELEGPURGE] {
        call(&s, &[(op, vec![0; 4])], NFS4ERR_BADXDR).await;
    }
    let claim = |kind: u32, tail: &[u8]| {
        (
            OP_OPEN,
            bytes(|w| {
                w.write_u32(2);
                w.write_u32(3);
                w.write_u32(0);
                w.write_u64(cid);
                w.write_string("open");
                w.write_bool(false);
                w.write_u32(kind);
                w.write_fixed_opaque(tail);
            }),
        )
    };
    call(&s, &[put(&fh), claim(1, &words(&[3]))], NFS4ERR_BADXDR).await;
    call(&s, &[ROOT, claim(2, &id)], NFS4ERR_BADXDR).await;
    let current = bytes(|w| {
        w.write_fixed_opaque(&id);
        w.write_string("README.txt");
    });
    call(&s, &[ROOT, claim(2, &current)], NFS4ERR_BAD_STATEID).await;
    call(
        &s,
        &[ROOT, claim(3, &bytes(|w| w.write_string("README.txt")))],
        NFS4ERR_NO_GRACE,
    )
    .await;
    ok(&s, &[put(&fh), read(&id, 0, 1)]).await;
    ok(&s, &[put(&fh), close(&id, 3)]).await;
}

#[tokio::test]
async fn stale_two_owner_lock_replay_cannot_resurrect_released_state() {
    let s = server();
    let cid = client(&s, "replay").await;
    let fh = handle(&s, "README.txt").await;
    let id = opened(&s, cid, &fh, 3).await;
    let request = [put(&fh), lock(cid, &id, 2, 0, 0, 100)];
    let lock = ok(&s, &request).await;
    ok(&s, &[put(&fh), unlock(&lock, 1, 0, u64::MAX)]).await;
    ok(
        &s,
        &[(
            OP_RELEASE_LOCKOWNER,
            bytes(|w| {
                w.write_u64(cid);
                w.write_string("locks");
            }),
        )],
    )
    .await;
    call(&s, &request, NFS4ERR_BAD_SEQID).await;
    call(&s, &[put(&fh), read(&lock, 0, 1)], NFS4ERR_BAD_STATEID).await;
    ok(&s, &[put(&fh), close(&id, 3)]).await;
}

#[tokio::test]
async fn darwin_setattr_accepts_only_matching_stat_type_bits() {
    let s = server();
    let file = |mode| {
        [
            ROOT,
            lookup("README.txt"),
            set(&ZERO, &[0, 2], &words(&[mode])),
        ]
    };
    ok(&s, &file(0o100640)).await;
    let id = s.fs.lookup(s.fs.root_id(), "README.txt").await.unwrap();
    assert_eq!(s.fs.getattr(id).await.unwrap().mode, 0o640);
    for invalid in [0o040755, 0o120777, 0o200000, 0o300600] {
        call(&s, &file(invalid), NFS4ERR_INVAL).await;
    }
    assert_eq!(s.fs.getattr(id).await.unwrap().mode, 0o640);
    ok(&s, &[ROOT, set(&ZERO, &[0, 2], &words(&[0o040750]))]).await;
    assert_eq!(s.fs.getattr(s.fs.root_id()).await.unwrap().mode, 0o750);
}

#[tokio::test]
async fn readdir_survives_removed_anchor_but_rejects_unrelated_changes() {
    // A small wire buffer forces capture just before REMOVE. macOS may
    // also resume mid-page when the first reply already included EOF.
    for max in [44, 4096] {
        let s = server();
        let dir = s.fs.create_dir(s.fs.root_id(), "d", 0o700).await.unwrap();
        for n in ["a", "b", "c", "d"] {
            s.fs.create_file(dir, n, 0o600).await.unwrap();
        }
        let fh = handle(&s, "d").await;
        let list = |cookie, verifier, bytes_limit| {
            [
                put(&fh),
                (
                    OP_READDIR,
                    bytes(|w| {
                        w.write_u64(cookie);
                        w.write_u64(verifier);
                        w.write_u32(0);
                        w.write_u32(bytes_limit);
                        w.write_bitmap(&[]);
                    }),
                ),
            ]
        };
        let first = ok(&s, &list(0, 0, max)).await;
        let mut r = Reader::new(&first);
        let v = r.read_u64().unwrap();
        assert!(r.read_bool().unwrap());
        let a = r.read_u64().unwrap();
        assert_eq!(r.read_string().unwrap(), "a");
        for n in ["a", "c"] {
            ok(&s, &[put(&fh), name(OP_REMOVE, n)]).await;
        }
        call(&s, &list(a, !v, 44), NFS4ERR_NOT_SAME).await;
        call(&s, &list(u64::MAX, v, 44), NFS4ERR_BAD_COOKIE).await;
        let next = ok(&s, &list(a, v, 44)).await;
        assert_eq!(next, ok(&s, &list(a, v, 44)).await);
        let mut r = Reader::new(&next);
        assert_eq!(r.read_u64().unwrap(), v);
        assert!(r.read_bool().unwrap());
        let b = r.read_u64().unwrap();
        assert_eq!(r.read_string().unwrap(), "b");
        assert_eq!(&next[40..], 0u32.to_be_bytes());
        ok(&s, &[put(&fh), name(OP_REMOVE, "b")]).await;
        let last = ok(&s, &list(b, v, 44)).await;
        let mut r = Reader::new(&last);
        assert_eq!(r.read_u64().unwrap(), v);
        assert!(r.read_bool().unwrap());
        let d = r.read_u64().unwrap();
        assert_eq!(r.read_string().unwrap(), "d");
        assert_eq!(&last[40..], 1u32.to_be_bytes());
        s.fs.rename(dir, "d", dir, "e").await.unwrap();
        call(&s, &list(b, v, 44), NFS4ERR_NOT_SAME).await;
        s.fs.remove(dir, "e").await.unwrap();
        let end = ok(&s, &list(d, v, 44)).await;
        assert_eq!(&end[8..], words(&[0, 1]));
        let replacement = s.fs.create_file(dir, "d", 0o600).await.unwrap();
        call(&s, &list(b, v, 44), NFS4ERR_NOT_SAME).await;
        assert_eq!(s.fs.lookup(dir, "d").await.unwrap(), replacement);
    }
}
