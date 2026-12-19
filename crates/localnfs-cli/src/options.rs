use super::{Failure, Result};
use localnfs_ntfs::Durability;
use std::{path::PathBuf, time::Duration};
pub const USAGE: &str = "localnfs [--device /dev/diskXsY | --image PATH | --mem] [--mount PATH]
  --media-id ID        require this IOMedia registry entry for --device
  --volname NAME       display name, default mount under /Volumes for named volumes
  --read-only          refuse writes at the VFS and NTFS layers
  --no-appledouble     hide ._* files, allow verified ditto ZIP staging on NTFS
  --remove-hiberfile   explicitly discard Windows hibernation data (irreversible)
  --uid UID --gid GID  mount owner, defaults to the invoking user
  --rsize BYTES --wsize BYTES    4096..1048576, power of two (default 524288)
  --cache-ms MS        metadata cache lifetime 0..1000 (default 100)
  --durability MODE    ordered (default): fsync/COMMIT orders writes to the
                       device, drive cache flushed within 0.5 s and at close;
                       full: flush the drive cache before every acknowledgment
  --recovery-report    print read-only NTFS intent report as JSON, no NFS mount
  --recover-portable OUT  recover on-volume log into a NEW image only
  --recover-deletes LOG OUT  export validated deletion log to a NEW image only
  --recover-copy OUT   resolve verified intents into a NEW private image only
  --import-appledouble RELPATH   move a verified companion to native streams
  --export-appledouble RELPATH   move native metadata to a verified companion
                       offline image operations, one relative path per run
  --recovery-dir DIR   opt-in restart journal + stable socket for --no-mount
  --supervised         retry orderly unmount if the spawning process exits
  --no-mount           serve only, print mount command, caller must detach first
  --port PORT          use loopback TCP instead of a private Unix socket
  --nobrowse           keep this mount out of Finder's sidebar
  --json               JSON lines on stdout, logs on stderr
  --help               show this help
  --version            print the version

No device selects a temporary, non-persistent memory filesystem.
Run in foreground. SIGTERM or SIGINT requests normal unmount and sync.
Use one process per volume. NTFS over explicit TCP requires a reserved client port.
Memory-mode TCP is for debugging only. Other local users can access that service.";

#[derive(Debug, Clone)]
pub enum Source {
    Memory,
    Image(PathBuf),
    Device(PathBuf),
}

#[derive(Debug)]
pub enum Offline {
    Recover(PathBuf),
    Deletes(Option<PathBuf>, PathBuf),
    Import(String),
    Export(String),
}

#[derive(Debug)]
pub struct Options {
    pub source: Source,
    pub media_id: Option<u64>,
    pub recovery_dir: Option<PathBuf>,
    pub recovery_report: bool,
    pub offline: Option<Offline>,
    pub parent: Option<libc::pid_t>,
    pub mount: Option<PathBuf>,
    pub volname: Option<String>,
    pub uid: u32,
    pub gid: u32,
    pub read_only: bool,
    pub no_appledouble: bool,
    pub remove_hiberfile: bool,
    pub no_mount: bool,
    pub nobrowse: bool,
    pub port: Option<u16>,
    pub json: bool,
    pub cache: Duration,
    pub durability: Durability,
    pub rsize: u32,
    pub wsize: u32,
}

fn invalid(msg: impl Into<String>) -> Failure {
    Failure::new("INVALID", msg)
}

impl Options {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self> {
        // SAFETY: these identity queries require no arguments or side effects.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let mut o = Self {
            source: Source::Memory,
            media_id: None,
            recovery_dir: None,
            recovery_report: false,
            offline: None,
            parent: None,
            mount: None,
            volname: None,
            uid,
            gid,
            read_only: false,
            no_appledouble: false,
            remove_hiberfile: false,
            no_mount: false,
            nobrowse: false,
            port: None,
            json: false,
            cache: Duration::from_millis(100),
            durability: Durability::default(),
            rsize: 524288,
            wsize: 524288,
        };
        let mut args = args.into_iter();
        let mut source_set = false;
        let mut seen = std::collections::HashSet::new();
        while let Some(arg) = args.next() {
            let arg = match arg.as_str() {
                "-m" => "--mount",
                "-p" => "--port",
                a => a,
            };
            if !seen.insert(arg.to_owned()) {
                return Err(invalid(format!("duplicate argument {arg}")));
            }
            let mut value = || {
                args.next()
                    .filter(|s| !s.is_empty() && !s.starts_with("--") && !s.contains('\0'))
                    .ok_or_else(|| invalid(format!("missing value for {arg}")))
            };
            let mut number = || {
                value()?
                    .parse::<u32>()
                    .map_err(|_| invalid(format!("invalid number for {arg}")))
            };
            match arg {
                "--device" | "--image" | "--mem" => {
                    if source_set {
                        return Err(invalid("select only one filesystem source"));
                    }
                    source_set = true;
                    o.source = match arg {
                        "--device" => Source::Device(value()?.into()),
                        "--image" => Source::Image(value()?.into()),
                        _ => Source::Memory,
                    };
                }
                "--media-id" => {
                    o.media_id = Some(
                        value()?
                            .parse::<u64>()
                            .ok()
                            .filter(|id| *id != 0)
                            .ok_or_else(|| invalid("invalid IOMedia id"))?,
                    );
                }
                "--recovery-dir" => o.recovery_dir = Some(value()?.into()),
                "--recover-portable"
                | "--recover-deletes"
                | "--recover-copy"
                | "--import-appledouble"
                | "--export-appledouble" => {
                    if o.offline.is_some() {
                        return Err(invalid("select only one offline operation"));
                    }
                    let path = value()?;
                    if !matches!(
                        arg,
                        "--recover-copy" | "--recover-deletes" | "--recover-portable"
                    ) && (path.len() > 4096
                        || path.split('/').any(|n| {
                            localnfs_vfs::validate_name(n).is_err()
                                || n.starts_with("._")
                                || n.contains([':', '\\'])
                        }))
                    {
                        return Err(invalid(
                            "use a relative path to an ordinary owner inside the image",
                        ));
                    }
                    o.offline = Some(match arg {
                        "--recover-deletes" => Offline::Deletes(Some(path.into()), value()?.into()),
                        "--recover-portable" => Offline::Deletes(None, path.into()),
                        "--recover-copy" => Offline::Recover(path.into()),
                        "--import-appledouble" => Offline::Import(path),
                        _ => Offline::Export(path),
                    });
                }
                "--recovery-report" => o.recovery_report = true,
                "--supervised" => (),
                "--mount" => o.mount = Some(value()?.into()),
                "--volname" => {
                    let name = value()?;
                    if name.contains(['/', ':'])
                        || name.chars().any(char::is_control)
                        || matches!(name.as_str(), "." | "..")
                        || name.len() > 255
                    {
                        return Err(invalid("invalid volume name"));
                    }
                    o.volname = Some(name);
                }
                "--uid" => o.uid = number()?,
                "--gid" => o.gid = number()?,
                "--port" => {
                    o.port = Some(
                        number()?
                            .try_into()
                            .map_err(|_| invalid("port must fit in 16 bits"))?,
                    )
                }
                "--cache-ms" => {
                    let ms = number()?;
                    if ms > 1000 {
                        return Err(invalid("cache-ms must be 0..1000"));
                    }
                    o.cache = Duration::from_millis(ms as u64);
                }
                "--durability" => {
                    o.durability = value()?
                        .parse()
                        .map_err(|_| invalid("durability must be ordered or full"))?;
                }
                "--rsize" | "--wsize" => {
                    let n = number()?;
                    if !(4096..=localnfs_vfs::MAX_IO as u32).contains(&n) || !n.is_power_of_two() {
                        return Err(invalid("invalid transfer size"));
                    }
                    if arg == "--rsize" {
                        o.rsize = n;
                    } else {
                        o.wsize = n;
                    }
                }
                "--no-mount" => o.no_mount = true,
                "--nobrowse" => o.nobrowse = true,
                "--read-only" => o.read_only = true,
                "--no-appledouble" => o.no_appledouble = true,
                "--remove-hiberfile" => o.remove_hiberfile = true,
                "--json" => o.json = true,
                _ => return Err(invalid(format!("unknown argument {arg}"))),
            }
        }
        if o.offline.is_some() {
            if !matches!(o.source, Source::Image(_))
                || seen.iter().any(|k| {
                    !matches!(
                        k.as_str(),
                        "--image"
                            | "--json"
                            | "--recover-portable"
                            | "--recover-deletes"
                            | "--recover-copy"
                            | "--import-appledouble"
                            | "--export-appledouble"
                    )
                })
            {
                return Err(invalid(
                    "offline operations require only --image and one operation",
                ));
            }
            if uid == 0 {
                return Err(Failure::new(
                    "PERMISSION",
                    "offline image operations must run as a regular user",
                ));
            }
            o.no_mount = true;
            o.json = true;
        }
        if o.recovery_report {
            if matches!(o.source, Source::Memory)
                || o.mount.is_some()
                || o.volname.is_some()
                || o.port.is_some()
                || o.remove_hiberfile
                || o.recovery_dir.is_some()
                || seen.contains("--supervised")
            {
                return Err(invalid("--recovery-report needs an NTFS source without mount, recovery or write options"));
            }
            o.no_mount = true;
            o.read_only = true;
            o.json = true;
        }
        if o.recovery_dir.is_some()
            && (!o.no_mount
                || o.port.is_some()
                || o.remove_hiberfile
                || matches!(o.source, Source::Memory)
                || (matches!(o.source, Source::Device(_)) && o.media_id.is_none()))
        {
            return Err(invalid(
                "recovery requires --no-mount, private socket, --image or --device with --media-id",
            ));
        }
        if seen.contains("--supervised")
            || (!o.recovery_report && o.json && matches!(o.source, Source::Device(_)))
        {
            o.parent = Some(unsafe { libc::getppid() });
        }
        if o.media_id.is_some() && !matches!(o.source, Source::Device(_)) {
            return Err(invalid("--media-id requires --device"));
        }
        if o.no_mount && o.mount.is_some() {
            return Err(invalid("--no-mount conflicts with --mount"));
        }
        if o.remove_hiberfile && (o.read_only || matches!(o.source, Source::Memory)) {
            return Err(invalid(
                "removing hibernation data requires a writable NTFS source",
            ));
        }
        if uid != 0 && (o.uid != uid || o.gid != gid) {
            return Err(Failure::new(
                "PERMISSION",
                "only root may override the mount owner",
            ));
        }
        if o.port.is_some() && uid != 0 && !matches!(o.source, Source::Memory) {
            return Err(Failure::new(
                "PERMISSION",
                "use a private socket for unprivileged NTFS mounts (omit --port)",
            ));
        }
        Ok(o)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(args: &str) -> Result<Options> {
        Options::parse(args.split_whitespace().map(String::from))
    }
    #[test]
    fn strict_flags() {
        for input in [
            "--device",
            "--media-id 5 --image a",
            "--device /dev/disk5s1 --media-id 0",
            "--foo",
            "--mount --json",
            "--read-only --remove-hiberfile --image x",
            "--mem --device x",
            "--port 99999",
            "--wsize 10000",
            "--mount foo --no-mount",
            "--volname ../disk",
            "--port oops",
            "--cache-ms 1001",
            "--device a --device b",
            "--mem --recovery-dir d --no-mount",
            "--image i --recovery-dir d",
            "--device /dev/disk1s1 --no-mount --recovery-dir d",
            "--image i --recovery-dir d --no-mount --port 55",
            "--image i --recovery-report --mount m",
            "--image i --recovery-report --remove-hiberfile",
            "--mem --recovery-report",
            "--device /dev/disk1s1 --recover-copy new.img",
            "--image a --recover-copy b --read-only",
            "--image a --recover-copy b --mount m",
            "--image a --recover-copy b --export-appledouble x",
            "--image a --import-appledouble /file",
            "--image a --import-appledouble dir/../file",
            "--image a --export-appledouble dir//file",
            "--image a --import-appledouble dir/._file",
            "--image a --import-appledouble x --remove-hiberfile",
            "--remove-hiberfile",
            "--image a --durability fast",
            "--image a --durability",
        ] {
            assert!(parse(input).is_err(), "{input}");
        }
    }
    #[test]
    fn report_is_read_only_and_does_not_mount() {
        let o = parse("--image test --recovery-report").unwrap();
        assert!(o.read_only && o.no_mount && o.json && !o.remove_hiberfile);
        let o = parse("--image a --no-mount --recovery-dir /tmp/d").unwrap();
        assert!(o.recovery_dir.is_some());
        assert!(parse("--image a --supervised").unwrap().parent.is_some());
    }
    #[test]
    fn parses_image_and_sizing() {
        let o=parse("--image a.ntfs -m /tmp/x --volname 模拟卷 --no-appledouble --cache-ms 0 --rsize 1048576 --wsize 131072 --json").unwrap();
        assert!(matches!(o.source, Source::Image(_)) && o.no_appledouble && o.json);
        assert_eq!(o.rsize, 1048576);
        assert_eq!(o.wsize, 131072);
        assert!(o.cache.is_zero());
        assert_eq!(o.durability, Durability::Ordered);
        let o = parse("--image a.ntfs --durability full").unwrap();
        assert_eq!(o.durability, Durability::Full);
    }
}
