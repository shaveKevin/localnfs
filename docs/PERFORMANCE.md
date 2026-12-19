# LocalNFS 与 FUSE-T 性能对标

[Build 24 目录先落盘与批量删除](PERFORMANCE-DELETE-BUILD24.md)记录了写回顺序和恢复边界。

[Build 23 随盘恢复、并发扫描和批量删除](PERFORMANCE-DELETE-BUILD23.md)记录了双日志提交和合并写回的验证结果。

[Build 22 的 SK USB 2.0 实测](PERFORMANCE-DELETE-BUILD22.md)比较了 Build 19、20、21、22 和 Fuse-T。千文件删除比 Build 21 少用 0.97 秒，仍需 Fuse-T 约 4.1 倍的时间。

[Build 17 复制后立即删除的回归与性能对比](PERFORMANCE-COPY-DELETE.md)覆盖同一次挂载中的扩展属性、跨目录符号链接和目录删除。

2026-12-18 的[个人版 Build 11、Build 12 和 FUSE-T 三方复测](PERFORMANCE-BUILD12.md)单独记录了小文件性能和适用范围。下文保留此前的测试条件和结果。

2026-12-17，Apple Silicon，macOS 27.2.1，Rust 1.100.0，普通用户运行。对照对象是 FUSE-T（go-nfsv4 + ntfs-3g），取自一个旧版应用包。两边交替运行，每轮使用独立新建的 NTFS 镜像，读写块都协商为 512 KiB。表中数字为三轮中位数。测试时系统盘约 97% 已用，曾有一整轮两边写入速度同时下降到正常的十分之一左右，该轮已作废重测。数字只描述本机私有镜像，不能推断 USB 硬盘的绝对速度。

## 结果

[compare-legacy.py](../scripts/compare-legacy.py)：

| 工作负载 | LocalNFS 本轮 | FUSE-T | 本轮之前的 LocalNFS |
| --- | ---: | ---: | ---: |
| 1 GiB 连续写入含 fsync | 2276 MiB/s | 994 MiB/s | 1222 MiB/s |
| 重新挂载后读取含 SHA-256 | 2182 MiB/s | 1664 MiB/s | 约 1740 MiB/s，同轮 A/B |
| 建目录并逐个创建 500 个小文件 | 1.85 s | 6.67 s | 11.13 s |
| 目录核名与抽读 | 6.1 ms | 41.2 ms | 9.1 ms |

[compare-metadata.py](../scripts/compare-metadata.py) 的结果，跑了两次，每次三轮。删除一行是加入直接删除之后另跑一次三轮的结果，之前为 0.22 / 0.11 s：

| 工作负载 | LocalNFS | FUSE-T |
| --- | ---: | ---: |
| 创建 300 个小文件 | 0.91 / 0.92 s | 4.16 / 3.97 s |
| 改名 100 次 | 0.25 / 0.14 s | 0.11 / 0.12 s |
| 删除 100 个文件 | 0.069 s | 0.065 s |
| 枚举并 stat 300 项，三遍 | 3 / 5 ms | 18 / 21 ms |
| mkdir 50 个再 rmdir | 0.15 / 0.12 s | 0.32 / 0.32 s |

虚拟块设备（用户自己附加的临时镜像，不是实体盘）上创建 300 个小文件：本轮之前 7.2 到 8.4 s，`--durability full` 7.1 到 8.6 s，默认 0.54 到 0.84 s。删除 100 个文件：本轮之前和 `full` 模式在 2.3 到 2.8 s 之间，默认 0.033 到 0.043 s。

改名在镜像上仍略慢于 FUSE-T。镜像上每次同步只要约 0.3 ms，这里的差距主要来自客户端与服务端的往返，不是同步。

## 实体 USB 硬盘

WD Elements 1 TB 移动硬盘（机械盘），GPT 下的空 NTFS 分区，卷标志 `0x0080`。本次连接协商为 USB 2.0（480 Mb/s）。用 sudo 运行 `device_bench.py`，两边交替各两轮，表中为中位数。卷检查（`ntfsfix --no-action`）在结束时通过。

| 工作负载 | LocalNFS 首测 | LocalNFS 现在 | FUSE-T | LocalNFS `--durability full` |
| --- | ---: | ---: | ---: | ---: |
| 1 GiB 连续写入含 fsync | 22.9 MiB/s | 22.4 MiB/s | 22.8 MiB/s | 22.4 MiB/s |
| 重新挂载后读取含 SHA-256 | 23.4 MiB/s | 22.8 MiB/s | 22.6 MiB/s | 22.8 MiB/s |
| 创建 500 个小文件 | 7.95 s | 8.87 s | 13.0 s | 8.50 s |
| 改名 100 次 | 2.94 s | 0.55 s | 0.47 s | 3.23 s |
| 删除 100 个文件 | 0.31 s | 0.32 s | 0.13 s | 3.85 s |
| 枚举并 stat 400 项，三遍 | 5.5 ms | 10 ms | 29 ms | 5 ms |
| mkdir 50 个再 rmdir | 2.30 s | 0.75 s | 1.42 s | 2.44 s |
| 列目录 | 41 ms | 60 ms | 163 ms | 62 ms |

"首测"是加入直接改名和空目录直接删除之前的结果，"现在"和 FUSE-T 两列来自之后的第二次完整测试，各两轮取中位数。

读写两边相同，卡在 USB 2.0 链路上，要在 USB 3 端口上重测才能比较引擎本身。这块盘上一次等待落盘约 3 ms。首测时改名要做 3 到 4 次同步，rmdir 走完整删除流程；加入直接改名和空目录直接删除后，两者都只做一次有序同步。剩下的差距是删除和改名每次仍等一次落盘，FUSE-T 从不等。NFS 要求这类操作在回复前进入稳定存储，因此保留这次同步。

首次测试暴露了一个兼容问题：卷标志 `0x0080` 未在 libntfs-3g 的掩码内，引擎为避免上游写回时把它清掉而拒绝可写挂载。Windows 8.1 起非系统卷默认带这一位（禁用 8.3 短文件名）。现在桥接层自己写卷标志并原样保留这一位，其他未知位仍拒绝可写挂载。

## 改了什么

1. **分级同步**（[bridge.c](../crates/localnfs-ntfs/src/bridge.c)、[volume.rs](../crates/localnfs-ntfs/src/volume.rs)、[lib.rs](../crates/localnfs-ntfs/src/lib.rs)）。本轮之前，每个 COMMIT 和每个命名空间修改都调用 `F_FULLFSYNC`，单次约 4.3 ms。一个小文件有 4 次（文件创建、`com.apple.provenance` 属性创建、两次 COMMIT），占总耗时约 75%。现在默认 `--durability ordered`：
   - COMMIT、稳定写入、命名空间修改：镜像文件用 `F_BARRIERFSYNC`（本机约 0.27 ms），块设备用 `fsync`。块设备上的做法与上游 libntfs-3g 相同。
   - 恢复记录的中间步骤：镜像上同上；块设备上再请求 `DKIOCSYNCHRONIZE` 的缓存屏障选项，不支持时改为完整刷新。
   - 恢复记录的最后一步（清除记录）只写回内核缓存，由下一次同步排序。
   - 后台线程在最近一次有序同步后 0.5 秒内补做一次完整同步。卸载、设置脏标记、批量发布和移除休眠文件始终使用完整同步。
   - `--durability full` 恢复本轮之前的行为。
2. **单连接流水线**（[localnfs-server/src/lib.rs](../crates/localnfs-server/src/lib.rs)）。本轮之前，每个连接收一个请求、执行、回复，然后才读下一个。macOS 每个挂载只用一条连接，内核的预读和后写因此无法重叠。现在接收、执行、回复分三段运行，执行仍严格按到达顺序进行。另外，接收大记录时不再先把缓冲区清零。
3. **直接删除和直接改名**（[volume.rs](../crates/localnfs-ntfs/src/volume.rs)）。默认模式下，未打开、只有一个名称的普通文件和空目录直接删除，然后做一次有序同步，不写意图记录、不建备份链接，同步从 4 次减为 1 次。只有一个名称的普通文件改到空闲名称时，先建新名再删旧名，各自验证，最后做一次有序同步，同样不写记录。中断后删除的对象要么仍在、要么已删除；改名的文件在旧名、新名或同时在两个名称下，内容不受影响。符号链接、多名称文件、打开中文件的删除，覆盖式改名、目录改名，以及 `--durability full` 仍执行完整流程。
4. **客户端属性缓存**（[macos.rs](../crates/localnfs-cli/src/macos.rs)）。从 `acregmin=0,acregmax=1,acdirmin=0,acdirmax=1` 改为文件 1 到 10 秒、目录 1 到 3 秒。FUSE-T 为 5 到 60 秒。

## 取舍

默认模式下，COMMIT（也就是应用的 fsync）回复时数据已按顺序交给设备，但可能仍在硬盘缓存里。这与 macOS 本地卷上 fsync(2) 的语义一致。突然断电最多丢失约 0.5 秒内已确认的修改。镜像文件上写入顺序得到保证。块设备上普通写入的顺序可能被硬盘缓存打乱，恢复记录的各步仍保持顺序。与 FUSE-T 相比：FUSE-T 在块设备上的 fsync 本来就不清空硬盘缓存，命名空间修改从不同步；在镜像文件上，它的 fsync 是 `F_FULLFSYNC`，比本引擎默认模式更强。

直接删除不再为未打开的单名称普通文件和空目录保留恢复记录和备份链接。这类删除如果被断电或进程崩溃打断，对象要么仍在、要么已删除，只读报告里查不到这次操作，被删文件也无法从备份链接找回。直接改名同样没有记录：中断后文件可能同时有两个名称，需要手动删掉一个；极少数情况下目录索引与文件记录不一致，需要 Windows chkdsk 修复，文件内容不会丢失。FUSE-T 的每次改名和删除都有同样的风险，且它从不为这些操作同步。被打开文件的删除、多名称文件、目录改名和所有覆盖式改名仍保留这些保护。

客户端属性缓存放宽后，只有服务端自身引起的变化会延迟显示。例如首次修改属性时迁移旧版 `._*` 伴随文件，之后目录列表最多滞后约 3 秒。

## 验证

- `./scripts/check-engine.sh --virtual` 通过。包括格式、严格 Clippy、rustdoc，以及 Debug 和 Release 各一遍单元/集成测试。真实挂载部分包括 17 组 macOS 镜像检查、三版 FUSE C 示例、旧版互通、进程隔离和虚拟块设备。最后一次代码改动（直接删除）之后又完整跑过一遍。
- 加入直接删除后，Release 270 项测试和完整回归又跑过一遍。27 个中断点的崩溃测试中，`delete.*` 改为在 full 模式下覆盖完整删除流程。
- 加入直接改名、空目录直接删除、`0x0080` 卷标志和删除伴随文件时迁移元数据之后，Release 273 项测试和 `./scripts/check-engine.sh --virtual` 又完整跑过一遍。`move.*` 崩溃用例和"精确拼写与目录恢复"用例改为在 full 模式下覆盖完整流程。新增测试：直接改名的适用范围（同目录、跨目录、仅改大小写、打开中的文件都只用 1 次屏障且无记录；覆盖、多名称和目录走完整流程）；带 `0x0080` 的镜像可写、卸载后两份卷标志仍为 `0x0080`，带 `0x0180` 的镜像仍拒绝可写挂载且镜像不变；删除伴随文件后元数据出现在主文件的原生流中，无法安全配对时仍拒绝。另在真实挂载上验证：FUSE-T 写过的目录用 `rm -rf` 删除，退出码 0；单独删除 `._x` 后扩展属性在重新挂载后仍在。
- 新增测试：[durability_tests.rs](../crates/localnfs-ntfs/src/durability_tests.rs) 覆盖有序同步只记一次屏障、补刷后不再重复、后台补刷、full 模式，以及直接删除的适用范围（单名称已关闭文件只用 1 次屏障且无记录；多名称、打开中的文件、目录和 full 模式走完整流程）；[transport_tests.rs](../crates/localnfs-server/src/transport_tests.rs) 覆盖流水线请求按到达顺序执行和回复，中间夹一个 1 MiB WRITE。CLI 增加了 `--durability` 解析测试。
- 新增测试抓到一个缺陷：上游 `ntfs_device_sync` 只在设备标记为脏时才调用同步钩子，而有序同步会清掉这个标记，导致后续的完整刷新被跳过。已修复：发起完整刷新前，如有未刷新的有序同步，先重新置脏。

## 复现

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --locked --release -p localnfs-cli
legacy=/path/to/fuse-t/bin   # 含 ntfs-3g 与 go-nfsv4 的目录
/usr/bin/python3 -B scripts/compare-legacy.py --legacy-bin "$legacy"
/usr/bin/python3 -B scripts/compare-metadata.py --legacy-bin "$legacy"
./scripts/profile-macos.py --entries 100
```

## 仍需验证

实体 USB 硬盘和 SSD、驱动是否支持缓存屏障选项、真实断电，以及 macOS 13 到 26。
