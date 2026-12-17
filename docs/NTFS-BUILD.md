# 在 Intel 和 Apple Silicon Mac 上重建 NTFS-3G 2026.9.28

在本机终端中，从仓库根目录运行下列命令。需要 Xcode 或 Command Line Tools，以及 macOS 13 或更新的 SDK。构建全程离线，无需 Homebrew、FUSE、管理员权限或系统安装。

```sh
./scripts/build-ntfs.sh
```

入口脚本调用 [完整构建脚本](../vendor/ntfs-3g/source/build.sh)。脚本先校验源码，再在私有临时目录中编译、检查和测试。全部通过后才将文件安装到 `vendor/ntfs-3g/`。

| 相对路径 | 内容 |
| --- | --- |
| `lib/libntfs-3g.91.dylib` | Universal 2 动态库，安装名为 `@rpath/libntfs-3g.91.dylib` |
| `lib/libntfs-3g.dylib` | 指向版本化动态库的相对符号链接，供 `-lntfs-3g` 使用 |
| `include/ntfs-3g/*.h` | 与源码一致的 39 个公共头文件 |
| `bin/` | `mkntfs`、`ntfscp`、`ntfsls`、`ntfscat`、`ntfsfix` |
| `source/` | 原始源码包、授权文本、作者信息、Darwin 配置、runlist 补丁和独立构建脚本 |

## 运行与验证

动态库和五个工具都包含 arm64 与 x86_64。五个工具均通过 `@loader_path/../lib` 查找库。移动时保留 `bin/` 和 `lib/` 的相对位置即可。库仅依赖系统的 CoreFoundation 和 libSystem，工具直接依赖随包的库和 libSystem。其他调用方需要自行配置指向库目录的 rpath。把调用方放在同一 `bin/` 下时，可使用 `-Wl,-rpath,@loader_path/../lib`。

构建脚本用 `lipo`、`otool` 和 `codesign` 检查架构、最低系统版本、安装名、加载路径、依赖和签名。每个能运行的架构都会单独在新建的 64 MiB 稀疏普通文件中快速创建 NTFS 卷，把源码压缩包写为 `测试.bin`，检查目录、逐字节比对读回内容，最后运行 `ntfsfix --no-action`。测试只处理脚本创建的临时文件，退出时清理。工具输出的 `Mounting volume` 指库在进程内打开卷，测试不会执行系统挂载。请勿把这些上游格式化或写入工具用于真实设备。

可用以下命令将源码单独重建到临时目录，比较本机产物。

```sh
(
    set -eu
    cd vendor/ntfs-3g
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    cp -R source "$work/source"
    /bin/bash "$work/source/build.sh" "$work/rebuilt"
    for dir in bin lib include; do
        diff -rq "$dir" "$work/rebuilt/$dir"
    done
)
```

本次在 macOS 27.2.1、Apple Clang 21.0.0、SDK 27.2 下完成独立重建，两次结果逐字节一致。不同 SDK 或链接器版本可能产生不同的二进制。六个 Mach-O 文件在两种架构下均标明 `minos 13.0`，尚未在 macOS 13 真机运行。签名为 Apple 链接器生成的临时签名，发行签名和公证需由下游处理。

## 源码与构建选择

[上游标签 2026.9.28](https://github.com/tuxera/ntfs-3g/archive/refs/tags/2026.9.28.tar.gz) 的 SHA-256 为 `8a75293f07bf40df5701d296de32a4cb0e46d6ae135abb4f41b438df9868a390`。归档保持原样。校验和解压后使用 `/usr/bin/patch -F 0 -p1` 应用 [runlist 补丁](../vendor/ntfs-3g/source/darwin-runlist.patch)，修正有符号负数左移，检查编码宽度、记录边界和簇号累加溢出。生产库与[原生诊断构建](VENDOR-SAFETY.md) 共用该补丁。独立复建比较覆盖修改后的动态库、工具和头文件。

构建按上游 `libntfs-3g/Makefile.am` 和 `ntfsprogs/Makefile.am` 选择 C 文件，使用 [固定的 Darwin 特性配置](../vendor/ntfs-3g/source/config.h) 和 Apple Clang，省去 Autotools 探测和系统路径依赖。

保留 Unix 文件 I/O、系统 UUID 和 CoreFoundation 文件名规范化。未编译 FUSE 驱动、fuse-lite、gettext 或可选加密工具。上游会发出关于紧凑结构字段地址及缺少 Linux TRIM 接口的编译警告，普通文件镜像也会触发几何参数提示。镜像测试只覆盖基本文件读写和卷检查，未验证真实设备、启动卷或故障恢复。

## 分发

按上游 README 的授权说明，动态库和这五个工具均为 **GPL-2.0-or-later**。`COPYING.LIB` 适用于源码包内未参与构建的 fuse-lite。分发这些二进制时请保留完整的 [source 目录](../vendor/ntfs-3g/source/README.md)。下游对源码的修改、链接的程序及其构建脚本需另行核查对应源码与许可义务。
