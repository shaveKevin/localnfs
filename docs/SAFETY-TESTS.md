# 离线安全回归

在仓库根目录以普通用户运行。默认执行纯 Rust 属性测试和 C 桥的 ASan、UBSan 检查。任何编译、插桩检查、断言或运行时诊断失败都会让脚本以非零状态退出。

```sh
./scripts/safety/run.sh
```

| 入口参数 | 检查范围 |
| --- | --- |
| `pure` | 内存中的 XDR 编解码、RPC 请求头和 VFS 文件名校验 |
| `sanitizers` | Apple Clang 为 `bridge.c` 启用 ASan 和 UBSan。通过实际的 Rust 工作线程、FFI 和回调运行镜像测试 |
| `miri` | 用固定版本的 Miri 解释执行 `pure` 的测试，缩小随机样本数，保留所有固定边界用例 |
| `rust-asan` | 用固定版本的 nightly 为 Rust 目标代码启用 ASan，C 桥启用 UBSan，运行同一组镜像测试 |

## 准备

常规测试沿用项目的 Rust 工具链和 Cargo.lock。提前在有网络的环境用 `cargo fetch --locked --target aarch64-apple-darwin --target x86_64-apple-darwin` 准备依赖缓存。镜像测试需要 Intel 或 Apple Silicon Mac、Xcode 命令行工具和仓库自带的 libntfs-3g、mkntfs、ntfscp、ntfscat、ntfsfix。缺少原生工具时运行项目的 [离线构建脚本](../scripts/build-ntfs.sh)。

两个可选模式需要单独的 nightly。首次安装及准备 Miri 标准库可能需要联网，不改变默认工具链。

```sh
export PATH="$HOME/.cargo/bin:$PATH"
rustup toolchain install nightly-2026-11-10 --profile minimal --component rust-src,miri --no-self-update
cargo +nightly-2026-11-10 miri setup
```

准备完成后可离线运行。

```sh
./scripts/safety/run.sh miri
./scripts/safety/run.sh rust-asan
```

## 覆盖范围与复现

- [脚本](../scripts/safety/run.sh) 在私有临时目录里复制工作区源码、清单、锁文件和 Cargo 配置，引用原有 vendor 目录，把测试放进临时副本。Cargo 使用 `--locked --offline`，构建产物与镜像随临时目录一起清理。脚本只接受上表中的模式，无需提供路径。测试不启动 NFS 服务，不连接客户端，不附加磁盘或执行系统挂载。
- [纯 Rust 用例](../scripts/safety/input.rs) 以 `0x4e46533458445201` 为基础种子，三组生成测试各执行 4096 次，Miri 下各执行 16 次。检查 XDR 大端编码、四字节填充、位图裁剪、截断、长度溢出、非法 UTF-8、RPC 字段和组数边界，以及含补充平面字符的 255 单元 UTF-16 限制。随机字节串最长 256 字节。重新运行相同模式即可重放输入序列。
- [镜像用例](../scripts/safety/bridge.rs) 复用项目的 [私有普通文件夹具](../crates/localnfs-ntfs/tests/common/mod.rs)。每个镜像为 64 MiB。对 512 和 4096 字节两种扇区分别从种子 `0x4e544653494f0001` 开始执行 128 步写入、截断和读回，用内存字节数组校验文件与命名流的内容、长度、EOF 和只读重开结果。另用 128 位运算检查 NTFS 时间边界，验证无效参数无法破坏原有数据。还运行已有的 `images`、`streams`、`stream_io`、`batch`、`native_boundary` 集成测试，串行使用镜像。
- C 桥通过临时的 `xcrun` 包装脚本向现有编译命令追加插桩参数。运行前用 `nm` 检查 C 对象中的 UBSan 符号，以及对应模式下 C 对象或 Rust 测试程序中的 ASan 符号。Apple Clang 与 rustc 使用不同的 ASan 运行库，两个模式分开运行，避免在一个进程中同时加载。预编译的 libntfs-3g、系统库和 Rust 标准库未重新插桩。Miri 只执行纯 Rust 用例。

要把动态库本身纳入 ASan 与 UBSan，运行 `./scripts/safety/vendor-sanitizers.py`。它从原始归档和本地补丁离线重建独立的插桩版本，见[发现与修复记录](VENDOR-SAFETY.md)。运行 `./scripts/check-engine.sh --safety` 会在常规工作区测试和内核挂载后依次执行上述全部检查。

这些检查覆盖有限输入和临时文件镜像。它们无法证明所有输入均安全，也无法代替设备、断电恢复或系统挂载验证。
