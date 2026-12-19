# LocalNFS 验证记录

[Build 24 分阶段断电验证](PERFORMANCE-DELETE-BUILD24.md)记录了回收前后的差异。常规回归复跑通过，目录记录撕裂时的原卷直读仍失败。

[Build 23 随盘恢复和并发扫描](PERFORMANCE-DELETE-BUILD23.md)记录了 64 项受保护读取、原卷直读失败和 1,210 次并发扫描。可运行 `python3 scripts/verify-copy-scan.py` 在新建的本地镜像上复测。严格断电检查仍未通过。

[Build 22 的断电模拟与验收](PERFORMANCE-DELETE-BUILD22.md)覆盖 48 项路径检查。保留匹配日志时全部恢复，无辅助读取失败 15 项。常规回归通过，严格断电检查未通过。

[Build 20 实盘对比与断电检查](PERFORMANCE-DELETE-BUILD20.md)记录了部分扇区落盘导致保留文件无法按路径读取的情况。常规检查通过后仍需单独评估故障恢复结果。

[Build 17 复制后立即删除的回归与性能对比](PERFORMANCE-COPY-DELETE.md)覆盖同一次挂载中的扩展属性、跨目录符号链接和目录删除。

2026-12-18 的 [macOS 批量删除回归](RECURSIVE-DELETE.md) 覆盖边枚举边删除、隐藏伴随文件保护和 PureNTFS 个人版 Build 13 的验证范围。

## 1.0.0 Universal 2

2026-12-17，在 Apple Silicon、macOS 27.2.1、SDK 27.2 和 Rust 1.100.0 上测试。两个架构各自编译 C 桥及 CLI，合并后逐一核对 CLI 和动态库的架构、签名、依赖、加载路径和最低部署版本 13.0。五个 NTFS 镜像工具也包含两种架构。

| 本机验证 | arm64 原生 | x86_64 经 Rosetta |
| --- | ---: | ---: |
| 工作区 Debug 测试 | 274 通过 | 274 通过 |
| 工作区 Release 测试 | 274 通过 | 274 通过 |
| 默认跳过的 3 项大目录测试，另以 Release 运行 | 3 通过 | 3 通过 |
| 私有镜像经 macOS NFS 客户端实际挂载 | 17 组通过 | 17 组通过 |
| AppleDouble 模拟数据迁移、工作进程隔离与退出 | 通过 | 通过 |

大目录测试覆盖 400 万个合成键、20 万个目录项及真实挂载下的 10 万文件。两种架构还交替挂载同一镜像，arm64 写入中文文件名、二进制扩展属性和资源叉，x86_64 核对后改名、追加内容并同步，最后 arm64 只读重挂，核对内容、元数据和镜像散列。原生 arm64 另通过虚拟分区、三版 FUSE 接口、Miri、ASan 与 UBSan 验证。

```sh
rustup target add aarch64-apple-darwin x86_64-apple-darwin
./scripts/build-universal.sh
./scripts/check-engine.sh --virtual --safety
# 以下跨架构测试要求 Apple Silicon 和 Rosetta
cargo test --workspace --locked --target x86_64-apple-darwin
cargo test --workspace --locked --target x86_64-apple-darwin --release
./scripts/verify-macos.py --engine target/x86_64-apple-darwin/release/localnfs
./scripts/verify-cross-arch.py
```

[CI](../.github/workflows/ci.yml) 分别使用 Intel 和 Apple Silicon macOS 运行器验证通用构建及本机测试。上述本机测试未覆盖 Intel 实机外接盘、macOS 13 真机、真实断电或 Windows 磁盘检查。系统版本下限由构建目标指定。

## 历史验证

> 进程隔离、恢复副本、旧版互通、压力测试及限制见[引擎加固与验证](ENGINE-HARDENING.md)。

本页保留较早一轮构建时的结果和限制。打包后的引擎更改、当前并发策略、百万文件测试和复测命令见 [LocalNFS 引擎优化验证](ENGINE-OPTIMIZATION.md)。

2026-12-17，本机为 Apple Silicon，macOS 27.2.1 (26B131)，SDK 27.2，Rust 1.100.0。部署目标为 macOS 13.0。本次只对新建的测试文件和它们附加出的虚拟分区写入，未接触用户实体盘或安装系统服务。

## 功能验收

| 测试入口 | 本次结果 | 覆盖范围 |
| --- | --- | --- |
| cargo test --workspace --locked | Debug 和 Release 各 117 项通过 | VFS 41 项、服务与传输 37 项、CLI 7 项、NTFS 20 项、C 适配 12 项。十万文件测试单独运行 |
| cargo fmt / clippy | 通过 | 工作区全部目标，Clippy 将警告视为错误 |
| verify-macos.py | 16 组检查通过 | 实际 mount_nfs、容量、双卷隔离、独占、大小写和 NFC/NFD、替换、时间、扩展属性、AppleDouble 保护、锁、忙碌重试、外部卸载、只读、满盘、错误卷、目录、系统复制与解压、父进程消失、恢复目录和只读报告 |
| verify-fuse.py | 三种配置通过 | FUSE_USE_VERSION 29、31、312，读写、容量、同步、权限、时间、目录移动、资源叉、目录扩展属性及两种退出方式。另有 10 项关闭挂载特性的测试 |
| verify-device.py | 通过 | 仅对私有镜像创建 MBR 后附加虚拟分区。错误 IOMedia ID 被拒，正确 ID 经 --device 访问。非对齐尾写、fsync、正常卸载、分离、ntfscat 比对和 ntfsfix --no-action |
| verify-large-directory.sh | 单项通过 | 单目录 100,000 个小文件由真实 NTFS 后端生成，关闭后从内核 NFS 挂载枚举，逐项去重、全量核对文件名、抽样读内容 |

磁盘满时收到 ENOSPC，其他文件内容保持不变。只读挂载前后镜像 SHA-256 相同。模拟进程意外退出后，下一次读写打开返回 DIRTY，仍可只读取回已提交内容。替换时注入目标已移除、源链接创建失败，回滚保留两个原文件。镜像测试还覆盖休眠、BitLocker 签名、损坏记录与挂载期间重用原文件名。

NTFS 进程中断测试覆盖 18 个步骤，另有 7 个同步失败点、空间不足回滚、备份链接被替换、CRC 损坏、启动扇区身份改变与 4096 字节逻辑扇区。子进程在删除已打开的文件后退出，CLI 拒绝写挂载并能只读报告保留链接和原文件引用，独立确认内容仍可读。16 项镜像集成测试另以 16 线程并行重复 3 轮。关卷显式解锁的回归用例模拟并发派生进程尚未释放的描述符。

NFS 协议测试覆盖 OPEN 和 LOCK 崩溃恢复、宽限期、重复请求、句柄、写入校验值和存储失败。真实内核测试只在尚未挂载的只读服务上模拟进程中断，随后复用同一私有套接字并正常挂载，拒绝不匹配的克隆镜像和损坏快照。未强杀带活跃内核挂载的引擎。另一项测试终止测试父进程，确认文件仍打开时服务继续写入，关闭文件后重试卸载，独立读回且能再次写挂载。

macOS 的 `ditto` 有时会把文件类型位随权限一并传入 SETATTR。已实际验证匹配的类型，错误类型由协议测试验证拒绝。使用 `cp -pR`、`ditto`、含 Mac 元数据的 ZIP 解压和只读重挂回拷比对文件内容、权限、FinderInfo、资源叉和二进制属性。使用 `scripts/verify-macos.py --case metadata` 同时验证启用和关闭过滤时的嵌套 ZIP 解压。关闭过滤重新挂载后检查临时目录已清理，再以只读方式重挂并核对内容。

实际 macOS 内核测试还覆盖跨目录替换、硬链接、符号链接、打开后删除、跨进程 fcntl 锁冲突。SQLite 使用 DELETE 日志和 FULL 同步，插入 500 行后提交，删除再回滚，关闭并以只读方式重挂，行数、抽查值和 integrity_check 均正确。未测试 WAL、多主机并发或长期数据库负载。

## 性能样本

下列结果只描述本机私有镜像。系统缓存、摘要计算、SSD 和后台负载都会影响结果。未与 FUSE-T 使用相同设备做对照，无法据此断言优于其他驱动。

- 通过内核逐个创建并写入 2,000 个小文件耗时 44.979 秒。卸载、重挂后，枚举和抽样耗时 0.048 秒。0.3.0 的同类创建样本为 25.092 秒。加入命名空间和元数据同步后，小文件批量创建开销显著，尚未按相同后台负载重复基准测试。
- 100,000 个 8 字节文件在专用 NTFS 工作线程直接创建、写入、同步、关卷共 4.970 秒。重挂后通过 macOS 内核枚举及抽样 2.041 秒。两项的文件创建路径不同。
- 默认 512 KiB 请求大小下，单个 4,097 MiB 文件完成写入、fsync、SHA-256 读回和卸载后独立比对，写入含摘要 982.12 MiB/s，读回含缓存和摘要 1583.53 MiB/s。单次数据仅用于跨 4 GiB 边界检查。
- 开发过程中还对同一 1 GiB 文件覆盖 100 轮，每轮校验 SHA-256 与 fsync。累计写入 100 GiB，含摘要和同步平均 500.93 MiB/s，含缓存和摘要读回 945.92 MiB/s。最后用 ntfscat 独立校验。该轮在最终收紧同步错误处理前执行，未创建单个 100 GiB 文件。

## 复现

在 LocalNFS 根目录执行。预先按 README 准备工具链和原生库。镜像脚本应以普通用户运行。大文件测试会写入相应量的数据，按需执行。

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo test --workspace --release --locked
cargo build --locked --release -p localnfs-cli
./scripts/verify-macos.py
./scripts/verify-fuse.py
cargo test --locked -p localnfs-fuse --no-default-features
./scripts/verify-large-directory.sh
./scripts/verify-device.py
./scripts/benchmark-macos.py --mib 4097 --passes 1 --block 524288
./scripts/benchmark-macos.py --mib 1024 --passes 100 --block 524288
```

## 尚待完成的实机验收

1. 在 macOS 13 和当前系统的独立测试机上验证签名、公证和 Gatekeeper，以及以 root 启动时的完整降权和关闭流程。
2. 使用有备份的独立 USB 测试盘，覆盖机械盘、SSD、4Kn、USB 集线器、同名多分区和多盘并发。验证系统只读卷切换、访达复制/解压、资源分支、Office 保存、目录重命名、休眠唤醒和安全推出。
3. 在可丢弃测试介质上做故障注入，包括掉线、介质故障、重命名中断、磁盘写缓存和断电。回到 Windows 核对摘要、chkdsk、快速启动、只读属性和跨系统往返。ntfsfix --no-action 不能代替这些检查。
4. 确认 GPL 对应源码随每个二进制发布交付，并按实际版本保存源码摘要和验证记录。

## 已知边界

NFSv4.0 单卷串行处理 COMPOUND，使用建议锁，无委托。默认句柄限当前实例。可选恢复目录只为同一可信导出保留已确认的普通文件和锁，参见 [恢复配置](../README.md)。NTFS 同步优先使用 F_FULLFSYNC，仅在不支持时回退到 fsync，块设备还需要介质缓存同步成功。实际持久性取决于控制器、驱动和供电。多步替换和删除遇断电可能保留链接或不完整记录，详见 [只读诊断](../crates/localnfs-ntfs/README.md)。

命名属性最大 16 MiB，1.0.0 初版最多 8,192 个合成句柄。个人版 Build 17 改为按对象生命周期保留，每次挂载最多 524,288 个身份。达到上限时仅拒绝新增身份，现有身份可继续使用。支持同一文件内属性改名与替换，通过同一 ExportFs 访问时序列化可见，不能保证断电原子性。属性不提供独立权限、独立时间戳或跨文件改名。Windows 重解析点和 EFS 操作返回不支持。通用 C 接口需要重新编译，范围见 [适配说明](../crates/localnfs-fuse/README.md)。使用前请保留备份。
