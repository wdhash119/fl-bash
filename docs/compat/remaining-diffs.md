# fl-bash v1.0.5 剩余差异明细与最小复现

> **历史快照（已归档）**：本文记录 `v1.0.5` 发布时的剩余差异明细，其中绝大多数差异已在 `v1.0.6`–`v1.1.8` 修复，正文保留历史基线；最新现状见 [docs/compat/README.md](README.md)。

> 对应基线：正式版 `v1.0.5`（提交 `4dd3510`，SHA-256 `1c960fe08ef0d73b690feba18beded6b2fa7413e94c0829d7a771bdcd09cc85b`）。
> 参照环境：Windows x64、Git for Windows Bash `5.3.15(1)-release (x86_64-pc-cygwin)`；扩展集同时核对了 Ubuntu 24.04 GNU Bash `5.2.21`。
> 完整机器可读记录见 [compat-edge-all-diffs.json](logs/v1.0.5/compat-edge-all-diffs.json)、[conformance-win.json](logs/v1.0.5/conformance-win.json)、[winsuite-win.json](logs/v1.0.5/winsuite-win.json)。

---

## 1. `compat-edge` 基础集（406 项）：剩余 8 项行为差异

> 相比 `v1.0.4` 的 9 项，**`io/dynamic-fd`（`exec {fd}>f; printf hello >&"$fd"; exec {fd}>&-`）已在 `v1.0.5` 中完整修复**（`file` / `-c` / `standby` 三种模式全同）。

单条复现模板（在仓库根目录运行，有差异返回退出码 1；用例均在隔离临时目录执行，切勿直接在项目目录运行正文）：

```bash
python3 tests/compat-edge/run.py <path-to-flash-sh> --suite all --only <CASE_ID> --json target/one.json
```

### 1.1 `grammar/parse-incremental`（文件行为差异，优先评估）

- **入口**：`file` / `-c` / `standby`；`diff`: `["files", "stderr-text"]`
- **最小脚本**：
  ```bash
  echo first > before
  if then
  ```
- **实测对比（`-c`）**：
  - Git Bash 5.3：`rc=2`，创建了文件 `before`（内容 `first\n`）
  - flash-sh 1.0.5：`rc=2`，`files={}`（整段预解析失败，未执行第一行）
- **根因**：flash-sh 先解析整个脚本再执行，而 GNU Bash 逐条顶层命令边解析边执行。

### 1.2 `scope/alias-parse`（解析期别名展开）

- **入口**：`file` / `-c` / `standby`；`diff`: `["rc", "out", "stderr-presence"]`
- **最小脚本**：
  ```bash
  shopt -s expand_aliases
  alias greeting='echo hello'
  greeting world
  ```
- **实测对比（`-c`）**：
  - Git Bash 5.3：`rc=0`，`out="hello world\n"`
  - flash-sh 1.0.5：`rc=127`，`err="flash-sh: line 3: greeting: command not found\n"`
- **根因**：受整段预解析架构影响，前一行执行的 `shopt -s expand_aliases` 与 `alias` 尚未介入后续行的词法解析。

### 1.3 `io/read-timeout-subst`（进程替换下的 `read -t` 超时退出码）

- **入口**：`file` / `-c` / `standby`；`diff`: `["out"]`
- **最小脚本**：
  ```bash
  read -r -t 0.05 x < <(sleep 0.3); echo rc=$?
  ```
- **实测对比（`-c`）**：
  - Git Bash 5.3：`rc=0`，`out="rc=142\n"`
  - flash-sh 1.0.5：`rc=0`，`out="rc=1\n"`
- **根因**：进程替换 `< <(...)` 在 flash-sh 中当前按先写临时文件再供读取实现，普通管道 `sleep 0.3 | read -r -t 0.05 x` 可正常超时返回 142，但 `< <(...)` 读到 EOF 返回 1。

### 1.4 `io/read-raw-crlf`（Windows 文本行尾 CR 剥离）

- **入口**：`file` / `-c` / `standby`；`diff`: `["out"]`
- **最小脚本**：
  ```bash
  printf 'xy\r\nline2\r\n' | while IFS= read -r line; do printf '%s:' "${#line}"; printf '%s' "$line"; done
  ```
- **实测对比（`-c`）**：
  - Git Bash 5.3：`out="3:xy\r6:line2\r"`
  - flash-sh 1.0.5：`out="2:xy5:line2"`
- **根因**：Windows 侧默认在 `read` 与部分命令替换中剥离 `\r\n` 的 `\r`，以兼容原生 Windows 工具输出；按字节处理 CRLF 的脚本会观测到长度差异。

### 1.5 `test/regex-longest`（`[[ =~ ]]` 最左最长匹配）

- **入口**：`file` / `-c` / `standby`；`diff`: `["out"]`
- **最小脚本**：
  ```bash
  [[ aa =~ (a|aa) ]]; echo "${BASH_REMATCH[0]}:${BASH_REMATCH[1]}"
  ```
- **实测对比（`-c`）**：
  - Git Bash 5.3：`out="aa:aa\n"`
  - flash-sh 1.0.5：`out="a:a\n"`
- **根因**：Rust `regex` crate 遵循首分支优先（leftmost-first），而非 POSIX ERE 最左最长（leftmost-longest）。

### 1.6 `tools/grep-leftmost`（`grep -Eo` 最左最长匹配）

- **入口**：`file` / `-c` / `standby`；`diff`: `["out"]`
- **最小脚本**：
  ```bash
  printf 'aa\n' | grep -Eo 'a|aa'
  ```
- **实测对比（`-c`）**：
  - Git Bash 5.3：`out="aa\n"`
  - flash-sh 1.0.5：`out="a\na\n"`
- **根因**：同上，Rust `regex` crate 引擎为 leftmost-first。

### 1.7 `cli/stdin-read`（`-s` 脚本流与内部 `read` 共享 stdin）

- **入口**：`cli`（argv: `["-s", "{stdin}"]`）；`diff`: `["out"]`
- **最小脚本**：
  ```bash
  read -r line
  : payload
  echo "<$line>"
  ```
- **实测对比（`cli`）**：
  - Git Bash 5.3：`out="<: payload>\n"`
  - flash-sh 1.0.5：`out="<>\n"`
- **根因**：`-s` 启动时一次性读完整段 stdin 脚本，导致脚本内部的 `read` 立即读到 EOF。

### 1.8 `words/unicode`（Git Bash 参照端非 BMP 缺陷，**非 flash-sh 缺陷**）

- **入口**：`file` / `-c` / `standby`；`diff`: `["out"]`
- **最小脚本**：
  ```bash
  s='a中🌲é'; echo "${#s}" "${s:1:2}" "${s//?/x}"; printf '%s\n' "${s%?}"
  ```
- **实测对比（`-c`）**：
  - Git Bash 5.3（Cygwin/UTF-16 代理对）：长度算作 `5`，切片截断四字节 `🌲` 输出非法 UTF-8 字节（hex `3520e4b8adf09f8c2078787878780a61e4b8adf09f8cb20a`）
  - Linux GNU Bash 5.2 / 5.3 与 flash-sh 1.0.5：均输出 `"4 中🌲 xxxx\na中🌲\n"`
- **结论**：属 Windows Git Bash 参照问题，不建议为字节一致而破坏 UTF-8。

---

## 2. `compat-edge` 扩展集（502 项）：`main` 上 0 项确认差异、2 项参照分歧、1 项诊断有无

在 `v1.0.4` 发现并经双参照确认的 **85 项扩展差异已在 `v1.0.5` 全部清零**；随后在 `v1.0.5` 上新增的 200 条深度组合用例检出的 **61 项行为差异也已在 `main`（未发布）全部清零**（详情见 [深度组合续测](deep-v1.0.5.md)）。全部 502 条扩展用例中，相对 Git Bash 5.3 仅剩以下 3 条非 `stderr-text` 项：

### 2.1 两套 GNU Bash 参照自身分歧（不计入确认缺陷）

| 用例 ID | 入口 | Git Bash 5.3.15 | Ubuntu Bash 5.2.21 | flash-sh 1.0.5 | 说明 |
|---|---|---|---|---|---|
| `vars/readonly-read` | `file`/`c`/`standby` | `out="2:old:prev\n"` | `out="1:old:prev\n"` | `out="1:old:prev\n"` | Bash 5.3 把 `read` 写只读变量的返回码从 1 改为 2；flash-sh 与 Bash 5.2 一致 |
| `reader/read-N-backslash` | `c`/`standby`（`file` 全同） | `c`: `0:<anb>\nc\d`；`file`: `0:<abc>\n\d` | `0:<abc>\n\d` | `0:<abc>\n\d` | 续测用 `BASH_EXECUTION_STRING` 证实 Windows Git Bash 的 `-c` 收到的连续反斜杠比原文少；不是 `read` 行为差异 |

另有 3 条参照分歧用例，flash-sh 与 Git Bash 5.3 一致而与 Ubuntu 5.2 不同（在 Linux 续测时预计会作为差异浮现，属正常版本差异）：
- `reader/sed-quit`、`reader/sed-limited`（`sed` 提前退出后是否消费后续输入缓冲区）
- `utilities/mv-noclobber`（GNU coreutils 9.4 起 `mv -n` 跳过时返回码变更）

### 2.2 仅诊断有无不同（1 项）

- `parse/noexec-heredoc`（`cli`，argv: `["-n", "case.sh"]`）：脚本 `cat <<END > marker\nbody` 缺少结束标记 `END`。双方均返回 `rc=0`、无输出、未创建 `marker`；Git Bash 在 stderr 打印 `warning: here-document at line 1 delimited by end-of-file (wanted 'END')`，flash-sh 静默通过。

---

## 3. `compat-edge` 仅 `stderr-text` 差异（31 项）

以下 31 个 ID 的退出码、stdout、最终文件状态与 stderr 有无均一致，仅诊断措辞、行号或前缀不同（完整原文见 [compat-edge-all-diffs.json](logs/v1.0.5/compat-edge-all-diffs.json)）：

- **基础集（24 项）**：
  - 语法/解析（3）：`grammar/missing-fi`、`grammar/missing-quote`、`grammar/missing-redirect`
  - 重定向与正则（6）：`io/ambiguous`、`io/empty-target`、`io/redirect-protect`、`io/redirect-input`、`io/append-multi`、`test/regex-syntax`
  - CLI 选项（3）：`cli/noexec-bad`、`cli/option-error`、`cli/dash-c-missing`
  - 内置命令与工具（12）：`grep/invalid-context`、`sed/zero-invalid`、`map/invalid-numbers`、`map/invalid-flag`、`map/readonly`、`wait/bare`、`wait/invalid`、`wait/subshell`、`wait/clear`、`wait/invalid-filter`、`locals/global-readonly`、`refs/explicit-again`
- **扩展集（7 项）**：
  - 重定向（4）：`redirect/array-many`、`redirect/array-empty`、`redirect/ambiguous-prefix`、`redirect/nonwhite-ifs`
  - `-n` 语法检查（3）：`parse/noexec-substitution`、`parse/noexec-conditional`、`parse/noexec-case`

---

## 4. 既有套件剩余失败项（Windows 实测）

### 4.1 Conformance（460 / 490，30 项失败）

原始脱敏结果见 [conformance-win.json](logs/v1.0.5/conformance-win.json)。按成因分类：

| 分类 | 数量 | 用例 ID |
|---|---:|---|
| 外部 Unix 路径依赖（`/bin/sh`、`/bin/cat`、`/usr/bin/head` 等在 Windows 不存在） | 15 | `p3-defer-external-child-pipe`、`p3-defer-file-break-head`、`p4-defer-external-sh-read-pipe`、`p4-defer-external-sh-read-heredoc`、`p4-defer-external-head-file`、`p4-defer-external-cat-pipe-midstream`、`p4-defer-applets-consume-rest`、`p4-defer-background-file-fd`、`p4-defer-cmdsub-file`、`p4-defer-subshell-file`、`p4-defer-dup-fd-redirect`、`p4-defer-herestring-midstream`、`p4-defer-while-read-nested-consumers`、`p4-defer-read-n-N-d-mixed`、`p4-defer-long-lines-pipe`、`p4-defer-pipe-writer-slow`（注：共 16 条外部子进程/共享流相关项，在 Linux Bash 5.2 下全部通过） |
| Unix 权限工具依赖（Windows 无原生 `chmod`/`stat`） | 3 | `umask-subshell-applies`、`umask-cmdsubst-pipeline`、`umask-cp-new-and-existing` |
| 算术报错文本/退出码细节 | 4 | `arith-nounset-127`、`arith-error-messages`、`arith-error-prefixes`、`arith-int-assign-fatal` |
| 校验和格式 / 参照工具差异 | 2 | `b2-md5`、`sums-check` |
| `sed` 扩展指令 | 2 | `p4-defer-sed-r-stdin`（`r /dev/stdin`）、`p4-defer-sed-e`（GNU `e` 执行指令） |
| `cmp` EOF 文件名引号 | 1 | `p5-cmp-basic`（Git Bash `cmp: EOF on 'a'` vs flash-sh `cmp: EOF on a`） |
| Windows CRLF / 管道描述符类型 | 2 | `p3-defer-crlf-lines`、`p4-defer-test-t-and-p` |

> 参考：v1.0.3 审计时，Linux 下对照 GNU Bash 5.2 文件模式为 **487 / 490**（仅 `p4-defer-sed-r-stdin`、`p4-defer-sed-e`、`p5-cmp-basic` 3 项差异）。建议在 Linux 设备上用 `v1.0.5` 复跑验证。

### 4.2 WinSuite（772 / 785，13 项失败）

原始脱敏结果见 [winsuite-win.json](logs/v1.0.5/winsuite-win.json)。

| 分类 | 数量 | 用例 ID | 说明 |
|---|---:|---|---|
| 外部工具/Windows 权限与符号链接 | 7 | `agent/heredoc-script-run`、`cond/files`、`cond/r-w-x`、`coreutils/nl-fold-rev`、`coreutils/realpath-ln`、`coreutils/sha-md5`、`coreutils/stat-size` | 缺少 `rev`/`sha1sum`/`stat`/`chmod` 或非管理员下符号链接/可执行位语义差异 |
| Windows CRLF 剥离 | 3 | `crlf/cmdsub-keeps-cr`、`crlf/read-keeps-cr`、`read/read-crlf-linux` | Windows 下主动去掉行尾 `\r` |
| 递归深度上限 | 1 | `function/recursion-depth` | 防栈溢出将默认函数递归深度限制在 200 层 |
| 进程替换 `read -t` 超时 | 1 | `read/t-timeout` | 同 `io/read-timeout-subst`（返回 1 而非 142） |
| 未实现语法 `coproc` | 1 | `scope/coproc-basic` | 协进程语法尚未实现（返回 2） |

---

## 5. MCP 层已知边界（v1.0.4 实测，[v1.0.5 复测](deep-v1.0.5.md#mcp)）

在第三轮对 Codex / Antigravity 安装的 Node stdio MCP 适配层进行的专项测试中：

- **已通过**：中文路径、UTF-8 跨字节 JSON 帧、10 路并发隔离、空 stdin、30,000 字节命令、双流大输出截断与落盘清理、正常 `exit 124` 与超时杀树区分、超时后恢复（启用预热 30/30 通过）。
- **已知限制（`ENAMETOOLONG`）**：
  - 构造约 36,000 字符（及 70,000 字符）命令测试默认预热策略：
    - 服务冷启动首次调用：**0 / 6 成功**（`spawn ENAMETOOLONG`）
    - 短命令触发预热后的单独长命令：**6 / 6 成功**（命中 standby 后经 `FSH1` 管道帧传递，不受命令行长度限制）
    - 预热后 3 路并发长命令：**6 / 18 成功**（仅命中预热槽的请求成功，溢出请求回退到 `runFlashSh` 走 Windows `-c` 命令行而失败）
  - **临时规避**：把超长脚本写入工作区文件后以 `bash ./script.sh` 执行（实测 70 KiB 脚本冷启动首次即可成功）。
  - **后续改进方向**：当 `command` 超过 Windows 命令行安全阈值且无可用 standby 进程时，MCP 适配层可自动改用 `-s` 通过 stdin 或临时脚本文件传递。
