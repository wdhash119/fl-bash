# v1.0.5 深度组合续测（Windows x64）

> **历史快照（已归档）**：本文记录 `v1.0.5` 发布包深度组合续测基线，正文保留历史实测数据；最新现状见 [docs/compat/README.md](README.md)。

> **修复状态（`main`，未发布）**：本文记录的是 `v1.0.5` 发布包实测基线；下述全部 **61/61** 条引擎行为差异（10 项根因）已在 `main` 分支修复并纳入 [compat_regressions.rs](../../tests/compat_regressions.rs)（`deep-` 200 项行为差异 `61 → 0`，Windows Dist 体积 `1,805,312 B → 1,804,288 B`）。[MCP](#mcp) 一节的 `ENAMETOOLONG` 属 Node 适配层启动路径，待后续单独处理。

本轮只测试发布包，不修改解释器。候选为 [发布基线](README.md) 的 Windows x64 二进制，两个安装目录的 SHA-256 均为 `1c960fe08ef0d73b690feba18beded6b2fa7413e94c0829d7a771bdcd09cc85b`。参照为 Git for Windows Bash 5.3.15 和 WSL Ubuntu 24.04 的 GNU Bash 5.2.21，使用 `C.UTF-8`、UTC。**WSL 只运行参照，不是 Linux 版 flash-sh 的测试结果。**

## 结果

- [新增用例](../../tests/compat-edge/extended.txt) 的 `deep-` 部分：200 个 ID、596 次比较。137 条完全一致，2 条仅诊断文本不同，**61 条行为差异**。两套 GNU Bash 在对应入口的退出码、标准输出、文件末态均相同。198 条通用脚本在文件、`-c` 和待命模式下检出相同的 61 条；另 2 条文件专用 CLI 测试均通过。无超时或缺失握手。
- 61 条中 **23 条最终文件不同**，其中 13 条的退出码和标准输出都相同。按 ID 计数，不代表有 61 个独立根因。用同一批脚本对照 Windows v1.0.4（通用脚本用 `-c`，文件专用脚本用 `case.sh`），有 26 条从行为不同变为相同，没有从相同变为不同的 ID。旧版不支持部分动态 FD 语法，两个版本都出错也可能是不同原因。
- 全量：908 个 ID、2,680 次比较，803 条完全一致、33 条仅诊断文本、1 条仅诊断有无、71 条行为差异。与[发布时 708 项](logs/v1.0.5/compat-edge-all-diffs.json)共有的每个 ID、每个入口的差异字段不变；原有 10 条行为差异包含 2 条参照分歧。关闭进程内加速后 886 条 `-c` 结果的退出码、标准输出、文件末态不变，3 条 `wait` 的诊断含不同 PID。独立待命协议 5/5。
- [增量基线 JSON](logs/v1.0.5/compat-edge-deep-diffs.json)：`all_ids` 记录每个入口的差异字段；`diffs` 保留 63 条非全同用例的脚本、原始结果及 Ubuntu `-c` 参照（`ubuntu_c`）。文件内容用十六进制表示。仅诊断文本不同的是 `deep-fd/varredir-close`、`deep-offset/closed-mapfile`。

以下按主要现象分组，包括 `deep-effects/` 下验证同一现象的脚本，每条只计一次。

| 现象 | 行为差异 | 其中涉及文件 | 代表 ID |
|---|---:|---:|---|
| 同一 FD 的读写偏移、关闭后的 `read` | 16 | 5 | `deep-effects/read-write-gate`、`deep-offset/closed-array` |
| 动态 FD 复制、存续和只读赋值 | 14 | 12 | `deep-effects/dup-out-arithmetic`、`deep-fd/nonexec` |
| DEBUG、RETURN、ERR 的继承和执行时机 | 12 | 2 | `deep-hook/return-sourced`、`deep-effects/debug-side` |
| 参数变换、`nocasematch` 替换 | 9 | 1 | `deep-expand/array-declaration`、`deep-effects/nocase-array` |
| 算术赋值顺序、带副作用的 nameref | 7 | 1 | `deep-math/assignment-order`、`deep-effects/nameref-append` |
| GNU diff 的 `-B` 与 `-w` / `-b` 组合 | 3 | 2 | `deep-effects/diff-space-guard`、`deep-effects/diff-tab-guard` |

## 优先复现：命令成功但文件错误

脚本只应由运行器在独立临时目录中执行。以下替代写法在相应用例上经过两套 Bash 和 Windows v1.0.5 验证，不是通用的脚本重写规则。

1. **读写交替后读到旧字节**（`deep-effects/read-write-gate`）。文件初始为 `ab`，用 `exec 3<>data` 读走 `a`，写入 `Z`，随后只在再读成功时把读到的字符写回。Bash 已到 EOF，文件为 `61 5a`；flash-sh 读到旧的 `b`，最终为 `61 5a 00 62`。两端均退出 0，无标准输出。可先用只读 FD 读取、把替换结果写入独立文件。排查 [read 窗口复用](../../src/builtins.rs) 中 `keeps_read_window`、`take_window` 和已有 FD 上的 `printf` / `echo` 写入；固定编号、复制的 FD 和动态 FD 均有复现。
2. **动态 FD 目标求值两次**（`deep-effects/dup-out-arithmetic`）。先打开 `3>left 4>right`，再执行 `i=3; exec {w}>&$((i++)); printf data >&"$w"`。Bash 的 `i=4`，写入 `left`；flash-sh 的 `i=5`，写入 `right`。换为命令替换时，计数文件也写了两次。可先执行 `src=$((i++))`，再用 `exec {w}>&"$src"`。[apply_redirs](../../src/shell.rs) 在判断动态关闭目标时展开一次，非关闭路径上又展开一次。
3. **非 exec 动态 FD 未保留**（`deep-offset/failure-gate`）。默认选项下，`: {w}>out` 之后 Bash 仍能写入，flash-sh 报坏描述符；启用 `set -e` 后会跳过后续命令。明确用 `exec {w}>out` 并在用完后 `exec {w}>&-`，两端结果相同。
4. **其他写盘差异**：`((b[i++] = b[i++]))` 在 `b=(2 3); i=0` 时，Bash 得到 `2 2`，flash-sh 得到 `3 3`（[算术求值](../../src/arith.rs)）。`diff -qwB` 对新增的纯空格行返回不同状态，会误触发“文件有变化”分支（[空行过滤](../../src/applets/diff.rs)）。`shopt -s nocasematch` 后对数组做模式替换未忽略大小写（[参数替换](../../src/expand.rs)）。

## 参照与复跑

Windows 下用 `BASH_EXECUTION_STRING` 逐字节核对发送给 Git Bash 的脚本，发现原有 688 条通用脚本中有 4 条的连续反斜杠在 `-c` 入口减少：`grammar/heredoc-backslash`、`reader/read-delim-backslash`、`reader/read-N-backslash`、`utilities/xargs-quoted`。均按原样保留历史基线。新增的 `deep-pattern/quoted-amp`、`deep-pattern/escaped-slash` 也存在此传参问题，故显式指定 `case.sh`。这 6 条在文件入口均与 Git Bash 一致。

从仓库根目录运行，先设置 `$exe` 为发布版或候选引擎路径，并确保 `target` 目录存在：

```powershell
python -X utf8 tests/compat-edge/run.py $exe --suite extended --only deep- --json target/edge-deep.json
python -X utf8 tests/compat-edge/diff_baseline.py docs/compat/logs/v1.0.5/compat-edge-deep-diffs.json target/edge-deep.json
python -X utf8 tests/compat-edge/run.py $exe --suite extended --only deep-effects/read-write-gate --json target/one.json
```

第一条在 v1.0.5 上会返回 1，表示发现差异。第二条仅比较分类和差异字段，原样复跑应返回 0；若需验证文件内容仍要查看原始 JSON。Linux 可在同一仓库用 `python3` 和 Linux 候选程序加 `--ref /bin/bash`。仅复核 Ubuntu 参照时，可在 WSL 的仓库根目录用下列命令重放，无需安装 Linux 版引擎：

```bash
python3 -B - <<'PY'
import json, sys
sys.path.insert(0, 'tests/compat-edge')
import run
for case in run.cases('extended'):
    if case[0].startswith('deep-'):
        for mode in (['cli'] if case[2] else ['file', 'c']):
            result = run.execute('/bin/bash', mode, case, 6)
            print(json.dumps([case[0], mode, result], default=run.text))
PY
```

## MCP

用 Node 24.18.0 分别启动 Codex、Antigravity 安装目录中的 v1.0.5 stdio 服务副本；不操作正在使用的客户端。两个包在启用和禁用待命池时，各自都有相同的 48/61 条重现（含 12 条文件差异）。其余 13 条触发适配器确认请求，测试客户端未启用交互确认，未执行，不能计为通过或引擎失败。

每个包另起 3 个服务进程，发送约 36,000 字符的注释加短命令。合计首次调用 0/6 成功，短命令预热后单发 6/6，预热后三路并发 6/18；失败均为 `spawn ENAMETOOLONG`，随后短命令 6/6 恢复。另测约 70,000 字符的脚本文件，冷启动用短命令 `bash ./long.sh` 调用，两套包均成功。该限制属于 Windows 适配器启动路径，与引擎的长帧测试分开统计。
