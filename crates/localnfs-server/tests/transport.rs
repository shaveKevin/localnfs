//! Local framing, credential filtering, isolation and graceful connection drain.
use localnfs_server::{
    rpc::{parse_rpc_call, read_rpc_record, write_rpc_record, MAX_RECORD, NFS_PROGRAM},
    xdr::{XdrReader, XdrWriter},
    Listener, Nfs4Server,
};
use localnfs_vfs::MemFs;
use std::{
    io::ErrorKind,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{io::AsyncWriteExt, net::TcpStream, sync::watch, time::timeout};

fn request(user: Option<u32>, proc_num: u32) -> Vec<u8> {
    let mut w = XdrWriter::new();
    for v in [97, 0, 2, NFS_PROGRAM, 4, proc_num] {
        w.write_u32(v);
    }
    if let Some(uid) = user {
        let mut c = XdrWriter::new();
        c.write_u32(1);
        c.write_string("localhost");
        c.write_u32(uid);
        c.write_u32(20);
        c.write_u32(2);
        c.write_u32(1);
        c.write_u32(10);
        w.write_u32(1);
        w.write_opaque(c.as_slice());
    } else {
        w.write_u32(0);
        w.write_opaque(&[]);
    }
    w.write_u32(0);
    w.write_opaque(&[]);
    if proc_num == 1 {
        w.write_string("live");
        w.write_u32(0);
        w.write_u32(2);
        w.write_u32(24);
        w.write_u32(10);
    }
    w.as_slice().to_owned()
}

#[test]
fn auth_and_xdr_lengths() {
    for expected in [Some(0), Some(502), None] {
        let msg = request(expected, 1);
        let mut r = XdrReader::new(&msg);
        let h = parse_rpc_call(&mut r).unwrap();
        assert_eq!(h.uid, expected);
        assert_eq!(r.read_string().unwrap(), "live");
    }
    let mut standalone = XdrReader::new(&[]);
    assert!(standalone.read_fixed_opaque(usize::MAX).is_err());
}

#[tokio::test]
async fn fragmented_stream_handles_short_reads_and_eof() {
    let (mut client, mut server) = tokio::io::duplex(2);
    let sender = tokio::spawn(async move {
        client
            .write_all(&[0, 0, 0, 2, 11, 12, 128, 0, 0, 1, 13])
            .await
            .unwrap();
        write_rpc_record(&mut client, &[14, 15, 16]).await.unwrap();
        write_rpc_record(&mut client, &[]).await.unwrap();
    });
    assert_eq!(
        read_rpc_record(&mut server).await.unwrap(),
        Some(vec![11, 12, 13])
    );
    assert_eq!(
        read_rpc_record(&mut server).await.unwrap(),
        Some(vec![14, 15, 16])
    );
    assert_eq!(read_rpc_record(&mut server).await.unwrap(), Some(vec![]));
    assert_eq!(read_rpc_record(&mut server).await.unwrap(), None);
    sender.await.unwrap();
}

#[tokio::test]
async fn incomplete_and_over_budget_records_fail_closed() {
    for bytes in [&[0u8][..], &[0, 0, 0, 0], &[128, 0, 0, 1]] {
        assert_eq!(
            read_rpc_record(&mut &*bytes).await.unwrap_err().kind(),
            ErrorKind::UnexpectedEof
        );
    }
    let mut fragments = vec![0u8; 4 * 257];
    assert_eq!(
        read_rpc_record(&mut &fragments[..])
            .await
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );
    fragments.clear();
    fragments.extend_from_slice(&[0, 0, 0, 1, 1]);
    fragments.extend_from_slice(&(MAX_RECORD as u32).to_be_bytes());
    assert_eq!(
        read_rpc_record(&mut &fragments[..])
            .await
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );
}

#[tokio::test]
async fn local_server_filters_identities_and_drains_idle_connections() {
    type Server = Nfs4Server<MemFs>;
    let invalid = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0));
    assert_eq!(
        Server::bind(invalid).await.unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
    let listener = Server::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = watch::channel(false);
    let server = Server::for_owner(Arc::new(MemFs::with_owner(502, 20)), 502);
    let task = tokio::spawn(server.serve_until(
        Listener::Loopback {
            listener,
            reserved: false,
        },
        rx,
    ));
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut incomplete = TcpStream::connect(addr).await.unwrap();
    incomplete.write_all(&[0, 0]).await.unwrap();
    for (uid, proc_num, allowed) in [
        (None, 0, true),
        (None, 1, false),
        (Some(501), 1, false),
        (Some(502), 1, true),
        (Some(0), 1, true),
    ] {
        write_rpc_record(&mut stream, &request(uid, proc_num))
            .await
            .unwrap();
        let data = timeout(Duration::from_secs(2), read_rpc_record(&mut stream))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let mut r = XdrReader::new(&data);
        assert_eq!(r.read_u32().unwrap(), 97);
        assert_eq!(r.read_u32().unwrap(), 1);
        assert_eq!(r.read_u32().unwrap(), u32::from(!allowed));
        if allowed {
            assert_eq!(r.read_u32().unwrap(), 0);
            assert!(r.read_opaque().unwrap().is_empty());
            assert_eq!(r.read_u32().unwrap(), 0);
            if proc_num == 1 {
                assert_eq!(r.read_u32().unwrap(), 0);
                assert_eq!(r.read_string().unwrap(), "live");
                assert_eq!(r.read_u32().unwrap(), 2);
            }
        } else {
            assert_eq!(r.read_u32().unwrap(), 1);
            assert_eq!(r.read_u32().unwrap(), 5);
        }
    }
    tx.send(true).unwrap();
    timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
