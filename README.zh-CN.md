# LocalNFS

**在 macOS 上读写 NTFS 磁盘：不装内核扩展，不用 FUSE，不关 SIP。**

[English](README.md)

LocalNFS 由一个普通的用户态进程提供文件系统，通过本机私有的 Unix 套接字交给 macOS 自带的 NFSv4.0 客户端。不开放任何网络端口，也不往内核里装任何东西。自带的 NTFS 后端基于 [libntfs-3g](https://github.com/tuxera/ntfs-3g)，在其上增加了可从中断中恢复的命名空间操作、进程隔离和沙箱。

NFS 服务端和文件系统抽象层是独立的 Rust crate，采用宽松许可证，可以用来提供其他文件系统，包括按 FUSE 高层接口编写的 C 文件系统。

## 特点

- **不装内核扩展、不用 FUSE、不改 SIP。** 通过 `mount_nfs` 以 `proto=ticotsord` 挂载私有 0700 套接字。AUTH_SYS 只接受挂载用户和 root。
- **隔离与沙箱。** 每个 NTFS 卷由独立的工作进程解析。该进程在读取引导扇区之前就从 root 降为 `nobody` 并进入 Darwin 沙箱。
- **提供有记录的多步操作恢复工具。** 多步命名空间操作先写入带校验和的意图记录。只读报告和离线的 `--recover-copy` 可在卷的副本上处理被中断的操作。
- **USB 硬盘小文件实测。** 创建 500 个小文件，LocalNFS 用时 8.87 秒，FUSE-T 用时 13.0 秒。改名和删除文件时，FUSE-T 更快。见[性能](#性能)。
- **持久化语义如实。** `fsync` 和 NFS `COMMIT` 的含义与 macOS 本地卷一致；`--durability full` 在每次确认前都清空硬盘缓存。
- **兼容 FUSE-T 写过的卷。** 读取 FUSE-T 写下的 Darwin AppleDouble `._*` 文件，并把元数据迁入 NTFS 原生流；`rm -rf` 先删到 `._*` 时也不会丢失元数据。
- **支持 Windows 8.1 及以后格式化的卷。** 保留"禁用 8.3 短文件名"的 `$Volume` 标志。拒绝写入休眠、未正常关闭或启用 BitLocker 的卷。

## 状态

LocalNFS 1.0.0 提供 **Universal 2 通用包**，同一份程序和 NTFS 动态库可在 Intel 和 Apple Silicon（M 系列）Mac 上原生运行。已在 macOS 27.2.1 上分别用 arm64 原生进程和 Rosetta 下的 x86_64 进程实挂私有镜像。详见[验证记录](docs/VALIDATION.md)和[外接硬盘性能测试](docs/PERFORMANCE.md)。

尚未验证真实断电、Windows `chkdsk` 往返和 Intel 实机外接硬盘挂载。读写挂载任何卷之前请先备份，并先用 `--read-only` 试用。

## 性能

两套方案都使用 NTFS-3G。LocalNFS 链接 `libntfs-3g`，FUSE-T 方案使用旧版应用包中的 `go-nfsv4` 和 `ntfs-3g`。测试在同一台 Mac 上交替运行，分别取中位数。测试方法和数据见 [docs/PERFORMANCE.md](docs/PERFORMANCE.md)。

![USB 硬盘实测，LocalNFS 创建文件、创建并删除目录、查询属性和列目录更快，FUSE-T 改名和删除文件更快。](docs/ntfs-usb.svg)

外接 WD Elements 1 TB 机械硬盘，USB 2.0 连接，空 NTFS 分区：

| 工作负载 | LocalNFS | FUSE-T |
| --- | ---: | ---: |
| 创建 500 个小文件 | **8.87 s** | 13.0 s |
| 改名 100 个文件 | 0.55 s | **0.47 s** |
| 删除 100 个文件 | 0.32 s | **0.13 s** |
| 建 50 个目录再删除 | **0.75 s** | 1.42 s |
| stat 400 项，三遍 | **10 ms** | 29 ms |
| 列出 400 项的目录 | **60 ms** | 163 ms |
| 1 GiB 连续写入含 `fsync` | 22.4 MiB/s | 22.8 MiB/s |
| 重新挂载后读取 | 22.8 MiB/s | 22.6 MiB/s |

本次测试中，两套方案的连续读写都受 USB 2.0 链路限制。每次改名或删除文件时，LocalNFS 都会等待一次磁盘同步，此次测试的 FUSE-T 版本跳过了这一步。

内置 SSD 上的 NTFS 镜像：

| 工作负载 | LocalNFS | FUSE-T |
| --- | ---: | ---: |
| 1 GiB 连续写入含 `fsync` | **2276 MiB/s** | 994 MiB/s |
| 重新挂载后读取含 SHA-256 | **2182 MiB/s** | 1664 MiB/s |
| 创建 500 个小文件 | **1.85 s** | 6.67 s |

## 安装

适用于 macOS 13 或更新版本的 Intel（x86_64）和 Apple Silicon（arm64）Mac。

### 预编译版本

从 [Releases](https://github.com/shaveKevin/localnfs/releases) 下载 `localnfs-1.0.0-macos-universal2.tar.gz`，用 `SHA256SUMS` 校验后解压。`lib/` 目录要和 `localnfs` 可执行文件放在一起。

```sh
shasum -a 256 -c SHA256SUMS --ignore-missing
tar -xzf localnfs-1.0.0-macos-universal2.tar.gz
cd localnfs-1.0.0-macos-universal2
xattr -dr com.apple.quarantine .   # 二进制只做了临时签名，没有公证
./localnfs --version
```

### 从源码构建

构建本机版本需要 Xcode Command Line Tools 和 Rust 稳定版。第一步会用 `vendor/` 里的源码包编译 libntfs-3g，并在临时镜像上自检。

```sh
git clone https://github.com/shaveKevin/localnfs.git
cd localnfs
./scripts/build-ntfs.sh
cargo build --locked --release -p localnfs-cli
target/release/localnfs --help
```

可执行文件通过 `@executable_path/lib` 加载 `target/release/lib/libntfs-3g.91.dylib`。

如需生成同时支持两种架构的通用版本，在源码根目录执行以下命令。脚本也会编译 NTFS 动态库和配套工具。

```sh
rustup target add aarch64-apple-darwin x86_64-apple-darwin
./scripts/build-universal.sh
target/universal2/release/localnfs --version
```

## 快速上手

### 不用磁盘先试试

挂一个临时内存卷。进程在前台运行，按 Ctrl+C 卸载，数据随之消失。

```sh
localnfs --mem --mount "$(mktemp -d)/mount"
```

### 挂载 NTFS 磁盘镜像

镜像必须从 NTFS 引导扇区开始（分区镜像，不能是带分区表的整盘镜像）。先用只读模式。

```sh
localnfs --image ~/Images/volume.raw --mount "$(mktemp -d)/ntfs" --read-only
```

### 挂载外接 NTFS 分区

只接受未挂载的外接分区。macOS 会自己以只读方式挂上 NTFS，先把它卸掉。把 `disk4s2` 换成你的分区。

```sh
diskutil list external                 # 找到 NTFS 分区
diskutil info /dev/disk4s2             # 核对类型、容量，确认是外接盘
diskutil unmount /dev/disk4s2          # 卸掉 macOS 自己的只读挂载
sudo localnfs --device /dev/disk4s2 --mount /Volumes/MyDisk \
  --uid "$(id -u)" --gid "$(id -g)"
```

只有打开设备需要 root。NTFS 解析在沙箱里以 `nobody` 身份运行，卷里的文件归 `--uid`/`--gid` 指定的用户所有。

停止时，先关闭卷内的文件，再按 Ctrl+C（或发送 SIGTERM）。LocalNFS 会卸载、处理完剩余请求、同步并关闭卷，最后记录 `volume closed`。看到这一行再拔盘，然后用 `diskutil eject /dev/disk4` 推出，或用 `diskutil mount /dev/disk4s2` 交还给 macOS。

写入前会先给 NTFS 卷设置脏标记，只有正常关闭后才清除。以下情况会拒绝读写挂载：

| 代码 | 含义 | 处理方法 |
| --- | --- | --- |
| `HIBERNATED` | 存在 Windows 休眠或快速启动数据 | 进入 Windows 后完全关机 |
| `DIRTY` | 卷或日志没有正常关闭 | 先只读备份，再在 Windows 上检查 |
| `LOCKED` | 启用了 BitLocker | 在 Windows 上解锁并解密 |
| `UNSUPPORTED` | 不认识的 `$Volume` 标志或 NTFS 版本 | 只读挂载 |
| `BUSY` | 停止时挂载仍在使用 | 关闭文件后再停止一次，期间卷继续提供服务 |

`--remove-hiberfile` 会丢弃 Windows 的休眠会话。这一操作不可逆，并且不会绕过脏卷或日志检查。

### 常用选项

完整列表见 `localnfs --help`：

| 选项 | 作用 |
| --- | --- |
| `--device PATH` / `--image PATH` / `--mem` | 来源：外接分区、分区镜像或内存 |
| `--mount PATH` | 挂载点。设备挂在 `/Volumes` 下 |
| `--read-only` | 在导出层和 NTFS 层都拒绝写入 |
| `--uid UID --gid GID` | 挂载后文件的所有者 |
| `--durability ordered\|full` | 同步强度，见[持久化](#持久化) |
| `--no-appledouble` | 隐藏并拒绝普通 `._*` 文件，保留命名属性，兼容 macOS ditto 的 ZIP 临时元数据 |
| `--nobrowse` | 不在访达侧栏显示 |
| `--json` | 在标准输出逐行输出 JSON 事件（`ready`、`error`、`stopped`） |
| `--rsize` / `--wsize` | NFS 传输块大小，4 KiB 到 1 MiB，默认 512 KiB |

## 持久化

默认的 `--durability ordered`：`fsync`、`COMMIT` 和命名空间修改，都要等之前的写入按顺序交给设备之后才回复。后台在 0.5 秒内清空一次硬盘缓存，卸载时一定清空。这与 macOS 本地卷上 `fsync(2)` 的语义一致：突然断电可能丢失最后半秒内已确认的修改。

多步改名、覆盖和删除的各个步骤，在块设备上用硬盘缓存屏障保证先后顺序。默认模式下有两类操作会跳过意图记录。

- 直接删除未打开、只有一个名称的普通文件，或删除空目录。
- 把只有一个名称的普通文件改到空闲名称时，先建新名，再移除旧名。

单独的直接删除等待一次有序同步。底层可让同目录中已排队的最多十六个合格普通文件共用一次完整刷新，再回复成功。顺序到达的 NFS 请求仍逐项同步。两种同步模式都无法保证正在进行的 NTFS 索引更新具有原子性。部分扇区写入后突然断电，未删除的文件也可能无法按路径读取。引擎拒绝在检测到脏标记或损坏时继续写入。详见 [Build 20 故障测试](docs/PERFORMANCE-DELETE-BUILD20.md)。

Build 23 仍在测试。默认有序模式读写挂载设备时，需要本机私有日志，并在 NTFS 根目录新建 16 MiB 的命名数据流 `LocalNFS.Delete.v23`。遇到同名流会停止，绝不覆盖。直接删除要等两处日志都刷盘并回读成功，随后可合并同一扇区的多次修改。正常退出前核对分配位置，再清理随盘日志。两份日志都可能包含文件名和小文件内容。

遇到 `DELETE_RECOVERY` 请保留日志，用新版引擎只读挂载，将文件复制到另一块盘。没有待处理的本机日志时，引擎可以从脏卷读取并验证随盘日志，即便换了用户也只在内存中恢复。对离线分区镜像，可用 `localnfs --image damaged.img --recover-portable recovered.img` 在私有目录中生成新副本。校验和不能证明数据来源。根目录或日志损坏可能导致无法恢复。普通 NTFS 驱动无法重放这份日志，本轮断电模拟仍有原卷无法直接读取的情况。详见 [Build 23 测试报告](docs/PERFORMANCE-DELETE-BUILD23.md)。

若已持有离线分区镜像和可信、匹配的私有日志，原用户可用 `localnfs --image damaged.img --recover-deletes host.wal recovered.img` 在私有目录中生成新副本。程序不修改原件。副本通过无日志目录遍历后才会以指定名称出现，仍带有脏标记，只用于只读救援。不要直接对物理设备使用此命令。

`--durability full` 在每次确认前都清空硬盘缓存（`F_FULLFSYNC` 或 `DKIOCSYNCHRONIZE`），所有命名空间修改都走完整恢复流程。小文件负载会慢很多。

## 与 FUSE-T 写过的卷互通

FUSE-T 把扩展属性、访达信息和资源叉存在 Darwin AppleDouble 格式的 `._文件名` 里。LocalNFS 把它们作为命名属性读出，改名时保持配对，在第一次修改属性时迁入 NTFS 原生流。主文件仍在时删除它的 `._文件名`，会先把元数据迁到主文件上，迁移失败则拒绝删除。因此 `rm -rf` 可以直接删除 FUSE-T 写过的目录，不会丢失元数据。

在未挂载的镜像上，可以逐个文件显式转换，两个方向都支持：

```sh
localnfs --image volume.raw --import-appledouble "资料/报告.txt"
localnfs --image volume.raw --export-appledouble "资料/报告.txt"
```

这两条命令会修改镜像，请在有备份的副本上操作。转换先核对内容并同步目标，再移除来源；两边值不同时保留双方。详见[兼容规则](crates/localnfs-vfs/README.md)。

## 恢复工具

```sh
# 只读：以 JSON 列出被中断的多步操作，不启动服务
localnfs --image volume-copy.raw --recovery-report

# 把已核实的意图处理到一个新镜像里，输入镜像不会被修改
localnfs --image volume-copy.raw --recover-copy recovered.raw
```

报告为空不能证明卷是健康的。这两条命令都不会重放日志、清除脏标记或修复卷；修复请用 Windows `chkdsk`。报告中的 64 位文件引用用十进制字符串表示。`--recover-copy` 只处理独占、只读打开的普通镜像，输出必须是可信目录中尚不存在的新文件，只按可复核的证据回滚或完成操作，并保留仍可找回的被覆盖或删除对象。副本仍带脏标记，不能直接读写挂载。详见[中断检查](crates/localnfs-ntfs/README.md)。

## 工作原理

```
 访达 / 应用
      │  POSIX 调用
 macOS 内核 NFSv4.0 客户端 ── mount_nfs, proto=ticotsord
      │  私有 Unix 套接字（0700）
 localnfs 管理进程 ── 打开来源，负责挂载与停机
      │  只传递继承的描述符
 NTFS 工作进程（nobody，沙箱内）
      ├─ localnfs-server   ONC RPC、XDR、NFSv4.0 COMPOUND、状态、锁
      ├─ localnfs-vfs      Vfs 接口、导出策略、AppleDouble、缓存
      └─ localnfs-ntfs     每卷一个线程，C 桥接 libntfs-3g
```

| Crate | 职责 | 许可证 |
| --- | --- | --- |
| [localnfs-vfs](crates/localnfs-vfs) | 异步 `Vfs` 接口；`ExportFs`（只读策略、缓存、命名属性目录、AppleDouble）；`MemFs` 参考实现 | MIT OR Apache-2.0 |
| [localnfs-server](crates/localnfs-server) | NFSv4.0 服务端：RPC、XDR、COMPOUND、租约、共享保留、字节范围锁、重放缓存、请求流水线 | MIT OR Apache-2.0 |
| [localnfs-fuse](crates/localnfs-fuse) | FUSE 2.9 和 3.x 高层 C 接口的源码兼容子集，静态库 | MIT OR Apache-2.0 |
| [localnfs-ntfs](crates/localnfs-ntfs) | NTFS 后端：libntfs-3g 桥接、意图记录、恢复、同步分级 | GPL-2.0-or-later |
| [localnfs-cli](crates/localnfs-cli) | `localnfs` 命令：管理进程、沙箱工作进程、挂载生命周期、JSON 事件 | GPL-2.0-or-later |

新后端实现 `Vfs` 即可，只需依赖 `localnfs-vfs` 和 `localnfs-server`。实现时注意：

- 按实际能力返回 `Capabilities`。
- 重命名时保持文件 ID 不变，并用代际信息拒绝已删除后又被复用的 ID。
- 目录 cookie 从 3 开始，必须能精确续读。
- 所有写路径都经过同一个 `ExportFs`，避免别名缓存漏失效。
- 稳定写和同步由后端自己保证，不得在 Tokio 工作线程里直接阻塞。

C 文件系统可以用 `crates/localnfs-fuse/include` 里的头文件重新编译，链接 `liblocalnfs_fuse.a`。运行 `./scripts/verify-fuse.py`，可以用同一份 C 示例验证 29、31、312 三种接口版本，见 [C 接口说明](crates/localnfs-fuse/README.md)。

独占镜像的批量导入可以直接调用 [`NtfsVfs::publish_directory`](crates/localnfs-ntfs/src/lib.rs)：一次创建 1 到 4096 个普通小文件，每个至多 64 KiB，总计至多 16 MiB。失败时请保留并核对 `.localnfs-batch-*`。

## 详细说明

### 隔离和退出

常规 NTFS 挂载和只读报告使用独立的工作进程。管理进程只负责打开来源、绑定端点、管理挂载与关闭回执。工作进程在启动 NTFS 解析前校验描述符、处理权限并启用 Darwin 沙箱。由 root 启动时必须先降为 nobody，任一必要步骤失败都拒绝解析。普通用户的离线操作和手动重启会话在本进程内使用范围受限的沙箱。直接把 Rust 库嵌入到别的程序时，进程隔离由宿主负责。

- 正常退出要依次完成：内核脱离、服务排空、再次核对挂载、同步关卷、带本次随机数的应答、工作进程正常退出。没有确认关闭之前不要拔盘。管理进程异常退出而挂载仍在时，工作进程继续提供服务，等客户端正常卸载后再同步关闭。
- `BUSY` 表示挂载仍在使用。服务继续运行，关闭占用者后再停止一次。不要强杀进程或直接拔盘。
- `DISCONNECTED` 表示介质身份丢失或改变。遇到 `IO` 或进程异常退出时，请保留镜像和日志，重新核实挂载状态。同步失败时不会发送成功关闭事件。

### 会话恢复

给管理挂载的宿主程序使用。恢复目录应是可信本地磁盘上的私有 0700 目录，每个逻辑会话单独使用一个，重启时复用同一路径；不要把它放在被导出的卷内。

```sh
session=$(mktemp -d /private/tmp/localnfs-session-XXXXXXXX)
localnfs --image volume-copy.raw --read-only --no-mount --recovery-dir "$session" --json
```

- 宿主使用 `ready` 事件中的 `source` 和 `options` 自行挂载。正常停止时先卸载，再发 SIGTERM。进程中断且存在已确认的状态时，服务重启后进入 90 秒的 NFSv4.0 恢复期，按原客户端、文件、共享权限和锁范围匹配，期间普通打开、读写和修改会收到 GRACE。
- `--recovery-dir` 只能和私有套接字、`--no-mount` 以及稳定的镜像或带 `--media-id` 的分区一起使用。状态绑定恢复目录、后端身份、导出配置和所有者；不同的镜像、损坏的记录和并发占用都会被拒绝。
- `--device --json` 自动启用父进程监控，镜像可以用 `--supervised` 开启。失去宿主时，遇到忙卷会继续服务并重试正常卸载。

### 挂载选项和边界

- 默认在随机的 0700 私有目录下建立 Unix 套接字，使用 `proto=ticotsord`、`sec=sys`、`nosuid`、`nodev`。每个挂载独立运行。
- 内核客户端的属性缓存为文件 1 到 10 秒、目录 1 到 3 秒。本服务独占卷，客户端会根据每次回复刷新缓存，所以只有服务端自己引起的变化会延迟显示。例如首次修改属性时迁移了 `._*` 文件，目录列表最多滞后约 3 秒。
- 只有手动指定 `--port` 才启用本机 TCP。NTFS 模式要求以特权启动并使用保留源端口。内存卷的 TCP 模式仅供调试，其他本机用户可能访问。不要转发给网络客户端。
- `--rsize`、`--wsize` 默认各 524288 字节，允许 4096 到 1048576 之间的二次幂。元数据缓存 `--cache-ms` 默认 100 毫秒，0 表示关闭，最大 1000。
- 每个连接分三段流水线：接收下一个请求、按到达顺序逐个执行、按同样顺序回复。大块读写的传输可以和相邻请求的执行重叠，执行顺序和重放规则不变。每个 NTFS 卷的原生调用只在一个专用线程上运行。
- 私有 Unix 套接字只供一次挂载使用。同一服务和可确认的同一对端重连后，120 秒内可以重放完全一致的修改请求的回复。服务重启不会恢复这个缓存。
- NTFS 和 MemFs 提供独立的创建时间，NTFS 的时间精度为 100 纳秒。
- `--volname` 用于默认挂载目录和事件，不会改写磁盘卷标。`--mount` 优先，要求是空目录、归当前挂载用户所有、组和其他用户不可写。设备的挂载点限定为 `/Volumes` 的直接子目录。
- 命名属性保存在 `LocalNFS.xattr.*` 数据流中，单项上限 16 MiB。根目录会隐藏 NTFS 保留项、回收站和 System Volume Information。开启 `--no-appledouble` 后，NTFS 挂载允许 macOS 的 ditto 在 `__MACOSX` 及其子目录暂存经过校验的 ZIP 元数据。直接创建 `._*` 的其他工具仍可能失败。
- `--media-id` 绑定本次的 IOMedia 注册表 ID。宿主在打开前后交叉核对设备，Rust 后端接收原始描述符，不再按路径打开。

## 限制

- 要求 Intel 或 Apple Silicon Mac，系统为 macOS 13 或更新版本。
- macOS 把卷识别为 NFS 挂载：Spotlight 不会索引，时间机器不会备份，少数应用会拒绝网络卷。
- 一个进程服务一个卷。只接受外接分区和分区镜像，从不接受内置卷或整块磁盘。
- 不支持：除经过严格校验的 Windows 相对符号链接（只读导出）以外的重解析点、EFS 解密、完整的 Windows ACL 映射、NFS 委托，以及与 libfuse 的二进制兼容。见[原生接口与特殊对象](crates/localnfs-ntfs/NATIVE-BOUNDARY.md)。
- 脏标记不是事务。多步替换如果被断电打断，可能留下恢复链接，恢复工具会报告它。

## 测试

```sh
cargo test --workspace --locked            # 单元和集成测试，不挂载
./scripts/check-engine.sh                  # 格式、Clippy、测试，以及私有镜像的真实挂载
./scripts/check-engine.sh --virtual        # 另外把生成的镜像附加为块设备测试
```

所有测试入口都以普通用户运行，只操作自己创建的镜像。更多测试：`--stress`、`--safety`（Miri、ASan、UBSan，见 [docs/SAFETY-TESTS.md](docs/SAFETY-TESTS.md)）、`--soak`（见 [docs/SOAK.md](docs/SOAK.md)）。[scripts/compare-device.py](scripts/compare-device.py) 可以在空测试分区上重现与 FUSE-T 的机械硬盘对比。其他文档见 [docs/](docs/README.md)。

## 参与贡献

欢迎提交问题报告、在其他 Mac 上的测试结果和 Pull Request。请先阅读 [CONTRIBUTING.md](CONTRIBUTING.md)。安全问题请按 [SECURITY.md](SECURITY.md) 私下报告。本项目遵守[行为准则](CODE_OF_CONDUCT.md)。

## 许可证

LocalNFS 按组件采用不同许可证：

- `localnfs-vfs`、`localnfs-server` 和 `localnfs-fuse` 可任选 [MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE)。
- `localnfs-ntfs`、`localnfs-cli`，以及因此 `localnfs` 可执行文件，链接了 libntfs-3g，采用 [GNU GPL 第 2 版或更新版本](LICENSE-GPL-2.0)。

NTFS-3G 以源码形式随附在 [vendor/ntfs-3g/source](vendor/ntfs-3g/source)，保留原作者声明，并附有一个小补丁。分发二进制时需要附带的内容见 [NOTICE.md](NOTICE.md)。

## 致谢

- [NTFS-3G](https://github.com/tuxera/ntfs-3g)，由 Tuxera 及其贡献者开发，是底层的 NTFS 实现。
- [FUSE-T](https://www.fuse-t.org/)，它证明了 macOS 的 NFS 客户端可以承载用户态文件系统，也是本项目的性能对比基准。

NTFS、Windows 和 BitLocker 是微软的商标。macOS、访达、Spotlight 和时间机器是苹果的商标。LocalNFS 与这两家公司均无关联。
