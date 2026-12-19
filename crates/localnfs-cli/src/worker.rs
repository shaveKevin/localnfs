// SPDX-License-Identifier: GPL-2.0-or-later
//! The broker alone owns the mount helper, paths and final receipt. The
//! parser gets a pre-opened file, pre-bound listener and a private control
//! socket. No command, path, mount option or pid is accepted from the parser.
mod journal;
pub(super) use journal::open as open_journal;
mod launch;
mod restrict;
pub(super) use restrict::{confine_copy, confine_offline, confine_session};

use super::{macos, recovery, Failure, Options, Result};
use localnfs_ntfs::{MountOptions, NtfsVfs};
use localnfs_server::{Listener, Nfs4Server};
use localnfs_vfs::{ExportFs, Vfs};
use std::{
    fs::File,
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::net::UnixStream as Channel,
    },
    process::ExitCode,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::{oneshot, watch},
};

pub(super) const FLAG: &str = "--internal-ntfs-worker";
const READY: u8 = b'R';
const DRAIN: u8 = b'S';
const DRAINED: u8 = b'A';
const LOST: u8 = b'F';
const CLOSE: u8 = b'Q';
const TIMEOUT: Duration = Duration::from_secs(60);
const NONCE: usize = 16;
const CLEAN: u8 = b'C';
const REPORT: u8 = b'D';
const MAX_REPORT: usize = 8 << 20;
const ERRORS: &[&str] = &[
    "IO",
    "PERMISSION",
    "INVALID",
    "BUSY",
    "DIRTY",
    "LOCKED",
    "NOT_NTFS",
    "UNSUPPORTED",
    "HIBERNATED",
    "READ_ONLY",
    "DISCONNECTED",
    "ISOLATION",
    "DELETE_RECOVERY",
];

type Service = std::pin::Pin<Box<dyn std::future::Future<Output = io::Result<()>> + Send>>;
pub(super) struct Worker {
    channel: UnixStream,
    exit: oneshot::Receiver<io::Result<()>>,
    monitor: Option<UnixStream>,
    pub pid: i32,
}

impl Worker {
    pub(super) async fn start(
        o: &Options,
        file: File,
        endpoint: Option<(&macos::Endpoint, Listener)>,
    ) -> Result<Self> {
        let (parent, child) = Channel::pair()?;
        let (source, kind, fd) = match &endpoint {
            Some((ep, Listener::Local(s))) => (ep.source.as_str(), "local", Some(s.as_raw_fd())),
            Some((
                ep,
                Listener::Loopback {
                    listener,
                    reserved: true,
                },
            )) => (ep.source.as_str(), "tcp", Some(listener.as_raw_fd())),
            Some((
                _,
                Listener::Loopback {
                    reserved: false, ..
                },
            )) => {
                return Err(Failure::new(
                    "PERMISSION",
                    "an NTFS listener must require a reserved port",
                ))
            }
            None => ("-", "inspect", None),
        };
        let trace = unsafe { libc::geteuid() } != 0
            && std::env::var("RUST_LOG").is_ok_and(|s| s == "localnfs_perf=trace");
        let journal = journal::open(o, &file)?;
        let args = [
            FLAG.into(),
            o.uid.to_string(),
            o.gid.to_string(),
            o.read_only.to_string(),
            o.remove_hiberfile.to_string(),
            o.no_appledouble.to_string(),
            o.cache.as_millis().to_string(),
            o.durability.to_string(),
            kind.into(),
            source.into(),
            trace.to_string(),
            journal.is_some().to_string(),
        ];
        parent.set_nonblocking(true)?;
        let monitor = if endpoint.is_some() {
            Some(UnixStream::from_std(parent.try_clone()?)?)
        } else {
            None
        };
        let channel = UnixStream::from_std(parent)?;
        // Never pass FD 2 to the parser. Only explicit unprivileged profiling
        // uses a one-way diagnostics channel, limited to 64 MiB per session.
        let diagnostics = if trace {
            let (reader, writer) = Channel::pair()?;
            writer.shutdown(std::net::Shutdown::Read)?;
            std::thread::Builder::new()
                .name("ntfs-trace".into())
                .spawn(move || {
                    let _ = io::copy(
                        &mut std::io::Read::take(reader, 64 << 20),
                        &mut std::io::stderr(),
                    );
                })?;
            Some(writer)
        } else {
            None
        };
        let (done, exit) = oneshot::channel();
        let (assign, job) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("ntfs-wait".into())
            .spawn(move || {
                if let Ok(pid) = job.recv() {
                    let _ = done.send(launch::reap(pid));
                }
            })?;
        let pid = launch::start(
            &args,
            child.as_raw_fd(),
            &file,
            fd,
            diagnostics.as_ref().map(AsRawFd::as_raw_fd),
            journal.as_ref(),
        )?;
        assign
            .send(pid)
            .map_err(|_| io::Error::other("cannot supervise worker"))?;
        drop((child, file, endpoint, diagnostics, journal));
        let mut worker = Self {
            channel,
            exit,
            monitor,
            pid,
        };
        let state = bounded(worker.channel.read_u8()).await;
        if matches!(state, Ok(READY)) && !o.recovery_report
            || matches!(state, Ok(REPORT)) && o.recovery_report
        {
            return Ok(worker);
        }
        let failure = match state {
            Ok(index) if (index as usize) < ERRORS.len() => {
                let mut detail = Vec::new();
                bounded((&mut worker.channel).take(512).read_to_end(&mut detail)).await?;
                let message = String::from_utf8_lossy(&detail)
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect::<String>();
                Failure::new(ERRORS[index as usize], message)
            }
            _ => Failure::new("IO", "isolated NTFS worker failed to start"),
        };
        drop(worker.channel);
        let _ = tokio::time::timeout(Duration::from_secs(3), worker.exit).await;
        Err(failure)
    }

    pub(super) async fn inspect(mut self) -> Result<()> {
        let len = bounded(self.channel.read_u32()).await? as usize;
        if len > MAX_REPORT {
            return Err(Failure::new("IO", "oversized recovery report"));
        }
        let mut report = vec![0; len];
        bounded(self.channel.read_exact(&mut report)).await?;
        self.exited().await?;
        let value: serde_json::Value = serde_json::from_slice(&report)
            .map_err(|_| Failure::new("IO", "invalid recovery report"))?;
        if value["event"] != "recovery-report"
            || value["readOnly"] != true
            || !value["intents"].is_array()
        {
            return Err(Failure::new("IO", "unexpected recovery report"));
        }
        super::emit(true, value)?;
        Ok(())
    }

    async fn exited(mut self) -> io::Result<()> {
        bounded(async {
            if self.channel.read(&mut [0u8; 1]).await? != 0 {
                return Err(io::Error::other("unexpected trailing worker message"));
            }
            self.exit.await.map_err(io::Error::other)?
        })
        .await
    }

    pub(super) fn service(&mut self) -> impl FnOnce(watch::Receiver<bool>) -> Service {
        let mut monitor = self.monitor.take().expect("a serving worker has a monitor");
        move |mut stop| {
            Box::pin(async move {
                // On service failure, hand control to the guard. This copy of
                // the socket may close but the underlying volume stays owned.
                tokio::select! {
                    biased;
                    _ = monitor.read_u8() => return Err(io::Error::other("isolated NFS service lost")),
                    _ = stop.changed() => {},
                }
                if !*stop.borrow() {
                    return Err(io::Error::other("lost detach authorization"));
                }
                handshake(&mut monitor, DRAIN, DRAINED).await
            })
        }
    }

    pub(super) async fn finish(mut self) -> io::Result<()> {
        // Called only after the broker checked the mount table again.
        handshake(&mut self.channel, CLOSE, CLEAN).await?;
        self.exited().await
    }
}

async fn bounded<T>(f: impl std::future::Future<Output = io::Result<T>>) -> io::Result<T> {
    tokio::time::timeout(TIMEOUT, f)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "worker protocol timeout"))?
}

async fn handshake(socket: &mut UnixStream, command: u8, reply: u8) -> io::Result<()> {
    let mut frame = [0u8; 1 + NONCE];
    getrandom::fill(&mut frame[1..])
        .map_err(|_| io::Error::other("cannot obtain shutdown nonce"))?;
    frame[0] = command;
    bounded(async {
        socket.write_all(&frame).await?;
        frame[0] = reply;
        let mut response = [0u8; 1 + NONCE];
        response[0] = socket.read_u8().await?;
        if response[0] != reply {
            return Err(io::Error::other("unexpected worker response"));
        }
        socket.read_exact(&mut response[1..]).await?;
        if frame != response {
            return Err(io::Error::other("invalid worker shutdown acknowledgment"));
        }
        Ok(())
    })
    .await
}

struct Config {
    options: MountOptions,
    no_appledouble: bool,
    cache: Duration,
    kind: String,
    source: String,
    trace: bool,
    journal: bool,
}
impl Config {
    fn parse(args: &[String]) -> Option<Self> {
        let [_, uid, gid, ro, hiber, hide, cache, durability, kind, source, trace, journal] = args
        else {
            return None;
        };
        let options = MountOptions {
            uid: uid.parse().ok()?,
            gid: gid.parse().ok()?,
            read_only: ro.parse().ok()?,
            remove_hiberfile: hiber.parse().ok()?,
            durability: durability.parse().ok()?,
        };
        let ms = cache.parse().ok()?;
        if ms > 1000
            || source.len() > 1024
            || !matches!(kind.as_str(), "local" | "tcp" | "inspect")
            || kind == "inspect" && (!options.read_only || options.remove_hiberfile)
        {
            return None;
        }
        Some(Self {
            options,
            no_appledouble: hide.parse().ok()?,
            cache: Duration::from_millis(ms),
            kind: kind.clone(),
            source: source.clone(),
            trace: trace.parse().ok()?,
            journal: journal.parse().ok()?,
        })
    }
}

pub(super) fn entry(args: &[String]) -> ExitCode {
    if restrict::drop_privileges().is_err() {
        return ExitCode::FAILURE;
    }
    let Some(config) = Config::parse(args) else {
        return ExitCode::FAILURE;
    };
    // Validate descriptor presence before the runtime creates any new fds.
    if launch::validate(&config).is_err() {
        return ExitCode::FAILURE;
    }
    // SAFETY: these unique descriptors were installed by launch::start.
    // Never reconstruct them twice or interpret argv as fd numbers.
    let mut channel = unsafe { Channel::from_raw_fd(launch::CONTROL) };
    let file = unsafe { File::from_raw_fd(launch::SOURCE) };
    let journal = config
        .journal
        .then(|| unsafe { File::from_raw_fd(launch::JOURNAL) });
    let result = (|| -> Result<()> {
        if config.trace {
            tracing_subscriber::fmt()
                // The broker closes this diagnostic socket at 64 MiB.
                // Reporting EPIPE back to the same closed stderr can panic
                // the I/O thread. Never let trace output decide a request.
                .log_internal_errors(false)
                .with_writer(io::stderr)
                .with_ansi(false)
                .with_env_filter("localnfs_perf=trace")
                .init();
        }
        restrict::confine().map_err(|e| Failure::new("ISOLATION", e.to_string()))?;
        channel.set_nonblocking(true)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let control = UnixStream::from_std(channel.try_clone()?)?;
            operate(config, control, file, journal).await
        })
    })();
    if let Err(e) = result {
        let code = ERRORS.iter().position(|&code| code == e.code).unwrap_or(0);
        let _ = channel.write_all(&[code as u8]);
        let _ = channel.write_all(&e.message.as_bytes()[..e.message.len().min(512)]);
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

async fn operate(
    config: Config,
    mut control: UnixStream,
    file: File,
    journal: Option<File>,
) -> Result<()> {
    let options = config.options;
    let ntfs = tokio::task::spawn_blocking(move || match journal {
        Some(log) => NtfsVfs::mount_with_portable_log(file, options, log),
        None => NtfsVfs::mount_file(file, options),
    })
    .await?
    .map_err(|e| Failure::new(e.code(), e.to_string()))?;
    if config.kind == "inspect" {
        let result = recovery::inspect(ntfs).await?;
        let bytes = serde_json::to_vec(&result).map_err(io::Error::other)?;
        if bytes.len() > MAX_REPORT {
            return Err(Failure::new("IO", "oversized recovery report"));
        }
        control.write_u8(REPORT).await?;
        control.write_u32(bytes.len() as u32).await?;
        control.write_all(&bytes).await?;
        return Ok(());
    }
    let fs = Arc::new(
        ExportFs::new(
            Arc::new(ntfs.with_metadata_cache(config.cache)),
            config.no_appledouble,
            options.read_only,
            config.cache,
        )
        .with_legacy_appledouble(true),
    );
    let result = serve_ntfs(&config, &mut control, fs.clone()).await;
    let sync = fs.sync_volume().await;
    let close = fs.unmount().await;
    sync?;
    close?;
    if let Some(mut frame) = result? {
        frame[0] = CLEAN;
        control.write_all(&frame).await?;
    }
    Ok(())
}

type Frame = [u8; 1 + NONCE];

async fn command(socket: &mut UnixStream) -> io::Result<Frame> {
    let tag = socket.read_u8().await?;
    finish_frame(socket, tag).await
}

async fn finish_frame(socket: &mut UnixStream, tag: u8) -> io::Result<Frame> {
    let mut frame = [0; 1 + NONCE];
    frame[0] = tag;
    socket.read_exact(&mut frame[1..]).await?;
    Ok(frame)
}

async fn wait_detached(source: &str) {
    // Broker died. Keep serving active customers. A pre-existing mount
    // helper may finish up to 20s after the broker's last decision.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(22);
    let mut seen = false;
    let mut absent = 0;
    loop {
        match macos::mounts() {
            Ok(table) if !table.iter().any(|m| m.source == source) => {
                absent += 1;
                if absent >= 2 && (seen || tokio::time::Instant::now() >= deadline) {
                    return;
                }
            }
            Ok(_) => {
                seen = true;
                absent = 0;
            }
            Err(_) => absent = 0,
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn serve_ntfs(
    config: &Config,
    control: &mut UnixStream,
    fs: Arc<ExportFs<NtfsVfs>>,
) -> Result<Option<Frame>> {
    fs.getattr(fs.root_id()).await?;
    fs.statfs().await?;
    // SAFETY: launch::validate checked the descriptor and listener type.
    let listener = if config.kind == "local" {
        let socket = unsafe { std::os::unix::net::UnixListener::from_raw_fd(launch::LISTENER) };
        Listener::Local(tokio::net::UnixListener::from_std(socket)?)
    } else {
        let socket = unsafe { std::net::TcpListener::from_raw_fd(launch::LISTENER) };
        Listener::Loopback {
            listener: tokio::net::TcpListener::from_std(socket)?,
            reserved: true,
        }
    };
    let server = Nfs4Server::for_owner(fs, config.options.uid);
    let (tx, rx) = watch::channel(false);
    control.write_u8(READY).await?;
    let mut serving = tokio::spawn(server.serve_until(listener, rx));
    let first = tokio::select! {
        _ = &mut serving => {
            // The service is gone but we still own the backing descriptor.
            // No close confirmation will be issued on this path.
            let _ = control.write_u8(LOST).await;
            while let Ok(frame) = command(control).await {
                if frame[0] == CLOSE {
                    return Err(Failure::new("IO","NFS service exited before detach"));
                }
            }
            wait_detached(&config.source).await;
            return Err(Failure::new("IO","lost service and broker"));
        },
        // read_exact is not cancellation safe. Only race a single byte so
        // simultaneous service loss cannot discard part of a CLOSE frame.
        tag = control.read_u8() => match tag {
            Ok(tag) => finish_frame(control, tag).await,
            Err(error) => Err(error),
        },
    };
    let mut frame = match first {
        Ok(frame) if frame[0] == DRAIN => Some(frame),
        _ => {
            wait_detached(&config.source).await;
            None
        }
    };
    let drained = tx.send(true).is_ok();
    let service = serving.await;
    if let Some(ref mut reply) = frame {
        reply[0] = if drained && matches!(service, Ok(Ok(()))) {
            DRAINED
        } else {
            LOST
        };
        if control.write_all(reply).await.is_err() {
            wait_detached(&config.source).await;
            return Ok(None);
        }
        match command(control).await {
            Ok(close) if close[0] == CLOSE => frame = Some(close),
            _ => {
                wait_detached(&config.source).await;
                frame = None;
            }
        }
    }
    service??;
    if !drained {
        return Err(Failure::new("IO", "shutdown raced NFS failure"));
    }
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Worker, UnixStream, oneshot::Sender<io::Result<()>>) {
        let (broker, parser) = Channel::pair().unwrap();
        broker.set_nonblocking(true).unwrap();
        parser.set_nonblocking(true).unwrap();
        let (done, exit) = oneshot::channel();
        let monitor = Some(UnixStream::from_std(broker.try_clone().unwrap()).unwrap());
        (
            Worker {
                channel: UnixStream::from_std(broker).unwrap(),
                exit,
                monitor,
                pid: 0,
            },
            UnixStream::from_std(parser).unwrap(),
            done,
        )
    }

    async fn echo(parser: &mut UnixStream, verb: u8, response: u8) -> Frame {
        let mut frame = command(parser).await.unwrap();
        assert_eq!(frame[0], verb);
        frame[0] = response;
        parser.write_all(&frame).await.unwrap();
        frame
    }

    #[tokio::test]
    async fn close_requires_fresh_nonce_after_drain() {
        let (mut worker, mut parser, done) = fixture();
        let (stop, rx) = watch::channel(false);
        let service = tokio::spawn(worker.service()(rx));
        stop.send(true).unwrap();
        let first = echo(&mut parser, DRAIN, DRAINED).await;
        service.await.unwrap().unwrap();
        assert_eq!(
            parser.try_read(&mut [0; 1]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let finish = tokio::spawn(worker.finish());
        let second = echo(&mut parser, CLOSE, CLEAN).await;
        assert_ne!(first[1..], second[1..]);
        drop(parser);
        done.send(Ok(())).unwrap();
        finish.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn service_loss_is_reported_before_close_authorization() {
        let (mut worker, mut parser, _done) = fixture();
        let (_stop, rx) = watch::channel(false);
        let service = tokio::spawn(worker.service()(rx));
        parser.write_u8(LOST).await.unwrap();
        assert!(service.await.unwrap().is_err());
        assert_eq!(
            parser.try_read(&mut [0; 1]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let finish = tokio::spawn(worker.finish());
        assert_eq!(command(&mut parser).await.unwrap()[0], CLOSE);
        drop(parser);
        assert!(finish.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn queued_or_wrong_phase_ack_cannot_authorize_shutdown() {
        for verb in [CLEAN, DRAINED, LOST] {
            let (worker, mut parser, _done) = fixture();
            let mut old = [0; 1 + NONCE];
            old[0] = verb;
            parser.write_all(&old).await.unwrap();
            assert!(worker.finish().await.is_err());
        }
    }

    #[tokio::test]
    async fn successful_ack_requires_exact_eof_and_zero_exit() {
        for trailing in [true, false] {
            let (worker, mut parser, done) = fixture();
            let finish = tokio::spawn(worker.finish());
            echo(&mut parser, CLOSE, CLEAN).await;
            if trailing {
                parser.write_u8(CLEAN).await.unwrap();
                let _ = done.send(Ok(()));
            } else {
                done.send(Err(io::Error::other("bad exit"))).unwrap();
            }
            drop(parser);
            assert!(finish.await.unwrap().is_err());
        }
    }
}
