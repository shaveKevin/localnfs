# Documentation

Most design and validation documents are currently written in Chinese.

| Document | Contents |
| --- | --- |
| [PERFORMANCE.md](PERFORMANCE.md) | Benchmarks against FUSE-T on images and an external USB hard disk, what changed, and the durability tradeoffs |
| [VALIDATION.md](VALIDATION.md) | Validation record: what was tested, how, and on which system |
| [ENGINE-HARDENING.md](ENGINE-HARDENING.md) | Process isolation, sandbox, shutdown order and the related tests |
| [ENGINE-OPTIMIZATION.md](ENGINE-OPTIMIZATION.md) | Earlier engine optimizations and their verification |
| [SAFETY-TESTS.md](SAFETY-TESTS.md) | Miri, AddressSanitizer and UndefinedBehaviorSanitizer runs (`check-engine.sh --safety`) |
| [SOAK.md](SOAK.md) | Multi-volume endurance and resource exhaustion tests (`check-engine.sh --soak`) |
| [NTFS-BUILD.md](NTFS-BUILD.md) | Rebuilding NTFS-3G 2026.9.28 on Intel and Apple Silicon Macs |
| [VENDOR-SAFETY.md](VENDOR-SAFETY.md) | Diagnostic sanitizer build of NTFS-3G |

Crate documentation:

| Document | Contents |
| --- | --- |
| [localnfs-vfs](../crates/localnfs-vfs/README.md) | Export layer and Darwin AppleDouble compatibility rules |
| [localnfs-server](../crates/localnfs-server/README.md) | NFSv4.0 server: connections, concurrency, session recovery and resource budgets |
| [localnfs-fuse](../crates/localnfs-fuse/README.md) | The FUSE high-level C API subset |
| [localnfs-ntfs](../crates/localnfs-ntfs/README.md) | Intent records, recovery and data protection |
| [NATIVE-BOUNDARY.md](../crates/localnfs-ntfs/NATIVE-BOUNDARY.md) | NTFS native interface and Windows file semantics |
