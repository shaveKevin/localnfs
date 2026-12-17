// SPDX-License-Identifier: GPL-2.0-or-later
//! Exercise the actual supervisor with a scripted Darwin mount table. No
//! listener, mount, backing volume, or process-wide signals are needed.
use super::*;
use crate::supervise;
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    future::{pending, ready},
};
use tokio::sync::{oneshot, watch};

const PATH: &str = "/Volumes/Session";
const SOURCE: &str = "</private/tmp/localnfs-test/rpc>:/";

fn endpoint() -> Endpoint {
    Endpoint {
        source: SOURCE.into(),
        port: 0,
        options: String::new(),
        socket: None,
    }
}

fn mount(path: &str, id: i32) -> Mounted {
    Mounted {
        path: path.into(),
        fsid: [42, id],
        nfs: true,
        source: SOURCE.into(),
    }
}

type Snapshot = Option<Vec<Mounted>>;
fn attached() -> Snapshot {
    Some(vec![mount(PATH, 1)])
}
fn gone() -> Snapshot {
    Some(Vec::new())
}

struct Script {
    snapshots: RefCell<VecDeque<Snapshot>>,
    unmounted: RefCell<Vec<Mounted>>,
    busy: Cell<usize>,
}

impl Script {
    fn new(snapshots: impl IntoIterator<Item = Snapshot>) -> Self {
        Self {
            snapshots: RefCell::new(snapshots.into_iter().collect()),
            unmounted: RefCell::default(),
            busy: Cell::default(),
        }
    }

    fn check(&self, expected: &[Mounted]) {
        assert!(
            self.snapshots.borrow().is_empty(),
            "returned before confirmation"
        );
        assert_eq!(&*self.unmounted.borrow(), expected);
    }
}

impl Kernel for &Script {
    const POLL: Duration = Duration::from_millis(2);
    fn mounts(&self) -> io::Result<Vec<Mounted>> {
        self.snapshots
            .borrow_mut()
            .pop_front()
            .expect("unexpected inspection")
            .ok_or_else(|| io::Error::other("getfsstat failed"))
    }
    async fn unmount(&self, m: &Mounted) -> Result<()> {
        self.unmounted.borrow_mut().push(m.clone());
        tokio::task::yield_now().await;
        if self.busy.get() != 0 {
            self.busy.set(self.busy.get() - 1);
            return Err(Failure::new("BUSY", "file still open"));
        }
        Ok(())
    }
}

async fn serve_until_stop(mut rx: watch::Receiver<bool>) -> io::Result<()> {
    rx.changed().await.expect("supervisor abandoned service");
    assert!(*rx.borrow());
    Ok(())
}

#[tokio::test]
async fn server_exits_during_install_then_busy_and_table_errors() {
    let script = Script::new([
        None,
        attached(), // installation cannot be cancelled or forgotten
        attached(),
        attached(),
        None,
        attached(), // BUSY, then inspection recovers
        attached(),
        attached(),
        None,
        gone(),
        gone(),
        gone(), // after drain
    ]);
    script.busy.set(1);
    let (exited, wait) = oneshot::channel();
    let install = async {
        wait.await.unwrap();
        Ok(())
    };
    let result = supervise(
        &Options::parse([]).unwrap(),
        MountGuard::new(&script, &endpoint()),
        Some((Path::new(PATH), install)),
        |rx| async move {
            drop(rx);
            exited.send(()).unwrap();
            Err(io::Error::other("accept failed"))
        },
        async || pending().await,
        || panic!("announced dead service"),
    )
    .await;
    assert_eq!(result.unwrap_err().message, "accept failed");
    script.check(&[mount(PATH, 1), mount(PATH, 1)]);
}

#[tokio::test]
async fn late_mount_after_timeout_is_rolled_back_before_service_drain() {
    let script = Script::new([
        gone(),
        None,
        gone(),
        attached(), // first seen during rollback
        attached(),
        gone(),
        attached(), // first post-umount read was misleading
        attached(),
        attached(),
        gone(),
        gone(),
        gone(), // after drain
    ]);
    let timeout = Err(Failure::new("MOUNT_FAILED", "mount_nfs timed out"));
    let result = supervise(
        &Options::parse([]).unwrap(),
        MountGuard::new(&script, &endpoint()),
        Some((Path::new(PATH), ready(timeout))),
        serve_until_stop,
        async || pending().await,
        || panic!("announced timed-out mount"),
    )
    .await;
    assert_eq!(result.unwrap_err().code, "MOUNT_FAILED");
    script.check(&[mount(PATH, 1), mount(PATH, 1)]);
}

#[tokio::test]
async fn unexpected_success_after_ready_reconciles_moved_fsid_only() {
    let moved = mount("/Volumes/Moved", 1);
    let other = mount(PATH, 2);
    let both = || Some(vec![other.clone(), moved.clone()]);
    let script = Script::new([
        attached(),
        attached(),
        both(), // path changed just before umount
        both(),
        both(),
        Some(vec![other.clone()]), // replacement remains
        None,
        gone(),
        gone(),
        gone(), // after drain
    ]);
    let (announced, wait) = oneshot::channel();
    let result = supervise(
        &Options::parse([]).unwrap(),
        MountGuard::new(&script, &endpoint()),
        Some((Path::new(PATH), ready(Ok(())))),
        |rx| async move {
            wait.await.unwrap();
            assert!(!*rx.borrow());
            Ok(())
        },
        async || pending().await,
        || {
            announced.send(()).unwrap();
            Ok(())
        },
    )
    .await;
    assert_eq!(result.unwrap_err().code, "IO");
    script.check(&[moved]);
}

#[tokio::test]
async fn replacement_or_stacked_mount_never_becomes_owned() {
    let foreign = Mounted {
        source: "different:/".into(),
        ..mount(PATH, 1)
    };
    let script = Script::new([
        attached(),
        Some(vec![mount(PATH, 2)]),
        Some(vec![mount(PATH, 1), mount(PATH, 2)]),
        Some(vec![foreign.clone()]),
        Some(vec![foreign]),
    ]);
    let ep = endpoint();
    let mut guard = MountGuard::new(&script, &ep);
    guard.confirm(Path::new(PATH), Ok(())).await.unwrap();
    for _ in 0..2 {
        assert_eq!(guard.released(true).await.unwrap_err().code, "BUSY");
    }
    assert!(guard.released(false).await.unwrap());
    script.check(&[]);
}

#[tokio::test]
async fn no_mount_waits_for_manual_clients_even_on_service_panic() {
    let script = Script::new([None, attached(), attached(), gone(), gone(), gone()]);
    let result = supervise(
        &Options::parse(["--no-mount".into()]).unwrap(),
        MountGuard::new(&script, &endpoint()),
        None::<(&Path, std::future::Ready<Result<()>>)>,
        |rx| async move {
            assert!(!*rx.borrow());
            panic!("transport panic");
        },
        async || pending().await,
        || Ok(()),
    )
    .await;
    assert_eq!(result.unwrap_err().code, "IO");
    script.check(&[]);
}

#[tokio::test]
async fn parent_loss_retries_until_confirmed_and_never_announces_ready() {
    let mut options = Options::parse([]).unwrap();
    options.parent = Some(1);
    let script = Script::new([
        attached(),
        attached(),
        attached(),
        attached(),
        attached(),
        attached(),
        None,
        gone(),
        gone(),
        gone(), // after drain
    ]);
    script.busy.set(1);
    supervise(
        &options,
        MountGuard::new(&script, &endpoint()),
        Some((Path::new(PATH), ready(Ok(())))),
        serve_until_stop,
        async || pending().await,
        || panic!("supervisor is gone"),
    )
    .await
    .unwrap();
    script.check(&[mount(PATH, 1), mount(PATH, 1)]);
}

#[tokio::test]
async fn normal_busy_keeps_serving_until_a_second_signal() {
    let script = Script::new([
        attached(),
        attached(),
        attached(),
        attached(), // BUSY
        attached(), // passive poll, no retry
        attached(),
        attached(),
        gone(),
        gone(),
        None,
        gone(), // final confirmation after drain
    ]);
    script.busy.set(1);
    let mut signals = 0;
    let mut wait_one_tick = true;
    supervise(
        &Options::parse([]).unwrap(),
        MountGuard::new(&script, &endpoint()),
        Some((Path::new(PATH), ready(Ok(())))),
        serve_until_stop,
        async || {
            if signals == 1 && std::mem::take(&mut wait_one_tick) {
                pending::<()>().await;
            }
            signals += 1;
        },
        || Ok(()),
    )
    .await
    .unwrap();
    assert_eq!(signals, 2);
    script.check(&[mount(PATH, 1), mount(PATH, 1)]);
}

#[tokio::test]
async fn client_appearing_during_drain_blocks_success() {
    let replacement = Some(vec![mount(PATH, 2)]);
    let script = Script::new([
        attached(),
        attached(),
        attached(),
        gone(),
        gone(),
        None,
        replacement.clone(),
        replacement,
        gone(),
        gone(),
    ]);
    let result = supervise(
        &Options::parse([]).unwrap(),
        MountGuard::new(&script, &endpoint()),
        Some((Path::new(PATH), ready(Ok(())))),
        serve_until_stop,
        async || (),
        || Ok(()),
    )
    .await;
    assert_eq!(result.unwrap_err().code, "IO");
    script.check(&[mount(PATH, 1)]);
}

#[tokio::test]
async fn timed_out_helper_is_reaped_before_return() {
    // Use only a sleeping instance of this test binary. No production hook.
    const CHILD: &str = "RNFS_CLI_TEST_SLEEPING_HELPER";
    if std::env::var_os(CHILD).is_some() {
        sleep(Duration::from_secs(10)).await;
        return;
    }
    let child = spawn_helper(
        tokio::process::Command::new(std::env::current_exe().unwrap())
            .env(CHILD, "1")
            .args([
                "--exact",
                "macos::lifecycle::timed_out_helper_is_reaped_before_return",
            ]),
    )
    .unwrap();
    let pid = child.id().unwrap() as libc::pid_t;
    let result = wait_helper(
        child,
        Duration::from_millis(10),
        "MOUNT_FAILED",
        "test helper",
    )
    .await;
    assert_eq!(result.unwrap_err().message, "test helper timed out");
    // SAFETY: query only our own child, without blocking or storing status.
    assert_eq!(
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
        -1
    );
    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[tokio::test]
async fn tcp_source_alone_does_not_identify_another_servers_mount() {
    let mut ep = endpoint();
    ep.port = 2049;
    ep.source = "127.0.0.1:/".into();
    let ours = Mounted {
        source: ep.source.clone(),
        ..mount(PATH, 1)
    };
    let other = Mounted {
        source: ep.source.clone(),
        ..mount("/Volumes/Other", 2)
    };
    let both = || Some(vec![ours.clone(), other.clone()]);
    let script = Script::new([
        both(),
        both(),
        both(),
        Some(vec![other.clone()]),
        Some(vec![other]),
    ]);
    let mut guard = MountGuard::new(&script, &ep);
    guard.confirm(Path::new(PATH), Ok(())).await.unwrap();
    assert!(guard.released(true).await.unwrap());
    script.check(&[ours]);
}

#[tokio::test]
async fn service_failure_during_detach_cannot_cancel_the_attempt() {
    let script = Script::new([
        attached(),
        attached(),
        attached(),
        None,
        attached(),
        attached(),
        attached(),
        gone(),
        gone(),
        gone(),
    ]);
    script.busy.set(1);
    let (fail, wait) = oneshot::channel();
    let mut fail = Some(fail);
    let result = supervise(
        &Options::parse([]).unwrap(),
        MountGuard::new(&script, &endpoint()),
        Some((Path::new(PATH), ready(Ok(())))),
        |rx| async move {
            wait.await.unwrap();
            assert!(!*rx.borrow());
            Err(io::Error::other("service failed during detach"))
        },
        async || {
            if let Some(fail) = fail.take() {
                fail.send(()).unwrap();
            } else {
                pending().await
            }
        },
        || Ok(()),
    )
    .await;
    assert_eq!(result.unwrap_err().message, "service failed during detach");
    script.check(&[mount(PATH, 1), mount(PATH, 1)]);
}
