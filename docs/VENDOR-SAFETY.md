# NTFS-3G 离线诊断构建

[诊断脚本](../scripts/safety/vendor-sanitizers.py) 同时检查上游动态库和项目的 C 桥。请以普通用户在 Intel 或 Apple Silicon Mac 上运行。需要 Xcode 或 Command Line Tools、Python 3.9 或更新版本、本机 Rust 工具链、Cargo.lock 对应的离线依赖缓存，以及仓库现有的 NTFS 镜像工具和版本化动态库。依赖准备见[安全回归说明](SAFETY-TESTS.md)。

```sh
./scripts/safety/vendor-sanitizers.py
```

默认对两处 C 代码都启用 ASan 和 UBSan。每个用例单独运行，检测到错误时立即停止该用例，继续其余用例。任一用例失败、超时、构建或插桩检查失败，脚本均以非零状态退出。

## 实测结果

2026-12-17，在 Apple Silicon、macOS 27.2.1、Apple Clang 21.0.0、Rust 1.100.0 上同时检查动态库和桥接层。初次检查在空间耗尽后恢复原数据的测试中发现上游错误。

```text
libntfs-3g/runlist.c:897:26: runtime error: left shift of negative value -1
```

NTFS 的簇号差值可以为负。GNU C11 下对有符号负数左移属于未定义行为。[本地补丁](../vendor/ntfs-3g/source/darwin-runlist.patch) 先检查两段字段各至多 8 字节且都在记录内，再用乘 256 和加字节进行符号扩展。累加虚拟和物理簇号时也检查溢出。保留原始上游压缩包，发行构建和诊断构建在解压后应用同一补丁。没有关闭该项诊断。修正后 39 项通过，含首次报告问题的满盘回滚路径、Windows 特殊对象和中途满盘的批量发布。

可用 `--vendor-asan-only` 单独定位地址问题。该选项仅关闭上游库的 UBSan，不能替代默认的两项检查。

## 构建与测试边界

- 脚本校验[原始离线归档](../vendor/ntfs-3g/source/README.md)的固定 SHA-256，从已校验的字节解压，使用仓库的 Darwin 配置和归档内的头文件。C 源文件选择与[生产构建](../vendor/ntfs-3g/source/build.sh)一致，使用 `-O1 -g -fno-omit-frame-pointer` 和 Apple Clang 的动态检测运行库。诊断库的安装名是本次临时目录内的绝对路径，不会安装到项目或系统中。
- 在私有工作区副本内用临时 `xcrun` 包装脚本给 `bridge.c` 追加参数，Cargo 使用 `--locked --offline -j2`。运行前用 `nm` 检查动态库和桥接对象的检测符号，用 `otool -L` 检查每个测试程序链接的诊断库路径及 ASan 运行库。创建、填充和交叉读回镜像的四个工具使用生产库的独立副本。工具、生产库、Rust 代码和系统库未插桩。
- 仅执行 `localnfs-ntfs` 的 `images`、`streams`、`stream_io`、`native_boundary`、`batch` 和[补充镜像测试](../scripts/safety/bridge.rs)。不接受镜像路径，不附加设备，不进行系统挂载，不启动 NFS 服务。[夹具](../crates/localnfs-ntfs/tests/common/mod.rs)使用新建的 64 MiB 稀疏普通文件。
- C 库编译限时 180 秒，Cargo 构建限时 300 秒。构建完成后检查临时目录占用，达到 1.5 GiB 即停止。各用例串行运行，每项限时 30 秒，单文件上限 128 MiB，关闭核心转储。每项结束后删除对应的临时镜像，脚本退出时删除工作区。ASan 隔离队列设为 64 MiB，这个值不限制整个进程的内存。目录占用只在测试前检查一次。

这些结果只覆盖所列工作负载和本次工具链。未启用单独的泄漏检测，未验证设备、挂载或断电恢复。
