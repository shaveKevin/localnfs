# LocalNFS 引擎优化与验证

> 本页是历史记录。最新的进程隔离、恢复副本、旧版互通、压力测试及限制见[引擎加固与验证](ENGINE-HARDENING.md)。

2026-12-17，Apple Silicon，macOS 27.2.1，Rust 1.100.0。基线为 [0.4.0 验证记录](VALIDATION.md) 对应的本机旧引擎。本轮只更改 LocalNFS，引擎以普通用户身份访问测试脚本新建的临时文件和由这些文件附加的虚拟分区。没有改动应用、安装系统服务或操作实体盘。

## 实测结果

### 通过 macOS 内核逐个创建文件

使用同一台机器和同一版测试脚本，按旧、新、旧、新的顺序运行，均关闭跟踪。每轮在新 NTFS 镜像的同一个目录中逐个创建并关闭 2,000 个小文件。卸载后以只读方式重挂，核对文件名集合与数量，每隔 179 项抽读内容。时间窗不含挂载和卸载。

| 计时阶段 | 第一次旧版 | 第一次新版 | 第二次旧版 | 第二次新版 |
| --- | ---: | ---: | ---: | ---: |
| 创建和写入 | 47.939 s | 47.230 s | 49.384 s | 48.909 s |
| 重新枚举和抽查 | 47 ms | 16 ms | 47 ms | 16 ms |

枚举和抽查用时在这两轮都减少约 66%。创建用时两轮均值从 48.662 秒变为 48.070 秒，差距约 1.2%，不足以认定写入吞吐稳定提升。样本仅用于定位本机瓶颈，未与 FUSE-T 同机同盘对测。

另开跟踪的 100 文件样本中，新建目录及写文件共用 2.478 秒。两个挂载会话共记录 404 次底层同步尝试，累计 1.680 秒，执行同步的工作项中位耗时 4.138 毫秒。OPEN 和 COMMIT 各累计 0.961 和 0.845 秒。在本机另行检查时，Python 写入的新文件还带有系统创建的 `com.apple.provenance`。工作线程、协议操作和同步计时相互包含，不可相加。未过滤系统元数据或延后同步确认。

### 百万项与规范化名称

- 在新镜像单个目录用 NTFS 后端创建 1,000,000 个空文件耗时 39.233 秒。在 131071、131072、131073 和百万项时，累计全目录扫描始终为一次。256 轮别名删除重建没有新增扫描。关闭后只读重开，首次规范化名称抽查含冷索引构建用时 425.109 毫秒。
- 另一组测试通过 NTFS 后端写入 1,000,000 个文件，每个 8 字节。独立运行时，生成、同步和关闭用时 58.370 秒。macOS 通过私有 NFS 端点只读重挂后，核对全部名称、拼写、重复和遗漏，每隔 997 项并在最后一项抽读，共用 4.976 秒。最后用 `ntfsfix --no-action` 检查镜像。与另一组高频刷盘测试并行时，两段耗时分别为 95.991 秒和 6.057 秒。该负载的创建阶段没有经过内核 NFS。
- 另用 4,000,000 个合成名称触发多次索引轮换，逐项确认没有漏判。本次新名称没有触发额外扫描。Bloom 过滤器可能误报，饱和后会增加扫描次数。它不直接决定文件身份。

### 资源叉与大文件

[命名流计量测试](../crates/localnfs-ntfs/tests/stream_io.rs) 在独立进程记录库的命名流数据读写请求。8 MiB 资源叉查询长度、打开及同步没有读取流内容。读 7 字节仅请求 7 字节，覆盖 7 字节先备份 7 字节再写入 7 字节，追加 4 字节没有读取旧值。截短需要备份删除的尾部。这里的字节数不包括索引、MFT、扇区对齐和系统缓存。

内核实挂另测 8 MiB 资源叉，在偏移 65533 覆盖 7 字节，截短 11 字节，fsync 后只读重挂。剩余 8,388,597 字节、主数据和只读前后镜像摘要均一致。在本机直接对不存在的 `..namedfork/rsrc` 使用 O_CREAT 遇到 ENOATTR，因此测试先通过系统扩展属性 API 创建 `com.apple.ResourceFork`。

| 实际协商块大小 | 写入含 SHA-256 和 fsync | 读回含 SHA-256 和系统缓存 |
| --- | ---: | ---: |
| 512 KiB | 765.83 MiB/s | 1646.74 MiB/s |
| 1 MiB | 835.47 MiB/s | 1718.14 MiB/s |

各一次 4,097 MiB 单文件测试。通过 `nfsstat -m` 核实协商值，卸载后用 `ntfscat` 独立读回比对摘要。保留 512 KiB 默认值。单次本地镜像数据无法预测 USB 硬盘吞吐量。

## 实现与限制

| 模块 | 已验证行为 | 仍需注意 |
| --- | --- | --- |
| [RPC](../crates/localnfs-server/src/replay.rs) | 一次私有挂载中，对端 UID、GID、PID、认证 UID、XID 和完整请求相同才复用修改回复。并发重复请求等待首次结果。accept 资源不足时从 50 毫秒退避至最多 2 秒 | 120 秒内小请求最多 2 MiB、大请求最多 8 MiB，可能提前淘汰。TCP 和身份不明的连接单独处理。已测真实本地套接字重连，未强制断开内核中的活跃挂载。重启后不提供跨会话去重 |
| [协议](../crates/localnfs-server/src/nfs4.rs) | 纯元数据 COMPOUND 可在不同连接间并发。响应直接在同一 XDR 缓冲区编码。READDIR 批量取属性并按实际编码长度截断，验证每行文件 ID | 文件读写、状态与修改仍独占。单卷 NTFS 调用串行。无委托，建议锁。重启恢复另需显式启用 |
| [NTFS](../crates/localnfs-ntfs/README.md) | 名称保留原始拼写并核对 MFT 引用。重解析点和 EFS 可有限枚举，带 RDATTR_ERROR 的请求返回逐项错误 | 未实现跟随、解密或修改这些特殊对象。分步覆盖、改名和删除无断电事务保证 |
| [导出缓存](../crates/localnfs-vfs/src/export/cache.rs) | 名称与属性分别按 LRU 淘汰，按对象、别名和父目录失效。内存测试中同目录 2,000 轮增写、截断和关闭，热点文件仅各触发一次后端 LOOKUP 和 GETATTR | 写入必须经过同一 ExportFs。重叠修改或无法确定对象时扩大失效范围。冷删除和改名可能增加查找 |
| [时间和 SETATTR](../crates/localnfs-server/src/nfs4/attrs.rs) | 先校验权限位、大小和时间再截断。运行时错误后核对已应用字段并同步，未知变化返回 IO。TIME_CREATE 经 GETATTR、VERIFY、SETATTR、OPEN、CREATE 和 READDIR 测试 | NTFS 精度 100 纳秒。内核 setattrlist 设置的创建时间在替换、改 mtime 和重挂后保留。实测 cp -p 和 ditto 未沿用源文件创建时间。命名属性没有独立创建时间 |
| [挂载生命周期](../crates/localnfs-cli/src/macos.rs) | 异常退出、超时和卸载前后核对来源和 fsid，保留未确认脱离的卷。仅干净关卷后确认会话 | 挂载表持续不可读时等待确认。按路径卸载在最后复核和系统调用间仍有竞态窗口 |
| [C 接口](../crates/localnfs-fuse/README.md) | 同一目录句柄复用已核实的原生偏移，异常时重新枚举。预检 SETATTR 和同步文件、父目录。29、31、312 三版内存示例实挂通过 | 需要重新编译源代码。仅支持部分高层回调，运行时回调失败不能撤销所有先前变更 |

## 复测

先按 [主文档](../README.md) 准备 Apple Silicon 工具链、库和镜像工具。在项目根目录用普通账号执行，压力测试会写入数 GiB 数据。只有 `--virtual` 会为测试镜像附加虚拟分区。

```sh
./scripts/check-engine.sh
./scripts/check-engine.sh --stress --virtual
```

常规检查包括 Debug 和 Release 各 176 项测试，其中 NFS 51、VFS 51、NTFS 36、CLI 18、C 适配 20。另有关闭默认功能的 C 适配 18 项测试、17 组 macOS 镜像检查和三版 C 示例实挂。三个默认忽略的大规模测试由 `--stress` 运行。严格 Clippy、格式、rustdoc、C 桥警告和 Python Ruff 检查均通过。关闭回执测试曾在并行派生进程时遇到临时锁未释放，改为显式释放探测锁后，Release CLI 的 17 个单元测试以 17 线程连续运行 100 轮通过。

分项复测可在构建 Release 引擎后执行。

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --locked --release -p localnfs-cli
./scripts/verify-macos.py --case directory --entries 2000
./scripts/verify-macos.py --case resource_fork
./scripts/profile-macos.py --entries 100
LOCALNFS_DIRECTORY_COUNT=1000000 cargo test --locked --release -p localnfs-ntfs --lib -- --ignored --nocapture --test-threads=1
LOCALNFS_KERNEL_COUNT=1000000 ./scripts/verify-large-directory.sh
./scripts/benchmark-macos.py --mib 4097 --passes 1 --block 524288
./scripts/benchmark-macos.py --mib 4097 --passes 1 --block 1048576
```

[采样脚本](../scripts/profile-macos.py) 启用 `RUST_LOG=localnfs_perf=trace`，按 NFS 操作编号、状态锁等待及租约清理、工作队列和同步耗时输出分位数。队列计时从取得队列席位后开始。physical_io 表示 C 桥实际成功传输的字节数与同步尝试次数，未包含关卷最后一次同步，不能作为硬件写入计数。正式测速时关闭跟踪。

仍需独立验证真实介质、断电和控制器故障、Windows 往返、macOS 13，以及已安装特权环境中的权限隔离。后续若拆分特权挂载管理和非特权 NTFS 解析进程，需同时核实设备描述符交接、会话回执与异常退出顺序。
