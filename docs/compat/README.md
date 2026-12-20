# fl-bash 兼容性测试现状与跨设备续测指南

> 当前最新版本：**`v1.0.10`**（提交 [`44c0275`](../../CHANGELOG.md)，Windows x64 正式版 `flash-sh.exe` SHA-256：`ec523650bde362d56432880e7f48f4d14a037e0e9a5586e05e6d033e99edb025`，`2,038,272 B`）；历史基线 **`v1.0.5`** 日志完整保留于 [logs/v1.0.5/](logs/v1.0.5/)，当前 `main` 脱敏日志归档于 [logs/main/](logs/main/)。
>
> 本文档及 [logs/main/](logs/main/)、[logs/v1.0.5/](logs/v1.0.5/) 内的脱敏日志用于记录已完成的兼容性检查结果、剩余已知差异和标准化复跑方法，便于在任意 Windows / Linux / WSL 设备上直接接续测试与对比基线。

**续测与修复更新**：
1. 在 `v1.0.5` 发布时的 708 项之外，[新增 200 条深度组合](deep-v1.0.5.md)，`--suite all` 固定为 **908 项 / 2,680 次比较**。`v1.0.5` 正式版上检出的 **61 条**双参照确认行为差异（[增量基线](logs/v1.0.5/compat-edge-deep-diffs.json)）已在 `4e11255` 全部清零（`61 → 0`）。
2. 首轮下游 Linux x86_64 反馈的 **10 套定向边界套件 + `jq` 24 项定向集**（共 61 项问题），[已在 `ed28a48` 修复 58/61 项](downstream-0e52f2f.md)（保留 `ENV-05`、`TXT-07`、`SED-03` 3 项既有/版本边界）。
3. 第二轮下游 Linux x86_64 反馈的 **10 个内置工具模块**（`head`/`tail`、`cat`/`tac`/`fold`、`uniq`、`paste`、`nl`、`sed`、`md5sum`/`sha256sum`、`find`、`ls`、`realpath`）已在 `7e49830` 全部修复并随 **`v1.0.6`**（提交 `dbc4fa2`）正式发布：聚焦集与 396/396 矩阵历史失败去重组 0 残留差异，`compat-edge --suite all` 908 项保持 **860 全同 · 37 仅 stderr 文本 · 1 仅 stderr 有无 · 10 原有/参照分歧差异**（0 回归），Rust 回归增至 **72/72**，`jq` 181/181 + 定向 24/24，解压后 MCP 自测 **38/38**，Linux/Windows CI 全绿，Windows 精简版体积维持 **`1,804,288 B`（`-1,024 B` vs `v1.0.5`）**、Stable **`2,258,432 B`（`-8,704 B`）**，配对 A/B 性能与 `v1.0.5` 持平或更优。最新脱敏日志归档在 [logs/main/](logs/main/)（含 [908 项基线](logs/main/compat-edge-all-diffs.json)、[禁用加速对照](logs/main/compat-edge-noinproc-diffs.json)、[conformance](logs/main/conformance-win.json)、[wintest](logs/main/wintest-win.json)、[winsuite](logs/main/winsuite-win.json)、[配对 A/B 性能](logs/main/ab-bench-vs-v1.0.5.json) 与 [suite-runs.log](logs/main/suite-runs.log)）。
4. **`v1.0.7`** 针对上游反馈完成 **`ls`/`find`/`du` 目录遍历性能弱侧优化**（Windows 复用 `WIN32_FIND_DATAW` / `DirEntry::file_type()` 消除逐项重复 `stat`，3,000 文件目录较 `v1.0.6` Dist 全面提速 **4.66×–12.91×**、为 Git Bash 耗时的 **0.05×–0.24×**，并新增 [bench/dir_enum_bench.py](../../bench/dir_enum_bench.py)），同时修复 `7e49830` `LC_ALL=C find -regex` 回归、下游 **FL-01 ~ FL-15** 全部 15 组问题与 `f938ce1` 历史 11 组问题；`compat-edge --suite all` 908 项与 `--no-inproc` 886 项相对 `v1.0.6` 基线均为 **0 回归**，Rust 回归增至 **73/73**，Linux Conformance 达 **485/490（99.0%）**，Windows 精简版体积为 **`1,882,624 B`（1.80 MiB）**。
5. **`v1.0.8`**（提交 `52a043c`）针对 `v1.0.7`（`6234198`）增量审计修复全部 **3 项优先回归（F01 `tee`、F02 `cmp`、F03 `base64`）** 及 20 余组 Shell/Applet 边界差异（POSIX 重定向花括号展开、`unset`、`mv`、`realpath -s/-L`、`test -ef`、`paste`、`EXIT` trap、`touch -h/-r+-d`、`nproc`/`uname`/`sleep`、`type`/`command`/`hash`、`wait`、`printf -v`/`%Q`、`getopts`、`mapfile`、`umask`、`nl`/`comm`/`od`/`cut`/`tr`）；同时通过冷路径去重与 `cmp` 分块比较，核心长循环较 `v1.0.7` 提速 **1.3%–5.3%**，`cmp` 5 MB 提速 **50.8%**；`compat-edge --suite all` 908 项（Dist == Stable 908/908 一致）与 `--no-inproc` 886 项均为 **0 回归**，Rust 回归增至 **74/74**，WinSuite **772/785**（`new_fail: 0`），Windows CI Conformance **462/490（94.3%）**，Linux Conformance **485/490（99.0%）**，解压后 MCP 自测 **38/38**，Windows 精简版体积为 **`1,892,352 B`（1.80 MiB）**。
6. **`v1.0.9`**（正式版，提交 `7d5dce3`，CI 全绿 `49974162440`）完成两轮重大改进：
   - **流式化与线性空间重构（`0da5240`）**：`diff` 线性空间 Myers 重写 + `-q` 64 KiB 流式快路径、12 个全量缓冲文本工具流式化（`head`/`tail`/`uniq`/`nl`/`fold`/`tac`/`comm`/`paste`/`join`/`split`/`base64 -d`/`od` 峰值内存压降至 `0.77–1.53 MiB`，**65×–648× 降幅**；`cut` 100k -47.3%）及 `sort -n` 整数快路径 + 多线程并行归并（`-55.8%`）。
   - **独立审计修复与 Shell/Applet 弱侧提速（`b0fb06a`）**：修复全部 P0 数据安全与回归项（`uniq in in` 原地保护、`od -j`/`tac -` 共享 stdin、`split` 自动扩展后缀/`-n`/`--numeric-suffixes`/`-e`、`diff -q` 二进制/`-r` 头/GNU `shift_boundaries`、`sort -n` 64 位精确整数/`-g`/`-t`、`join -i`/顺序检查/`-z`、`printf '%d' ''`）、高优先级 Applet 差异（`sed`/`grep`/`awk`/`xargs`/`ls`）及 Bash 5.3 Shell 语法/内建差异（逐行错误恢复、`[[ -R ]]`/`test -R`、`export -f`、`CallFrame` 调用栈、`declare -f`、`local` 无参、`shopt -o`/`set +o/+B`/`xpg_echo`、`PPID`/`UID`/`EUID`/`SHELLOPTS`/`BASHOPTS`/`SRANDOM`/`SECONDS`/`BASH_ENV`/`command_not_found_handle`/`read -i` 等）；同时消除 Shell 核心 $O(n^2)$ 弱侧（`replace_star_2k` **96.0×**、`replace_lit_16k` **29.3×**、`extglob_parse_8k` **29.1×**、`trim_star_16k` **11.1×**、`cond_regex_5k` **3.25×**），新增 `diff` GNU `too_expensive` 截断（`diff_perm_20k` **49.4×**、`diff_bswap_20k` **15.2×**、`diff_repeat_50k` **12.9×**）与流式 `diff -q`（`-` stdin **111×** 降内存、`-i` **71×** 降内存）、并行 `sort -f/-k2`/多键/`-m` 最小堆（**1.72×–3.41×**）、`cmp` 128 KiB 缓冲（**2.86×**）及并行 `grep -c`（**1.26×–10.6×**），并通过 `Arc<FuncEntry>` + 单字节特殊变量快门使常规热路径进一步提速（`arith_loop` -3.1%、`string_ops` -11.3%、`func_calls` -8.2%）。零新增依赖，`compat-edge --suite all` 908 项（`exact` `860 → 867`，Dist == Stable 908/908 一致）与 `--no-inproc` 886 项（`exact` `846 → 853`）均为 **0 回归**，Rust 回归增至 **77/77**，Windows CI Conformance **462/490（94.3%）**，Linux Conformance **485/490（99.0%）**，解压后 MCP 自测 **38/38**，Windows 精简版体积为 **`1,986,560 B`（1.89 MiB）**。
7. **`v1.0.10`**（正式版，提交 `44c0275`，CI 全绿 `50472222676`）针对 `v1.0.9` 独立性能与增量兼容性评测完成全面修复与瓶颈消除，并将仓库默认 `README.md` 切换为简体中文（英文版迁至 `README.en.md`）：
   - **P0 正确性与增量回归（`9a38fa2`）**：修复 Windows `xargs` 超长命令行静默 `rc=127` / 截断输出（引入 Windows UTF-16 `CreateProcessW` 长度预算切批与标准退出码 `124`/`126`/`127`），并为 `xargs`/`find -exec` 接入进程内无状态内建快路径（`find -exec echo` 1k **411.0×**、`xargs -n 100` **331.9×**、`-n 1000` **52.0×**）；修复 `shopt -s checkhash` 失效缓存重解析（`FL-R01`）、`mv --backup` 全模式与 `-n` 互斥（`FL-N01`）、`cp -H`/`--preserve`/`--update=none-fail`（`FL-O01`）。
   - **核心性能瓶颈消除**：`awk` `Val::Str(Rc<String>)` 原地追加消除 $O(N^2)$ 拼接退化（400k 累加 `11,545 → 47.1 ms`，**244.9×**，峰值内存 `7.9 → 1.8 MiB`；`out = out $0 "\n"` 10k 行 **21.1×**）；`Rc<Regex>` 保留 DFA 缓存并加速单次替换（`awk sub` 180k **14.4×**、`gsub` **9.28×**、`[[ =~ ]]` 5k **2.29×**）；`OrdMap` 改用 `FxHashMap` 索引并加速数值循环（10M 迭代 **1.71×**）；内置 `jq` 宽对象引入 32 键阈值 `FxHashMap` 索引（50k 键 `3,163 → 36.0 ms`，**88.0×**）；常规 Shell 核心热路径零回退（`arith_loop` -4.1%、`echo_printf` -1.5%、`string_ops` -2.5%、`func_calls` -0.2%）。
   - **Shell / Applet 与 gawk 扩展**：修复 17 项 Shell/内建边界差异（`readonly -f`、Unix `access()` 防 FIFO 挂起、`wait -n -p` 数组、`read -a`、`cd` 逻辑路径与只读 `PWD`、`source` 带参恢复、未加引号 `${u:-$@}`、`set -m` 禁用 `lastpipe`、`[[ =~ ]]` 非法正则 `&&`/`||`/`!` 状态传播、`@a` 参数转换、脚本文件重定向 `EXIT` trap、`printf %.Nq/%.NQ`/C locale/`-v`、`globstar` 符号链接、here-string `\0`、字节级 `getopts`），新增 `awk` `BEGINFILE`/`ENDFILE`/`ERRNO`/`gensub`/`strtonum`/`patsplit`/`asort`/`asorti` 与标量转数组 `rc=2`、`sed F`/反向引用/标志校验、`jq` 重复 `--arg` 以及 `mkdir`/`rmdir`/`mktemp`/`realpath`/`du`/`touch` DST/`cmp`/`wc`/`uniq`/`cut`/`tr`/`paste`/`comm`（Unix `strcoll_l`）/`nl`/`shuf`/`od`/`seq` 边界修复。
   - **全套验证**：零新增依赖，Rust 回归增至 **78/78**、`compat-edge --suite all` 908 项（Dist == Stable 908/908 一致）与 `--no-inproc` 886 项及全部 10 个专项扩展套件均 **0 回归**，`awk-gawk` **61/61**，`jq` **181/181**，`winsuite` **772/785**（`new_fail: 0`），本地 Windows Conformance **461/490**（+1 修复 `umask-cmdsubst-pipeline`）、CI Windows Conformance **462/490（94.3%）**、Linux Conformance **485/490（99.0%）**，解压后 MCP 自测 **38/38**，Windows 精简版体积为 **`2,038,272 B`（1.94 MiB）**。

## 1. v1.0.5 发布时全套件实测总览

参照环境：Windows x64、Git for Windows Bash `5.3.15(1)-release (x86_64-pc-cygwin)`（`C.UTF-8`、UTC）。原始脱敏控制台输出见 [suite-runs.log](logs/v1.0.5/suite-runs.log)。

| 测试套件 | 结果 | 说明与脱敏日志 |
|---|---:|---|
| 边界差分 `compat-edge --suite all` | **708 项 / 2,084 次比较** | 666 全同 · 31 仅 stderr 文本 · 1 仅 stderr 有无 · 10 行为差异（基础 8 项 + 扩展 2 项跨参照分歧，**扩展 302 项确认差异 0**）· [compat-edge-all-diffs.json](logs/v1.0.5/compat-edge-all-diffs.json) |
| 边界差分 `--modes c --no-inproc` | **688 项** | 与常规 `-c` 逐项一致（654 全同 · 25 仅 stderr 文本 · 9 行为差异），禁用进程内加速无额外差异 · [compat-edge-noinproc-diffs.json](logs/v1.0.5/compat-edge-noinproc-diffs.json) |
| Standby 协议专项 `standby.py` | **5 / 5** | `env-cwd`、`empty-stdin`、`streams-exit`、`long-frame`、`timeout` 全部通过 |
| Rust 单元与黑盒回归 `cargo test --release` | **68 / 68** | 46 项单元测试 + 22 项 [compat_regressions.rs](../../tests/compat_regressions.rs) 黑盒测试 |
| 内置 `jq` 测试套件 | **181 / 181** | 对照仓库固定预期 `tests/jq/expected.json`（源自 jq 1.7） |
| Windows 专项 `wintest.py` | **30 / 30** | 盘符路径、`PATHEXT`、Job Object 杀进程树、Ctrl-C/Break、UTF-8、大管道 · [wintest-win.json](logs/v1.0.5/wintest-win.json) |
| Conformance（Windows / Git Bash） | **460 / 490** (93.9%) | 30 项失败均为既有项（含 15 项依赖 `/bin/sh` 等外部 Unix 路径、3 项 umask 权限工具等）· [conformance-win.json](logs/v1.0.5/conformance-win.json) |
| WinSuite（Windows） | **772 / 785** (98.3%) | 13 项失败均为既有项（工具/权限、CRLF、200 层递归、read 超时、`coproc`）· [winsuite-win.json](logs/v1.0.5/winsuite-win.json) |
| MCP 适配层自测 `test/mcp.mjs` | **38 / 38** | 正式版 `fl-bash-mcp-1.0.5-win32-x64.zip` 解压后实测通过 |
| GitHub Actions CI（`main`） | **Linux / Windows 全绿** | 发布提交 `4dd3510` 双平台构建、单测、jq、进程/Windows 专项全部通过 |

### `compat-edge` 按套件与入口拆解（v1.0.5）

| 维度 | 总数 | 完全一致 | 仅 stderr 文本不同 | 仅 stderr 有无不同 | 行为差异（rc/out/files） |
|---|---:|---:|---:|---:|---:|
| 基础集 `cases.txt`（去重） | 406 | 374 | 24 | 0 | **8** |
| 扩展集 `extended.txt`（去重） | 302 | 292 | 7 | 1 | **2**（均属 Git Bash 5.3 与 Ubuntu 5.2 分歧，确认差异 **0**） |
| 合并去重 `all` | 708 | 666 | 31 | 1 | 10 |
| 入口：`file` | 688 | 655 | 25 | 0 | 8 |
| 入口：`-c` | 688 | 654 | 25 | 0 | 9 |
| 入口：`--standby` | 688 | 654 | 25 | 0 | 9 |
| 入口：独立 CLI | 20 | 12 | 6 | 1 | 1 |

> 注意：`compat-edge` 用例为专门构造的边界/偏门场景，以上计数反映的是已纳管边界集合的消除进度，**不代表对所有 Bash 脚本的总体兼容率**。

## 2. 跨版本演进（v1.0.3 → main）

| 版本 | 基础集 406 项行为差异 | 扩展集 502 项确认差异（原 302 + 深度 200） | WinSuite | Rust 测试 | Windows 精简版体积 |
|---|---:|---:|---:|---:|---:|
| `v1.0.3`（官方基线） | 179 | 112（297 有效项中） | 771 / 785 | 46 / 46 | 1,814,016 B |
| `v1.0.4` | 9 | 85（原 302 项） | 772 / 785 | 63 / 63 | 1,805,824 B |
| `v1.0.5` | 8（修复动态 FD `exec {fd}>file`） | 0（原 302 项）/ 61（深度 200 项） | 772 / 785 | 68 / 68 | 1,805,312 B |
| `v1.0.6` | 8 | 0（全部 502 项，深度 61 → 0；两轮下游 58/61 + 10 模块全修复） | 772 / 785 | 72 / 72 | `1,804,288 B` |
| `v1.0.7` | 8 | 0（908 项与 `--no-inproc` 0 回归；`ls`/`find`/`du` 4.66×–12.91× 提速 + FL-01..FL-15 与 11 组历史问题修复） | —（Windows Conformance 460/490 · Linux 485/490） | 73 / 73 | `1,882,624 B` |
| `v1.0.8` | 8 | 0（908 项与 `--no-inproc` 0 回归；F01–F03 + 20 余组增量审计差异全修复，核心循环提速 1.3%–5.3%） | 772 / 785（Windows CI Conformance 462/490 · Linux 485/490） | 74 / 74 | `1,892,352 B` |
| `v1.0.9` | 8 | 0（908 项 `exact 860→867` 与 `--no-inproc` 0 回归；线性 `diff`/流式 12 工具 + 独立审计 P0/Shell/Applet 全面修复 + 弱侧最高 96× 提速） | —（Windows CI Conformance 462/490 · Linux 485/490 · MCP 38/38） | 77 / 77 | `1,986,560 B` |
| **`v1.0.10`** | **8** | **0（908 项 + 10 个专项扩展套件与 `--no-inproc` 0 回归；`xargs` 预算修复 & `awk`/`jq`/`xargs` 提速最高 411× + gawk 扩展 + 50 余项兼容修复）** | **772 / 785（本地 Conformance 461/490 · CI 462/490 · Linux 485/490 · MCP 38/38）** | **78 / 78** | **`2,038,272 B`** |

详细历轮排查过程见 [history.md](history.md)；v1.0.5 所有剩余差异的脚本、两端原始输出与根因分析见 [remaining-diffs.md](remaining-diffs.md)。

---

## 3. 在另一台设备上继续测试

### 3.1 准备环境

- **通用依赖**：Rust 工具链（`cargo`）、Python 3.10+、真正的 GNU Bash（不要把会自转发的 `flash-sh` 当参照）。
- **Windows**：需要 Git for Windows（默认参照 `C:/Program Files/Git/bin/bash.exe`）；运行 WinSuite 需要 `pwsh`。
- **Linux / WSL**：默认参照 `/bin/bash`，需要 GNU coreutils、grep、sed、gawk、findutils、diffutils。

### 3.2 一键复跑全套件并对比 v1.0.5 基线

**Windows（PowerShell，仓库根目录）：**

```powershell
# 1. 构建 release（或直接指向已下载的 v1.0.5 flash-sh.exe）
cargo +stable-x86_64-pc-windows-gnu build --release --locked --target-dir target/gnu
$exe = 'target/gnu/release/flash-sh.exe'
$ref = 'C:/Program Files/Git/bin/bash.exe'

# 2. 跑 908 项边界差分（all）与禁用进程内加速对照
python -X utf8 tests/compat-edge/run.py $exe --ref $ref --suite all --json target/edge-new.json
python -X utf8 tests/compat-edge/run.py $exe --ref $ref --suite all --modes c --no-inproc --json target/edge-new-noinproc.json

# 3. 与当前 main 908 项基线直接对比（也可与 v1.0.5 历史基线对比）
python -X utf8 tests/compat-edge/diff_baseline.py docs/compat/logs/main/compat-edge-all-diffs.json target/edge-new.json
python -X utf8 tests/compat-edge/diff_baseline.py docs/compat/logs/v1.0.5/compat-edge-all-diffs.json target/edge-new.json
python -X utf8 tests/compat-edge/run.py $exe --ref $ref --suite extended --only deep- --json target/edge-deep.json
python -X utf8 tests/compat-edge/diff_baseline.py docs/compat/logs/v1.0.5/compat-edge-deep-diffs.json target/edge-deep.json

# 4. 其余套件
python -X utf8 tests/compat-edge/standby.py $exe
python -X utf8 tests/jq/run.py $exe
python tests/windows/wintest.py $exe --json target/wintest-new.json
python -X utf8 tests/conformance/run.py $exe --ref $ref --json target/conformance-new.json
pwsh -NoProfile -File winsuite/run.ps1 -FlashSh $exe -NoBench -NoOpen -NoRefScore -OutDir target/winsuite-new
cargo +stable-x86_64-pc-windows-gnu test --release --locked --target-dir target/gnu
```

**Linux / WSL（Bash，仓库根目录）：**

```bash
# 1. 构建与 Rust 单测
cargo build --release --locked
cargo test --release --locked
exe=./target/release/flash-sh

# 2. 跑 908 项边界差分并与当前 Windows main 基线对照（关注跨平台/参照差异）
python3 tests/compat-edge/run.py "$exe" --ref /bin/bash --suite all --json target/edge-linux.json
python3 tests/compat-edge/diff_baseline.py docs/compat/logs/main/compat-edge-all-diffs.json target/edge-linux.json
python3 tests/compat-edge/diff_baseline.py docs/compat/logs/v1.0.5/compat-edge-all-diffs.json target/edge-linux.json
python3 tests/compat-edge/run.py "$exe" --ref /bin/bash --suite extended --only deep- --json target/edge-deep.json
python3 tests/compat-edge/diff_baseline.py docs/compat/logs/v1.0.5/compat-edge-deep-diffs.json target/edge-deep.json
python3 tests/compat-edge/standby.py "$exe"

# 3. Linux 专项套件（Windows 未覆盖的 POSIX 专项）
python3 tests/conformance/run.py "$exe" --ref /bin/bash --json target/conformance-linux.json
python3 tests/jq/run.py "$exe"
bash tests/process/run.sh "$exe"
sh tests/read-fuzz/run.sh "$exe" 250 11 23 135 2026
bash tests/awk-gawk/run.sh "$exe"
bash tests/arith-errors/run.sh "$exe"
```

### 3.3 复现单条差异与新增边界用例

```bash
# 只复现某组或某条用例
python3 tests/compat-edge/run.py "$exe" --suite all --only grammar/parse-incremental --modes c standby --json target/one.json
```

新增用例时请遵循 [tests/compat-edge/README.md](../../tests/compat-edge/README.md) 规范：
1. 保持 `tests/compat-edge/cases.txt`（406 项）不动作为历史基线，把新用例追加到 `tests/compat-edge/extended.txt`（格式 `### group/case-name` + 脚本正文；CLI 用例写成 `### group/case-name -n case.sh`）。
2. 所有写盘用例只能操作当前临时工作目录的相对路径，切勿写入工作目录之外或直接把整份 `.txt` 当脚本运行。
3. 发现新差异后，建议在 Linux GNU Bash 5.2/5.3 与 Git Bash 5.3 双参照下复核，排除单端平台/工具版本差异，再将最小复现固化为 [tests/compat_regressions.rs](../../tests/compat_regressions.rs) 黑盒回归断言。

---

## 4. 下一阶段建议测试与排查方向

按优先级整理，方便在另一台设备直接切入：

1. **Linux / WSL 原生 `v1.0.5` 全量跑分（尚未在本地完成）**
   - 跑完 `compat-edge --suite all`（908 项）+ `--no-inproc` + `conformance` + `process` + `awk-gawk` + `read-fuzz` + `arith-errors`，核对 v1.0.5 相对 v1.0.3 Linux 档案的改进，并把 Linux 脱敏基线补入 `docs/compat/logs/v1.0.5/`。
2. **MCP 适配层冷启动超长命令限制**
   - 详见 [remaining-diffs.md#5-mcp-层已知边界](remaining-diffs.md#5-mcp-层已知边界)：未命中 standby 预热进程时，>32 KiB 命令因走 Windows `-c` 命令行触发 `spawn ENAMETOOLONG`。可排查在冷启动/并发耗尽待命池时改用 stdin `-s` 或临时脚本文件传递。
3. **剩余 8 项基础差异中的可评估项**
   - `grammar/parse-incremental`（多行脚本后续语法错误前已完整命令的增量执行）
   - `scope/alias-parse`（`shopt -s expand_aliases` 解析期展开）
   - `io/read-timeout-subst`（进程替换 `< <(...)` 与 `read -t` 返回 142 而非 1）
   - `test/regex-longest` 与 `tools/grep-leftmost`（POSIX ERE 最左最长匹配，当前 `regex` crate 为 NFA 首分支优先）
   - `io/read-raw-crlf`（Windows 文本换行 CR 剥离策略的取舍）
   - `cli/stdin-read`（`-s` 从 stdin 读脚本时与内部 `read` 共享输入流）
4. **偏门语法与内置工具组合（部分已覆盖，先查 [deep- 续测记录](deep-v1.0.5.md)）**
   - **Trap 与调试钩子**：`DEBUG` / `RETURN` trap、`set -T`（`functrace`）、`set -E` 叠加管道/子 shell/命令替换时的 trap 继承与复位。
   - **高级参数展开与引用变换**：`${var@A}` / `${var@Q}` / `${var@P}` / `${var@K}` / `${var@k}` 在标量、稀疏数组、关联数组上的输出；`${var//pat/rep}` 中 `&`、`\`、换行与 `shopt -s patsub_replacement` / `extglob` 交互；`${!prefix@}` 与 `${!arr[@]}` 边界。
   - **算术溢出与进制边界**：`base#num`（2–64 进制）、八进制前导零（`08` 报错）、`i64::MIN / -1` 与 `i64::MIN % -1`、逗号运算符、嵌套三元表达式、动态数组下标的副作用求值。
   - **动态 FD 与并发进程控制**：`exec {fd}>file` 跨函数/子 shell/管道继承、`exec {fd}<&3`、只读变量作 `{fd}` 目标、重复关闭动态 FD、`coproc`（WinSuite `scope/coproc-basic` 当前不支持）。
   - **内置工具复杂组合**：`sed` 多行模式空间（`N`/`P`/`D`）与保持空间（`h`/`H`/`g`/`G`/`x`）+ 分支标签循环；`awk` 多维数组、`getline var < file`、`close()`、自定义函数递归与 `ORS`/`OFS`/`SUBSEP`；`find -exec ... +` / `-prune` / `-depth`；`xargs -0 -P -I -n -L`；`sort -z` / 多键混合修饰符（`-k1,1nr -k2,2V`）；`diff -u -r -w -B`；`cut --complement` / `--output-delimiter`。
   - **长时/高并发 MCP 压力**：多路并发 standby 进程池、大输出溢写清理、非 UTF-8（GBK/二进制）输出穿透、含空格与特殊符号的 Windows/UNC/中文路径。
