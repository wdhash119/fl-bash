# fl-bash 兼容性测试现状与跨设备续测指南

> 当前最新版本：**`v1.2.3`**（Windows x64 正式版 `flash-sh.exe` SHA-256：`13aa7bfd90e2f5c25567abcd6f8551caf0a350bfcda29f73a4ddab45795fad10`，`3,276,800 B`）；历史基线日志完整保留于 [logs/v1.0.5/](logs/v1.0.5/)（`v1.0.5` 快照）与 [logs/main/](logs/main/)（`v1.0.6` JSON / `v1.0.10` `suite-runs.log` 历史基线快照）。
>
> 本文档及 [logs/main/](logs/main/)、[logs/v1.0.5/](logs/v1.0.5/) 内的脱敏历史基线快照用于记录各阶段兼容性检查结果、剩余已知差异和标准化复跑方法，便于在任意 Windows / Linux / WSL 设备上直接接续测试与对比基线。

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
8. **`v1.1.0`**（正式版，提交 `58c7a4c`，CI 全绿 `50734389965`）解决 `v1.0.10` 上游反馈全部 5 项性能与并发问题，并面向 50 个高频 CLI / Agent 场景完成 6 项专项提速：
   - **`xargs -P` 真并发与动态正则/函数重构**：实现 `xargs -P` / `--max-procs` 真正多线程并发工作池（`-P 0` 上限 256 线程，`xargs -P8` `1,981.7 → 378.3 ms` **5.24×**）与 `find::try_run_cmd_inproc` 线程局部 `OUTBUF` flush；为 `awk` 与 Shell `[[ =~ ]]` 引入零编译 `SimpleRe` 快路径与 2,048 项 O(1) `BoundedReCache`（20k 动态正则提速 **9.05×–14.05×**，1k 复杂正则循环 **6.3×–9.1×**）；重构 `awk` 函数 O(1) 槽位分派与 `LOCAL_BIT` 扁平帧池（`M=1024` 提速 **5.73×**）、定点纯度分析支持 `s = s f()` / `a[k] = a[k] f()` / `s = s sprintf(...)` 原地追加（200k 提速 **13.81×**）以及 `print`/`printf`/`sprintf_into` 零分配快路径（200k 行提速 **2.82×–3.66×**）。
   - **高频 CLI / Agent 场景专项提速**：`sed -n 'A,Bp'`/`'Np'`/`'A,+Np'`/`'A,$p'` SIMD `memchr` 块扫描与普通文件早停（**1.53×**，0.19× GNU）；`base64 -d` 4 字节查表批解码（**1.66×**）与 `tr` 四条无分支/SIMD 热循环（**1.39×–1.51×**，并修复 `tr -cd` 单字符补集边界）；内置 `jq` 对象键驻留（2,048 上限）、无转义字符串与 15 位短整数零分配快路径（**1.41×**）；Shell `${var#pat}`/`${var%pat}` 单 `*` UTF-8 原地 `drain`/`truncate` 快路径（**1.29×**，0.01× Git Bash）。50 个常用场景（49 项有 Git Bash/GNU 对照）全部位于 **0.01×–0.48×**。
   - **全套验证**：零新增依赖，Rust 回归增至 **80/80**，`jq` **181/181**，Windows 专项 **30/30**，Linux 进程测试 **17/17**，standby **5/5**，`compat-edge --suite all` 908 项（`exact: 867`，Dist == Stable 908/908 一致）与 `--no-inproc` 886 项（`exact: 853`）均 **0 回归**，Windows CI Conformance **462/490（94.3%）**，Linux Conformance **485/490（99.0%）**，解压后 MCP 自测 **38/38**，Windows 精简版体积为 **`2,076,672 B`（1.98 MiB）**。
9. **`v1.1.1`**（正式版，提交 `197f2d1`，CI 全绿 `50754624753`）完成三轮深度边界兼容性补齐与高频管道热点优化，Linux Conformance 跃升至 **489/490（99.8%）**：
   - **深度兼容性补齐**：新增 `grep` BRE/ERE/PCRE 反向引用 `\1..\9`（复用 `sed` 迭代堆栈回溯 VM，支持 `-i`/`-v`/`-o`/`-w`/`-x`/`-n`/`-c`/多 `-e`）；新增 `awk` gawk 时间与位运算内建（`systime`/`strftime`/`mktime`/`and`/`or`/`xor`/`compl`/`lshift`/`rshift`）、实时 `ARGV[1..ARGC]` 动态输入流、POSIX 最左最长 `FPAT`/`patsplit` 与 `sub`/`gsub` 非 `&` 前 `\\` 语义对齐；新增 `sed` GNU `r /dev/stdin` / `e` / `s///e` / `R` / `W`（修复 Conformance `p4-defer-sed-r-stdin` 与 `p4-defer-sed-e`）；新增 `diff -s` / `-I RE` / `-c`/`-C N` 上下文格式；新增内置 `jq` 高频数组与字符串过滤器（`sort`/`sort_by`/`group_by`/`unique`/`unique_by`/`reverse`/`min`/`max`/`flatten`/`any`/`all`/`first`/`last`/`nth`/`values`/`ascii_downcase`/`ascii_upcase`/`tonumber`/`startswith`/`endswith`/`ltrimstr`/`rtrimstr`/`split`/`join`/`contains`/`inside`，完整保留 10 项 `UNSUPPORTED` 护栏）；对齐 Bash 5.3 算术语法报错文案。
   - **高频场景性能突破**：`awk split()` `OrdMap` 槽位原地复用 + 单字节/`" "` 快路径（200k **4.02×**，0.14× gawk）；`awk printf`/`sprintf` 借用 `&Val` + 24 字节栈缓冲零分配（200k **2.41×–3.00×**，0.21×–0.35× gawk）及借用键 `a[$k] += x`（**1.18×**）；`sed` 链式字面量多 `-e` 256 KiB 整块 SIMD 乒乓替换（150k **2.53×**，0.09× GNU）、通用多 `-e` 零分配逐行乒乓（**1.55×**）与 `/re/d`/`-n /re/p` 正则过滤快路径（**1.71×–1.84×**）；`sort -t, -kN,Nn` SIMD `memchr_iter` + 15 位无损整数免重析（200k **1.61×–2.15×**，0.26×–0.30× GNU）；`cut -c` ASCII 快路径（**1.58×**，0.09× GNU）、多文件 `head` 复用缓冲及 `jq` 单值就地对象构造（**1.15×**）。官方 `v1.1.0` Dist vs `v1.1.1` Dist 12 项配对 A/B 全部加速 **1.15×–4.02×**（0.09×–0.35× Git Bash）。
   - **全套验证**：零新增依赖，Rust 回归增至 **83/83**，`jq` **181/181**，Windows 专项 **30/30**，Linux 进程测试 **17/17**，standby **5/5**，`compat-edge --suite all` 908 项（`exact: 867`）与 `--no-inproc` 886 项（`exact: 853`）均 **0 回归**，Windows CI Conformance **464/490（94.7%，+2）**（本地 Dist 462/490，+2），Linux Conformance **489/490（99.8%，+4）**，解压后 MCP 自测 **38/38**，Windows 精简版体积为 **`2,131,456 B`（2.03 MiB）**。
10. **`v1.1.2`**（正式版，提交 `06c026d`，CI 全绿 `50983695697`）面向 83 个常见 CLI / Agent 场景开展多轮深度性能挖掘，并集中修复 9 项边界兼容性问题（`compat-edge --suite all` 行为差异由 `10 → 6`、`stderr-presence` 清零）：
    - **全链路常见场景深度加速**：`sed y///` 256 字节 ASCII LUT 整块转换（300k **8.60×**）、分块 `/addr/s///`（**3.00×**）、无捕获定偏 DFA 替换（**1.88×**）与 `s/^//`/`s/$//`/首次字面量快路径（**1.45×–1.55×**）；Shell 进程内纯命令替换 `$(echo/printf/basename/dirname/pwd)`（**5.11×–5.48×**）、零分配多列 `read`（**1.88×**，70.4× Git Bash）、`printf` 栈缓冲快路径（**1.43×**）与 `BASH_REMATCH` 就地复用；`awk` 稠密整数数组（**3.86×**）、`length(toupper/tolower/substr)` 免分配求长与短字面量 `index()` SIMD 扫描（**3.68×–3.77×**）、`push_float_fixed_fast`（**2.78×**）、`split()`（**1.42×**）、`with_expr_str`/`SimpleRe`（**1.39×–1.43×**）及延迟 `get_field` + 零克隆 `a[$1]=$2` 哈希连接（**1.24×**）；`grep -o` 整块流式匹配（**1.80×**）、`fold` 与 UTF-8 `cut -c` 分块批处理（**1.82×**）、`sort` 32 字节内联双键并行排序（**1.40×**）以及 `jq` 叶子过滤器/就地更新优化（**1.10×–1.16×**）。
    - **9 项边界兼容性修复**：全工具链（`[[ =~ ]]`/`grep`/`awk`/`sed`）共享 `expand_posix_alts` 实现 POSIX ERE 最左最长分支选择（修复 `test/regex-longest`、`tools/grep-leftmost` 及 `module-awk-sed` 全部 2 项差异 -> **16/16 exact**）；修复 `read` 只读变量无 `read: ` 前缀与非末尾退出码 `2`（`vars/readonly-read`）；新增未闭合 here-doc EOF 警告（`parse/noexec-heredoc`）；`< <(cmd)` 切换为实时 OS 管道流式传输（`io/read-timeout-subst`）；修复 `awk -0.0` 负号保留与 `gsub`/`gensub` 空匹配规则。
    - **全套验证**：零新增依赖，Rust 回归增至 **85/85**，`jq` **181/181**，Windows 专项 **30/30**，Linux 进程测试 **17/17**，standby **5/5**，`module-awk-sed` **16/16 exact**，`compat-edge --suite all` 908 项（`exact: 867 → 872` **+5**，`stderr-presence: 1 → 0`，`behavior: 10 → 6`）与 `--no-inproc` 886 项（`exact: 853 → 857` **+4**）均 **0 回归**，Windows CI Conformance **464/490（94.7%）**，Linux Conformance **489/490（99.8%）**，解压后 MCP 自测 **38/38**，Windows 精简版体积为 **`2,209,792 B`（2.11 MiB）**。
11. **`v1.1.3`**（正式版，提交 `127909a`，CI 全绿 `51118429690`）完成 20 个常见高频场景深度提速、外部独立兼容性审计全部 21 项问题修复与 7 大 GNU 参考矩阵深挖（新增 **+1,800** 项 GNU 对照通过）：
    - **常见场景深度加速**：官方 `v1.1.2` Dist vs `v1.1.3` Dist 20 项配对 A/B（5 轮交替中位，0 差异）全部加速，几何平均 **1.61×**、最高 **7.44×**（相对 Git Bash / GNU 快 **2.28×–12.02×**）：`seq -f` 整数/定宽直出（**7.44×**）、`awk asort`/`gensub`（**1.94×–3.33×**）、`od -tx1` 查表分块（**2.48×**）、`grep -C` 整块跳转（**1.41×–1.77×**）、Shell `${s//a/b}`/`^^` 与 `[[ == glob ]]`/`case` 缓存（**1.48×–1.65×**）、`find -exec wc -l` 并行（**1.62×**）、`sed` 多 `-e` 批处理（**1.60×**）、`jq` NDJSON 池化（**1.30×**）及 `wc -lwc`（**1.19×**）。
    - **审计全量修复与 7 矩阵深挖（`11,044/11,315`，+1,800 vs `7047d63`）**：`grep -P` `(?:...)`/`(?=...)`/`(?!...)`/惰性+反引/ASCII `\w` 与 `-P/-E/-G -w` 回溯（**2,490/2,490 = 100.0%**）；`arith-flow` `ArithAbort`/`IntArith`/间接下标透传（`-c` 与 `file` 双模式均 **1,456/1,456 = 100.0%**）；`awk` 重定向 `getline` 与运行期 `ARGV`/`ARGC`（**316/316 = 100.0%**）；`date -f` 批处理/`@comma`/DST（**857/885**）；`join` locale `JoinDelim`/POSIX `isblank`/`--header`/读行乱序与 `seen_unpairable` 时序（**2,028/2,112**，`C`/`C.UTF-8` **100.0%**）；`printf %b` `\c`/逗号小数 locale/`C` `\u`（**926/968**）；`seq -f` 精确十进制/`-0.0`/`inf`（**1,515/1,632**）；及 `sed`/`find`/`diff`/`xargs`/`split`/`sort`/`cut`/`paste`/`jq`/`globstar`/`lastpipe`/`mapfile`/`read` 边界修复。
    - **全套验证**：零新增依赖，Rust 回归增至 **88/88**，`jq` **181/181**，Windows 专项 **30/30**，Linux 进程测试 **17/17**，standby **5/5**，`module-awk-sed` **16/16 exact**，`compat-edge --suite all` 908 项（`exact: 872`）与 `--no-inproc` 886 项（`exact: 857`）均 **0 回归**，Windows CI Conformance **464/490（94.7%）**，Linux Conformance **489/490（99.8%）**，解压后 MCP 自测 **38/38**，Windows 精简版体积为 **`2,271,232 B`（2.17 MiB）**。
12. **`v1.1.4`**（正式版，提交 `4421fd0`，CI 全绿 `51319758597`）清零 `compat-edge` 全部剩余非 Windows 行为差异并达成 Linux Conformance **490/490（100.0%）**，同时完成 11 个 Shell/`grep`/`awk`/`sed` 热点负载深度提速（**1.57×–30.60×**）：
    - **兼容里程碑（Linux Conformance 100.0% & `compat-edge` 非 Windows 行为差异清零）**：顶层脚本、`eval`、`source` 切换为 Bash 逐行逻辑解析执行（修复 `grammar/parse-incremental` 与中段 `set -n`）；实现 `shopt -s expand_aliases`、`alias`/`unalias`/`BASH_ALIASES`（修复 `scope/alias-parse`）；`-s`/stdin 切换为逐行流式执行（修复 `cli/stdin-read` 与 `launch-env/cli-stdin-read-data-on-next-line`，`cli` **22/22 零差异**）；`cmp` locale 感知 EOF 文件名引号修复最后一项 Linux Conformance 差异 `p5-cmp-basic`（**490/490 = 100.0%**）；补齐 `grep -P` 定宽/变宽正负后顾 `(?<=...)`/`(?<!...)` 与 `\t`/`\n`/`\r`、`awk` `PROCINFO["sorted_in"]` 全部 10 种排序及 gawk 精确 `FPAT` 空字段规则、`diff -x`/`-E`/`-Z`/`-p`/`-e`/`-y`/`-W`、`sed l [WIDTH]`、`xargs -I` 保留尾随空格与 `declare -a/-A='(...)'`。
    - **11 项热点负载深度提速（官方 `v1.1.3` Dist vs `v1.1.4` Dist 5 轮交替配对中位数，0 差异；7 项核心护栏负载 `0.94×–1.05×` 零回退）**：`grep -P` SIMD 必含字面量预筛 + TLS VM 帧池 + 整块/并行 `-c`（22 MB `669.7 → 21.9 ms`，**30.60×**）；Shell 只读 `set_pipestatus` 避免子 shell 深拷贝大环境变量表（**8.21×**）；`awk` 缓存 `FPAT` + 快速 CSV `memchr` 扫描（**6.35×**）、正则 `FS` 256 字节 LUT 跳转（**6.19×**）、`match` 3 参数零分配复用 `OrdMap`/`CaptureLocations`（**5.91×**）与 `forin_hint` 直读索引（**1.57×**）；融合单遍 `**/PAT` `globstar`（**5.48×**）；`sed` SIMD `A,Bd` 整块跳删（**4.08×**）与 UTF-8 首字节 256 项自同步分块 `y///`（**2.58×**）；快路径 `$(wc -l < file)`（**1.93×**）与零分配 `IFS=.. read`（**1.92×**）。
    - **全套验证**：零新增依赖，Rust 回归增至 **89/89**（48 单元 + 41 黑盒，0 告警），`jq` **181/181**，Windows 专项 **30/30**，Linux 进程测试 **17/17**，standby **5/5**，`module-awk-sed` **16/16 exact**，`compat-edge --suite all` 908 项（`cli` **22/22 零差异**，`file` 2 项、`c`/`standby`/`--no-inproc` 3 项均为 Windows 专属差异，非 Windows 行为差异 **0**），Windows CI Conformance **465/490（94.9%，+1）**，Linux Conformance **490/490（100.0%，+1）**，解压后 MCP 自测 **38/38**，Windows 精简版体积为 **`2,321,408 B`（2.21 MiB）**。
13. **`v1.1.5`**（正式版，提交 `5ea0871`，CI 全绿 `51492309071`）历经 5 轮实测深度性能挖掘与兼容性补齐，在保持 Linux Conformance **490/490（100.0%）** 与 `compat-edge` 非 Windows 行为差异清零的前提下，32 项针对性负载相对 `v1.1.4` Dist 加速 **1.11×–95.50×**（5 项核心护栏负载 `0.97×–1.01×` 零回退）：
    - **兼容补齐与修复**：修复索引数组复合赋值缺失花括号展开（`a=({1..20000})`）、`shopt -s expand_aliases` 下 `type`/`command -v/-V` 别名解析、`declare -A` 混合下标报错与负长度数组切片报错；新增 `awk` `switch`/`case`/`default`/`@fn()`/`typeof`/`%n$`/`IGNORECASE` 比较/`getline` `ERRNO`、`grep -P` `\K`/`\Q..\E`/`\xHH`/`-f -`、`sed` 替换 `\xHH`/`\a`/`\f`/`\v`、`jq -R`/`-S`/`--slurpfile`/`--rawfile`、`diff --suppress-common-lines`/`--left-column`/`-F`、`cp --parents`、`find -printf %T` `TZ` 与 `env -C`。
    - **5 轮热点深度提速（官方 `v1.1.4` Dist vs `v1.1.5` Dist 5 次串行配对中位数，37/37 输出零差异）**：`shuf -i -n` 稀疏蓄水池采样（**95.50×**）；`awk` 正则 `RS` 流式缓存（**92.16×**）、`patsplit`（**6.15×**）、4 参 `split`（**4.57×**）、`gsub` LUT（**3.04×**）、`gensub`（**1.76×**）、`sorted_in`/`asort`/`fixed_cap2` `match`/用户函数（**1.11×–1.37×**）；Shell 零系统调用 `read <<<` / `read <<`（**8.92×–17.15×**）、数组切片（**3.30×**）、零分配 `printf -v`（**2.32×**）、`ArithFor` 预编译（**1.63×**）、`${x##*/}` 栈缓冲赋值（**1.62×**）、`declare -A` 算术下标直读（**1.46×**）、`[[ =~ ]]` 与通配符 `${x//glob/}`（**1.39×**）、函数 `POS_POOL` 与 SIMD `mapfile`（**1.21×–1.26×**）；并行递归 `diff -rq`（**4.63×**）；SWAR `wc -L`（**3.75×**）与 `cat -n/-A`（**2.06×–2.21×**）；`sed` 大小写替换与双捕获 DFA（**1.40×–2.44×**）；`jq` 零克隆 `to_entries`/`from_entries` 与借用键 `sort_by`（**1.11×–1.30×**）。
    - **全套验证**：零新增依赖，Rust 回归增至 **90/90**（48 单元 + 42 黑盒，0 Rust 告警），`jq` **181/181**，Windows 专项 **30/30**，Linux 进程测试 **17/17**，standby **5/5**，`module-awk-sed` **16/16 exact**，`compat-edge --suite all` 908 项（`cli` **22/22 零差异**，非 Windows 行为差异 **0**）与 `--no-inproc` 886 项均 **0 回归**，Windows CI Conformance **465/490（94.9%）**，Linux Conformance **490/490（100.0%）**，解压后 MCP 自测 **38/38**，Windows 精简版体积为 **`2,429,952 B`（2.32 MiB）**。
14. **`v1.1.6`**（正式版，提交 `0b1f8b5`，CI 全绿 `51618750295`）历经 7 轮实测深度性能挖掘与 280 项额外 Bash/GNU 边界兼容探测，在保持 Linux Conformance **490/490（100.0%）** 与 `compat-edge` 非 Windows 行为差异清零的前提下，40 项针对性负载相对 `v1.1.5` Dist 加速 **1.07×–87.59×**（5 项核心护栏负载 `0.95×–1.01×` 持平）：
    - **兼容与缓存修复**：修复负数前导零花括号序列展开（`echo {-03..2}`）、`declare -u`/`-l` 原地 `+=` 拼接大小写语义与快速变量写 `PATH` 缓存失效守卫；升级 `CmdCache` 为 `Option<PathBuf>` 修复 `path_first`（`jq`）未命中 `PATH` 重复探测黑洞。
    - **7 轮热点深度提速（官方 `v1.1.5` Dist vs `v1.1.6` Dist 5 次串行配对中位数，45/45 输出零差异）**：2–8 段内存零管道/零线程流水线融合（`jq` **87.59×**、5 段链 **18.17×**、`sed` **12.12×**、3 段链 **11.54×**、`awk` **9.14×**、`head`/`base64`/`grep`/`cut`/`tr`/`wc`/`tail` **6.22×–8.14×**）与 `$(cat file)` 直读（**2.00×**）；Shell 8 寄存器算术循环 VM（**5.55×**）、标量原地 `+=`（**4.55×**）、零分配 `[ ]`/`[[ ]]`（**1.79×–3.16×**）、栈缓冲 `${x//pat/rep}` 与 `${#var}`（**1.38×–1.91×**）、惰性局部帧函数与 `AMap::get_mut` 关联数组（**1.75×–1.78×**）；`sed` ASCII 类 LUT（**4.18×**）与免正则捕获多 `-e` 乒乓管线（**1.64×–2.41×**）；`awk` SIMD 空白 `FS`（**1.97×**）、免正则 `gensub`（**1.83×**）、`sprintf` 预编译缓存（**1.47×**）与惰性 `$0`/原地 `gsub`（**1.42×**）；`grep -i`/`-iw`/`-w`/`-F -f` 整块 SIMD（**1.41×–1.81×**）；`sort -V` 16B 寄存器并行排序（**2.14×**）、`diff` 对齐行短路（**1.10×**）及 `jq` 4 槽内联 `JObj`/流式投影/原地更新/融合 `map|add`（**1.20×–1.52×**）。
    - **全套验证**：零新增依赖，Rust 回归增至 **97/97**（48 单元 + 49 黑盒，0 Rust 告警），`jq` **181/181**，Windows 专项 **30/30**，Linux 进程测试 **17/17**，standby **5/5**，`module-awk-sed` **16/16 exact**，`compat-edge --suite all` 908 项（`cli` **22/22 零差异**，非 Windows 行为差异 **0**）与 `--no-inproc` 886 项均 **0 回归**，Windows CI Conformance **465/490（94.9%）**，Linux Conformance **490/490（100.0%）**，解压后 MCP 自测 **38/38**，Windows 精简版体积为 **`2,533,888 B`（2.42 MiB）**。
15. **`v1.1.7`**（正式版，提交 `3d8effc`）聚焦 Windows 进程树与控制台隔离、无损可逆原始字节透传、Windows CP936 路径严格解码、正则与 `awk`/`sed`/`grep` 兼容性修复以及 AVX2 `base64` 加速：
    - **Windows 进程树与无黑框隔离（#13、PR #18）**：统一 `CreateProcessW` + `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` + `PROC_THREAD_ATTRIBUTE_JOB_LIST`（`CREATE_SUSPENDED` 原子入组回退）与前台子孙整树回收（新增 `tests/windows/job_control.py` **35/35**）；无控制台时自动附加 `CREATE_NO_WINDOW`，并通过 `kernel32::FreeConsole()` + `GetStartupInfoW(SW_HIDE)` 保护在零 `user32.dll` 依赖下兼顾去黑框、ConPTY、共享终端与 `CTRL_C_EVENT`/`CTRL_BREAK_EVENT`。
    - **可逆原始字节隧道与 CP936 路径解码（#15、#16、dsh-flash-presets #165/#166）**：引入 `U+10FF7F` 前缀转义实现双射原始字节编解码，彻底消除合法 `U+10FF80`（`f4 8f be 80`）与原始 `0x80` 碰撞；在 Windows 文件系统边界按活动非 UTF-8 码页（`MultiByteToWideChar` + `MB_ERR_INVALID_CHARS`）严格解码 CP936 原始路径字节，保留变量/管道原始字节且不改写合法 UTF-8（`engine-regress.mjs` **21/21**、`fl-bash-extra.mjs` **9/9**）。
    - **正则与工具修复（#17、PR #19）**：全链路正则移除 `[!a]`/`[!]` 误取反、修复 `grep -F` 多模式最长匹配与 `-wF` 同起点短词回退、补齐 `awk` 与 `sed` `[...]` 内外 GNU 转义及 `[a\]` 解析、支持 `-lc`/`-ilc` 组合选项与 `x86_64` AVX2 `base64` 编码加速。
    - **全套验证**：零新增外部 crate，Rust 回归增至 **112/112**（59 单元 + 53 黑盒，0 Rust 告警），`jq` **181/181**，`wintest.py` **30/30**，`job_control.py` **35/35**，`engine-regress.mjs` **21/21**，`fl-bash-extra.mjs` **9/9**，standby **5/5**，`module-awk-sed` **16/16 exact**，`compat-edge --suite all` 908 项 0 回归，解压后 MCP 自测 **38/38**，Windows 精简版体积为 **`2,546,176 B`（2.43 MiB）**。
16. **`v1.1.8`**（正式版）完成 13 轮深度语法/语义挖掘与高频场景性能优化，并集中闭环 Issue #20（全部 9 项 Bug）、#21（`FLASH_SH_KEEP_DESCENDANTS=1` 脚本/单命令级支持与文档）与 #22（路径列表与严格环境变量路径转换 + `MSYS_NO_PATHCONV=1`/`MSYS2_ARG_CONV_EXCL` + 7 项高频特性 + CRLF 文档说明）：
    - **Issue #20/#21/#22 闭环**：Windows 零后台线程跨进程软信号通道使 `kill`/`timeout` 正常触发 `TERM`/`EXIT` trap；管道 `stderr` 写前立即 flush；`xargs` 保留非 UTF-8 原始字节；修复 `declare -A m=([a b]=1)`、`sed` `a`/`i`/`c` `\xHH`、`awk` `\xHH` UTF-8 序列合并与自定义 `PROCINFO["sorted_in"]` 函数、内置 `expand` 及按目标时间戳计算本地 DST 偏移；新增 `/dev/stdin`/`/dev/stdout`/`/dev/stderr`/`/dev/fd/N` 文件参数、`tail -f`/`-F`、`find -newermt`/`-newerXY`/`-perm`/`-readable`/`-writable`/`-executable`、Windows `/bin/*` & `/usr/bin/*` 回退映射、`date -d` 英文月名/RFC 2822、`ls --full-time`/`--time-style` 及冒号路径列表转换与 `MSYS_NO_PATHCONV=1`。
    - **13 轮深度兼容修复与热点加速**：修复涵盖 `[[ ... ]]` 词内 `]]`、`posix_alts` 捕获组编号、`LC_ALL=C` 字节模式、`glob`/`extglob`/`globskipdots`/`globstar`、`declare -c`、nameref、复合 `DEBUG` trap、`jq` 字符串插值与切片赋值/更新、以及 20 余个内置 Applet 边界缺陷；同步落地 `jq` 流式聚合与剪枝（最高 **3.42×**）、`awk` 256 KiB 分块预筛与零分列直出（最高 **2.66×**）、`grep` `MultiLit` SIMD（最高 **1.48×**）、`xargs` 进程内直调与 `< <(cmd)` 零拷贝管道。
    - **全套验证**：合并 PR #23/#24 审计修复（`env` 清除 `FLASH_SH_APPLET` 与有效环境表标志、`sed y///` 纯字面分隔、`sed e` 继承导出环境变量及 `awk`/`find`/`xargs` 原始字节透传），零新增外部 crate，Rust 回归增至 **136/136**（60 单元 + 76 黑盒，0 Rust 告警），`jq` **181/181**，`wintest.py` **30/30**，`job_control.py` **35/35**，standby **5/5**，`module-awk-sed` **16/16 exact**，`compat-edge --suite all` 908 项 0 回归，解压后 MCP 自测 **38/38**，Windows 精简版体积为 **`2,818,560 B`（2.69 MiB）**。
17. **`v1.1.9`**（正式版）完成 6 轮深度兼容性扩展与高频常见场景性能深挖，新增内置 GNU `readlink` Applet 与大批 `jq` 1.7 语言/标准库特性，并在全部 6 轮定向配对 A/B 测试中持续录得 **1.21×–1.65×** 几何平均提速（核心护栏零回退）：
    - **兼容性扩展与修复**：新增内置 GNU `readlink`（`-f`/`-e`/`-m`/`-n`/`-q`/`-s`/`-v`/`-z` + 进程内无状态快路径与 `$(readlink ...)` 免派生）；内置 `jq` 大幅补齐 1.7 能力（`--indent`/`--tab`/`--args`/`--jsonargs`/`$ARGS`、`try-catch`/`error`、`foreach`/`label`/`break`、解构 `as`、`halt`/`halt_error`、正则族 `test`/`match`/`capture`/`sub`/`gsub`/`scan`/`splits`/2 参 `split`、路径族 `paths`/`leaf_paths`/`getpath`/`setpath`/`delpaths`/`walk`/`pick`、`map_values`/`IN`/`INDEX`/`JOIN`/`env`/`debug`/`stderr`/`input`/`inputs`/`tostream`/`fromstream`/`builtins`/`tojson`/`fromjson`/`in`/`index`/`rindex`/`indices`/`transpose`/`explode`/`implode`/`utf8bytelength`/`bsearch`/`combinations`/`repeat`/`skip`/`limit`/`isempty`/`first`/`last`/`nth`/`range`/`while`/`until`/`any/2`/`all/2`/`add/1`/`recurse`/`trim` 系列、纯 Rust UTC 日期族与完整数学函数族），并修复 `extract_top_fields_eq` 回退误判；修复 `process_subst` 可写临时目录回退、`GLOBIGNORE` `FNM_PATHNAME`、`expand` `LC_ALL=C`、`grep` 重复交替子组（修复 gawk CSV `FPAT`）、`awk` `typeof` `"untyped"` vs `"unassigned"` 与 `isarray()`。
    - **6 轮高频场景提速（官方 `v1.1.8` Dist vs `v1.1.9` Dist 交替配对，100% SHA-256 一致）**：`sed -E` 锚定分隔符捕获（**3.37×**）；`awk` 模式直出/去重/分组聚合/标量聚合/`NR`&`FNR` 过滤输出（**1.24×–2.38×**）；Shell 默认 `IFS` `[ ... ]`（**1.98×**）与 `printf -v`（**1.64×**）、栈缓冲参数展开（**1.12×–1.19×**）与关联/索引数组算术原地写（**1.04×–1.09×**）；`jq` 正则缓存（**11.96×**）、`unique_by|len`/`sort_by|[:K]`（**2.50×–2.58×**）、`to_entries`（**2.18×**）、`.+{...}`（**2.15×**）、`map_values(.+1)`（**1.75×**）、`|=` 文本更新（**1.68×–1.71×**）、`.tags|map`（**1.69×**）、`group_by+agg`/`ObjProj`/`StrInterp`/`StrPred`/`@csv`/`@tsv`/`FieldLen`（**1.13×–1.28×**）；`sort -f` SWAR `FoldRec`（**1.54×–1.83×**）、`uniq -c/-ic`（**1.39×–1.70×**）、`tr -s` SIMD（**1.40×**）、`expand`（**1.29×**）、`cut -f N-`/`--complement`（**1.20×–1.21×**）、AVX2 `base64 -d`（**1.15×**）及 `diff -y/-i/-w`/`paste`/`split -l`/`sort -n/-m/-c/-h`（**1.01×–1.14×**）。
    - **全套验证**：零新增外部 crate，Rust 回归增至 **144/144**（62 单元 + 82 黑盒，0 Rust 告警），`jq` **181/181**，`wintest.py` **30/30**，`job_control.py` **35/35**，standby **5/5**，`module-awk-sed` **16/16 exact**，`compat-edge --suite all` 908 项（2,680 次比较）与 `--no-inproc` 886 项相对 `v1.1.8` 基线均 **0 回归**，解压后 MCP 自测 **38/38**，Windows 精简版体积为 **`3,047,936 B`（2.91 MiB）**。
18. **`v1.2.0`**（正式版）完成 6 轮深度兼容性补齐与高频工作负载性能优化，新增 12 项 Bash 5.3 / GNU `readlink` / `jq` 1.7 CLI 与标准库兼容特性，并在 6 轮共 78 项定向负载的独占交替配对 A/B 基准中录得每轮 **1.58×–2.47×** 几何平均提速（最高 **5.79×**，核心护栏零回退）：
    - **兼容性扩展与修复**：`printf '%()T'` 空格式默认 `%X`（对齐 Bash 5.3）；`readlink -n` 多参数 stderr 警告（对齐 GNU coreutils）；内置 `jq` 新增 5 项常用 1.7 CLI 参数（`-f`/`--from-file`、`-M`/`--monochrome-output`、`--unbuffered`、`--raw-output0`、`-a`/`--ascii-output`）以及 `path(expr)`、`@urid`、`trimstr(s)`、`toboolean`、路径表达式 `..`/`recurse`/类型选择器/`if-then-else`；修复 `awk` 聚合快路径 EOF `RT` 保存与空过滤数组提升守卫。
    - **6 轮高频场景提速（官方 `v1.1.9` Dist vs `v1.2.0` Dist 独占交替配对，100% SHA-256 一致）**：`jq -R` CSV→选滤/对象/TSV（**3.36×–5.79×**）、`.tags |= map(upcase)`（**3.32×**）、`select | del`（**3.20×**）、`-s` 条件过滤 `group_by`/`sort_by`/`unique_by`/`max_by`/`add`/`avg`/`length`/`[-1]`（**1.43×–3.19×**）、`select(.tags|len>1)`（**2.16×–2.97×**）、`to_entries[]`（**2.39×**）、`.tags|join`（**2.31×**）、`.+{ntags/dbl}`（**2.20×–2.24×**）与投影/插值/迭代（**1.14×–1.71×**）；`awk` 融合改写/`split`/`gsub`/分组极值/列运算/正则条件/哈希连接/条件标量与分组聚合（**1.34×–3.31×**）；`sed` 锚定 2/3 捕获含 `(.*)`、单类/3 类全局捕获与同长原地补丁（**1.22×–3.03×**）；Shell `for` 数组寄存器 VM & `a+=($i)`（**2.09×**）、`while read` 64 KiB 分块（**1.71×**）、`m[$k]="v$i"`/`a+=("v$i")`（**1.25×–1.47×**）与 `case` 预编译分发（**1.20×**）；`grep` 共享前缀 4096 模式 `CommonPrefix`（**1.17×**）、`wc -m` 单遍 SWAR（**1.16×**）及 `fold` 有界 SIMD Tab 跳转（**1.13×–1.14×**）。
    - **全套验证**：零新增外部 crate，Rust 回归增至 **151/151**（63 单元 + 88 黑盒，0 Rust 告警），`jq` **181/181**，`wintest.py` **30/30**，`job_control.py` **35/35**，standby **5/5**，`module-awk-sed` **16/16 exact**，`compat-edge --suite all` 908 项（2,680 次比较）与 `--no-inproc` 886 项相对 `v1.1.9` 基线均 **0 回归**，解压后 MCP 自测 **38/38**，Windows 精简版体积为 **`3,219,456 B`（3.07 MiB）**。
19. **`v1.2.1`**（正式版）集中闭环公开 Issue **#27**、**#28** 的数据安全、作用域重定向、fd 继承、输出进程替换及内置工具兼容性缺陷，并落地 Issue **#25** 的纯静态默认拒绝只读分析与 AST 检查 CLI：
    - **Issue #27 & #28 闭环**：`cp`/`mv`/`ln` 引入同级临时暂存与失败回滚机制（消除 `ln -f`、Windows 锁文件覆盖、`cp -b`/`mv -b` 备份冲突、跨设备误回退及 `cp -b -T` 覆盖目录等全部 P0 丢文件风险），补齐 `dir/.` 路径语义与 Windows `ls /dev/null`；Shell 以版本化 `Shell::exec_ver` + `RareShell::exec_ops` 替代 TLS `EXEC_IO`，完整修复 `exec` 重定向跨作用域丢失与单语句函数临时重定向泄漏；补齐自调用子进程 `fd >= 3` 继承（Windows `HANDLE_LIST` + Unix 异步信号安全纯栈 `pre_exec`）、`ERR` trap 去重与作用域保护、`${!#}`、`source /dev/stdin` / `/dev/fd/N`、重定向按序写当前 fd 2 与实时管道输出进程替换 `N> >(cmd)` + `wait $!`；补齐 `grep`/`sed` `{,n}`、`sort -k1,1.3`、`sed '$a\'`、`awk` `printf` 千分位 `'`、`tail -f`/`-F` 管道行为及 `date -d` 12 小时制 `am`/`pm`。
    - **Issue #25 静态只读分析（`src/check.rs`）**：新增 `--check=read-only [--json]`（`0` 允许 / `1` 拒绝 / `2` 语法或参数错误）与 `--inspect`（结构化 JSON AST 摘要），复用真实 `flash-sh` 解析器、零执行且不加载 `BASH_ENV`；明确拒绝 `--check=workspace-write`（退出码 `2`）并在 `SECURITY.md` 标明其为建议性静态分类器而非 OS 沙箱。
    - **全套验证**：零新增外部 crate，Rust 回归增至 **155/155**（64 单元 + 91 黑盒，0 Rust 告警），`jq` **181/181**，`wintest.py` **30/30**，`job_control.py` **35/35**，standby **5/5**，`module-awk-sed` **16/16 exact**，`compat-edge --suite all` 908 项（2,680 次比较）相对 `v1.2.0` 基线 **0 回归**，解压后 MCP 自测 **38/38**，Windows 精简版体积为 **`3,270,144 B`（3.12 MiB）**。
20. **`v1.2.2`**（正式版）修复公开 Issue **#29**（Windows 下 `ln -s` 相对路径与 `ln -sr` 将 `/` 原样写入 NTFS reparse point 导致符号链接不可读）：
    - **Issue #29 修复**：在 Windows `make_symlink` 中以 UTF-16 无损将 `/` 转为 `\`，修正 `ln -s`/`ln -sr` 目标路径计算与跨盘符 `ln -sr` 原生绝对路径回退，并在 `cp -P`/`-a` 与 `ln -s` 中保留悬空目录符号链接类型提示；`-v` 展示与 `readlink` 输出仍保持 POSIX `/` 语义不变。
    - **全套验证**：零新增外部 crate，Rust 回归增至 **157/157**（65 单元 + 92 黑盒，0 Rust 告警，Windows CI 真机校验 NTFS reparse point 读取），`jq` **181/181**，`wintest.py` **30/30**，`job_control.py` **35/35**，standby **5/5**，`module-awk-sed` **16/16 exact**，解压后 MCP 自测 **38/38**，Windows 精简版体积为 **`3,271,168 B`（3.12 MiB）**。
21. **`v1.2.3`**（正式版）集中修复公开 Issue **#30** 全部 10 项（含评论补充项）与 6 项同类延伸审计问题：
    - **Issue #30 与同类审计修复**：`path::resolve("")` 按 POSIX 4.13 返回空路径并护卫单参 `ln`（彻底消除 `rm -rf ""` 误删当前目录风险，且空路径在 `mkdir`/`cat`/`ls`/`cp`/`mv`/`ln` 均正确报错）；`cp -b`/`mv -b` 拒绝递归删除非空已有备份目录、`-S`/`--suffix` 隐含开启备份（除非显式 `--backup=none`）并补齐 `cp --remove-destination`、`SIMPLE_BACKUP_SUFFIX` 与 `VERSION_CONTROL`；`cat` 与 `grep`（普通/格式化/stdin/递归/并行）检测输入输出自追加环路；Shell 执行层重构为单所有权 `&mut Io` + `temp_saved` 临时重定向回滚，完整修复作用域 `exec` 重定向、函数/`EXIT` trap 内 `exec > >(cmd)` 等待死锁、`command exec` 持久性及 `set -o posix` 特殊内建临时赋值/重定向语义；修复 Windows `cp /dev/null`、`test`/`[[` 对 `/dev/*` 与 `/dev/fd/N` 及 `-t N`、Windows 仅大小写目录重命名（`mv foo FOO`）、`ls -l` 正斜杠符号链接展示以及全链路（`resolve`/`rm`/`find`/`cp -r`/`ls`/`du`/`grep -r`/`diff -r`）的 `\\?\` 尾随空格/点文件名保留；修复 `tail -F` 单/多文件含 `-` 前置拒绝与 `tail -n0/-c0 -f` 管道 EOF、`date -d` ASCII 字节 `am`/`pm` 判别防止 UTF-8 边界 panic，以及 `type -a`/`which -a` 在被遮蔽的 `PATH` 命中前列出激活的内置 Applet 与自解释器。
    - **全套验证**：零新增外部 crate，Rust 回归增至 **159/159**（65 单元 + 94 黑盒，0 Rust 告警），`jq` **181/181**，`wintest.py` **30/30**，`job_control.py` **35/35**，standby **5/5**，`module-awk-sed` **16/16 exact**，`compat-edge --suite all` 908 项（2,680 次比较）**0 回归**，解压后 MCP 自测 **38/38**，Windows 精简版体积为 **`3,276,800 B`（3.12 MiB）**。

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
| `v1.0.10` | 8 | 0（908 项 + 10 个专项扩展套件与 `--no-inproc` 0 回归；`xargs` 预算修复 & `awk`/`jq`/`xargs` 提速最高 411× + gawk 扩展 + 50 余项兼容修复） | 772 / 785（本地 Conformance 461/490 · CI 462/490 · Linux 485/490 · MCP 38/38） | 78 / 78 | `2,038,272 B` |
| `v1.1.0` | 8 | 0（908 项与 `--no-inproc` 0 回归；`xargs -P` 真并发 + `awk`/Shell 动态正则/函数/输出提速最高 14.05× + `sed`/`tr`/`base64`/`jq`/参数展开 6 项常用场景提速） | —（Windows CI Conformance 462/490 · Linux 485/490 · MCP 38/38） | 80 / 80 | `2,076,672 B` |
| `v1.1.1` | 8 | 0（908 项与 `--no-inproc` 0 回归；`grep` 反向引用/`awk` 时间与位运算+动态 `ARGV`/`sed` GNU `r`/`e`/`s///e`/`R`/`W`/`diff -s`/`-I`/`-c`/内置 `jq` 扩展 + `awk`/`sed`/`sort`/`cut`/`jq` 1.15×–4.02× 提速） | —（Windows CI Conformance 464/490 · Linux 489/490 · MCP 38/38） | 83 / 83 | `2,131,456 B` |
| `v1.1.2` | 4（+5 修复） | 0（908 项 `exact 867→872`、`stderr-presence 1→0`、`module-awk-sed 16/16` 全过；全工具链 POSIX ERE 最左最长/`read` 只读/heredoc EOF 警告/`< <(cmd)` 实时管道/`awk -0.0`&空匹配 + 34 项高频场景最高 8.60× 提速） | —（Windows CI Conformance 464/490 · Linux 489/490 · MCP 38/38） | 85 / 85 | `2,209,792 B` |
| `v1.1.3` | 4 | 0（908 项与 `--no-inproc` 0 回归；外部审计 21 项全修复 + 7 大 GNU 矩阵深挖 +1,800 通过，`grep`/`arith-flow`/`awk-argv` 达 100% + 20 项常见场景几何平均 1.61×、最高 7.44× 提速） | —（Windows CI Conformance 464/490 · Linux 489/490 · MCP 38/38） | 88 / 88 | `2,271,232 B` |
| `v1.1.4` | 1（仅 Windows `io/read-raw-crlf`，非 Windows 0） | 0（908 项 `cli` 22/22 零差异、非 Windows 行为差异清零；逐行增量解析/`alias`/`-s` 流式/`cmp` locale EOF/`grep -P` 后顾/`awk PROCINFO`&精确 `FPAT`/`diff -x -E -Z -p -e -y -W` + 11 项热点负载 1.57×–30.60× 提速） | —（Windows CI Conformance 465/490 · Linux 490/490 100% · MCP 38/38） | 89 / 89 | `2,321,408 B` |
| `v1.1.5` | 1（仅 Windows `io/read-raw-crlf`，非 Windows 0） | 0（908 项 `cli` 22/22 零差异、非 Windows 行为差异 0；数组花括号展开/`type` 别名/`awk switch`&`@fn()`&`typeof`/`grep -P \K`/`jq -R -S`/`diff -F`/`cp --parents`/`env -C` + 5 轮 32 项热点负载 1.11×–95.50× 提速，5 项护栏 0.97×–1.01×） | —（Windows CI Conformance 465/490 · Linux 490/490 100% · MCP 38/38） | 90 / 90 | `2,429,952 B` |
| `v1.1.6` | 1（仅 Windows `io/read-raw-crlf`，非 Windows 0） | 0（908 项 `cli` 22/22 零差异、非 Windows 行为差异 0；负数零填充花括号展开/`path_first` 负缓存 + 7 轮 40 项热点负载 1.07×–87.59× 提速：2–8 段内存流水线/`jq` 87.59×/8 寄存器算术 VM 5.55×/标量原地 `+=` 4.55×/`sed` LUT 4.18×/`[ ]` 3.16×/`sort -V` 2.14×/`awk`&`grep`&`jq` 1.20×–1.97×，5 项护栏 0.95×–1.01×） | —（Windows CI Conformance 465/490 · Linux 490/490 100% · MCP 38/38） | 97 / 97 | `2,533,888 B` |
| `v1.1.7` | 1（仅 Windows `io/read-raw-crlf`，非 Windows 0） | 0（Windows `CreateProcessW` 句柄白名单/Job 树回收 `job_control.py` 35/35 + 无黑框去窗/`SW_HIDE` 保护；可逆 `U+10FF7F` 原始字节隧道 + Windows CP936 路径严格解码 `engine-regress` 21/21 & `fl-bash-extra` 9/9；正则 `[!a]`/`grep -F` 最长匹配/`awk`&`sed` `[...]` 转义 + `-lc` 组合选项 & AVX2 `base64` 编码） | —（`wintest` 30/30 · `job_control` 35/35 · `engine-regress` 21/21 · `fl-bash-extra` 9/9 · MCP 38/38） | 112 / 112 | `2,546,176 B` |
| `v1.1.8` | 1（仅 Windows `io/read-raw-crlf`，非 Windows 0） | 0（PR #23/#24 + 13 轮深度语法与性能优化 + Issue #20 全部 9 项/#21 脚本级 `FLASH_SH_KEEP_DESCENDANTS=1`/#22 路径列表与 `MSYS_NO_PATHCONV=1` & 7 项 Git Bash 高频特性：`expand`/`tail -f`/`find -newermt -perm -readable`/`ls --full-time`/`/dev/std*`/`/bin/*`/`date` 英文月名） | —（`wintest` 30/30 · `job_control` 35/35 · `jq` 181/181 · `module-awk-sed` 16/16 · standby 5/5 · MCP 38/38） | 136 / 136 | `2,818,560 B` |
| `v1.1.9` | 1（仅 Windows `io/read-raw-crlf`，非 Windows 0） | 0（6 轮深度兼容与性能挖掘：内置 GNU `readlink`、`jq` 1.7 语言/正则/路径/流/UTC 日期/数学大幅补齐、`process_subst`/`GLOBIGNORE`/`awk isarray&typeof`/`grep FPAT`/`expand -C` 修复 + `sed` 3.37×/`awk` 2.38×/Shell `[ ]` 1.98×/`sort -f` 1.83×/`uniq` 1.70×/`jq` 1.13×–11.96× 全面提速） | —（`wintest` 30/30 · `job_control` 35/35 · `jq` 181/181 · `module-awk-sed` 16/16 · standby 5/5 · MCP 38/38） | 144 / 144 | `3,047,936 B` |
| **`v1.2.0`** | **1（仅 Windows `io/read-raw-crlf`，非 Windows 0）** | **0（6 轮深度兼容与性能挖掘：`printf '%()T'`/`readlink -n`/`jq` `-f -M -a --raw-output0 --unbuffered` + `path()`/`@urid`/`trimstr`/`toboolean`/路径递归与类型选择器 + 78 项负载每轮 1.58×–2.47× 几何平均提速：`jq` 最高 5.79×/`awk` 3.31×/`sed` 3.03×/Shell `for` 2.09× & `read` 1.71×/`grep` 1.17×/`wc -m` 1.16×/`fold` 1.14×）** | **—（`wintest` 30/30 · `job_control` 35/35 · `jq` 181/181 · `module-awk-sed` 16/16 · standby 5/5 · MCP 38/38）** | **151 / 151** | **`3,219,456 B`** |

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

# 3. 与历史基线快照直接对比（logs/main/ 为 v1.0.6 908 项快照，也可与 v1.0.5 历史基线对比）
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

# 2. 跑 908 项边界差分并与历史 Windows 基线快照对照（logs/main/ 为 v1.0.6 快照，关注跨平台/参照差异）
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

> 注：早期 `v1.0.5` 阶段列出的 Linux/WSL 全量跑分（Linux Conformance 已达 490/490 = 100.0%）以及 7 项非 Windows 基础行为差异（`grammar/parse-incremental`、`scope/alias-parse`、`io/read-timeout-subst`、`test/regex-longest`、`tools/grep-leftmost`、`cli/stdin-read` 等）均已在 `v1.0.6`–`v1.1.8` 闭环解决。以下仅保留尚未关闭的已知边界与持续演进方向：

1. **已知边界与设计取舍**
   - **`io/read-raw-crlf`**（Windows 文本换行 CR 剥离策略取舍）：`compat-edge` 908 项中唯一保留的 Windows 专属行为差异（非 Windows 行为差异已清零）。
   - **未实现语法 `coproc`**：WinSuite `scope/coproc-basic` 当前不支持协进程语法（返回 2），如未来需补齐可作为独立特性评估。
   - **MCP 适配层冷启动超长命令限制**：详见 [remaining-diffs.md#5-mcp-层已知边界](remaining-diffs.md#5-mcp-层已知边界)；未命中 standby 预热进程时，>32 KiB 命令因走 Windows `-c` 命令行触发 `spawn ENAMETOOLONG`，需在 JS 适配层侧评估冷启动改走 `-s` / 临时脚本文件。
2. **持续压力与跨平台深化测试**
   - **长时/高并发 `--standby` 与 MCP 压力**：多路并发 standby 进程池、大输出溢写清理、非 UTF-8（GBK/CP936/二进制）穿透与含空格/特殊符号的 Windows/UNC/中文路径回归。
   - **Bash 5.3 与 GNU 工具新边界扩充**：在现有 908 项 `compat-edge` 与 151 项 Rust 回归之外，持续沉淀真实 Agent 场景触发的新组合边界用例（如多维关联数组与 nameref 交互、复杂 trap/子 shell 继承、Windows 进程树与信号隔离等）。
