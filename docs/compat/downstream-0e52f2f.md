# 下游反馈 61 项兼容问题核对与修复记录（基线 `0e52f2f`）

> **历史快照（已归档）**：本文记录 `0e52f2f`（`v1.0.5` → `v1.0.6` 阶段）下游反馈核对与修复基线，正文保留历史数据；最新现状见 [docs/compat/README.md](README.md)。

> **来源基线**：`main @ 0e52f2f`（Linux x86_64 下游反馈，参照 GNU Bash 5.2.37 / 5.3.0、GNU coreutils 9.7、GNU gawk 5.2.1、GNU sed 4.9、jq 1.7 / 1.7.1）。
> **修复状态（`main`，未发布）**：61 项中已修复 **58 项**（含全部 P0、P1 与可行 P2/P3），明确保留/跳过 **3 项**；新增回归断言见 [compat_regressions.rs](../../tests/compat_regressions.rs)（`downstream_feedback_regressions`），10 套定向边界用例与 `jq` 24 项定向集见 [tests/compat-edge/README.md](../../tests/compat-edge/README.md) 与 [tests/jq/edge.md](../../tests/jq/edge.md)。

## 1. 修复分类汇总（58 / 61）

| 类别 | 范围 | 已修 / 总计 | 关键改动 |
| --- | --- | :---: | --- |
| Filesystem | `FS-01`..`FS-10` | 10 / 10 | 跨平台文件标识（Unix `dev/ino/nlink`、Windows `GetFileInformationByHandle`）；`cp`/`ln -f`/`mv` 同文件与硬链接保护（保留 Windows 仅大小写重命名）；拒绝写入悬空符号链接目标；`cp -P` 替换非目录目标；`cp -a`/`-d` 保留硬链接拓扑；`ln -T` 多余参数与 `ln -n` 目录符号链接报错；`realpath ""` 报错及悬空目标逐级解析 |
| Shell / IO / Env | `IO-01..02`, `SH-01..08`, `ENV-01..05` | 14 / 15 | `read -n/-N` 严格校验非负整数；`m>&n-` 仅在目标 FD 原未打开时持久关闭 `n`；`${v:o:l}` 越界短路；`{Z..a}` 转义 `\` 产出空字段；`test` 空路径拒绝；`<<-` 行续接不剥离制表符/不误判界定符；`extglob` 控制参数展开模式；`set -u` 稀疏数组空槽算术与关联数组空键报错；多前缀赋值左到右求值及 `export`/`readonly`/`declare` 提升；`exec -a/-c/-l/--`；`-eu -c`/`-u -s` 退出码 `1` |
| Printf | `FMT-01`..`FMT-05` | 5 / 5 | 负 `*` 精度忽略；`%#08x`/`%#08X` 零填充位于 `0x`/`0X` 后；`%.0d`/`%.0x` 对 `0` 输出空串（`%#.0o` 保留 `0`）；实现 `%a`/`%A`（Linux x86_64 匹配 80-bit `0x8p-3`，Windows/其他平台 `0x1p+0`）；`printf %b` 支持 `\ddd` 与 `\0ddd` |
| Built-in `jq` | `JQ-01`..`JQ-08` | 8 / 8 | 保留十进制字面量精确比较；移除 `1e309` 提前截断并改用 `i128` 取模；`null \| has(...)` 返回 `false`、`null \| add` 报错；`.a[]?` 逐级抑制与 `//` 透传左侧错误；`delpaths` 负索引归一化去重；字面量/数字 token 边界与孤立 UTF-16 代理项拒绝；`from_entries` 兼容 `Value`；多文件缺省继续处理并返回 `2` |
| Text Applets | `TXT-01`..`TXT-08` | 7 / 8 | `tr` 拒绝多余操作数；`wc -m`/`-L` 按有效 UTF-8 字符与显示宽度（宽字符=2、`\r` 归零、忽略非法 UTF-8）统计且不拖慢 `wc -l`/`-c`；`od -j` 越界报错；`comm` 默认顺序检查；`cmp -i SKIP[:SKIP2]`；`grep -v` 二进制 NUL 分段匹配 |
| `sed` / `awk` | `SED-01..05`, `AWK-01..02` | 6 / 7 | `sed` 跟踪 hold space 终止符标志修复无末尾换行 `G` 与 `-z` 下 `D`/`P`/`N`/`H`/`G`/`x`；`sed -z l` 将 `\n` 转义为 `\n`；UTF-8 区域下 `[[:alpha:]]` 等 POSIX 类按 Unicode 匹配（`LC_ALL=C` 保持字节）；`awk` `match(..., m)` 填充 `start`/`length`、`split(..., sep)` 填充第 4 参分隔符数组、支持 `FPAT` 与 `FIELDWIDTHS` |
| `date` | `DATE-01`..`DATE-08` | 8 / 8 | 负小数 epoch 与 `date -r` 负文件时间向下取整纳秒；DST 春季跃迁空洞拒绝；`hours`/`minutes`/`seconds` 在本地基准转 UTC 后累加；修复 `%V`/`%U`/`%W` 跨年周号；显式绝对日期忽略相对星期；拒绝 `23:59:60`；支持 `%0e`、`%c`（C.UTF-8 无时区名）、`%G`/`%g`、`%<w>N`、`--rfc-3339=date\|seconds\|ns` |

## 2. 明确保留 / 跳过的 3 项

1. **`ENV-05`（`launch-env/cli-stdin-read-data-on-next-line`）**：与既有 [remaining-diffs.md](remaining-diffs.md#17-clistdin-read-s-脚本流与内部-read-共享-stdin) 中的 `cli/stdin-read` 同源（整段读完 `-s` stdin 后再执行，非逐行流式解析）。
2. **`TXT-07`（`applet-cut/gnu-9-7-character-option`）**：原反馈已标为版本相关备注；GNU coreutils 9.7 `cut -c` 仍按字节切分，本项目刻意保留 UTF-8 字符语义，不做回退。
3. **`SED-03`（`par-awk` / `par-sed` 同起点交替最长匹配 `(a|aa)`）**：与既有 `test/regex-longest`、`tools/grep-leftmost` 同源，属 Rust `regex` crate 线性时间 NFA 首分支优先边界。

## 3. 体积、性能与 Linux 复测提示

- **产物体积**：通过清理重复容器/泛型单态化（`BTreeMap::from_iter`、冷 `HashMap`/`VecDeque`、`BufWriter<Box<dyn Write>>`、重复 `strftime_utc` 与 `env`/`printenv` 解析、无状态 applet 去内联），Windows Dist (`BUILD_STD=1`) 维持 **`1,804,288 B`（比 `v1.0.5` 小 `1,024 B`）**，Stable Release 降至 **`2,255,872 B`（比 `v1.0.5` 小 `11,264 B`）**，零新增依赖。
- **Linux 待复跑确认项**：Windows 上已完成全部 10 套 + `jq` 定向集与既有全套件（908 `compat-edge`、70 Rust、181 `jq`、5 `standby`、19 `check_sort`、30 `wintest`、460/490 `conformance`、772/785 `winsuite`）验收。以下依赖 Unix 内核/工具链的 `#[cfg(unix)]` / `#[cfg(target_os = "linux")]` 路径已在源码逐行核对，建议在 Linux x86_64 下直接跑对应定向套件复验：
  - `filesystem`（符号链接创建与悬空目标解析、`cp -a` 配合 `/usr/bin/stat`）
  - `launch-env`（`exec -a` via `CommandExt::arg0`、`/usr/bin/printenv` 与 `/usr/bin/printf`）
  - `saturation`（Linux x86_64 `printf %a`/`%A` 80-bit 形式 `0x8p-3` / `0X8P-3`）
  - `module-datetime`（系统 `/usr/share/zoneinfo` 配合 DST 空洞与跨 DST 24 小时）
