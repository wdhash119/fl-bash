# fl-bash 兼容性测试演进记录（v1.0.3 → v1.0.5）

> **历史快照（已归档）**：本文记录 `v1.0.3` → `v1.0.5` 早期兼容性排查演进，正文保留历史记录；后续版本演进见 [docs/compat/README.md](README.md)。

本文汇总前期多轮兼容性排查、修复与验证的关键脉络，便于后续测试直接衔接，避免重复排查已经关闭的问题。

---

## Round 0：v1.0.3 全面初检（2026-12-12）

- **测试对象**：`v1.0.3`（提交 `0c31e19`），含 Windows MCP 安装版、本地 Windows GNU 构建、WSL2 Linux 构建。
- **对照环境**：Windows Git Bash 5.3.15；WSL2 Ubuntu Bash 5.2.21 与 Bash 5.3.9。
- **新建基线**：设计并落盘首版 `tests/compat-edge/cases.txt`（256 个 ID，覆盖分词展开、数组、算术、控制流、作用域、文法、I/O、glob、条件、工具、CLI）及 `standby.py`（5 项协议测试）。
- **主要发现**：
  - 256 项边界用例在 Windows 检出 **62 项**行为差异（其中 59 项在 Linux Bash 5.2/5.3 同样复现），含 8 项假成功、16 项文件末态差异。
  - P0 风险集中于：`-n` / `set -n` 未阻止脚本执行、非法 CLI 选项报错后仍继续执行、未引号多词重定向未报 ambiguous redirect 而直接建/写文件、命令替换/后台任务下 `set -e` 失效、`printf >&-` 忽略写入错误。
  - P1 风险集中于：`read -n/-N` UTF-8 截断与短读 EOF、`declare -A` 键值对列表、数组 nameref 与 `declare -g`、空数组切片、`wait -n -p`、`mapfile -C`、以及 `grep -z`/`sed 0,/re/`/`sort -V` 等。
  - 既有套件跨平台核验：Rust 46/46、Windows 专项 30/30、Linux 进程专项 17/17、`jq` 181/181（实测上游 jq 1.8.1 为 177/181）、`awk-gawk` 61/61、`read-fuzz` 1,000/1,000、WinSuite 771/785、Conformance Windows 460/490 / Linux 5.2 487/490 / Linux 5.3 485/490。
  - 确认 `words/unicode` 属 Windows Git Bash 5.3 参照端 UTF-16 代理对缺陷（Linux Bash 5.2/5.3 与 flash-sh 一致）。

## Round 1–2：v1.0.4 修复与 406 项边界验收（2026-12-12）

- **用例扩充**：`cases.txt` 由 256 项扩充至 **406 项**（1,194 次比较/轮），并新增 17 组 Rust 黑盒测试（`tests/compat_regressions.rs`，总单测升至 63/63）。
- **核心修复**：
  - 全面修复 `-n`/选项校验、未引号多词重定向保护（先报错再开文件）、`set -e`/`ERR`/`BASH_SUBSHELL`/`local -`/`declare -g`/稀疏数组/nameref/`wait -np`、`read -n/-N` 按 UTF-8 字符计数、`mapfile` 回调与限量读取，以及 `grep -z/-Z`、`sed 0,/re/`、`sort -V`、`wc`/`head`/`tail` 边界。
- **验收结果（发布 PR #11 → `v1.0.4`，提交 `cc269f8`）**：
  - 406 项边界集行为差异由官方 `v1.0.3` 的 **179 项降至 9 项**（另有 24 项仅 stderr 文本不同，假成功归零）。
  - WinSuite 提升至 **772 / 785**（修复 `coreutils/wc-forms`）。
  - Windows 精简发行版体积降至 **1,805,824 B**（比 v1.0.3 小 8,192 B）。
  - 性能复测记录了数组与版本排序提速，同时如实记录了连续 12 轮管道（+1.1%–1.5%）与混合 standby（+0.9%）的小幅回退。

## Round 3：v1.0.4 扩展边界深测与 MCP 压力排查（2026-12-12 ～ 2026-12-13）

- **用例扩充**：新增 `tests/compat-edge/extended.txt`（**302 项**组合边界用例，引入 `--suite base|extended|all`），总规模达 **708 个 ID、2,084 次比较**。
- **双重参照**：以 Windows Git Bash 5.3.15 与 Ubuntu Bash 5.2.21 双重对照，对比 `v1.0.3` 与 `v1.0.4`，并对 25 个重点用例连续复跑 500 次确认零抖动。
- **主要发现**：
  - 排除 5 项两套 Bash 参照自身分歧的用例后，在 297 项有效扩展用例中检出 **85 项**行为差异（18 项涉及最终文件状态）：
    - **P0**：`set -C`（`noclobber`）下 `&>` / `>&` 仍覆盖已有文件；`lastpipe` 末段的 `exit` / `return` / `break` / `continue` 未阻断后续命令与写入。
    - **P1（v1.0.4 回归）**：关联数组复合赋值以 `[k]+=...` 起头时丢失后续 `[next]=C`（2 项回归用例 `bindings/assoc-following-key`、`bindings/assoc-first-empty`）。
    - **P1**：整数/大小写属性数组（`declare -ai`、`declare -Au`）、`read` 处理 NUL 字节、`base64 -d` 缺填充仍返回 0、`local -I` / `export -n`、`awk` 多字符 `RS`/`RT`、`grep` 多文件上下文分隔符 `--`、`sed -z`、`sort -n` 带 `+` 号、`cut -b` 重叠/邻接区间、`cmp` 退出码等。
  - **MCP 边界实测**：常规序列（中文路径、10 路并发、大输出溢写、超时恢复）全部通过（30/30）；发现冷启动或并发溢出未命中 standby 进程时，约 36 KiB 以上命令会因 Windows `-c` 命令行长度限制报 `spawn ENAMETOOLONG`。

## Round 4：v1.0.5 全部扩展差异清零、动态 FD 与性能/体积优化（2026-12-13）

- **关键提交**：`60739da`（提交 302 项扩展用例）→ `35998b9`（修复 85 项扩展差异 + 实现动态 FD）→ `90f036d`（内核与内置工具性能优化及体积削减）→ `4dd3510`（发布 `v1.0.5`）。
- **兼容性成果**：
  - **扩展集 302 项确认差异：85 → 0**（含 v1.0.4 关联数组回归、`set -C` `&>`/`>&`、`lastpipe` 控制流、属性数组、`read` NUL、`base64 -d` 严格校验等）。
  - **基础集 406 项行为差异：9 → 8**（完整实现 `exec {fd}>file` / `exec {fd}>&-` 动态文件描述符）。
  - Rust 黑盒回归测试增至 22 组（总单测 **68 / 68**）。
- **性能与体积成果**：
  - 256 KiB Windows 匿名管道、`Value::Int(i64)` 与预编译 `for (( ))` 算术缓存、`cat | grep` / `sort | head` 零管道融合、多核并行归并 `sort` + Top-K 流式堆（最高 4.1×–12.8×）、256 KiB 整块 SIMD `grep`/`sed`/`wc`（2.4×–6.8×）、流式 `base64`/`awk`/`sha256sum`（2.0×–2.7×）。
  - 将 v1.0.4 的连续 12 轮管道与混合 standby 耗时回退分别扭转为下降 **45.9%** 与 **8.3%**。
  - 移除 `const-oid`（Windows 依赖降至 17 个 crate），精简发行版体积降至 **1,805,312 B**（较 v1.0.4 再减 512 B；Stable Release 减 43,520 B）。
- **已验证并发布**：GitHub Actions `main` CI（Run #49119320383，Linux / Windows 全绿）、两次独立可复现 `BUILD_STD=1` 构建字节一致、正式版 `v1.0.5` 6 个附件全部回下载校验通过。
