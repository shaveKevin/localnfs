# localnfs-fuse

为小型 C 回调文件系统提供 FUSE 2.9 和 3.x 高层接口的**源码子集**。使用本目录的头文件重新编译，链接 Rust 静态库。回调经 `FuseVfs` 接入 LocalNFS，macOS 通过系统的 NFSv4.0 客户端挂载。无需系统 libfuse、FUSE-T、NTFS 引擎、内核扩展、签名身份或管理员权限。应用看到的卷类型为 NFS。

本地头文件有专用结构布局，**没有 libfuse 二进制兼容性**。本次新增回调改变了两种 API 的表大小，请用配套头文件重新编译所有 C 对象。请勿混用其他项目的头文件、已编译的插件或对象文件。仅加载可信的 C 代码，回调在服务进程内运行。

## 编译和试用

在仓库根目录用普通用户执行。需要原生 Rust 工具链和 Xcode Command Line Tools。示例在内存中保存最多 128 个目录项，根目录和每个硬链接名字各占一项。指向同一常规文件的名字共享数据和扩展属性，每个文件上限 1 MiB。进程退出后数据全部丢失。

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --locked --release -p localnfs-fuse
work=$(mktemp -d)
mkdir -m 700 "$work/volume"
cc -std=gnu11 -Wall -Wextra -Werror -DFUSE_USE_VERSION=31 \
  -Icrates/localnfs-fuse/include crates/localnfs-fuse/examples/ram.c \
  "${CARGO_TARGET_DIR:-target}/release/liblocalnfs_fuse.a" -o "$work/ram"
printf 'Mountpoint %s\n' "$work/volume"
"$work/ram" -f -s -o nobrowse "$work/volume"
```

另一终端可读取挂载目录中的 `hello.txt`，用 `ln` 增加硬链接，用 `ln -s` 创建符号链接，也可创建文件、改名、修改权限和时间。验证后关闭所有占用者，按 Ctrl+C，或在另一终端用 `/sbin/umount` 正常卸载。进程保留调用者的挂载目录。示例可换成 `-DFUSE_USE_VERSION=29` 或 `312` 再编译。仓库的 `scripts/verify-fuse.py` 验证三种配置的 macOS 私有内存实挂，包括资源叉及目录属性。

| 参数 | 行为 |
| --- | --- |
| `-f`、`-s` | 前台运行，每卷一个回调线程。默认已采用此方式 |
| `-r` 或 `-o ro` | 同时启用内核只读挂载和适配层写保护。没有任何变更回调时自动只读 |
| `-o nobrowse` | 隐藏访达侧栏入口 |
| `-o noappledouble` | 隐藏所有目录内的 `._*` 文件并拒绝创建、删除或改名，保留已有内容。默认允许 AppleDouble，macOS 可能创建这些文件。启用过滤后，依赖资源叉或扩展属性的应用可能保存失败 |
| `-o nobrowse,noappledouble` | 逗号组合选项。未知选项和多个挂载目录都会报错 |

挂载点须为调用者所有、组和其他人不可写的现有空目录。适配层加锁并复查目录身份，在随机 0700 目录创建 Unix 套接字，仅接受挂载用户和 root 的 AUTH_SYS 请求。挂载选项包括 `nosuid,nodev`。信号 SIGINT、SIGTERM、SIGHUP 触发正常卸载。遇到忙卷会继续服务，关闭占用者后再次发送信号。检测到外部卸载后，服务停止接受连接，等待在途请求，再同步、释放和销毁回调状态。同步或关闭失败时进程返回非零。

## 迁移已有 C 代码

- 使用 `#include <fuse.h>` 或 `#include <fuse3/fuse.h>`，以字段名初始化 `struct fuse_operations`，保留 `fuse_main(argc, argv, &ops, data)`。前者默认选择 29，后者默认 31。版本宏支持 29、30 至 39，以及 300 至 399 的 3.x 编号形式。所有 3.x 编号使用同一组有限回调。
- 必须提供 `getattr`，并使 `/` 返回目录。路径为以根开头的 UTF-8 字符串，回调返回负 errno，读写成功时返回实际字节数。单次最大 I/O 为 1 MiB。保留 `st_mode` 的文件类型位，设置正确的 UID、GID、权限和大小。提供 `statfs` 才能报告容量，缺省返回零。
- 目录回调有 `opendir`、`readdir`、`releasedir`。请按稳定顺序枚举到结尾或 filler 返回非零。每页最多返回 4096 项，跳过点目录，预读一个可见名字核对续读位置。每卷最多保留上一页的一个枚举句柄。filler 可提供互异的正偏移，表示下次从该项之后开始，偏移仅用于原句柄。全零、混用零值、重复偏移、拒绝定位、续读名字不符或请求位置超出缓存时从头重扫。VFS cookie 按可见顺序从 3 编号。
- 忽略 filler 的可选属性，以 `getattr` 核对身份。目录属性按批在回调线程读取，按需查询扩展属性。filler 的名称必须是有效的 NUL 结尾字符串，单个名字最多 255 个 UTF-16 码元。filler、上下文、文件信息结构、缓冲区及其他借入指针仅限本次同步调用，禁止跨线程或延后调用。回调必须遵守传入的容量，返回长度检查无法防止 C 代码实际越界写入。
- 常规文件支持 `open`、`create`、`read`、`write`、`flush`、`fsync`、`release`。VFS 按文件 ID 计数，同一文件的并行打开共享一个 `fh`，写升级使用 `O_RDWR`。最后一次关闭释放句柄。`create` 的临时句柄会先释放，后续 NFS OPEN 再调用 `open`。未提供 `create` 时，使用 `mknod(path, S_IFREG | mode, 0)` 创建普通文件，不产生临时句柄。`create` 报错时直接返回该错误。匿名 I/O 可临时打开文件。请勿依赖每个客户端描述符独立的句柄状态。
- 写入和截断要求 `fsync`，缺失时在修改数据前返回不支持。NFS 稳定写和 COMMIT 调用该回调，`flush` 无法代替它。卷同步逐个处理未同步对象。有相应回调时，文件元数据变更使用 `fsync`，目录元数据和增删改名涉及的父目录使用 `fsyncdir`。仅同步数据不会清除待同步的元数据。缺少同步回调时，获准执行的变更须自行保证持久性。RAM 示例仅校验内存句柄。
- 命名和属性回调有 `mkdir`、`unlink`、`rmdir`、`rename`、`chmod`、`truncate`、`utimens`、`symlink`、`readlink`。3.x 的 rename 和 readdir 标志为 0。符号链接目标必须是非空 UTF-8 字符串，最多 1 MiB，`readlink` 要在缓冲区中写入结尾 NUL。
- 打开期间先用路径 `getattr` 核对身份，再通过 2.9 的可选 `fgetattr` 或 3.x 的 `getattr` 取得句柄属性。两次查询必须返回相同的设备号、inode、类型和代际。3.x 的 `chmod`、`truncate` 和 `utimens` 在有合适的打开句柄时传入 `fi`，其他情形传入 NULL。涉及截断时只传可写句柄。2.9 有可写句柄时优先使用 `ftruncate`，只提供 `ftruncate` 时按需临时打开可写句柄。
- 在 macOS 上，直接使用 `FuseVfs::from_raw` 或通过 `fuse_main` 只读挂载时，单项和批量属性都从 `struct stat` 的 `st_birthtimespec` 读取创建时间。全零或纳秒值无效表示未知，其他平台也返回未知。回调不支持设置创建时间。可写挂载会在单项和批量属性中省略创建时间，避免 macOS 因 NFS 声明支持 `time_create` 而在新建目录时要求设置该字段。
- 多项 SETATTR 先检查大小、权限位、时间精度和所需回调，再依次执行截断、修改权限和设置时间。运行时失败不会回滚已成功的修改，这些修改仍纳入同步。独占创建依赖回调精确保留时间戳。
- 同时提供 `listxattr`、`getxattr` 时启用 NFS 命名属性。列表为一组以 NUL 结尾的 UTF-8 名称，最大 1 MiB、8192 项。单值最大 16 MiB。读取先用空指针及大小 0 查询长度，再读取完整值。仅查询大小时直接使用第一次返回的长度。缺失的属性返回 `-ENOATTR`。写入需要 `setxattr`，删除需要 `removexattr`。macOS 头文件在读写回调末尾增加 `uint32_t position`，此处固定传 0。按偏移修改由导出层组装，写入整值时 flags 为 0。文件属性修改要求 `fsync`，目录属性修改要求 `fsyncdir`，符号链接不提供属性写入。RAM 示例每个节点最多 16 项，每项最多 64 KiB。
- `init` 可以从 `fuse_get_context()->private_data` 读取初始数据，返回值随后交给各回调和 `destroy`。上下文 UID、GID 和 PID 表示服务进程，umask 为 0。连接能力和缓存配置仅提供有限字段供编译，内核 FUSE 协商、缓存提示和 direct_io 等选项无效。回调不得抛出跨 C 边界的异常，也不得递归访问本挂载卷。

## 硬链接与文件身份

提供 `link(existing, new_path)` 时启用硬链接创建。可链接普通文件和符号链接，目录禁止硬链接。回调需要更新所有名字的 `st_nlink`，同一文件的所有路径应返回一致的身份和属性。适配器按文件 ID 共享打开计数、句柄、变更记录及待同步状态。删除和改名操作使用请求中指定的名字。两个名字已指向同一对象时，改名成功且保留两个名字。按 ID 的回调和 `parent_of` 使用已发现的存活路径中字典序最前的一个，因此回调路径可能随链接和改名操作变化。

适配器对卷内、通过同一实例操作的大小写敏感路径维护身份。改名保留 ID 并更新已知子树路径。删除或覆盖名字时，仍有已知名字的对象保留 ID。删除或覆盖已打开对象的最后一个已知有效名字会返回 Busy。最后一个已知名字消失后，旧 ID 返回 Stale，后续发现其他名字可能分配新 ID。ID 表保留已发现的存活路径，适用于小型文件系统。

已有硬链接的自动识别要求非零且稳定的 inode、相同的设备号、类型、macOS 代际和一致的大于 1 的链接数。适配器会再次核对已知路径。零 inode 后端只能跟踪本次运行中经 `link` 创建的别名。检测到外部替换时会移除受影响的名字，无法可靠识别相同 inode 被即时复用、零 inode 后端的外部替换或其他名称别名。请让本适配器独占名称变更。创建链接后若属性校验失败，操作可能已生效，适配器不会自动删除目标。

未提供低层 FUSE 请求协议、`fuse_opt` 参数解析、后台守护进程、`allow_other`、设备节点、按进程鉴权或变更属主。缺少对应操作时返回不支持或只读。NFS 共享拒绝和建议锁由服务器按文件 ID 处理。当前 VFS 接口不向后端传递锁持有者、范围和命令，因此没有接入 C 的 `lock`、`flock` 回调，也无法协调在导出之外直接访问后端的进程锁。

## 不挂载的验证

```sh
cargo test --locked -p localnfs-fuse
cargo test --locked -p localnfs-fuse --no-default-features
cargo clippy --locked -p localnfs-fuse --all-targets --no-deps -- -D warnings
```

测试在 Cargo 构建目录用本机 cc 编译并加载 C 示例，直接通过 `Vfs` 调用，覆盖硬链接、句柄属性、读写边界、打开请求取消、回调错误和资源释放次数。默认特性还验证 macOS 的选项和挂载点检查。禁用默认特性会去掉 NFS 服务依赖和挂载实现，保留 `FuseVfs::from_raw` 供 Rust 宿主使用。该构造函数同步初始化专用线程。回调代码及私有数据须保持有效，直至工作线程退出。放弃等待已提交的打开请求时，适配器会排队释放未被调用方接收的打开引用。清理失败时仍会尝试释放句柄，并在卸载时报告错误。其他已提交的变更仍可能执行。调用者须遵守构造函数的安全约定，结束时调用 `Vfs::unmount` 以获取同步错误。
