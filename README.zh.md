# fl-bash（`flash-sh`）

[![CI](https://github.com/LarryE135/fl-bash/actions/workflows/ci.yml/badge.svg)](https://github.com/LarryE135/fl-bash/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/LarryE135/fl-bash)](https://github.com/LarryE135/fl-bash/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](./LICENSE)

[English](./README.md) | **简体中文**

一个轻量、单文件、**Windows 优先的 Rust Bash 兼容 Shell 解释器**（`flash-sh`），专为非交互式 CLI 与 AI Agent 工具调用打造——**无需安装 Git Bash、WSL 或 MSYS2**。

本项目是 [LarryE135/dsh-flash-presets](https://github.com/LarryE135/dsh-flash-presets)（DeepSeek Harness）中 `fl-bash` 插件底层解释器 `flash-sh.exe` 的开源仓库。

---

## 核心特性

- **单文件静态产物（约 1.89 MiB）**：`x86_64-pc-windows-gnu` 目标仅静态链接 **17 个**宽松许可（MIT / Apache-2.0 / Unlicense）Rust crate，零 uutils / ICU4X / MinGW 运行时 DLL，也不链接任何网络 DLL。
  - 标准 stable 构建（`cargo build --release`）：约 2.3 MB
  - Nightly `build-std` 体积优化构建（`BUILD_STD=1 ./build-dist.sh`）：**1.89 MiB**（`v1.0.9` 实测 `1,986,560 B`）
- **高兼容 Bash 语法子集**：管道、重定向、Heredoc 与 Here-string、进程替换 `<(cmd)`、命令替换 `$(...)`、参数展开（`${var:-x}` / `${#v}` / `${v%x}` / `${v//a/b}` / `${v:1:2}`）、算术展开 `$((...))`、索引与关联数组、函数与 `local`、`[[ ]]` 与 `=~` 正则、`trap`、`set -euo pipefail`、`shopt`、`read`（无过读管道/文件）、`mapfile` / `readarray`、`eval`、`source`、`getopts`、`time`。
- **全内置就地执行 Applet**（常用文本/文件管道不再反复创建子进程）：
  - 文本与流处理：`sed`（`regex::bytes` + 迭代堆栈回溯 VM，原生 GBK/原始字节安全）、`awk` / `gawk`（POSIX + 常用 gawk 扩展，原始字节/GBK 安全）、`grep` / `egrep` / `fgrep`、`jq`（1.7 子集，181/181 用例通过）、`diff`（Myers）、`sort`（Schwartzian 键排序）、`uniq`、`cut`、`tr`、`wc`、`head`、`tail`、`tac`、`paste`、`comm`、`nl`、`fold`、`join`、`split`、`od`、`shuf`、`cat`、`tee`、`seq`、`expr`、`yes`、`rev`、`column`、`strings`、`hexdump`、`xxd`、`dos2unix` / `unix2dos`、`patch`（unified / context / normal 三种 diff 格式）。
  - 文件系统与系统工具：`ls`、`find`、`xargs`、`cp`、`mv`、`rm`、`mkdir`、`rmdir`、`touch`、`ln`、`realpath`、`basename`、`dirname`、`cygpath`、`mktemp`、`du`、`cmp`、`base64`、`md5sum`、`sha256sum`、`date`（支持 GNU `-d` 与 IANA `TZ`）、`sleep`、`env`、`printenv`、`uname`、`whoami`、`nproc`、`timeout`，以及 `stat`、`readlink`、`chmod`、`chown`、`chgrp`、`install`、`tree`、`file`、`hostname`、`uptime`、`free`、`df` 和进程网络报告工具 `ps`、`pgrep`、`pkill`、`lsof`、`netstat`、`nc`（内建 applet 共 90 个）。
  - 解释器、编码与压缩：`bc`（任意精度计算器，带 `-l` 数学库）、`iconv`（UTF-8/16/32、UCS-2、Latin-1、CP1252/CP437/CP850、ASCII）、`gzip` / `gunzip` / `zcat` 与 `zip` / `unzip`，全部基于自写 CRC32 + DEFLATE/inflate（不引入压缩 crate）。
- **Windows 优先体验与进程隔离**：
  - 自动双向路径转换（`/c/x` ↔ `C:\x`、`~`、`/tmp`、`/dev/null`、`/dev/zero`、`/dev/urandom`）。
  - Windows Job Object 整树回收：`--timeout` 超时、Ctrl+C 或父进程退出时自动清理全部子孙进程，零孤儿残留。
  - 预热待命单次执行模式（`--standby`：`FSHR` 就绪握手 + `FSH1` 帧协议，并将命令 stdin 重定向到 `NUL` / `/dev/null`），在保持每条命令独立 OS 进程隔离的前提下显著压低 Windows 冷启动开销。
- **行为在真实机器上对照 GNU 校验**：新增 applet 与 WSL Debian 的 coreutils、util-linux、procps、gzip、zip/unzip、GNU diffutils 以及 glibc `iconv` 做过逐字节比对，测到的每条错误路径连退出码一起对齐。剩下的差异写进 README 与变更日志，不做掩饰：`chmod`/`chown`/`chgrp` 落到 Windows ACL；`df` 用盘符命名设备且没有 POSIX inode；`free`/`uptime` 在 Windows 上没有 page cache 与 load average；`ps`/`lsof` 只能读到 API 暴露的内容；`iconv` 对未内置的代码页（GBK、GB18030、Shift_JIS、Big5、KOI8-R）直接报不支持；`bc` 的运行期错误里 `adr=` 固定为 0，不模拟字节码地址；`gzip` 输出 fixed-Huffman DEFLATE，与 GNU gzip 可互解但不逐字节相同。

---

## Windows x64 实测性能

在 Windows x64 上与 `cmd.exe`、`gitbash -c`、`gitbash -lc`、`pwsh -NoProfile` 实测对比：

### 一、启动与内存

| Shell | 冷启动 | 最小 | 启动内存 | `grep 23MB` 峰值内存 |
|---|---:|---:|---:|---:|
| **`flash-sh`** | **14.4 ms** | **12.5 ms** | **5.3 MB** | **5.6 MB** |
| `cmd.exe` | 14.3 ms | 13.0 ms | — | — |
| `gitbash -c` | 49.5 ms | 44.6 ms | 11.1 MB | — |
| `pwsh -NoProfile` | 350.6 ms | 335.3 ms | 80.7 MB | 265.2 MB |
| `gitbash -lc` | 385.4 ms | 354.5 ms | 13.2 MB | 13.3 MB |

### 二、12 项负载（单次调用，中位 ms）

| 负载 | `flash-sh` | `gitbash -c` | `gitbash -lc` | `pwsh` | 相对 `gitbash -lc` | 相对 `pwsh` |
|---|---:|---:|---:|---:|---:|---:|
| 空命令 | **14.4** | 49.5 | 385.4 | 350.6 | 26.8× | 24.3× |
| `grep -c` 23 MB | **33.8** | 84.0 | 410.3 | 1499.6 | 12.1× | 44.4× |
| `wc -l` 23 MB | **33.2** | 99.2 | 424.8 | 2543.4 | 12.8× | 76.6× |
| CSV 求和 30 万行 | **102.1** | 110.7 | 476.8 | 1631.1 | 4.7× | 16.0× |
| 排序 10 万整数 | **30.4** | 138.6 | 469.6 | 844.4 | 15.4× | 27.8× |
| 递归找 3000 文件 | 121.0 | 113.9 | 466.6 | 379.9 | 3.9× | 3.1× |
| `git log` 50 条 | **72.3** | 126.9 | 496.5 | 419.5 | 6.9× | 5.8× |
| Shell 循环 1 万次 | **18.4** | 98.5 | 418.6 | 301.9 | 22.8× | 16.4× |
| `base64` 23 MB | **80.4** | 122.9 | 454.3 | 305.5 | 5.7× | 3.8× |
| `cat` 23 MB 计字节 | **23.3** | 101.7 | 475.6 | 364.5 | 20.4× | 15.6× |
| `sed` 替换 30 万行 | **45.8** | 259.2 | 570.1 | 3145.0 | 12.4× | 68.7× |
| 启动 Python 子进程 | **60.0** | 94.5 | 431.7 | 364.5 | 7.2× | 6.1× |

### 三、DSH 工具层端到端等待耗时（配合 `fl-bash` 插件 `--standby` 预热池）

| 任务 | `fl_bash` 工具 | `gitbash`（经 pwsh 工具） | `pwsh` 工具 |
|---|---:|---:|---:|
| `echo` | **39 ms**（最小 **3 ms**） | 871 ms | 559 ms |
| `grep 23MB` | **24 ms** | 886 ms | 1679 ms |
| `find 3000` | **114 ms** | 937 ms | 607 ms |
| `git log 50` | **61 ms** | 964 ms | 666 ms |

---

## 快速开始

### 下载预编译二进制（Windows x64）

如需接入 MCP，请从 [GitHub Releases](https://github.com/LarryE135/fl-bash/releases) 下载 `fl-bash-mcp-1.0.9-win32-x64.zip`，按照包内 README 配置（需要 Node.js 22.15+）。独立运行解释器无需 Node.js。

前往 [GitHub Releases](https://github.com/LarryE135/fl-bash/releases) 下载 `flash-sh.exe` 或 `flash-sh-1.0.9-win32-x64.zip`，核对 `SHA256SUMS.txt` 后即可直接运行：

```powershell
.\flash-sh.exe --version
.\flash-sh.exe -c 'echo "hello from $(uname -s)" | tr a-z A-Z'
.\flash-sh.exe --timeout 5 -c 'seq 1 5 | awk "{s+=\$1} END{print s}"'
```

### 在 DeepSeek Harness（DSH）中使用

DSH 插件封装层（`fl-bash`，包含安全审批分类器、`StandbyPool` 待命池与大输出溢写管理）维护并发布于 [LarryE135/dsh-flash-presets](https://github.com/LarryE135/dsh-flash-presets)（`plugins/flash-sh/`）。

---

## 从源码构建

### 标准构建（Stable Rust）

```bash
# 本机构建
cargo build --release --locked

# Windows x64 GNU 构建（约 2.3 MB）
cargo build --release --locked --target x86_64-pc-windows-gnu
```

### 体积优化发行构建（Nightly + `rust-src`，约 1.65 MB）

```bash
# 需安装：rustup toolchain install nightly-x86_64-pc-windows-gnu --component rust-src
BUILD_STD=1 ./build-dist.sh x86_64-pc-windows-gnu
```

交叉编译参数与构建机路径去敏（`--remap-path-prefix`）详见 [build-dist.sh](./build-dist.sh) 与 [env.sh.example](./env.sh.example)。

---

## 运行测试

脚本文件、`-c`、CLI 参数和单次预热协议的差分与回归测试，见[边界测试说明](tests/compat-edge/README.md)；`v1.0.9` 全套件兼容性实测情况、脱敏日志、剩余差异与跨设备续测指南见 [docs/compat/README.md](docs/compat/README.md)。

```bash
# Rust 单元与回归测试
cargo test --release --locked

# 内置 jq 测试集（181 项）
python tests/jq/run.py target/release/flash-sh

# Windows 专项测试（路径转换、PATHEXT、Job Object 杀进程树）
python tests/windows/wintest.py target/release/flash-sh.exe

# Linux 进程隔离与超时测试
bash tests/process/run.sh ./target/release/flash-sh

# Bash 一致性对照测试（对比 bash / Git Bash）
python tests/conformance/run.py target/release/flash-sh --ref /bin/bash

# Windows 完整差分与基准套件（PowerShell 5.1 / 7）
pwsh -File winsuite/run.ps1 -FlashSh target/release/flash-sh.exe -NoBench
```

---

## 目录结构

- `src/` — Rust Shell 引擎（`shell.rs`、`parser.rs`、`ast.rs`、`expand.rs`、`pattern.rs`、`builtins.rs`、`arith.rs`、`path.rs`、`proc.rs`、`fast.rs`、`jobs.rs`、`timeout.rs`、`main.rs`、`tests.rs`）与内置 Applet（`src/applets/`）
- `tests/` — 一致性、`jq`、Windows、`awk`、算术报错、进程树与 `read` 模糊测试集
- `winsuite/` 与 `winsuite-src/` — Windows 差分用例库与基准脚本
- `bench/` — 启动耗时、吞吐与二进制体积分析脚本
- `docs/` — 架构与性能优化笔记（注：阶段 1 笔记写于 `0.1.7` 去 uutils 重构之前，保留作设计演进参考）
- `.github/workflows/ci.yml` — Linux 与 Windows 自动构建测试矩阵

---

## 许可与声明

- `flash-sh` 采用 [MIT License](./LICENSE) 开源。
- Windows x64 静态产物包含的全部 18 个第三方 crate 清单与完整许可文本见 [NOTICE](./NOTICE)、[THIRD_PARTY_LICENSES.md](./THIRD_PARTY_LICENSES.md) 与 [THIRD_PARTY_LICENSE_TEXTS.txt](./THIRD_PARTY_LICENSE_TEXTS.txt)。
- 进程隔离边界与漏洞上报见 [SECURITY.md](./SECURITY.md)，版本演进记录见 [CHANGELOG.md](./CHANGELOG.md)。
