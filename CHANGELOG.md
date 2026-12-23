# Changelog

All notable changes to `flash-sh` (distributed via `fl-bash`) are documented in this file.

## [Unreleased] - 2026-12-20

### Fixed
- **trap 动作的语法错误不再污染退出码或中断脚本（`src/shell.rs`）**：`run_exit_trap` / `run_trap` / `after_builtin` 此前把动作解析失败返回的 `Flow::Exit(2)` 当成动作内显式 `exit N`，导致 EXIT trap 写错引号时整个脚本以 2 退出、ERR/DEBUG/信号 trap 写错时直接中断后续命令。现改为先解析后执行（`run_trap_source`）：解析错误按 bash 的上下文前缀（`exit trap:` / `error trap:` / `debug trap:` / `trap:`，RETURN 静默）报告到 stderr，保留原退出码并继续执行；只有动作内真正的 `exit N` 才传播。显式 `exit`、`false` 等边界行为不变。
- **`declare -c` / `local -c` 首字母大写属性（`src/builtins.rs`、`src/shell.rs`）**：此前 `-c` 被静默忽略。现按 bash 语义实现：赋值时把值的首字符大写（Unicode，与既有 `-u`/`-l` 约定一致），其余字符不变；同一调用给两个及以上大小写属性（`-c -u`、`-l -c` 等）全部抵消；`+c` 清除属性；更换属性不重转已存值；数组/关联数组逐元素应用；`declare -p` 正确显示 `-c`。四处赋值转换点统一为 `apply_case_attr`。
- **`declare` 属性过滤列举（`src/builtins.rs`）**：`declare -u` / `-l` / `-c` / `-i` / `-a` / `-A` / `-n` 无参数列举此前输出全部变量，现按属性过滤（与 bash 一致）；`local` 的列举分支同样生效。
- **命令替换的 CRLF 剥离收敛到尾部（`src/expand.rs`）**：此前 Windows 上会把捕获结果中的内部 CRLF 对全部改写成 LF（破坏字节级往返，含 PNG 等二进制）；现只在收尾处按 bash / Git Bash 语义剥除尾部换行：末尾 CRLF 对与 `\n` 一样去掉，内部 CRLF 原样保留；`$(<file)` 同样适用。
- **`sed -i` 沿用原文件主导行尾（`src/applets/sed.rs`、`src/applets/patch.rs`）**：Windows 文本模式读取会去掉 CR，此前 `sed -i` 会把 CRLF 文件静默改写成 LF。现复用 patch applet 的 `detect_eol`（改为 `pub(crate)`）在写回时恢复主导行尾：CRLF 文件保持 CRLF、LF 文件保持 LF；`-b`/`--binary` 仍保留原始 CR 且不会重复加 CR。
- **heredoc 缺少定界符时输出 bash 警告（`src/parser.rs`、`src/shell.rs`、`src/builtins.rs`）**：`warning: here-document at line N delimited by end-of-file (wanted \`EOF')` 输出到 stderr（带脚本名与行号，`-c`/文件/stdin/eval/source/trap 均生效），内容仍按原方式执行、退出码不变。
- **特殊变量的 integer 属性（`src/shell.rs`、`src/builtins.rs`）**：`OPTIND`、`PPID`、`UID`、`EUID` 标为 `-i`；为 `BASHPID`、`HISTCMD`、`RANDOM`、`SRANDOM` 建立带 integer 属性的占位（`declare -i` 列举与 bash 一致），`declare -p RANDOM` 等显示动态计算值；补充 `HISTCMD`（非交互为 `0`）；`OPTIND=1+2` 按整数算术求值。
- **诊断信息对齐 bash（`src/parser.rs`、`src/shell.rs`、`src/builtins.rs`）**：未闭合引号/`${`/`$((` 等报错改为指回构造开始所在行（`unexpected EOF while looking for matching \`"'\`` 等；`$((` 文案改为缺失 `)`，`${` 改为缺失 `}`）；`eval` 报错前缀为 `name: eval: line N: msg`；`source` 解析错误不再双重加外层脚本前缀，且 `source` 内运行期错误以被加载文件名为前缀；未闭合 `$(...` 报 `unexpected EOF while looking for matching \`)'`。
- **算术错误文案按位置分类 + 反斜杠字面化（`src/arith.rs`、`src/parser.rs`）**：`T::Bad` token 在操作数位置报 `syntax error: operand expected`、在操作符位置报 `syntax error: invalid arithmetic operator`（与 bash 一致；`value too great for base`、`bad array subscript` 等专用诊断在两种位置都保持原样）；`$(( ... ))` 内反斜杠不再做 shell 式转义而按字面字符参与算术解析（`1 \+ 2` 报 invalid operator；`\`+换行仍作为行继续剥除）。
- **ERR/DEBUG trap 解析错误行号与函数返回后的调用行（`src/shell.rs`）**：ERR/DEBUG trap 动作解析错误按 bash 规则报「触发行 + 动作内行号 - 1」（EXIT/信号 trap 仍用动作内行号）；`call_function` 返回后恢复 `self.line` 为调用点行，修复函数返回非零时 ERR trap 的 `$LINENO`/报错行号停留在函数体最后一行的问题。
- **下标与 `$(( ... ))` 注释扫描对齐 bash（`src/parser.rs`、`src/expand.rs`）**：`${a[...]}` 下标改用算术模式解析——索引数组下标里反斜杠与单引号按字面进入算术求值（`${a[1 \+ 0]}` 报 invalid arithmetic operator，`${a['0']}` 报 operand expected），双引号片段照常去引号、变量/命令替换照常展开；关联数组键在展开时对未加引号的字面量还原反斜杠转义（`m[k\+x]` 查找 `k+x`、`m["k\+x"]` 保持 `k\+x` 字面）。`$(( ... ))` 展开时按 bash 注释扫描：词首 `#`（开头、空白或 `(` 之后）注释到行尾，若闭合 `))` 同行在其后（无换行）则注释吞掉闭合，展开期报 `bad substitution: no closing `)' in $(( ... ))`（状态 1，与 bash 同）；`16#ff` 等 base 数字不受影响，`(( ... ))` 命令形式保持原算术错误。
- **Windows 参数路径转换支持 MSYS 兼容关闭开关（`src/path.rs`、`src/shell.rs`、`src/applets/sys_ops.rs`）**：新增 `ArgConv` 策略并在生成子进程参数时统一应用。`MSYS_NO_PATHCONV`（任意非空且不为 `0` 的值）关闭全部参数路径改写；`MSYS2_ARG_CONV_EXCL` 支持 `;` 分隔的前缀列表（`*` 关闭全部，尾部 `*` 视为通配，如 `--remote=*`），命中的原始参数原样传给原生程序。前缀赋值（`MSYS_NO_PATHCONV=1 cmd /tmp/x`）、导出变量（`export MSYS_NO_PATHCONV=1`）以及 `env MSYS_NO_PATHCONV=1 cmd /tmp/x` 均生效；默认行为保持不变（`/tmp/x` → `%TEMP%\x`，`//tmp/x` 仍为 `/tmp/x`）。便于把 `/tmp/...` 形式的远端 POSIX 路径交给 ssh/scp/sftp 或自研远程脚本而不再被静默改写成本地临时目录。
- **命令替换保留非 UTF-8 原始字节（`src/expand.rs`）**：`$(...)` / 反引号的结果改为走 `encode_raw_bytes` 哨兵往返，不再用 `from_utf8_lossy` 把 GBK（如 Windows 原生程序的汉字输出）或二进制的非法 UTF-8 字节替换成 U+FFFD；`x=$(...); printf '%s' "$x"` 逐字节一致，`wc -c` 不再虚增。直接输出到管道/文件仍保持 POSIX 字节透明，shell 不做有损转码。
- **`ls -b` / `--quoting-style=escape` 与 `--quoting-style=c`（`src/applets/fs_ops.rs`）**：实现 GNU `-b` 风格转义（空格写 `\ `，反斜杠/引号/控制字符按 C 转义，可打印 UTF-8 原样保留），`-b` 与 `-Q` 以最后出现者为准，覆盖短格式、`-l` 长格式（含符号链接目标）、`-m` 逗号格式与递归列表；此前 `-b` 报 `ls: unsupported option '-b'`。

### Changed
- **同步上游 `upstream/main` v1.0.10（22ac28f）**：合并 `9a38fa2` 的兼容性与性能修复（xargs UTF-16 命令预算分批、find/xargs 进程内快路径、awk 原地追加与正则 DFA 缓存、jq 宽对象索引、shell/builtins 17 项兼容修复等），保留本分支 `feat/missing-applets` 的全部新增 applet、`--serve` FSH2 守护进程与 Windows CRLF 处理；README 采用上游方案（`README.md` 中文，`README.en.md` 英文）。

## [1.1.0] - 2026-12-09

### Added
- **Thirty new in-process applets (`src/applets/`, registered in `src/applets/mod.rs` and `src/fast.rs`)** — the dispatch table no longer stops at text and file tools; `flash-sh --applets` now lists 90 tools. Each group was written against the GNU tool of the same name and compared with it on a real machine (WSL Debian: coreutils, util-linux, procps, gzip, zip/unzip, GNU diffutils, net-tools, glibc), usually byte for byte.
  - **Filesystem and metadata (`src/applets/fs_meta.rs`)**: `stat` (default and `--format`/`-c`/`-t` templates), `readlink` (`-f`, `-e`, `-m`, `-n`, `-v`), `chmod`, `chown`, `chgrp` (recursive `-R`, `-v`, symbolic and octal modes), `install` (`-d`, `-m`, `-o`, `-g`, `-b`, `-s`, `-v`), `tree` (`-a`, `-d`, `-L`, `-I`, `--prune`, `--dirsfirst`, GNU branch characters and the `N directories, N files` summary) and `file` (magic sniffing for ELF/PE/ZIP/gzip/scripts, GNU diagnostic wording).
  - **Text (`src/applets/text_ops.rs`)**: `rev` (grapheme-safe, UTF-8 aware), `column` (`-t`, `-s`, `-o`, `-c`, `-x`, and util-linux' "mutually exclusive arguments" error), `strings` (`-a`, `-n`, `-t`, `-e`, binutils error wording), `hexdump` (`-b`, `-c`, `-d`, `-x`, `-C`, `-e`/`-f` formats), `xxd` (`-b`, `-c`, `-g`, `-i`, `-l`, `-p`, `-r`, `-s`, `-u`, `-C`), `dos2unix` / `unix2dos` (`-n`, `-f`, `-k`, `-ascii`, conversion messages as GNU prints them).
  - **Calculator (`src/applets/bc.rs`)**: a decimal `bc` — arbitrary precision, `scale`/`ibase`/`obase` (input bases 2-16 with letters), arrays, user-defined functions with auto/`local`, `if`/`else`/`while`/`for`/`break`/`continue`/`quit`, `print`, `read`, `length`, `sqrt`, and the `-l` math library: `s`, `c`, `a` (arctan, with the reciprocal fold above 1), `l`, `e` and `j` (Bessel J of integer order, negative orders included). `scale=4; 1/3` is `.3333`, `bc -l` starts at scale 20, and `e(1)`, `l(10)`, `s(1)`, `c(1)`, `a(1)`, `a(2)`, `a(-1)`, `j(0,1)`, `j(1,1)`, `j(2,0.5)`, `j(-1,1)` match GNU bc 1.07.1 digit for digit at scale 20. A line containing a character outside bc's alphabet produces no value, as GNU's error recovery does.
  - **Patch (`src/applets/patch.rs`)**: unified, context and normal diffs with multi-hunk files, `-p`, `-d`, `-l`, `-t`, `-N`, `-r`, `-b`, `--dry-run`, `.orig`/`.rej` handling; the eight acceptance cases (single/multi hunk, context, normal, create, delete, offset fuzz, already-applied) come out identical to GNU patch.
  - **Compression (`src/applets/deflate.rs`, `gz.rs`, `zip_ops.rs`)**: self-written CRC32 and DEFLATE — a full decoder (stored, fixed and dynamic Huffman blocks) plus an LZ77 + fixed-Huffman encoder, so no compression crate is needed. On top of it: `gzip` / `gunzip` / `zcat` (`-1`..`-9`, `-c`, `-d`, `-f`, `-t`, `-v`, `-q`, `-n`, `-S`, `-l` with GNU's exact table, including its 24-byte-overhead totals quirk) and `zip` / `unzip` (`-r`, `-q`, `-0`, `-d`, `-z`, `-u`, `-l`, `-t`, `-p`, `-n`, safe path sanitisation). GNU-compressed data decodes here and here-compressed data decodes with GNU, in both directions verified by SHA-256; `unzip -l` / `-t` / `-p` and `zip -l` are byte-identical to unzip 6.0 / zip 3.0 on the same archive.
  - **Encodings (`src/applets/codec.rs`)**: `iconv` for UTF-8, UTF-16LE/BE/16, UTF-32LE/BE/32, UCS-2, Latin-1, CP1252, CP437, CP850 and ASCII with GNU's alias handling, BOM rules, streamed prefix on error, byte-offset error messages and exit 64 for a usage error. 21 conversion pairs are byte-identical to glibc iconv; the CP437 and CP850 high ranges match glibc over all 128 entries.
  - **Machine and process reporting (`src/applets/sysinfo.rs`, `src/applets/proc_info.rs`)**: `hostname`, `uptime` (`-p`, `-s`), `free`, `df` (`-h`, `-T`, `-i`, `-P`, `-a`, `-m`, `--total`), `ps` (default, `aux`, `-ef`, `-f`, `-l`, `-p`, `--no-headers`, BSD/SYSV selection), `pgrep`, `pkill` (`-l`, `-c`, `-f`, `-a`, `-u`, `-n`, `-o`, `-P`, `-i`, `-g`, `-x`, `-v`, signal selection) and `lsof` (`-p`, `-c`, `-i`, `-P`, `-n`, `-l`, `-t`, `-u`, module-based file listing on Windows). Every header row is byte-identical to procps / coreutils / util-linux; the process table comes from Toolhelp32 and ProcessStatus APIs on Windows and from `/proc` on Unix.
  - **Network (`src/applets/net.rs`)**: `netstat` (`-t`, `-u`, `-l`, `-a`, `-n`, `-p`, `-e`, `-i`, `-r`, `-s`, `-o`, `-x`, `-w`) with net-tools' header rows, and `nc` (`-l`, `-p`, `-n`, `-u`, `-w`, `-q`, `-v`, `-e`, `-k`) with a real listen/connect loop verified over loopback.
- **`windows-sys` gains the features these need** (`Win32_System_SystemInformation`, `Win32_System_ProcessStatus`, `Win32_System_Diagnostics_ToolHelp`, `Win32_NetworkManagement_IpHelper`, `Win32_Networking_WinSock`). No new crate: the dependency count is unchanged.

### Fixed
- **A runtime error in `bc` no longer swallows the following statement (`src/applets/bc.rs`)**: recovery rewound to wherever the token stream had already advanced instead of back to the start of the failing statement, so `bc -l` on `f(1); s(1); 2+2` printed the error and then `4`, losing `s(1)`; GNU prints the error, `.84147098480789650665` and `4`. Every statement after an undefined function, a divide by zero or a bad argument now runs, and a call to a known-but-unimplemented math-library name (`y`) is reported as GNU's runtime error instead of a syntax error.

### Changed
- **Exit statuses of the new tools are the ones the GNU tools really return**: 50 cases (bad option, `--help`, `--version`, no operands, "nothing to do") were measured on WSL Debian and aligned, including the surprising ones — `zip` with no arguments exits 0 while a bad `zip` option exits 127, `iconv`'s usage error is 64, `netstat`'s is 3, GNU `xxd` exits 0 after an unknown option, `hostname` returns 255, and `gzip`/`gunzip`/`zcat` return 1 for a bad option but 0 after `--help` or `--version` (`src/applets/gz.rs` now distinguishes the two).
- **`--version` of a new applet says ``<tool>` (flash-sh)`**, like the applets added in earlier releases, instead of quoting the upstream package version it imitates (`free from procps-ng 4.0.4` and the like).
- **`--applets` no longer lists a name twice** (`src/applets/mod.rs`), and it now also reports dispatchable stateless applets.

### Known differences from GNU
- `chmod` / `chown` / `chgrp` map onto Windows ACLs: mode bits are not a native concept, so the mode round-trips only through the read-only attribute and the owner name comes from the current token or the current user.
- `df` names devices by drive letter, has no POSIX inodes (`-i` prints zeros) and takes the `-T` type from the volume format; `free` has no page cache (`shared` and `buff/cache` are 0, `available` equals `free`, swap is the page file); `uptime` has no load average and no login count; `ps`/`lsof` show what the Windows API exposes (the `USER` column is the current user and `C` is 0 for other users' processes).
- `iconv` refuses code pages it does not carry (GBK, GB18030, CP936, Shift_JIS, Big5, KOI8-R) with `conversion ... is not supported` rather than guessing.
- `bc` runtime messages keep GNU's wording but report `adr=0`, because flash-sh interprets the token stream instead of compiling to GNU's bytecode; the `-l` library lacks `y` (Bessel Y), which the reference build also reports as undefined, and `atan2`, which GNU also reports as undefined. A digit that is not valid in the current `ibase` (for example `ibase=2` with `17`) is left as an unresolved name, because both POSIX and the GNU manual leave that case undefined and GNU's own answers for it are mutually inconsistent; every valid-digit input matches GNU.
- `iconv` returns 1 for a conversion error, which is what scripts test for; the glibc build in the reference image returned 0 for several runtime conversion errors, while agreeing on the usage error (64).
- `gzip` writes fixed-Huffman DEFLATE, so its output is valid for and understood by GNU gzip but is not byte-identical (on a 1.1 MB repetitive file: 9,142 B against GNU's 3,297 B). Compression levels change search effort, not the format.
- Standard stable builds are now ~2.4 MB (`2,519,040 B`) because of the added applets; the size-optimised nightly figure in the README was measured on 1.0.1 and has not been rebuilt.

### Verification
- `cargo test --release --locked`: 78 passed (26 of them new applet tests: CRC32/DEFLATE round trips, gzip containers and CRC tampering, iconv conversions and error offsets, ZIP timestamps and central directory, process-table helpers).
- `python tests/jq/run.py`: 181/181. `python tests/windows/wintest.py`: 30/30. `python tests/conformance/run.py`: 462/490 (94.3%), unchanged from 1.0.3; the remaining cases are Windows-environment differences (`/bin/sh` missing, umask/file-mode semantics under Git Bash).
- GNU comparison: a 252-line script covering `rev`, `column`, `strings`, `hexdump`, `xxd`, `dos2unix`, `unix2dos`, `bc`, the gzip family, zip/unzip listings and `iconv` differs from WSL Debian in 4 lines, all of them the documented `bc` `adr=` field and the two compressed-size figures that follow from fixed-Huffman output.

## [1.0.10] - 2026-12-19

### Fixed
- **P0 correctness & `v1.0.9` incremental regressions (`src/applets/{xargs,find,fs_ops,mod}.rs`, `src/{shell,builtins}.rs`)**:
  - `xargs`: enforced Windows UTF-16 `CreateProcessW` command-line length budget (~31 KiB) and Unix budget across default, `-n`, `-L`, and `-I` modes, removed the 5,000-argument hard cap, stopped immediately on child exit `126`/`127`/`255` (returning `124` + diagnostic on `255`), and fixed silent `rc=127` / partial output on large inputs like `seq 100000 199999 | xargs echo`.
  - `shopt -s checkhash` (`FL-R01`): re-resolved stale `hash_tbl` entries when the cached target path no longer exists and refreshed the hash table.
  - `mv` (`FL-N01`): implemented full `BackupMode` (`none`/`simple`/`existing`/`numbered`), `-b`/`--backup`/`-S`, and conflict rejection with `-n`/`--update=none*`.
  - `cp` (`FL-O01`): implemented top-level-only `-H` dereference, `--preserve=...` attribute validation, `--update=none-fail` diagnostic & flag precedence, and proper `-n`/`-i`/`-f` interaction.
- **Shell language & builtins (`src/{shell,builtins,expand}.rs`)**:
  - `readonly -f` / `declare -fr` / `unset -f` protection against function redefinition and unsetting.
  - Unix non-blocking `libc::access` for `test -r`/`-w`/`-x` (avoids hanging on FIFOs).
  - `wait -n -p 'a[1]'` array preservation, `read -a` validation for readonly/associative arrays, `cd` logical path & readonly `PWD`/`OLDPWD` exit `1`, `source` restoring caller positional args when arguments are passed, and `localvar_inherit` assignment fast path.
  - Unquoted `${u:-$@}` expansion with non-space `IFS`, disabling `lastpipe` under `set -m`, exact Bash 5.2/5.3 exit-status propagation (`&&`/`||`/`!`) for invalid `[[ =~ ]]` regexes, `${a[2]@a}` / `${ui[@]@a}` parameter transforms, `EXIT` trap on redirected `{ false; } >f` under `set -e` in script files, arithmetic nameref single-element warning, `printf %.Nq`/`%.NQ` + C-locale escaping + `-v` integer-arithmetic errors, `globstar` symlink-dir skipping & deduplication, here-string `\0` truncation, and byte-level `getopts`.
- **Built-in applets & gawk / GNU extensions (`src/applets/{awk,sed,jq,fs_ops,sys_ops,small,text,mod}.rs`, `src/fast.rs`)**:
  - `awk`: implemented `BEGINFILE`/`ENDFILE`/`ERRNO` (with `nextfile` semantics), `gensub`, `strtonum`, `patsplit`, `asort`/`asorti` (10 `@...` sort modes), and fatal `rc=2` on scalar-then-array misuse.
  - `sed`: implemented GNU `F` filename command, parse-time & runtime `s///` RHS backreference validation, and invalid/duplicate `s///` flag rejection (`0`, `gg`, `pp`, multiple numbers).
  - `jq`: fixed duplicate `--arg`/`--argjson` precedence (first wins).
  - `mkdir` / `rmdir` / `mktemp` / `realpath` / `du` / `touch` / `cmp`: preserved trailing slashes and intermediate permissions under restrictive `umask` in `mkdir -pv`, rejected `.`/`x/.` in `rmdir -p`, added `mktemp -u` non-directory parent check, added userspace symlink loop detection + `-P`/`-s` fixes in `realpath`, aligned `du --apparent-size` directory size to `0` and added `-H`/`-P`/`--si`/`-s -d0`/`-t`/`--exclude`/`-X`/`--files0-from`, fixed `touch -r ref -d 'UTC 1 day'` across DST, and fixed `cmp - -`, octal/binary/unit parsing, and stdout write error reporting.
  - `wc` / `uniq` / `cut` / `tr` / `paste` / `comm` / `nl` / `shuf` / `od` / `seq`: `POSIXLY_CORRECT` NBSP handling and `--files0-from=-` rejecting `'-'` in `wc`; Turkish/Azeri `uniq -i`, leading whitespace in numeric options, and unambiguous GNU long-option prefix matching (`tr`/`uniq`/`shuf`); `cut` space/comma range validation, `-d $'\n'`, and `-z` trailing delimiter; `tr` equivalence/character class validation; `paste` parallel deferred directory error; Unix `comm` `strcoll_l` locale collation; `nl` multibyte `-d`; `shuf --random-source`; `od -S+N` and `-S -N` cutoff flush; `seq` comma-decimal locales.
- **Docs**: switched repository default `README.md` to Simplified Chinese (`README.en.md` for English).

### Performance
- **`awk` & `[[ =~ ]]` bottlenecks (`src/applets/awk.rs`, `src/shell.rs`)**:
  - `Val::Str(Rc<String>)` with in-place `Rc::make_mut` self-concatenation eliminated $O(N^2)$ string accumulation (`awk_concat_400k`: `11,545 → 47.1 ms`, **244.9×**, RAM `7.9 → 1.8 MiB`; `awk_concat_200k`: **60.9×**; `awk_out_10k`: **21.1×**; `awk_out_180k`: **73.3 ms**).
  - `Rc<Regex>` preserved per-regex DFA caches (in both `awk` and `[[ =~ ]]` `COND_RE_CACHE`) and added single-match/no-match fast paths (`awk_sub_180k`: `1,100 → 76.4 ms`, **14.4×**; `awk_gsub_180k`: `1,092 → 117.7 ms`, **9.28×**; `cond_regex_5k`: **2.29×**).
  - Indexed `OrdMap` with `FxHashMap<Rc<str>, usize>` and sped up numeric loops (`awk_num_loop_10m`: `705 → 412 ms`, **1.71×**; `awk_map_180k`: **-5.1%**).
- **Built-in `jq` wide objects (`src/applets/jq.rs`)**:
  - Added thresholded `FxHashMap` index (`JObj`, threshold 32 keys) eliminating $O(N^2)$ parsing & lookup (`jq_wide_50k_last`: `3,163 → 36.0 ms`, **88.0×**; `jq_wide_50k_first`: **83.6×**; `jq_wide_25k`: **28.5×**; `jq_wide_10k`: **8.75×**).
- **`xargs` & `find -exec` in-process applets (`src/applets/{xargs,find,mod}.rs`, `src/builtins.rs`)**:
  - Routed `:`, `true`, `false`, `echo`, and stateless built-in applets in-process (`find_exec_echo_1k`: `12,766 → 31.1 ms`, **411.0×**; `xargs_n100_100k`: `13,438 → 40.5 ms`, **331.9×**; `xargs_n1000_100k`: **52.0×**; `xargs_n6000_12k`: **4.90×**).
- **Core shell hotpaths & binary size**: zero regression across core loops (`arith_loop` **-4.1%**, `echo_printf` **-1.5%**, `string_ops` **-2.5%**, `func_calls` **-0.2%**); **zero new Cargo dependencies** (17 Windows crates / 18 total); Windows x64 Dist (`BUILD_STD=1`): **2,038,272 B** (1.94 MiB).

### Verification
- Added comprehensive integration test `v109_post_audit_regressions` in [tests/compat_regressions.rs](tests/compat_regressions.rs).
- **78/78** Rust unit & black-box tests (`cargo test --release --locked`, 48 unit + 30 integration), **181/181** `jq`, **61/61** `awk-gawk`, **30/30** Windows special, **5/5** standby, **908/908** `compat-edge --suite all` (`exact: 867`, **0 regressions**, Dist == Stable 908/908 parity), **886/886** `--no-inproc` (**0 regressions**), all 10 extra `compat-edge` suites (**0 regressions**), **461/490** local Windows Conformance (**+1 fixed** `umask-cmdsubst-pipeline`, `new_fail: 0`), **772/785** WinSuite (`new_fail: 0`), and **38/38** audit replay probes.

## [1.0.9] - 2026-12-17

### Fixed
- **P0 data safety & `v1.0.9` audit regressions (`src/applets/{text,diff}.rs`, `src/builtins.rs`)**:
  - `uniq`: prevented `uniq in in` in-place truncation by buffering/writing safely when input and output refer to the same file (`F-2`).
  - `od` / `tac`: preserved shared stdin stream positions across `od -j` and `tac -`, validated `-N 0` file opens, suppressed trailing `0000000` when all opens fail, and rejected conflicting `-S` + format flags (`F-1`, `F-4`, `F08`, `F09`).
  - `split`: implemented GNU auto-extending suffix widths, `-a` exhaustion exit `1`, `--numeric-suffixes=FROM`, `-e`/`--elide-empty-files`, `-n N|K/N|l/N|l/K/N|r/N|r/K/N`, and bundled short options (`P-1`, `F13`, `APP-18`).
  - `diff`: unified `diff -q` binary output (`Files ... differ`), echoed original flags in `diff -r` headers, and added descending-`k` Myers tie-breaking with GNU `shift_boundaries` post-pass (`F01`, `F02`, `F-3`, `APP-21`).
  - `sort` / `join`: added 64-bit exact integer tie-breaking for `sort -n`, `PreKey::GenNum` for `sort -g`, multi-char `-t` rejection, `join -i` file1 casing preservation, default order checks (`--check-order`/`--nocheck-order`), and `join -z` (`APP-03`, `F04`, `APP-15`, `F05`, `APP-16`, `F06`, `APP-11`, `F07`, `APP-17`).
  - `printf`: returned exit `1` on empty numeric arguments like `printf '%d' ''` (`F12`).
- **Built-in applets (`src/applets/{sed,grep,awk,xargs,fs_ops}.rs`)**:
  - `sed`: restricted regex address flags to uppercase `I`/`M` (fixing `/pat/i text`), added `s///M` multi-line substitution, and isolated missing trailing newlines across multiple input files (`APP-01`, `APP-10`, `APP-20`).
  - `grep`: fixed `-w` on non-word tokens via boundary checks, handled `-r` on single regular files and implicit `.`, and added `--group-separator`, `--no-group-separator`, and `-T` (`APP-02`, `APP-05`, `APP-13`).
  - `awk`: preserved exit `2` for unreadable files across `END`, formatted exact integers above `1e15`, preserved current-record fields when mutating `FS`/`FPAT`/`FIELDWIDTHS`, and implemented `IGNORECASE` (`APP-06`..`APP-09`).
  - `xargs`: rejected unclosed quotes with exit `1`, implemented standard exit codes (`123`/`124`/`126`/`127`), and added `-a`/`--arg-file`, `--max-args`, `--max-lines`, `--replace`, `--delimiter`, `--max-chars`, and `--max-procs` (`APP-23`..`APP-25`).
  - `ls`: human-readable `total` under `-lh`, plus `-m`, `-Q`, `-I`, and `--hide` (`APP-26`, `APP-27`).
- **Shell language, error recovery & builtins (`src/{ast,parser,jobs,shell,expand,builtins,main}.rs`)**:
  - Bash 5.3 per-line error recovery (`Flow::CmdAbort`, `Flow::IntArith`, `RedirErr`, `ParamOp::BadSubst`) so expansion/subscript/readonly/integer-arithmetic errors abort the current logical line instead of terminating scripts (`SC-01`).
  - `[[ -R ]]` / `test -R` nameref tests (`SC-02`/`R-09`), `export -f` & `BASH_FUNC_*%%` inheritance (`SC-05`/`R-03`), unified `CallFrame` stack (`BASH_SOURCE`, `BASH_LINENO`, `FUNCNAME`, `caller`, `SC-06`/`SC-07`/`R-05`), and source-preserving `declare -f`/`type`/`command -V` (`SC-08`/`R-04`).
  - `local` with no arguments prints current-frame locals only (`SC-09`); `shopt -o`, `set +o`, `set +B`, `xpg_echo`, `sourcepath`, and default-on `globasciiranges` (`SC-10`/`SC-11`/`R-07`).
  - Special variables `PPID` (Unix `getppid` / Windows `NtQueryInformationProcess`), `UID`, `EUID`, `SHELLOPTS`, `BASHOPTS`, `SRANDOM`, `BASH_EXECUTION_STRING`, `DIRSTACK`, and `SECONDS` assignment baseline (`SC-12`/`SC-13`/`R-01`/`R-02`).
  - `break`/`continue` argument validation & subshell loop-depth reset (`SC-15`/`SC-16`), `declare -p` associative key quoting (`SC-17`), `times` (`SC-18`), `BASH_COMMAND` expansion (`SC-19`/`R-08`), `RETURN` trap `$?` semantics (`SC-20`), clearing `$_` after assignment-only commands (`SC-21`), `BASH_ENV` (`R-06`), `command_not_found_handle` (`R-10`), `read -i` (`R-11`), and `trap -p` subshell snapshots (`R-12`).

### Performance
- **Linear-space `diff`, worst-case heuristic & streaming `-q` (`src/applets/diff.rs`)**:
  - Replaced Myers per-iteration state cloning ($\Theta((N+M)\cdot D)$ memory) with zero-copy `Line<'a>` (`memchr_iter`), open-addressed `u32` line-key interning, missing-line pruning, linear-space bidirectional Myers (1986 §4b), GNU `too_expensive` heuristic (`sqrt(n+m).max(256)`), and incremental $O(N)$ `unified()` hunk tracking (`diff_perm_20k` **49.4×**, `diff_bswap_20k` **15.2×**, `diff_repeat_50k` **12.9×**, `diff` 50k/500 edits peak RAM **110×** lower).
  - Extended streaming `diff -q` to `-` stdin (`100.0 → 0.9 MiB`, **111×** less RAM) and added streaming normalized-line `diff -q` for `-i`/`-b`/`-w`/`-B`/`--strip-trailing-cr` (`56.7 → 0.8 MiB`, **71×** less RAM, **1.46×** faster).
- **Constant-memory streaming for 12 text applets & faster `cmp`/`grep`/`sort` (`src/applets/{text,small,grep}.rs`)**:
  - Converted `head` (negative `-n`/`-c`), `tail`, `uniq`, `nl`, `fold`, `tac`, `comm`, `paste`, `join`, `split`, `base64 -d`, and `od` to constant-memory streaming (**`0.77–1.53 MiB`** peak RAM on 16–128 MiB inputs, **65×–648×** memory reduction; `cut` 100k **-47.3%**).
  - Added parallel numeric `sort -n` (`par_sort_num`, **-55.8%**), 16-byte zero-alloc parallel `KeyRec` for `sort -f`/`-b`/single `-k` (`sort -f` **3.41×**, `sort -k2` **3.12×**), parallel multi-key merge sort (`1.85×`), and binary min-heap streaming `sort -m` (**1.72×**).
  - Bumped `cmp` chunk buffer to 128 KiB (**2.86×** on 50 MiB); added exact-line literal fastpath (`^a$` **10.6×**), `whole_buf_mode` multi-line anchors (`grep -E -c` **3.34×**), and 8-thread newline-aligned parallel `grep -c` (`grep -c` literal **1.26×**).
- **Shell core $O(n^2)$ elimination & zero-regression hotpaths (`src/{parser,pattern,expand,shell,builtins}.rs`)**:
  - Eliminated $O(K^2)$ `extglob` parsing (**29.1×**), $O(n^2)$/`O(n^3)` parameter replacement & prefix/suffix trimming (`replace_star_2k` **96.0×**, `replace_lit_16k` **29.3×**, `trim_star_16k` **11.1×**), and `${#BIG}`/`${BIG:o:l}` full-string clones (**1.83×**).
  - Added 16-entry MRU regex cache for `[[ =~ ]]` (**3.25×**), zero-alloc ASCII glob matching (**1.16×**), `Arc<FuncEntry>` + zero-alloc `CallFrame`, single-byte special-variable fast gate, and lazy zero-alloc `printf` locale check (core hotpaths faster than pre-audit `v1.0.9`: `arith_loop` **-3.1%**, `string_ops` **-11.3%**, `func_calls` **-8.2%**).
- Zero new crate dependencies (17 Windows crates / 18 total in `Cargo.lock`); Windows x64 Dist (`BUILD_STD=1`): **1,986,560 B** (1.89 MiB).

### Verification
- Added 510-case DP-oracle unit test `linear_myers_matches_dp_oracle` in `src/applets/diff.rs` and `perf_streaming_and_linear_diff_regressions` + `v109_audit_regressions` in [tests/compat_regressions.rs](tests/compat_regressions.rs).
- **77/77** Rust unit & black-box tests (`cargo test --release --locked`, 48 unit + 29 integration), **181/181** `jq`, **30/30** Windows special, **17/17** Linux process tests, **5/5** standby, **908/908** `compat-edge --suite all` (`exact` improved `860 → 867`, **0 regressions**, Dist == Stable 908/908 parity) & **886/886** `--no-inproc` (`exact` `846 → 853`, **0 regressions**), **460/490** local Windows Conformance (`new_fail: 0`), plus full `v1.0.9` audit replay (`compat-shell fa01..fa20` 40/40, `repro` 22/22, `root` 40/40, worst-case `diff -u` patch reconstruction 4/4).

## [1.0.8] - 2026-12-16

### Fixed
- **Priority `v1.0.7` (`6234198`) audit regressions (F01–F03)**:
  - `tee` (F01, `src/applets/text.rs`): implemented 5-mode `--output-error` policy (`warn`, `warn-nopipe`, `exit`, `exit-nopipe`, default) with unbuffered 8 KiB direct fd writes (stdout first, then files), immediate exit 1 without touching later targets on `exit`/`exit-nopipe` open or write failure, and immediate SIGPIPE (`141`) on default broken pipe.
  - `cmp` (F02, `src/applets/small.rs`): enforced `i64::MAX` upper bound on skip/limit values, supported leading whitespace, `+`/`-0`, `0x` hex, `0` octal, and GNU `k`/`kB`/`KB`/`KiB`..`EiB` suffixes while rejecting `c`/`w`/`b`, used `SeekFrom::Current` on regular files, and switched comparison to an unmonomorphized 8 KiB chunked reader (~2× faster on 5 MB identical inputs).
  - `base64` (F03, `src/applets/text.rs`): accepted leading ASCII whitespace, `+`, and `-0` in `--wrap`/`-w` while preserving strict `=` padding validation in `-d`.
- **Shell & builtins (`src/builtins.rs`, `src/expand.rs`, `src/shell.rs`, `src/jobs.rs`)**:
  - POSIX redirections: ran brace expansion before `expand_nosplit` under `set -o posix` so `printf NEW > {x,y}` fails as an ambiguous redirect without splitting/globbing `$v` or `*.log`.
  - `unset`: clustered short flags, `-nv`/`-vn` nameref-only deletion with readonly checks, `-v -f` conflict rejection, exit 2 on unknown options, and scalar subscript restriction to `[0]`.
  - `EXIT` traps & POSIX `return`: prevented self-reinstalled `EXIT` traps from re-firing; returned exit code 2 for top-level/EXIT-trap invalid `return` under `set -o posix`.
  - `type` / `command` / `hash`: clustered option flags (`-at`/`-ap`/`-aP`/`-af`/`-tf`), `--`, `-f` function bypass, `-P` PATH-only lookup, function definition display, mixed `command -v`/`-V` exit status, and full `hash` (`-r`/`-d`/`-t`/`-p`/`-l`/`--`, cleared on `PATH` change).
  - `wait`: supported array subscript targets in `-p` (unset before waiting) and forgot waited PIDs under `set -o posix` so re-waiting returns 127.
  - `printf -v` & `%Q`: truncated `printf -v` values at the first NUL byte and implemented `%Q` (raw precision truncation before shell quoting and field width).
  - `getopts`: clamped `OPTIND` to `$# + 1`, honored `OPTERR=0`, unset `OPTARG` on non-silent missing option argument, handled leading `::`, and advanced `OPTIND`/`OPTARG` before validating/assigning target variables.
  - `mapfile` & `umask` & `test`: trimmed whitespace on `mapfile` numeric arguments with `u32` `-O` index wrap; accepted `0..=0o7777` octal masks and printed symbolic output for `umask -S <mode>`; implemented `test`/`[`/`[[` `-ef` via file-ID comparison (hardlinks) and rejected empty paths in `-ef`/`-nt`/`-ot`.
- **Built-in applets (`src/applets/{fs_ops,sys_ops,text,small,mod}.rs`, `src/fast.rs`)**:
  - `mv`: rejected `-t`+`-T`, multiple `-t`, and extra `-T` operands; separated interactive flags from `--update=older|none|none-fail`; checked skip policy before hardlink same-file error; compared `lstat` mtime for `-u`; added `--strip-trailing-slashes` and `-b`/`--backup`/`-S`.
  - `touch`: combined `-r ref -d spec` using ref atime/mtime as base (preserving base offset for pure relative offsets across DST and supporting leading `UTC` TZ tokens); added `-h`/`--no-dereference` (`AT_SYMLINK_NOFOLLOW` / `FILE_FLAG_OPEN_REPARSE_POINT`).
  - `realpath`: preserved literal `\` in relative output on non-Windows and fixed all 48 `-s`/`-se`/`-L`/`-eL` missing-parent, non-directory-intermediate, and dangling-symlink cases.
  - `paste` / `nl` / `comm` / `od` / `tail` / `cut` / `tr`: parallel `paste` opens/reads named files before consuming stdin `-`; `nl` detects line-number overflow and honors `RE_DOT_NOT_NULL` in `C`/`C.UTF-8`; `comm` suppresses default order warnings until an unpairable line is seen; `od` adds `--endian`, short aliases (`-D/-O/-h/-l/-I/-L/-F/-H/-X/-S`), shortest round-trip float formatting, and multi-type column padding; `tail` rejects `-2q`; `cut -c` uses byte mode in `C`/`POSIX` locale; `tr` warns on ambiguous octal escapes `> \377`.
  - `nproc` / `uname` / `sleep`: `nproc` handles `--`, unknown option rejection, Unix `_SC_NPROCESSORS_ONLN` under `--all`, and exported `OMP_NUM_THREADS`/`OMP_THREAD_LIMIT`; `uname` supports `--`/`--help`/`--version`/`-p`/`-i` (`unknown`, omitted in `-a`) and real `libc::uname`; `sleep` supports GNU option permutation, `--`, hex floats (`0x1p-10s`), and `-0`.

### Performance & Binary Size
- Outlined `unset_builtin` and cold builtins, deduplicated cold error formatters (`err_msg`/`err_extra`/`err_val`/`err_arg_for`, `Shell::err_kv`/`err_kv2`), merged `od` float formatting (removing the sole `f32::parse` monomorphization), de-monomorphized `cmp_readers`, and reused `HashMap<String, String>` for `hash_tbl`.
- Paired A/B vs official `v1.0.7` Dist: all 6 core long shell loops faster (**-1.3% to -5.3%**), `cmp` 5 MB **-50.8%**, `cut -c` in `C` locale **-40.1%**, `unset` **-7.6%**, `mapfile` **-7.3%**.
- Zero new crate dependencies (17 Windows crates / 18 total in `Cargo.lock`).
- Windows x64 Dist (`BUILD_STD=1`, nightly `6c709eb42`): **1,892,352 B** (1.80 MiB, +9.7 KB vs `v1.0.7`); Windows x64 Stable MSVC Release: **2,227,200 B** (2.12 MiB).

### Verification
- Added `v107_6234198_audit_regressions` (including `#[cfg(unix)]` cases) in [tests/compat_regressions.rs](tests/compat_regressions.rs).
- **74/74** Rust unit & black-box tests (`cargo test --release --locked`, 47 unit + 27 integration), **181/181** `jq`, **30/30** Windows special, **5/5** standby, **908/908** `compat-edge --suite all` & **886/886** `--no-inproc` (**0 regressions** vs `main` baseline, Dist == Stable 908/908 parity), **772/785** WinSuite (`new_fail: 0`), **462/490** Windows CI Conformance (460/490 local), **485/490 (99.0%)** Linux Conformance vs GNU Bash, and **38/38** unpacked MCP self-tests.

## [1.0.7] - 2026-12-15

### Performance
- **Directory enumeration fast paths (`src/applets/fs_ops.rs`, `src/applets/find.rs`)**:
  - `ls`: added plain-listing fast path (zero `PathBuf` allocations and zero `symlink_metadata` syscalls); reused `DirEntry::file_type()` and Windows `DirEntry::metadata()` (`WIN32_FIND_DATAW`) cached in `LsEntry` across long formatting and block totals.
  - `find`: reused `DirEntry::file_type()` for `-type` and directory traversal, conditionally cached Windows `DirEntry::metadata()` only when `expr_needs_meta()` requires attributes (`-size`/`-mtime`/`-printf`), and reused DFS path buffers.
  - `du`: cached Windows `DirEntry::metadata()` during walk and inline-accumulated hidden leaf entries without sorting when `depth >= max_depth`.
  - Added reproducible benchmark script [bench/dir_enum_bench.py](bench/dir_enum_bench.py).
  - Paired A/B benchmarks on 3,000-file trees (`v1.0.7` Dist vs `v1.0.6` Dist & Git Bash): `ls` **9.09×** (289.9 → 31.9 ms, 0.20× of Git Bash), `ls -l` **8.37×** (301.1 → 36.0 ms, 0.05×), `ls -F` **10.37×** (314.0 → 30.3 ms, 0.05×), `ls -lt` **8.48×** (242.3 → 28.6 ms), `ls -R` **7.99×** (251.6 → 31.5 ms), `find -type f` **9.28×** (224.3 → 24.2 ms, 0.16×), `find -type f -size +0c` **12.91×** (317.2 → 24.6 ms, 0.05×), `du -s` **6.83×** (144.3 → 21.1 ms, 0.05×).

### Fixed
- **`7e49830` regression (`src/applets/find.rs`)**:
  - Switched `find -regex` matching to `regex::bytes::Regex` so `LC_ALL=C find ... -regex '.*'` no longer fails regex compilation under `(?-u)`.
- **Shell & builtins (`src/builtins.rs`, `src/expand.rs`, `src/shell.rs`)**:
  - `cd` / `pushd` / `popd` / `dirs` (FL-01): added `-L`/`-P`/`-e`/`-@`/`--`, `CDPATH`, `OLDPWD` guard when `PWD` is unset, and full Bash stack semantics (`-n`, `+N`/`-N`, literal `-n` push, swap-before-cd, `~` shortening).
  - `IFS` word splitting (FL-07): fixed splitting of unquoted literals inside `${v:-...}`/`${v:+...}` while preserving quoted/escaped segments, and aligned unquoted `$@`/`$*`/`${a[@]}`/`${a[*]}` `IFS[0]` joining and leading-whitespace absorption with Bash.
  - `read` (FL-08): bypassed whitespace fast path when `IFS` contains non-whitespace delimiters, stripped a single trailing non-whitespace `IFS` delimiter on the last variable when no surplus fields exist, and preserved backslash escapes for `read -a`.
  - Parameter `@` transforms (FL-09): returned unset state for unset vars, emitted per-byte UTF-8 octal for control chars in `@Q`, honored `C` locale in `@U`/`@L`/`@u`/case-mod, restricted `@k`/`@K` key-value formatting to whole arrays, and aligned `@A`/`@a` on positional params, empty assoc arrays, and declared-unset arrays.
  - `printf` (FL-11): strict option parsing (`-v`/`--` only, unknown options return 2), separated signed/unsigned/float/hex-float parsing (`strtoimax`/`strtoumax`/`strtod`) with partial output + exit status 1, preserved `-0.0`, C-locale char constants, and missing hex/unicode digit warnings.
  - POSIX special builtins & `umask`/`ulimit`: persisted prefix assignments on special builtins under `set -o posix` (including `export`/`readonly` decl-assigns) and aborted on missing `.` targets; added symbolic `umask` (`u=rwx,g=rx,o=`) and real Unix `getrlimit`/`setrlimit` for `ulimit`.
- **Built-in applets (`src/applets/{text,fs_ops,grep,sys_ops,diff,small,mod}.rs`, `src/fast.rs`)**:
  - `shuf` (FL-02), `tr` (FL-03, incl. `[=c=]` and octal overflow), `cut` (FL-04, NUL `-d ''`/`--output-delimiter=''` and strict validation), `grep` (FL-05, strip `\r` only on Windows text mode), `mktemp` (FL-06), `env` / `printenv` (FL-10, `--` assignments, bundled flags, `-C`/`-0` validation, temp-assign passthrough).
  - `seq` (FL-12): exact scaled `i128` decimal path (values beyond `i64::MAX` / `2^53`, scientific notation, exact endpoints), hex floats, `-w` width calculation, strict `-f` validation.
  - `expr` (FL-13): arbitrary-precision integer arithmetic, `00`/`-00` falsiness, short-circuit `|`/`&` with syntax-checked skipped RHS, locale-aware string ops, and a dedicated POSIX BRE leftmost-longest matcher with `\1`..`\9` backreferences.
  - `wc` (FL-14): control/NUL word characters, chunk-safe GNU Unicode whitespace classification, `--total=auto|always|only|never`, `--files0-from=F`.
  - `basename` / `dirname` (FL-15): strict option stop (`+as:z`), bundled `-zs.txt`, `POSIXLY_CORRECT` handling.
  - Prior `f938ce1` sweep: raw-byte `diff`, directory-safe `cmp` with hex/repeated `-i`/`-n` and dual-stdin `- -`, validated symbolic/octal `mkdir -m` and `rmdir -pv`, directory/`TZ`/`-r`/`-t` `touch`, Unix sparse-block & inode-dedup `du` with `DU_BLOCK_SIZE`/`BLOCK_SIZE`/`BLOCKSIZE`, `tee` write/flush & `-p`/SIGPIPE handling, `base64 -d` non-zero padding rejection, `comm` NUL/conflicting `--output-delimiter`, and `od` `-tf4`/`-tf8`/`-a`/`z`/LCM width/hex `-j`.

### Binary Size & Dependencies
- Zero new crate dependencies (17 Windows crates / 18 total in `Cargo.lock`).
- Windows x64 Dist (`BUILD_STD=1`, nightly `995a63205`): **1,882,624 B** (1.80 MiB, +78.3 KB vs `v1.0.6`); Windows x64 Stable MSVC Release: **2,215,936 B** (2.11 MiB).

### Verification
- Added `v106_f938ce1_compat_regressions` in [tests/compat_regressions.rs](tests/compat_regressions.rs).
- **73/73** Rust unit & black-box tests (`cargo test --release --locked`, 47 unit + 26 integration), **181/181** `jq`, **30/30** Windows special, **5/5** standby, **908/908** `compat-edge --suite all` & **886/886** `--no-inproc` (**0 regressions** vs `main` baseline), **460/490** Windows Conformance, **485/490 (99.0%)** Linux Conformance vs GNU Bash, and **38/38** unpacked MCP self-tests.

## [1.0.6] - 2026-12-14

### Fixed
- **Deep shell & expansion compatibility (`src/shell.rs`, `src/parser.rs`, `src/expand.rs`, `src/arith.rs`, `src/builtins.rs`)**:
  - Resolved all **61/61** double-reference-confirmed diffs from the 200 new deep edge cases (`deep-*`), covering dynamic/moved fd propagation (`>&-`/`{fd}>&-`), `set -u` exit semantics (`-u` 127 vs `-eu` 1), `trap RETURN`/`ERR` across `source`/subshells/pipelines, RHS-before-LHS arithmetic assignment & nameref subscript side effects, `${v@A}`/`${v@K}`/`${v@P}`, `shopt -s nocasematch` parameter substitutions, `read` negative/invalid `-n`/`-N` validation, `extglob` stripping, `<<-` heredoc tab-stripping with line continuations, and prefix temporary assignments (`K=v M=$K env`, `K=v export K`).
  - Fixed `printf` precision/format edge cases (`%.*s` with negative precision, `%#08x`, `%.0d`, `%#.0o`, `%b` octal escapes), `diff -wB`/`-bB` blank-line whitespace handling, and `test -e ''`.
- **Built-in `jq`, `awk`, `date`, `tr`/`wc`/`od`/`cmp`/`comm` (`src/applets/*`)**:
  - `jq`: exact decimal comparison for large integer literals (`1000000000000000001 == 1000000000000000000`), `1e309 * 0 -> null`, `i128` modulo precision, `null | has(...)`, multi-target `|= empty`, `from_entries` `Value` key, and multi-file error continuation.
  - `awk` / `date`: 3-arg `match(..., arr)` start/length, 4-arg `split(..., sep)`, `FPAT`, `FIELDWIDTHS`; GNU `date` negative fractional `@` epochs, DST spring-forward gap rejection, IANA `TZ` transitions, ISO `%G/%g/%V`, `%U`/`%W`, `%3N`/`%0e`/`%c`, and `--rfc-3339`.
  - `tr` extra-operand validation, `wc -m -L` UTF-8 display width, `od -j` past-EOF rejection, `cmp -i` skip offsets, and `comm` unsorted-input status.
- **10-module downstream applet compatibility sweep (`src/applets/{text,sed,sums,find,fs_ops}.rs`, `src/pattern.rs`, `src/fast.rs`)**:
  - `head` / `tail`: exact bounded fd reads for `head -c` (no pipe over-read), saturating oversized counts to `u64::MAX`, obsolete `-2q`/`-2c` count forms.
  - `cat` / `tac` / `fold`: unified cross-file `cat` state (`-n`/`-b`/`-s`/`-E` showing CRLF as `^M$` even without `-v`); `tac -s ''` (NUL separator), right-to-left overlapping separator search, and missing `-s` arg rejection; `fold -b` control handling and `-w 1` column wrap.
  - `uniq`: GNU 3-boolean output model (`-du`/`-Du`/`-cD`), `--all-repeated[=none|prepend|separate]`, `--group[=separate|prepend|append|both]`, UTF-8 char stepping for `-w`/`-s` vs `LC_ALL=C`, `-z -f` newline field separator, long-option and extra-operand validation.
  - `paste` / `nl`: `paste -d` `\r`/`\b`/`\f`/`\v` escapes, trailing-`\` rejection, and `-s` missing-file continuation; `nl` logical page sections (`\:\:\:`/`\:\:`/`\:`, `-p`, `-h`/`-f`/`-d`/`-l`) and strict option validation.
  - `sed`: reject 2-address `q`/`Q`, fix `Addr::Last` EOF range closing (`1,$c`/`$,$c` vs unclosed `/a/,/b/c`), `N` skipping range bounds, `q` trailing separator, and `-s` cross-file unterminated state.
  - `md5sum` / `sha256sum`: reject conflicting check/generate flags, `\`, `\n`, `\r` filename escaping/unescaping, BSD `--tag` `-c` verification, blank & `#` comment lines under `--strict`, and stderr open errors under `--status`.
  - `find` / `ls` / `realpath`: real Unix `ctime`, signed future ages (`-mmin -0`/`-mtime 0`), strict `-size`/`-type`/`-xtype`, default Emacs `-regex` + `-regextype`, `LC_ALL=C` POSIX classes, gnulib `%f`; `ls` last-sort-wins (`-tS`/`-St`), order-independent `-ul`/`-lu`, `-v` version sort, `--group-directories-first` with `-r`, `-F dirlink`, `-L`/`-lL` broken symlinks, `POSIXLY_CORRECT` 512-byte blocks; `realpath` 3-way canonicalization (`AllButLast`/`Existing`/`Missing`), `-se`, and strict `--relative-to`/`--relative-base` validation.

### Performance & Binary Size
- Deduplicated cold error/formatting paths across shell core and applets, unified `head`/`tail` option parsing, added fast slice copy in `cat` and single-syscall `canonicalize` fast path in `realpath`.
- Zero new dependencies (17 Windows crates / 18 total in `Cargo.lock`). Windows x64 Dist (`BUILD_STD=1`) is **1,804,288 B** (−1,024 B vs v1.0.5); Stable Release is **2,258,432 B** (−8,704 B vs v1.0.5).
- Paired A/B benchmarks vs v1.0.5 Dist are neutral to faster across core shell and touched applets (`tac` −27.1%, `nl` −5.0%, `cat` −5.4%, `arith_loop` −3.2%, `redirect` −6.1%, `read_chars` −7.8%, `realpath` −1.4%).

### Verification
- Expanded [tests/compat-edge](tests/compat-edge/README.md) to **908 cases / 2,680 runs** (`+200` deep cases + 10 downstream focused suites + 24 focused `jq` cases): 0 confirmed diffs on all 502 extended cases (`61 → 0`), 58/61 resolved in first downstream round, 10/10 modules verified in second downstream round (396/396 matrix groups, 0 regressions).
- 72/72 Rust unit & black-box tests (`cargo test --release --locked`), 5/5 standby, 181/181 jq, 30/30 Windows special, 460/490 Conformance, 772/785 WinSuite, 38/38 unpacked MCP self-tests.

## [1.0.5] - 2026-12-13

### Fixed
- **Redirections and noclobber (`src/shell.rs`, `src/parser.rs`)**: enforce `set -C` (`noclobber`) on `&>` / `>&` redirections; reject unsupported dynamic file descriptor assignments (`exec {fd}>file`) before creating or truncating targets; fix fd-move (`>&-` / `{fd}>&-`) propagation across lists and subshells.
- **`lastpipe` and control flow (`src/shell.rs`, `src/builtins.rs`)**: propagate `exit`, `return`, `break`, `continue`, `EXIT`/`ERR` traps, and `getopts` state cleanly from `lastpipe` final stages and sourced scripts.
- **Typed arrays, compound append & expansion (`src/shell.rs`, `src/expand.rs`, `src/builtins.rs`)**: fix v1.0.4 regression where `m+=([k]+=B [next]=C)` on associative arrays dropped subsequent keys; honor `-i`/`-u`/`-l` attributes on indexed and associative array elements, `read`, and `printf -v`; fix empty array parameter expansion, `local -I`, `export -n` on locals, `extglob` replacements, and `[[ -v 'm[$k]' ]]`.
- **NUL bytes and text applets (`src/builtins.rs`, `src/applets/*`)**: preserve NUL-byte counting and stream position in `read -n/-N`; fix `base64 -d` strict validation of incomplete/corrupt input; align `grep`, `sed -z`, `awk` regex `RS`/`RT`, `sort -n` signed numbers, `cut -b` overlapping ranges, and `cmp` exit/output edge cases with GNU tools.

### Performance & Binary Size
- **Shell & pipeline engine (`src/shell.rs`, `src/arith.rs`, `src/builtins.rs`)**: increase Windows anonymous pipe buffers to 256 KiB; add `Value::Int(i64)` and compiled `for (( ))` arithmetic expressions with `FxHashMap` parse cache; fuse common stateless 2-stage pipelines (`cat <file> | grep/egrep/fgrep`, `sort | head -n K`) without spawning extra threads or pipes; use `memchr` in `read`.
- **Built-in applets (`src/applets/text.rs`, `grep.rs`, `awk.rs`, `sed.rs`, `sums.rs`)**:
  - `sort`: 16-byte 8-byte-prefix-packed `PlainRec`, multi-core `std::thread::scope` parallel merge sort, and zero-allocation streaming top-K max-heap for `sort | head` (up to **12.8×** faster on 200k-line `sort | head -n 5`, **4.1×** faster on full 200k-line `sort`).
  - `grep`: 256 KiB whole-buffer SIMD `memmem`/regex scanning and deterministic multi-file parallel scanning for `grep -rn` (**2.5×–3.6×** faster on 50 MiB logs and 500-file trees; `cat | grep -c` **3.2×** faster).
  - `awk` / `sed` / `base64` / `wc` / `sha256sum`: zero-alloc single-byte `RS` reading and lazy field slicing in `awk` (**2.6×**); chunked `memmem` literal `s///g` in `sed` (**2.4×**); single-pass streaming `base64` encoder (**2.7×**); $O(1)$ `wc -c` stat + SIMD `wc -l` (**3.2×–6.8×**); 256 KiB read buffer + `opt-level = 3` on `sha2` (**2.0×**).
  - Reversed the v1.0.4 `pipeline_12` (+1.5%) and `standby_mix` (+0.9%) regressions to **−45.9%** and **−8.3%**.
- **Smaller binary with fewer dependencies**: disabled default features on `md-5`/`sha2` (removing `const-oid`; 17 Windows crates total), shared a non-generic `compact_sort` for cold metadata sorts, and eliminated dead AST `PartialEq`/`Clone` and remaining SipHash maps. Dist binary is **1,805,312 B** (−512 B vs v1.0.4); Stable Release is **2,267,136 B** (−43,520 B vs v1.0.4).

### Verification
- Expanded [tests/compat-edge](tests/compat-edge/README.md) with 302 extended edge cases (708 total across `cases.txt` + `extended.txt`, 0 confirmed diffs on the 302 extended cases; base diffs reduced from 9 to 8 after fixing `exec {fd}>file`).
- 68/68 Rust unit & black-box tests, 5/5 standby, 181/181 jq, 30/30 Windows special, 19/19 randomized sort + 7/7 100k parallel sort checks, 460/490 Conformance, 772/785 WinSuite.

## [1.0.4] - 2026-12-12

### Fixed
- **Shell invocation and redirection**: `-n` checks syntax without running commands or creating files. Handle combined flags, `--`, `-s`, and invalid options consistently. Reject ambiguous redirections, including `$(<file)` with a multi-field target, before opening a file.
- **Execution and scope**: correct `errexit` and `ERR` trap propagation, `BASH_SUBSHELL`, trace output descriptors, `local -`, `declare -g`, temporary assignments, and `wait -n -p`. Subshells no longer consume their parent's jobs.
- **Expansion and input**: preserve empty quoted fields during IFS splitting, handle sparse arrays and name references to array elements, and respect case attributes. `read -n/-N` counts UTF-8 characters. `mapfile` and `readarray` handle callbacks, custom delimiters, offsets and limited reads without consuming later records.
- **Text tools**: distinguish NUL-delimited records (`grep -z`) from NUL-terminated filenames (`-Z`); fix match limits, context and status. Correct `sed` zero-address ranges, `sort -V` and multi-key ties, and `head`, `tail` and `wc` handling of zero counts, missing files, directories and shared input.

### Performance
- Avoid copying whole arrays for common queries and updates. Batch unrestricted `mapfile` reads, reuse sort keys and reduce redundant command lookup and file handling. No new dependencies.

### Verification and limits
- Added 17 black-box Rust tests and a [406-case differential suite](tests/compat-edge/README.md) covering script files, `-c`, standby and CLI options. Against Git for Windows Bash 5.3.15, the number of cases with differing exit status, stdout or final files fell from 179 in v1.0.3 to 9. Another 24 differ only in stderr bytes. These are selected cases, not a general compatibility rate.
- **Known differences**: avoid `exec {fd}>file` (the target can be truncated before the unsupported command fails). A later syntax error can prevent earlier lines from executing. Alias expansion, shared script stdin, CRLF, read timeouts, POSIX longest matches and non-BMP characters also have differences from the reference.

## [1.0.3] - 2026-12-05

### Fixed
- **`umask` in a subshell now applies to what the subshell creates (`src/umask.rs`, `src/builtins.rs`, `src/shell.rs`, `src/expand.rs`, applets)**: flash-sh runs subshells on threads, so a subshell's `umask` was only recorded and never applied: `(umask 077; touch f)` made a `644` file and `(umask 077; sh -c umask)` printed `0022`, while bash gives `600` and `0077`. Each subshell (`( … )`, `$( … )`, pipeline stages, `&` jobs, `>(…)` consumers) now keeps its mask on its own thread and applies it to redirection targets, `touch`, `mkdir` (every directory `-p` creates), `cp`, `tee`, `sort -o`, `sed w`, awk `>` / `>>`, and to the processes it starts. The process mask is still changed only by the main shell, so nothing leaks into the parent or into other subshells.
- **`cp` file modes (`src/applets/fs_ops.rs`)**: a new file gets the source's mode less the umask, and an existing destination keeps its own mode, as with GNU cp (before, both got the source's mode as is, e.g. `umask 077; cp f g` made a `644` copy).
- **Applet options (`src/applets/*`)**: unknown or unimplemented options are implemented or rejected instead of silently ignored (`find` permission tests, `rm` / `cp` / `mv -i`, `touch -h`, `ln -r` / `-n`, and others); `find -printf %k` reports allocated blocks; `ls -l` shows real owner and group names (lookups are serialized); `grep -u`, `realpath -L`, `find -xdev` and `rm --one-file-system` work. In a 510-case comparison against GNU coreutils, identical results went from 407 to 414.
- **`umask` no longer leaks out of a subshell** into the parent shell's process mask.

### Performance
- **`grep` with literal patterns is about 30% faster** (2 million lines, median of 9: `grep -c 7` 180.3 → 123.6 ms, `seq | grep -c 7` 141.5 → 100.3 ms), with output identical to GNU grep.

## [1.0.2] - 2026-12-05

### Security
- **Fixed: `${!x}` indirect expansion executed code in every released version up to and including v1.0.1.** In flash-sh 0.1.9 (the version in this repository's first commit and the one bundled in dsh-flash-presets 0.3.4 on npm; verified), v1.0.0 and v1.0.1 the *value* of `x` was parsed and run as shell code, so e.g. `x='a}$(touch /tmp/PWNED)${b'; echo "${!x}"` ran `touch`. Builds older than 0.1.9 are not in this repository and were not tested, but most likely carry the same code and are affected too. A `flash-sh --version` of 0.1.9 does **not** mean you are safe. Anyone who lets untrusted text reach a variable used with `${!x}` should upgrade to 1.0.2. Details of the fix follow.
- **`${!x}` indirect expansion no longer runs code (`src/expand.rs`, `src/parser.rs`)**: the value of `x` was spliced into `"${...}"` and parsed as a script, so `x='a}$(cmd)${b'` ran `cmd`. The target is now checked like bash's valid-name test: a variable name, `name[@]` / `name[*]`, `name[SUB]`, a positional number, or a special parameter (`@ * # ? - $ !`). A target that is not one of these shapes fails with `<value>: invalid variable name` (exit 1) and nothing runs; a well-formed `name[SUB]` whose subscript is not valid arithmetic (`a[$y]` with `y='$(cmd)'`) fails with the arithmetic error instead. `unset x; ${!x}` now reports `x: invalid indirect expansion` like bash 5. A subscript is read as one word and may use `$name`, `${name}`, `${name[i]}`, `${#name}`, `$((...))`, `$[...]`, `~` and quotes; `$(...)`, backquotes, process substitution and expansion operators inside it are refused (bash would run them). `${!@}` / `${!*}` now join the positional parameters with a space and check the result as one name (`set -- a b; ${!@}` is `a b: invalid variable name`, as in bash); before, the joined text was parsed as code. `${!prefix*}`, `${!prefix@}`, `${!arr[@]}`, `${!arr[*]}` are unchanged.
- **`${!x}` subscripts are evaluated read-only (`src/arith.rs`, `src/expand.rs`)** — *stricter than bash*: the subscript of an indirect target may not assign. `=`, `+=` and the other compound assignments, `++` and `--` fail with `assignment not allowed in an indirect expansion subscript` (exit 1) and nothing is written, also when the assignment is reached through a variable's value (`x='a[i]'` with `i='PATH=7'`) or a nested `$((...))` / `${a[...]}`. bash performs these assignments (`x='a[PATH=0]'; : "${!x}"` sets `PATH=0`), so the variable written would come from data. Arithmetic gains a read-only evaluation mode for this; subscripts written in the script itself (`${a[n++]}`, `${!x[n++]}`) are unchanged.

### Fixed
- **`${!ref}` on a nameref (`src/expand.rs`)**: expands to the name the reference points at, following a chain to its end (`v=hello; declare -n r=v; echo "${!r}"` prints `v`), like bash 5.2; `local -n` too. Before it gave the target's value or failed with `invalid variable name`.
- **`set -u` and `${!x}` (`src/expand.rs`)**: an unset positional target (`${!1}` with no arguments), `${!@}` / `${!*}` with no arguments, and an unset target variable or element now fail with bash's `!1: unbound variable` / `!x: unbound variable` (exit 127 for `-c`, 1 for a script file, as other `set -u` errors). Before, `${!1}` and `${!@}` expanded to nothing and the message named the target (`nosuch: unbound variable`).
- **Bad array subscripts no longer pick a default element (`src/builtins.rs`, `src/shell.rs`, `src/expand.rs`)**: `unset 'a[SUB]'`, `printf -v 'a[SUB]'` and `read 'a[SUB]'` evaluate `SUB` like an assignment (with `$i` / `${i}` / `$((...))` expanded first) instead of falling back to the last element (`unset`) or element 0 (`printf -v`) when it did not evaluate; `read 'a[1]'` now assigns the element instead of creating a variable named `a[1]`, and `printf -v 'h[$k]'` uses the value of `$k` as the key. An arithmetic error ends the script with status 1 like bash; a subscript that would run a command (`a[$(cmd)]`, backquotes) prints `a[...]: bad array subscript` and fails with status 1 (*stricter than bash*, which runs it). A negative index before the first element is `a[-9]: bad array subscript` everywhere (`a[-9]=x` and `declare 'a[-9]=x'` fail, `a=([-9]=x)` reports it and skips the element as bash 5.2 does (bash 5.3 ends the script there), `unset 'a[-9]'` and `printf -v` / `read` fail with status 1, `(( a[-9]=1 ))` is an arithmetic error) instead of writing or deleting element 0. `unset 'a[@]'` empties the array (it stays declared, as in bash) instead of deleting its last element; `unset 'a[]'` does nothing; unsetting an element of a readonly array fails. `[[ -v 'a[SUB]' ]]` / `test -v 'a[SUB]'` evaluate `SUB` as arithmetic like bash (`a[1+1]`, `a[-1]`, `a[@]`) instead of accepting only a literal number. `printf -v`, `read`, `read -a`, `mapfile` and `getopts` reject names that are not valid identifiers (`not a valid identifier`) instead of creating them.
- **`>(cmd)` no longer hangs a pipeline or a command substitution (`src/shell.rs`, `src/expand.rs`)**: an output process substitution's consumer used to run only when flash-sh exited, while still holding the pipe it was expanded in, so `x=$(echo hi > >(cat))`, `echo hi > >(cat) | wc -l` and `echo x | tee >(cat >/dev/null) | cat` waited until `--timeout` killed them. Each consumer now runs (with the file as its stdin) as soon as the command that wrote the file is done; inside a function in a pipeline its output is no longer lost. A bare `exec >(cmd)` / `exec 2> >(cmd)` keeps its consumer until the shell (or the subshell, pipeline stage, command substitution or background job it is in) ends. This also fixes `exec > >(tee log)` losing everything printed after the first external command (the old code ran every pending consumer, including the `exec` one, after any external command). The consumer still runs after the writer instead of alongside it, so its output comes after the writer's (bash's order is not fixed).
- **`/dev/stdout`, `/dev/stderr`, `/dev/stdin` and `/dev/fd/N` in redirections are the shell's current descriptors (`src/shell.rs`)**: `{ echo x >/dev/stdout; } >f` writes to f, `x=$(echo y >/dev/stdout)` captures y and `echo e >/dev/stderr 2>/dev/null` prints nothing, as in bash. Before, `/dev/stdout` and `/dev/stderr` were the descriptors flash-sh was started with, so such output escaped redirections and `$(...)`; `/dev/stdin` and `/dev/fd/N` did not exist on Windows.
- **`rm` refuses `.` and `..` and, with `-r`, the root (`src/applets/fs_ops.rs`)**: like GNU rm, `rm -rf .`, `rm -rf ..`, `rm -r dir/.` print `refusing to remove '.' or '..' directory` and remove nothing (before, `rm -rf .` emptied the current directory and `rm -rf ..` the parent, the current one included, and only then reported an error), and `rm -r /` (also `/tmp/..`, `C:\`, `/c` on Windows) needs `--no-preserve-root`.
- **`cp -r` / `mv` into the directory itself (`src/applets/fs_ops.rs`)**: `cp -r a a/b` and `mv a a/b` fail with GNU's `cannot copy a directory, 'a', into itself` / `cannot move 'a' to a subdirectory of itself` instead of copying the tree into itself until descriptors or path length ran out (about a thousand nested directories left behind; `mv` fell back to that copy when the rename failed). Following symbolic links, a link back to a directory being copied is `cannot copy cyclic symbolic link`. `rm -r` and `cp -r` read each directory fully before descending, so deep trees no longer run out of open files.
- **`cp -r` copies symbolic links as links (`src/applets/fs_ops.rs`)**: as in GNU cp, recursive copies no longer follow links unless `-L` / `-H` / `--dereference` is given (before, a link to `..` or `/` inside the tree copied what it pointed at).
- **`seq` with a step below the numbers' precision (`src/applets/text.rs`)**: `seq 1e18 1e18` printed the same number a hundred million times; it now stops when the next value would not change.

### Added
- **Operators on an indirect expansion (`src/parser.rs`, `src/expand.rs`, `src/ast.rs`)**: `${!x:-w}` `${!x-w}` `${!x:=w}` `${!x=w}` `${!x:+w}` `${!x+w}` `${!x:?m}` `${!x?m}` `${!x#p}` `${!x##p}` `${!x%p}` `${!x%%p}` `${!x/a/b}` (and `//`, `/#`, `/%`) `${!x^}` `${!x^^}` `${!x,}` `${!x,,}` `${!x~}` `${!x@Q}` (and the other `@` transforms) and `${!x:off:len}` now work as in bash 5.2: the indirection is resolved first, with exactly the same name check as `${!x}` (an invalid target is `<value>: invalid variable name`, exit 1, and runs nothing for every operator) and the target's subscript evaluated read-only; then the operator is applied to the parameter it names (`x=y; y=hello; echo ${!x^}` prints `Hello`, `${!x:=v}` assigns `y`). The operator's own words (the default, the pattern) are expanded normally and only when needed. Errors name the indirect expansion as bash does (`!x: parameter null or not set`, `!x: unbound variable` under `set -u` except for the `-` `=` `+` `?` family). On a nameref the operator applies to the name it points at. `${!x:=v}` with a subscripted target (`x='a[5]'`) is `a[5]: invalid variable name`, as in bash. `${#!x}` stays a bad substitution (bash agrees). Before, all of these were `bad substitution`.

## [1.0.1] - 2026-12-02

### Security & Undefined-Behavior Fixes (P0)
- **Unix `kill` bounds & process-group isolation (`src/jobs.rs`, `src/builtins.rs`, `src/proc.rs`, `src/timeout.rs`)**: split `signal_pid` (single PID only, rejecting `pid == 0`, `pid > i32::MAX`, and out-of-range signals) from `signal_pgid` (shell-owned jobs only, rejecting `pgid <= 1`), eliminating the risk of `kill(-1, sig)` / `kill(0, sig)` broadcasting signals across user sessions.
- **Unix `dup_std` UB fix (`src/shell.rs`)**: validate `n >= 0 && fcntl(n, F_GETFD) >= 0` *before* constructing `BorrowedFd::borrow_raw(n)`.
- **Private CSPRNG temp files (`src/shell.rs`, `src/expand.rs`, `src/applets/fs_ops.rs`)**: process substitution `<(cmd)` / `>(cmd)` and `mktemp` now use OS CSPRNG (`BCryptGenRandom` / `/dev/urandom`), `O_CREAT | O_EXCL` (`create_new(true)`), and mode `0600` (files) / `0700` (directories) on Unix.

### Reliability, Protocol & Panic-Safety Hardening (P1)
- **Process tree & signal handling (`src/proc.rs`, `src/timeout.rs`, `src/jobs.rs`, `src/applets/awk.rs`)**: flush stdout before `TerminateJobObject` on Windows; close Job handles on `AssignProcessToJobObject` failure with `TerminateProcess` fallback in `timeout`; reject negative signals and treat `timeout -s 0` as no-op; reap `JobCtl.children` on `unregister` and track `awk` `system()` and pipe children; replace Unix `static mut` signal globals with atomics, set `O_NONBLOCK` on self-pipe, save/restore `errno`, and use default helper thread stack size.
- **`--standby` (`FSH1`) hardening (`src/main.rs`, `src/shell.rs`)**: enforce cumulative frame (64 MiB) and env (4 MiB) byte limits with incremental `Read::take` reads (no upfront allocation from untrusted length prefixes); strip `FLASH_SH_APPLET` in `run_standby` and non-applet `build_command`; distinguish clean 0-byte EOF (`exit 0`) from malformed magic (`exit 2`); normalize `cwd` via `path::to_native`.
- **Release `panic = "abort"` / OOM / stack-overflow hardening**: safe clamped `safe_duration` for `--timeout` / `timeout` / `read -t`; handle `NaN` / `inf` safely in `printf` `c_exp` / `c_general` and eliminate O(N²) zero-padding; bound `printf` / `awk` / `nl` widths, `awk` `NF`/field indices/recursion depth, `jq` string multiplication/`setpath` indices/`paths` depth/`unsigned_abs`, shell/arith/sed/find parser nesting, `source` nesting, Windows `shebang_for` recursion, and `globstar` / `du -L` symlink cycles; add MSVC `/STACK:8388608` in `build.rs`.
- **CI fix (`.github/workflows/ci.yml`)**: fixed Linux conformance summary Python `SyntaxError` and pinned `actions/cache` to a commit SHA.

### Correctness, Licensing & Docs (P2–P3)
- **`jq` `$ENV` & `awk` `ENVIRON` (`src/fast.rs`, `src/applets/jq.rs`, `src/applets/awk.rs`)**: pass shell-exported variables and temp assignments into in-process `jq` and `awk` (and exclude `find -okdir` from stateless fast path).
- **Path & applet edge cases (`src/path.rs`, `src/applets/find.rs`, `src/applets/sed.rs`)**: fix `path::normalize("../../a")` and `path::normalize("/../a")`, `path::resolve` prefix handling, `cygpath --`, `find -delete` via `symlink_metadata`, and atomic same-directory temp file + rename for `sed -i` with saturating math & 64 MiB pattern/hold space caps.
- **License & test hygiene**: added Unix-only `libc 0.2.191` to `NOTICE`, `THIRD_PARTY_LICENSES.md`, and `THIRD_PARTY_LICENSE_TEXTS.txt`; explicit UTF-8 in `tests/jq/run.py`; non-zero exit on failures in `tests/windows/wintest.py`; `--locked` & configurable `LOG_FILE` in `build.sh` / `build-dist.sh`.
- **Prebuilt Windows x64 binary (`1,739,776 B`, 1.66 MB)**: SHA-256 `5fb53626b131d7acd7e67549f1c54bbeb404ad9a2d4ba491a110291443296c41` (`cargo test` 31/31, `jq` 181/181, `wintest` 30/30, zero host path leaks).

## [1.0.0] - 2026-12-02

### Highlights
- **First public open-source stable release (`v1.0.0`)** of the complete `flash-sh` (`fl-bash`) Rust source code, test suites (`tests/`, `winsuite/`), and Linux/Windows GitHub Actions CI under the MIT License (graduating the finalized `0.1.9` release codebase to `1.0.0`).
- **Prebuilt Windows x64 binary (`1,725,952 B`, 1.65 MB)** — SHA-256 `bfe811d4b5694d8ca0c0bcec0781e29df065086e82fb324e7738038b984df12e` (`--version`: `flash-sh 1.0.0 (bash-compatible subset)`, 18 normal Rust crate dependencies, zero non-system DLLs, zero build-host paths).

### Included Engine Milestones (from 0.1.8 / 0.1.9 pre-release)
- **`--standby` handshake & stdin isolation (`src/main.rs`)**: emit and flush the 4-byte `"FSHR"` readiness magic after process & Job Object initialization before reading a single `FSH1` frame, then redirect command fd 0 (stdin) to `NUL` / `/dev/null`.
- **`sed` iterative backref VM (`src/applets/sed.rs`)**: replaced recursive backtracking with an iterative heap-stack bytecode VM (eliminating stack overflow on pathological patterns and returning exit code `1` on step-budget exhaustion); continue processing subsequent files when an input file is missing.
- **`awk` raw-byte / GBK safety (`src/applets/awk.rs`)**: preserved non-UTF-8 / GBK raw bytes without adding `unsafe`.
- **`date` parsing (`src/applets/sys_ops.rs`)**: fixed two-digit timezone offset parsing and rejected invalid calendar dates cleanly.
- **Verification**: `cargo test` 30/30, `jq` 181/181, `wintest` 30/30, `sed` differential 1200/1200, `conformance` 434/461 vs Git Bash on Windows.

## [0.1.8] - 2026-11-26

- Upgraded `sed` to byte-safe `regex::bytes` with built-in backreferences (1,188/1,200 differential pass rate).
- Added Schwartzian key transform to `sort -k` (200k-line sort reduced from 612 ms to 97 ms).
- Added GNU `date -d` calendar arithmetic, IANA `TZ` support, and GBK-safe `cut -c`.
- Windows x64 binary: `1,721,344 B` (1.64 MB), 18 normal crates.

## [0.1.7] - 2026-11-26

- **Four-stage architecture & size overhaul**: removed `uutils`, `ICU4X`, and `fancy-regex` (**225 → 18 normal crates**), cutting the Windows x64 binary from `7.51 MB` to `1.60 MB` (-78.7%).
- Implemented all built-in coreutils, `sed`, `awk`, `grep`, `diff`, `find`, `xargs`, and `jq` as in-process Rust applets.
- Added `--standby` single-use pre-warmed worker mode (`FSH1` protocol) and nightly `BUILD_STD=1` size-optimized build script (`build-dist.sh`).

## [0.1.6] - Baseline

- Initial Windows x64 baseline (`7,878,656 B`, 225 crates, uutils-backed applets) with Job Object process-tree cleanup and POSIX/Windows path bridging.
