// SPDX-License-Identifier: GPL-2.0-or-later
//! One foreground process owns one NTFS volume and one NFS endpoint.
//! stdout is reserved for the optional Helper protocol.
mod macos;
mod marker;
mod options;
mod recovery;
mod worker;

use localnfs_ntfs::{MountOptions, NtfsVfs};
use localnfs_server::Nfs4Server;
use localnfs_vfs::{ExportFs, MemFs, Vfs};
use macos::{Endpoint, Kernel, MountGuard, MountPoint};
use options::{Options, Source};
use serde_json::{json, Value};
use std::{
    future::Future,
    io::{self, Write},
    path::Path,
    process::ExitCode,
    sync::Arc,
};
use tokio::{
    signal::unix::{signal, Signal, SignalKind},
    sync::watch,
};
use tracing::{error, info};

#[derive(Debug)]
struct Failure {
    code: &'static str,
    message: String,
}
type Result<T> = std::result::Result<T, Failure>;
impl Failure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
    fn report(&self, json_mode: bool) {
        error!(code = self.code, "{}", self.message);
        let _ = emit(
            json_mode,
            json!({"event":"error","code":self.code,"message":self.message}),
        );
    }
}
impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Self::new(
            match e.kind() {
                io::ErrorKind::PermissionDenied => "PERMISSION",
                io::ErrorKind::AddrInUse | io::ErrorKind::WouldBlock => "BUSY",
                _ => "IO",
            },
            e.to_string(),
        )
    }
}
impl From<tokio::task::JoinError> for Failure {
    fn from(e: tokio::task::JoinError) -> Self {
        Self::new("IO", e.to_string())
    }
}
impl From<localnfs_vfs::VfsError> for Failure {
    fn from(e: localnfs_vfs::VfsError) -> Self {
        Self::new(
            match e {
                localnfs_vfs::VfsError::Busy => "BUSY",
                localnfs_vfs::VfsError::ReadOnly => "READ_ONLY",
                localnfs_vfs::VfsError::Unsupported => "UNSUPPORTED",
                _ => "IO",
            },
            e.to_string(),
        )
    }
}

fn emit(enabled: bool, event: Value) -> io::Result<()> {
    if enabled {
        let mut out = io::stdout().lock();
        writeln!(out, "{event}")?;
        out.flush()?;
    }
    Ok(())
}

struct Signals {
    term: Signal,
    interrupt: Signal,
    hangup: Signal,
}
impl Signals {
    fn install() -> io::Result<Self> {
        Ok(Self {
            term: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }
    async fn next(&mut self) {
        tokio::select! {
            _=self.term.recv()=>{},
            _=self.interrupt.recv()=>{},
            _=self.hangup.recv()=>{}
        }
    }
}

fn orphaned(o: &Options) -> bool {
    o.parent
        .is_some_and(|parent| parent <= 1 || unsafe { libc::getppid() } != parent)
}

fn check_parent(o: &Options) -> Result<()> {
    if orphaned(o) {
        return Err(Failure::new(
            "DISCONNECTED",
            "supervisor exited during startup",
        ));
    }
    Ok(())
}

async fn run(o: Options) -> Result<()> {
    // Register before creating resources. A signal during startup is delivered
    // once mount_nfs completes, while the NFS server is still serving I/O.
    let signals = Signals::install()?;
    check_parent(&o)?;
    if o.recovery_dir.is_some() && unsafe { libc::geteuid() } == 0 {
        return Err(Failure::new(
            "PERMISSION",
            "use an unprivileged manual export for restart journals",
        ));
    }
    if let Some(operation) = o.offline {
        return recovery::offline(o.source, operation).await;
    }
    let point = if o.no_mount {
        None
    } else {
        Some(MountPoint::prepare(&o)?)
    };
    match &o.source {
        Source::Memory => {
            run_volume(&o, point, signals, MemFs::with_owner(o.uid, o.gid), None).await
        }
        Source::Image(_) | Source::Device(_) => {
            let options = MountOptions {
                uid: o.uid,
                gid: o.gid,
                read_only: o.read_only,
                remove_hiberfile: o.remove_hiberfile,
                durability: o.durability,
            };
            let (o, file, recovery) = tokio::task::spawn_blocking(move || {
                let file = macos::open_source(&o.source, options.read_only, o.media_id)?;
                check_parent(&o)?;
                let recovery = o
                    .recovery_dir
                    .as_ref()
                    .map(|dir| recovery::Session::prepare(&o, &file, dir))
                    .transpose()?;
                Ok::<_, Failure>((o, file, recovery))
            })
            .await??;
            if o.recovery_report {
                return worker::Worker::start(&o, file, None).await?.inspect().await;
            }
            if let Some(session) = &recovery {
                let journal = worker::open_journal(&o, &file)?;
                worker::confine_session(&session.dir)?;
                let volume = tokio::task::spawn_blocking(move || match journal {
                    Some(log) => NtfsVfs::mount_with_portable_log(file, options, log),
                    None => NtfsVfs::mount_file(file, options),
                })
                .await?
                .map_err(|e| Failure::new(e.code(), e.to_string()))?;
                return run_volume(&o, point, signals, volume, recovery).await;
            }
            let (ep, listener) = Endpoint::bind(&o, true, None).await?;
            let mut worker = worker::Worker::start(&o, file, Some((&ep, listener))).await?;
            let result = serve(
                &o,
                point.as_ref(),
                signals,
                &ep,
                Some(worker.pid),
                worker.service(),
            )
            .await;
            let closed = worker.finish().await;
            result?;
            closed?;
            drop(ep);
            drop(point);
            stopped(&o)
        }
    }
}

async fn run_volume<F: Vfs>(
    o: &Options,
    point: Option<MountPoint>,
    signals: Signals,
    inner: F,
    recovery: Option<recovery::Session>,
) -> Result<()> {
    let fs = Arc::new(
        ExportFs::new(Arc::new(inner), o.no_appledouble, o.read_only, o.cache)
            .with_legacy_appledouble(!matches!(o.source, Source::Memory)),
    );
    let outcome = async {
        fs.getattr(fs.root_id()).await?;
        fs.statfs().await?;
        check_parent(o)?;
        let server = if let Some(r) = &recovery {
            let (fs, owner, dir, identity) = (fs.clone(), o.uid, r.dir.clone(), r.identity.clone());
            tokio::task::spawn_blocking(move || {
                Nfs4Server::for_owner_with_recovery(fs, owner, dir, &identity)
            })
            .await??
        } else {
            Nfs4Server::for_owner(fs.clone(), o.uid)
        };
        let (ep, listener) = Endpoint::bind(o, fs.capabilities().xattrs, recovery.as_ref()).await?;
        check_parent(o)?;
        serve(o, point.as_ref(), signals, &ep, None, |rx| {
            server.serve_until(listener, rx)
        })
        .await
    }
    .await;
    // serve retains the kernel mount guard through rollback and joins the
    // NFS task on every exit, including failed installation or service loss.
    // Attempt both operations even if the first failed, and never emit stopped
    // on a failed sync or close.
    let sync = fs.sync_volume().await;
    let close = fs.unmount().await;
    if let Err(e) = &sync {
        error!(%e,"volume synchronization failed");
    }
    if let Err(e) = &close {
        error!(%e,"volume close failed");
    }
    sync?;
    close?;
    outcome?;
    drop(point);
    stopped(o)
}

fn stopped(o: &Options) -> Result<()> {
    // Confirm only after the kernel mount, NFS workers and NTFS volume are
    // all gone. The helper may already have exited and closed the event pipe.
    marker::acknowledge(o)?;
    if let Err(e) = emit(o.json, json!({"event":"stopped"})) {
        if e.kind() != io::ErrorKind::BrokenPipe || !orphaned(o) {
            return Err(e.into());
        }
    }
    info!("volume closed");
    Ok(())
}

async fn serve<S: Future<Output = io::Result<()>> + Send + 'static>(
    o: &Options,
    point: Option<&MountPoint>,
    mut signals: Signals,
    ep: &Endpoint,
    worker_pid: Option<i32>,
    server: impl FnOnce(watch::Receiver<bool>) -> S,
) -> Result<()> {
    let guard = MountGuard::new(macos::Darwin, ep);
    let path = point.map(|p| p.path.as_path());
    // The listener is already bound. A preflight/spawn error here cannot
    // leave a child installing a mount or a detached server task.
    let install = match check_parent(o).and_then(|()| point.map(|p| p.start(ep)).transpose()) {
        Ok(Some(child)) => Some((path.expect("mount point"), macos::wait_mount(child))),
        Ok(None) => None,
        Err(e) => {
            // The private service may already be accepting a manual mount.
            // An unpublished endpoint cannot authorize us to unmount it.
            let no_install: Option<(&Path, std::future::Ready<Result<()>>)> = None;
            supervise(
                o,
                guard,
                no_install,
                server,
                async || signals.next().await,
                || Err(io::Error::other("mount preparation failed")),
            )
            .await?;
            return Err(e);
        }
    };
    let announce = || {
        let ready = json!({
            "event": "ready", "mount": path, "port": ep.port, "source": ep.source,
            "options": ep.options, "volname": o.volname, "readOnly": o.read_only,
            "pid": std::process::id(), "workerPid":worker_pid
        });
        if let Some(path) = path {
            info!("mounted {} on {}", ep.source, path.display());
        } else {
            info!(
                "mount manually with /sbin/mount_nfs -o '{}' '{}' <mountpoint>",
                ep.options, ep.source
            );
        }
        emit(o.json, ready)
    };
    supervise(
        o,
        guard,
        install,
        server,
        async || signals.next().await,
        announce,
    )
    .await
}

/// Neither installation nor detach is cancellation-safe. Select only while
/// waiting for a reason to inspect the kernel, never against a mount helper.
async fn supervise<K: Kernel, S: Future<Output = io::Result<()>> + Send + 'static>(
    o: &Options,
    mut guard: MountGuard<'_, K>,
    install: Option<(&Path, impl Future<Output = Result<()>>)>,
    server: impl FnOnce(watch::Receiver<bool>) -> S,
    mut signal: impl AsyncFnMut(),
    ready: impl FnOnce() -> io::Result<()>,
) -> Result<()> {
    let (tx, rx) = watch::channel(false);
    let task = tokio::spawn(server(rx));
    let startup = match install {
        Some((path, helper)) => guard.confirm(path, helper.await).await,
        None => Ok(()),
    };
    let ended = || task.is_finished() || tx.is_closed();
    let mut retry = startup.is_err() || ended() || orphaned(o) || ready().is_err();
    let mut stopping = retry;
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + K::POLL, K::POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if !stopping {
            tokio::select! {
                biased;
                _ = tx.closed(), if !retry => (),
                _ = signal() => stopping = true,
                _ = tick.tick() => (),
            }
        }
        let automatic = retry || ended() || orphaned(o);
        stopping |= automatic;
        match guard.released(stopping).await {
            Ok(true) => break,
            Ok(false) => (),
            Err(e) => {
                // Normal BUSY keeps serving until another explicit request.
                // After supervisor or service loss there may be no next signal.
                if !retry {
                    e.report(o.json);
                }
                stopping = false;
            }
        }
        retry = automatic;
    }
    let unexpected = ended() || tx.send(true).is_err();
    let joined = task.await;
    let detached = guard.after_drain().await;
    joined??;
    detached?;
    if unexpected {
        return Err(Failure::new("IO", "NFS service ended unexpectedly"));
    }
    startup
}

fn main() -> ExitCode {
    let args: Vec<_> = match std::env::args_os()
        .skip(1)
        .map(|s| s.into_string())
        .collect()
    {
        Ok(args) => args,
        Err(_) => {
            eprintln!("arguments must be UTF-8");
            return ExitCode::from(2);
        }
    };
    if args.first().is_some_and(|s| s == worker::FLAG) {
        return worker::entry(&args);
    }
    main_async(args)
}

#[tokio::main(worker_threads = 2)]
async fn main_async(args: Vec<String>) -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", options::USAGE);
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("localnfs {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let json = args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--json"
                | "--recovery-report"
                | "--recover-copy"
                | "--import-appledouble"
                | "--export-appledouble"
        )
    });
    let result = match Options::parse(args) {
        Ok(o) => run(o).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            e.report(json);
            ExitCode::from(if e.code == "INVALID" { 2 } else { 1 })
        }
    }
}
