# Security Policy

LocalNFS opens block devices as root, parses untrusted on-disk NTFS structures and serves the macOS kernel over a socket. Security reports are taken seriously.

## Supported versions

| Version | Supported |
| --- | --- |
| 1.0.x | Yes |
| < 1.0 | No |

## Reporting a vulnerability

**Do not open a public issue.** Report privately through GitHub's private vulnerability reporting:

1. Go to <https://github.com/shaveKevin/localnfs/security/advisories/new>.
2. Describe the problem, the affected version and macOS version, and how to reproduce it. A crafted image is welcome if it contains no personal data.

You will receive an acknowledgement as soon as possible. Once the issue is confirmed, a fix and a GitHub security advisory will be prepared, and you will be credited unless you prefer otherwise. Please give reasonable time for a fix before disclosing publicly.

## Scope

In scope:

- Memory safety issues or crashes triggered by a crafted NTFS volume or image.
- Escaping the worker's privilege drop or Darwin sandbox.
- Access to the private socket or the mounted volume by a local user other than the one given in `--uid` or root.
- Data corruption or loss caused by LocalNFS on a volume that was clean before mounting.
- Flaws in recovery records that could make `--recover-copy` delete or overwrite user data.

Out of scope:

- Problems that require an attacker who already has root.
- Denial of service by the user who started `localnfs` against their own mount.
- The optional `--port` TCP mode used with a memory volume, which is documented as debug-only and reachable by other local users.
- Vulnerabilities in NTFS-3G that LocalNFS does not make worse. Please report those to [NTFS-3G](https://github.com/tuxera/ntfs-3g) as well.

## Hardening already in place

- The NTFS worker drops root to `nobody`, clears supplementary groups and enters a Darwin sandbox before it parses the boot sector.
- The mount uses a private Unix socket in a random 0700 directory with `nosuid` and `nodev`. AUTH_SYS accepts only the configured UID and root.
- Only external partitions that are not mounted and partition images are accepted, never internal volumes or whole disks.
- libntfs-3g is patched to bound mapping-pair decoding. The C bridge and the native library are tested under AddressSanitizer and UndefinedBehaviorSanitizer, and the Rust code under Miri.
