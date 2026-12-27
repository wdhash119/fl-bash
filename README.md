# fl-bash（`flash-sh`）

[![CI](https://github.com/LarryE135/fl-bash/actions/workflows/ci.yml/badge.svg)](https://github.com/LarryE135/fl-bash/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/LarryE135/fl-bash)](https://github.com/LarryE135/fl-bash/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](./LICENSE)

**简体中文** | [English](./README.en.md)

一个轻量、单文件、**Windows 优先的 Rust Bash 兼容 Shell 解释器**（`flash-sh`），专为非交互式 CLI 与 AI Agent 工具调用打造——**无需安装 Git Bash、WSL 或 MSYS2**。

本项目是 [LarryE135/dsh-flash-presets](https://github.com/LarryE135/dsh-flash-presets)（DeepSeek Harness）中 `fl-bash` 插件底层解释器 `flash-sh.exe` 的开源仓库。

---

## 核心特性

- **单文件静态产物（约 3.12 MiB）**：`x86_64-pc-windows-gnu` 目标仅静态链接 **17 个**宽松许可（MIT / Apache-2.0 / Unlicense）Rust crate，零 uutils / ICU4X / MinGW 运行时 DLL，也不链接任何网络 DLL。
  - 标准 stable 构建（`cargo build --release`）：约 3.7 MB
  - Nightly `build-std` 体积优化构建（`BUILD_STD=1 ./build-dist.sh`）：**3.12 MiB**（`v1.2.3` 实测 `3,276,800 B`）
- **高兼容 Bash 语法子集**：增量逐行解析、管道、重定向、Heredoc 与 Here-string、进程替换 `<(cmd)`、命令替换 `$(...)`、参数展开（`${var:-x}` / `${#v}` / `${v%x}` / `${v//a/b}` / `${v:1:2}` / `${v@a}`）、算术展开 `$((...))`、索引与关联数组、函数与 `local` / `readonly -f` / `export -f`、`alias` / `unalias` / `BASH_ALIASES`、`[[ ]]` 与 `=~` 正则、`trap`、`set -euo pipefail`、`shopt`、`read`（无过读管道/文件）、`mapfile` / `readarray`、`eval`、`source`、`getopts`、`time` 及流式 `-s` 标准输入。
- **全内置就地执行 Applet**（常用文本/文件管道不再反复创建子进程，含 `xargs`/`find -exec` 进程内快路径）：
  - 文本与流处理：`sed`（`regex::bytes` + 迭代堆栈回溯 VM，支持 GNU `F`/`R`/`W`/`e`/`s///e`/`r /dev/stdin`/`l [WIDTH]`、`\u`/`\U`/`\l`/`\L`/`\E`、`\xHH`、UTF-8 分块 `y///`、SIMD `A,Bd` 与 GBK/原始字节安全）、`awk` / `gawk`（POSIX + `BEGINFILE`/`ENDFILE`/`ERRNO`/`gensub`/`strtonum`/`patsplit`/`asort`/`asorti`/`PROCINFO["sorted_in"]`/`switch`/`@fn()`/`typeof`/`%n$`/`systime`/`strftime`/`mktime`/位运算/`IGNORECASE`/动态 `ARGV` 等常用 gawk 扩展，原地追加无二次退化，原始字节/GBK 安全）、`grep` / `egrep` / `fgrep`（含 `\1..\9` 反向引用、`-P` 前向/后向断言与 `\K`/`\Q..\E`/`\xHH` 及 SIMD 预筛）、`jq`（1.7 常用子集，含 `-f`/`--from-file`/`-M`/`-a`/`--raw-output0`/`--unbuffered`/`-R`/`-S`/`--indent`/`--tab`/`--args`/`--jsonargs`/`--slurpfile`/`--rawfile`、`try`/`catch`/`error`、`foreach`/`label`/`break`、解构 `as`、正则 `test`/`match`/`capture`/`sub`/`gsub`/`scan`/`splits`、路径 `path`/`paths`/`getpath`/`setpath`/`delpaths`/`walk`/`pick`、`@urid`/`trimstr`/`toboolean`/`map_values`/`IN`/`INDEX`/`JOIN`/`tostream`/`fromstream`/`input`/`inputs`、UTC 日期与数学函数、流式聚合与哈希宽对象索引，181/181 用例通过）、`diff`（线性空间 Myers，支持并行 `-rq`、`-u`/`-c`/`-e`/`-y`/`-W`/`-p`/`-F`/`--suppress-common-lines`/`--left-column`/`-q`/`-s`/`-r`/`-N`/`-x`/`-E`/`-Z`/`-I`）、`sort`（多线程并行与最小堆流式 `-m`）、`uniq`、`cut`、`tr`、`wc`、`head`、`tail`（含 `-f`/`-F`）、`tac`、`paste`、`comm`、`nl`、`fold`、`expand`、`join`、`split`、`od`、`shuf`、`cat`、`tee`、`seq`、`expr`、`yes`。
  - 文件系统与系统工具：`ls`、`find`、`xargs`（Windows UTF-16 命令行预算自动分批 + `-P` 真并发工作池）、`cp`（含 `--parents`）、`mv`（含 `--backup`）、`rm`、`mkdir`、`rmdir`、`touch`、`ln`、`readlink`、`realpath`、`basename`、`dirname`、`cygpath`、`mktemp`、`du`、`cmp`、`base64`、`md5sum`、`sha256sum`、`date`（支持 GNU `-d` 与 IANA `TZ`）、`sleep`、`env`（含 `-C`）、`printenv`、`uname`、`whoami`、`nproc`、`timeout`。
- **Windows 优先体验与进程隔离**：
  - 自动双向路径转换（`/c/x` ↔ `C:\x`、路径列表 `/c/a:/d/b` → `C:\a;D:\b`、`~`、`/tmp`、`/dev/null`、`/dev/zero`、`/dev/urandom`、`/dev/stdin`/`/dev/stdout`/`/dev/stderr`，并兼容 `MSYS_NO_PATHCONV=1` / `MSYS2_ARG_CONV_EXCL` 与常见 `/bin/*`、`/usr/bin/*` 命令映射）。
  - Windows Job Object 整树回收：前台命令结束、`--timeout` 超时、Ctrl+C 或父进程退出时自动清理全部遗留子孙进程，防止 `$(...)` / 管道被孤儿进程占管卡死。若前台脚本需要启动并在返回后继续存活的后台服务（如 `.cmd` 内 `start /b`），可设置 `FLASH_SH_KEEP_DESCENDANTS=1`（支持父进程环境、`export` 或单条命令前缀 `FLASH_SH_KEEP_DESCENDANTS=1 ./start.cmd`），或直接使用 Bash 后台语法 `cmd &`。
  - **行尾（CRLF）约定**：`sed` 与 `awk` 默认遵循 Linux/GNU 字节精确语义（`\r` 视为行内容而不静默剥离，确保 `sed -i` 不会破坏 Windows CRLF 文件原有行尾、且跨平台行为一致）；处理 CRLF 文本时可按需显式使用 `tr -d '\r'`、`sed 's/\r$//'` 或 `awk -v RS='\r?\n'`。
  - 预热待命单次执行模式（`--standby`：`FSHR` 就绪握手 + `FSH1` 帧协议，并将命令 stdin 重定向到 `NUL` / `/dev/null`），在保持每条命令独立 OS 进程隔离的前提下显著压低 Windows 冷启动开销。
  - 静态只读分析与 AST 检查（`--check=read-only [--json]` / `--inspect`）：直接复用真实 `flash-sh` 解析器在不执行命令的前提下提供默认拒绝（fail-closed）的只读判定与结构化 JSON 摘要（供上层 Agent 审批层使用，非 OS 沙箱，边界见 [SECURITY.md](./SECURITY.md)）。

---

## 编码与兼容性说明

- **`/tmp` 映射与路径改写**：Windows 上 shell 内部的 `/tmp` 对应 `%TEMP%`；传给原生 Windows 程序的 `/tmp/...`、`--opt=/tmp/...` 参数默认会被改写成该本地目录。需要把远端 POSIX 路径（如 ssh/scp/远程脚本参数）按字面传递时，设置 `MSYS_NO_PATHCONV=1` 或在命令前加 `MSYS_NO_PATHCONV=1`，也可用 `//tmp/...` 保持字面 `/tmp/...`。
- **直接输出字节透明**：外部原生 Windows 程序写往管道/文件的字节原样透传（与 POSIX shell / Git Bash 一致，二进制安全）；如果原生程序默认按系统 ANSI 代码页（中文 Windows 为 GBK）写文字导致在 UTF-8 终端或调用方里显示乱码，请让程序输出 UTF-8：Python 用 `python -X utf8` 或 `PYTHONIOENCODING=utf-8`（或导出 `PYTHONUTF8=1`），其他程序使用各自的 UTF-8/代码页选项。
- **命令替换与变量捕获**：`$(...)` / 反引号保留非 UTF-8 原始字节（GBK、二进制均不会被替换为 U+FFFD），与直接输出和后续管道保持逐字节一致。Windows 上仅在收尾处剥除尾部换行：末尾的 CRLF 对与 `\n` 一样被去掉，内部的 CRLF 原样保留（与 Git Bash 一致）；`sed` / `awk` / `mapfile -t` / `cut` / `uniq` / `sort` 等数据流 applet 采用 Linux/GNU 字节精确语义，行内 `\r` 原样保留（需要时用 `tr -d '\r'` 或 `sed 's/\r$//'` 显式去除；`sed -i` 因此天然保持原文件行尾），`read` 与 `grep` 仍在 Windows 文本模式下把行尾 CRLF 当作 LF（`grep -U` 保留原始 CR）。
- **`ls` 引号风格**：支持 `-b` / `--escape`（空格与控制字符转义，可打印 UTF-8 保持原样）和 `-Q` / `--quote-name`，两者同时出现时以最后出现的为准。

## Windows x64 实测性能

以 **`v1.2.1`** 官方精简发行版（`3,270,144 B`；`v1.2.2`–`v1.2.3` 仅包含兼容性与安全修复，执行引擎性能一致）在 Windows 11 x64（Intel Core Ultra 5 125H / 24 GB RAM）上同机对照 `cmd.exe`、`Git Bash 5.3.9`（`-c` 与 `-lc`）与 `PowerShell 7.6.4`（`-NoProfile`）。全部用例逐字节校验输出一致，复现脚本见 [bench/readme_bench.py](./bench/readme_bench.py)（绘图脚本 [bench/render_readme_charts.py](./bench/render_readme_charts.py)）。

### 一、启动与进程树峰值内存

![启动耗时与进程树峰值内存](./docs/images/bench-startup-memory.webp)

| Shell | 冷启动中位 | 最小 | 启动峰值内存 | `grep 22 MB` 进程树峰值 | 相对 `gitbash -lc` |
|---|---:|---:|---:|---:|---:|
| **`flash-sh --standby`** | **2.3 ms** | **2.1 ms** | 预热复用 | — | **160× 快** |
| **`flash-sh`（冷启动）** | **22.9 ms** | **21.8 ms** | **5.4 MB** | **7.8 MB** | **16.3× 快** |
| `cmd.exe` | 16.5 ms | 15.5 ms | 5.4 MB | — | 22.6× 快 |
| `gitbash -c` | 63.1 ms | 61.6 ms | 9.0 MB | 14.4 MB | 5.9× 快 |
| `pwsh -NoProfile` | 331.7 ms | 322.7 ms | 74.3 MB | 103.6 MB | 1.1× 快 |
| `gitbash -lc` | 373.6 ms | 358.5 ms | 54.5 MB | 54.5 MB | 1.0× |

> 启动耗时取 21 次中位数（预热 3 次）；内存取 Win32 `max(PeakWorkingSet, Job PeakJobMemoryUsed)` 进程树峰值，完整计入 `gitbash` 派生的 `grep.exe` 及 `/etc/profile` 子进程开销。

### 二、12 项经典单次调用负载（中位 ms）

![12 项经典单次调用负载](./docs/images/bench-12-workloads.webp)

| 负载 | `flash-sh` | `gitbash -c` | `gitbash -lc` | `pwsh` | 相对 `-c` | 相对 `-lc` | 相对 `pwsh` |
|---|---:|---:|---:|---:|---:|---:|---:|
| 空命令 | **22.4** | 66.6 | 376.5 | 336.2 | **3.0×** | **16.8×** | **15.0×** |
| `grep -c` 22 MB | **26.3** | 100.0 | 414.2 | 1,149.4 | **3.8×** | **15.8×** | **43.7×** |
| `wc -l` 22 MB | **28.4** | 117.6 | 430.0 | 1,613.0 | **4.2×** | **15.2×** | **56.9×** |
| CSV 求和 30 万行 | **31.7** | 146.4 | 455.6 | 1,100.6 | **4.6×** | **14.4×** | **34.7×** |
| 排序 10 万整数 | **35.4** | 143.2 | 469.2 | 2,475.4 | **4.0×** | **13.3×** | **70.0×** |
| 递归找 3000 文件 | **33.2** | 145.9 | 464.5 | 513.1 | **4.4×** | **14.0×** | **15.4×** |
| `git log` 50 条 | **86.3** | 154.7 | 478.3 | 506.0 | **1.8×** | **5.5×** | **5.9×** |
| Shell 循环 1 万次 | **24.0** | 102.3 | 420.0 | 376.3 | **4.3×** | **17.5×** | **15.7×** |
| `base64` 22 MB | **32.6** | 154.4 | 476.0 | 509.9 | **4.7×** | **14.6×** | **15.7×** |
| `cat` 22 MB 计字节 | **30.4** | 171.0 | 484.3 | 484.1 | **5.6×** | **15.9×** | **15.9×** |
| `sed` 替换 30 万行 | **33.9** | 333.0 | 648.8 | 3,134.8 | **9.8×** | **19.2×** | **92.6×** |
| 启动 Python 子进程 | **62.9** | 107.6 | 412.5 | 467.0 | **1.7×** | **6.6×** | **7.4×** |

> 12 项全部快于三种对照 Shell，几何平均提速：**3.9×**（vs `gitbash -c`）、**13.3×**（vs `gitbash -lc`）、**23.0×**（vs `pwsh`）。其中 22 MB 测试文件为 30 万行 `21,900,000 B`。

### 三、高频 CLI 与 AI Agent 常见场景（中位 ms）

针对 AI Agent 与工程脚本高频出现的多段管道、进程内 `find`/`xargs`、小命令循环、`awk`/`sed` 大表处理、`diff -rq` 目录比对、`while read` 逐行解析以及零外部依赖的内置 `jq`（10 项全胜，几何平均 **19.5×** vs `gitbash -c`、**31.1×** vs `gitbash -lc`）：

![高频 CLI 与 AI Agent 常见场景提速](./docs/images/bench-common-scenarios.webp)

| 常见场景 | `flash-sh` | `gitbash -c` | `gitbash -lc` | 相对 `-c` | 相对 `-lc` |
|---|---:|---:|---:|---:|---:|
| 循环内 200 次小命令（`cat /dev/null`） | **25.6** | 8,092.7 | 9,013.2 | **316.4×** | **352.4×** |
| `while read` 逐行解析 5 万行 CSV | **28.3** | 5,430.5 | 5,745.4 | **191.8×** | **202.9×** |
| `sed -E` 30 万行捕获重组 | **39.3** | 1,087.2 | 1,460.4 | **27.6×** | **37.1×** |
| 3000 文件 `find \| xargs grep` | **106.5** | 1,791.7 | 2,136.2 | **16.8×** | **20.1×** |
| Agent 混合命令（建 30 文件 / 搜 / 排 / 删） | **52.4** | 672.3 | 1,027.2 | **12.8×** | **19.6×** |
| 10 级文本管道（10 万行） | **35.8** | 387.6 | 704.6 | **10.8×** | **19.7×** |
| `diff -rq` 递归对比 1000 文件 | **65.8** | 535.5 | 841.9 | **8.1×** | **12.8×** |
| 内置 `jq` 4 万行 NDJSON 过滤投影¹ | **34.1** | 253.3 | 566.0 | **7.4×** | **16.6×** |
| 5 段日志过滤融合管道（30 万行） | **42.0** | 261.3 | 577.4 | **6.2×** | **13.7×** |
| `awk` 30 万行分组求和计数 | **36.6** | 202.3 | 519.9 | **5.5×** | **14.2×** |

> ¹ Windows 版 Git Bash 不自带 `jq`，上表 `jq` 项以 `gitbash` 调用 `Python 3.13 json` 作对照；同机 `pwsh`（`ConvertFrom-Json`）耗时 **2,016.7 ms**（慢 **59×**）。

### 四、`--standby` 预热待命单次调用延迟（中位 ms）

通过真实 `FSHR` + `FSH1` 管道帧协议执行一次性预热进程（每条命令仍独立 OS 进程与 Job Object 隔离，与 MCP / DSH `StandbyPool` 同源）：

| 任务 | `flash-sh --standby`（最小） | `flash-sh` 冷启动 | `gitbash -c` | `gitbash -lc` | `pwsh` |
|---|---:|---:|---:|---:|---:|
| `echo hi` | **2.4**（**2.2**） | 22.8 | 64.4 | 373.6 | 448.0 |
| `grep -c` 22 MB | **5.6**（**5.4**） | 25.3 | 100.1 | 419.9 | 1,145.3 |
| `find` 3000 文件 | **11.7**（**11.5**） | 31.9 | 149.2 | 469.5 | 518.6 |
| 内置 `jq` 4 万行 NDJSON | **13.9**（**13.6**） | 35.6 | 249.2¹ | 565.0¹ | 2,016.7 |
| `git log` 50 条 | **65.4**（**64.5**） | 82.8 | 140.6 | 483.0 | 502.6 |

---

## 快速开始

### 下载预编译二进制（Windows x64）

如需接入 MCP，请从 [GitHub Releases](https://github.com/LarryE135/fl-bash/releases) 下载 `fl-bash-mcp-1.2.3-win32-x64.zip`，按照包内 README 配置（需要 Node.js 22.15+）。独立运行解释器无需 Node.js。

前往 [GitHub Releases](https://github.com/LarryE135/fl-bash/releases) 下载 `flash-sh.exe` 或 `flash-sh-1.2.3-win32-x64.zip`，核对 `SHA256SUMS.txt` 后即可直接运行：

```powershell
.\flash-sh.exe --version
.\flash-sh.exe -c 'echo "hello from $(uname -s)" | tr a-z A-Z'
.\flash-sh.exe --timeout 5 -c 'seq 1 5 | awk "{s+=\$1} END{print s}"'
.\flash-sh.exe --check=read-only --json -c 'git status && grep -rn foo src | head -n 20'
```

### 在 DeepSeek Harness（DSH）中使用

DSH 插件封装层（`fl-bash`，包含安全审批分类器、`StandbyPool` 待命池与大输出溢写管理）维护并发布于 [LarryE135/dsh-flash-presets](https://github.com/LarryE135/dsh-flash-presets)（`plugins/flash-sh/`）。

---

## 从源码构建

### 标准构建（Stable Rust）

```bash
# 本机构建
cargo build --release --locked

# Windows x64 GNU 构建（约 3.3 MB）
cargo build --release --locked --target x86_64-pc-windows-gnu
```

### 体积优化发行构建（Nightly + `rust-src`，约 3.12 MiB）

```bash
# 需安装：rustup toolchain install nightly-x86_64-pc-windows-gnu --component rust-src
BUILD_STD=1 ./build-dist.sh x86_64-pc-windows-gnu
```

交叉编译参数与构建机路径去敏（`--remap-path-prefix`）详见 [build-dist.sh](./build-dist.sh) 与 [env.sh.example](./env.sh.example)。

---

## 运行测试

脚本文件、`-c`、CLI 参数和单次预热协议的差分与回归测试，见[边界测试说明](tests/compat-edge/README.md)；`v1.2.3` 全套件兼容性实测情况、脱敏日志、剩余差异与跨设备续测指南见 [docs/compat/README.md](docs/compat/README.md)。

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

- `src/` — Rust Shell 引擎（`shell.rs`、`parser.rs`、`ast.rs`、`check.rs`、`expand.rs`、`pattern.rs`、`builtins.rs`、`arith.rs`、`path.rs`、`proc.rs`、`proc/win_spawn.rs`、`fast.rs`、`jobs.rs`、`timeout.rs`、`umask.rs`、`main.rs`、`tests.rs`）与内置 Applet（`src/applets/`）
- `tests/` — 一致性、`jq`、Windows、`awk`、算术报错、进程树与 `read` 模糊测试集
- `winsuite/` 与 `winsuite-src/` — Windows 差分用例库与基准脚本
- `bench/` — 基准测试、图表渲染与二进制体积分析脚本（`readme_bench.py`、`render_readme_charts.py`、`dir_enum_bench.py`、`size_by_crate.py`）
- `docs/` — 架构笔记、兼容性基线（`docs/compat/`）与 README 基准图表（`docs/images/`）
- `.github/workflows/ci.yml` — Linux 与 Windows 自动构建测试矩阵

---

## 许可与声明

- `flash-sh` 采用 [MIT License](./LICENSE) 开源。
- Windows x64 静态产物链接的全部 17 个第三方 crate（`Cargo.lock` 含 Unix 专属 `libc` 共 18 个）清单与完整许可文本见 [NOTICE](./NOTICE)、[THIRD_PARTY_LICENSES.md](./THIRD_PARTY_LICENSES.md) 与 [THIRD_PARTY_LICENSE_TEXTS.txt](./THIRD_PARTY_LICENSE_TEXTS.txt)。
- 进程隔离边界与漏洞上报见 [SECURITY.md](./SECURITY.md)，版本演进记录见 [CHANGELOG.md](./CHANGELOG.md)。
