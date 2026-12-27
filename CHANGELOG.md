# Changelog

All notable changes to `flash-sh` (distributed via `fl-bash`) are documented in this file.

## [1.2.4] - 2026-12-28

### Changed
- **同步上游 `LarryE135/fl-bash` v1.2.3（自 v1.0.10 起 46 个提交，v1.1.0–v1.2.3）**：合并上游增量解析与别名展开（`run_source_incremental`、`parse_next_line`、`ParseError::incomplete`）、raw-byte 双向隧道（`encode_raw_vec`/`decode_raw_bytes`）、Windows soft-signal 与 `tests/windows/job_control.py`、`--check=read-only`/`--inspect` 静态审查（`src/check.rs`）、builtin `readlink` 与 `#29` 符号链接目标斜杠归一、`jq` 1.7 新特性、`awk`/`sed`/`grep` 热路径优化、`expand` applet，以及 1.1.0–1.2.3 全部兼容与安全修复。fork 自有扩展（`--serve` FSH2 服务、`bc`/`net`/`gzip`/`zip`/`patch`/`fs_meta`/`proc_info`/`sysinfo`/`text_ops`/`codec` 等 applet）全部保留。

### Removed / Adjusted
- **CRLF 语义改随上游字节精确**：移除 fork 在 `sed`/`awk`/`mapfile`/`cut`/`uniq`/`sort`/`text` applet 中 Windows 文本模式剥 CR 的补丁及 `sed -b`/`--binary`/`restore_crlf`；数据 applet 与 Linux/GNU 一致保留行内 `\r`（`sed -i` 天然保持原行尾）。`read` 与 `grep` 仍由上游按 Windows 文本模式处理（`grep -U` 保留原始 CR）。
- **移除 fork 重复的 `readlink`（`fs_meta::readlink`）**：统一使用上游 builtin `readlink`（含 `#29` 相对/绝对符号链接目标正斜杠修复与多参数 `-n` 警告）。
- **参数路径转换恢复上游实现**：`ArgConv` 由 `path::convert_arg_with_env` / `is_no_pathconv` 取代（含前缀赋值与 `env` applet），并在 `arg_conv_excluded` 保留 fork 的尾随 `*` 通配与空白裁剪语义。
- **算术错误文案采用上游 Bash 5.3 风格（`arithmetic syntax error: ...`）**，同时保留 fork 的按位置分类（操作数位置 `operand expected`、操作符位置保留 token 自身消息）与反斜杠字面化。
- **`declare -c`** 采用上游 `Var::apply_case`（首字母大写、其余小写，与 bash 一致）；保留 fork 的属性过滤列举与动态特殊变量 unset 占位显示（合并进上游缓冲输出）。
- **`source`/`eval` 改走上游 `run_source_incremental`**（增量解析；修复 `source` 语法错误重复前缀），保留 fork 的 `trap` 动作解析隔离（`run_trap_source` 基于 `parse_script_with_warnings`）、`$(( ... ))` `#` 注释吞噬闭括号与 `${a[...]}` 算术下标模式。

### Verification
- `cargo test --release`：102 单元 + 101 `compat_regressions` + 7 `serve` 全通过；`python tests/jq/run.py` 181/181；`python tests/windows/wintest.py` 30/30；`python tests/windows/job_control.py` 35/35；`python tests/conformance/run.py --ref` Git Bash：479/490（97.8%）；`tests/compat-edge --suite all` 908 项：相对 main 基线 7 项改善，`refs/*`（5 项）与 `test/regex-syntax` 差异来自参照 Git Bash 5.2.26 与基线 5.3.15 的版本差，无行为回归；`tests/process/run.sh` 16/17（`script-file-args` 为 Git Bash 向原生 exe 传参时自动改写 `/tmp` 路径的既有环境差异）。

## [1.2.3] - 2026-12-27

### Fixed
- **Issue #30 — Empty-path safety, `cp`/`mv` backup protection, self-append loop guards, `exec` scoping, Windows paths, `tail`/`date`/`type -a`, and 6 sibling audits**:
  - **POSIX 4.13 empty-path handling (`src/path.rs`, `src/applets/fs_ops.rs`)**: Made `path::resolve("")` return an empty `PathBuf` rather than resolving to the current directory and guarded single-arg `ln`, so `rm -rf ""` no longer deletes cwd (exiting `0` silently like GNU coreutils while `rm ""` and `rm -r ""` fail with `ENOENT`), and `mkdir ""`, `cat ""`, `ls ""`, `cp "" dst`, `mv "" dst`, and `ln ""` fail cleanly.
  - **`cp`/`mv` backup safety & GNU options (`src/applets/fs_ops.rs`)**: Prevented `cp -b`/`mv -b` from recursively deleting non-empty existing backup directories, implied backup creation when `-S`/`--suffix` is given unless `--backup=none` was explicitly passed, and added `cp --remove-destination` plus `SIMPLE_BACKUP_SUFFIX` and `VERSION_CONTROL` support across `cp` and `mv`.
  - **Self-output append loop detection (`src/applets/text.rs`, `src/applets/grep.rs`)**: Detected input/output file identity (including through symlinks and `>>` stdout redirections) in `cat` and `grep` (plain, formatted, stdin, recursive, and parallel modes) to abort before infinite file growth.
  - **Single-owner `&mut Io` execution & `exec` scoping (`src/shell.rs`, `src/builtins.rs`, `src/expand.rs`, `src/fast.rs`, `src/main.rs`)**: Refactored shell execution from cloned `Io` snapshots to single-owner `&mut Io` with `temp_saved` rollback, fixing scoped `exec` redirections in functions/blocks/subshells, eliminating `exec > >(cmd)` deadlocks in functions and `EXIT` traps, preserving `command exec` redirections, and tightening `set -o posix` special-builtin temporary assignment and redirection semantics.
  - **Windows `/dev/*`, case-only directory `mv`, `ls -l`, and trailing-space/dot filenames (`src/path.rs`, `src/builtins.rs`, `src/applets/{fs_ops,find,grep,diff}.rs`)**: Fixed Windows `cp /dev/null`, `test`/`[[` on `/dev/null`, `/dev/zero`, `/dev/urandom`, `/dev/stdin`, `/dev/stdout`, `/dev/stderr`, `/dev/fd/N`, and `-t N`, Windows case-only directory renames (`mv foo FOO`), `ls -l` forward-slash symlink display, and Windows trailing-space/dot filenames via `\\?\` verbatim paths across `resolve`, `rm`, `find`, `cp -r`, `ls`, `du`, `grep -r`, and `diff -r`.
  - **`tail`, `date`, and `type -a` / `which -a` (`src/applets/{text,sys_ops}.rs`, `src/builtins.rs`)**: Rejected `tail -F` upfront when `-` (stdin) appears in single- or multi-file operands, fixed `tail -n0 -f` / `tail -c0 -f` pipe EOF handling, guarded `date -d` `am`/`pm` suffix checks with ASCII byte comparisons to prevent UTF-8 boundary panics on multi-byte inputs, and updated `type -a` / `which -a` to list active built-in applets and self-shell entries before shadowed `PATH` hits.
- **Zero new Cargo crate dependencies** (`Cargo.lock` external crate set unchanged); Windows x64 Dist (`BUILD_STD=1`): **3,276,800 B** (3.12 MiB).

### Verification
- Added `issue_30_regressions` and `issue_30_windows_regressions` in [tests/compat_regressions.rs](tests/compat_regressions.rs) covering all 10 items in Issue #30 plus 6 audited sibling issues.
- **159/159** Rust unit & black-box tests (`cargo test --release --locked`, 65 unit + 94 integration, 0 Rust warnings), **181/181** `jq`, **30/30** `wintest.py`, **35/35** `job_control.py`, **5/5** standby, **16/16** `module-awk-sed` (0 diffs), **908/908** `compat-edge --suite all` (2,680 checks, 0 regressions), and **38/38** unpacked `fl-bash-mcp-1.2.3` self-tests.

## [1.2.2] - 2026-12-27

### Fixed
- **Issue #29 — Windows NTFS symlink target slash normalization (`src/applets/fs_ops.rs`)**:
  - Normalized `/` → `\` losslessly in UTF-16 inside `make_symlink` on Windows and updated `ln -s` / `ln -sr` (`--relative`) target computation so relative POSIX targets (`./target.txt`, `../target.txt`, `sub/file.txt`, `ln -sr target.txt sub/link`) and forward-slash Windows paths (`C:/...`, `//server/share/...`) write valid `\`-separated NTFS reparse points readable by `flash-sh` (`cat`, `realpath`) and native Windows programs (PowerShell, Node.js, Win32) alike, while keeping POSIX `/` display for `ln -v` and `readlink`.
  - Fixed cross-drive `ln -sr` fallback on Windows to emit the resolved native absolute target (e.g. `D:\...`) instead of an unconverted POSIX `/d/...` string.
  - Preserved Windows directory-symlink type hints (`is_symlink_dir()` and trailing-slash targets) when copying or creating dangling directory symlinks via `cp -P`/`cp -a` and `ln -s`.
- **Zero new Cargo crate dependencies** (`Cargo.lock` external crate set unchanged); Windows x64 Dist (`BUILD_STD=1`): **3,271,168 B** (3.12 MiB).

### Verification
- Added `applets::fs_ops::audit_tests::issue_29_ln_symlink_target_normalization` in [src/applets/fs_ops.rs](src/applets/fs_ops.rs) and `issue_29_relative_and_slash_symlinks` in [tests/compat_regressions.rs](tests/compat_regressions.rs) (verifying live NTFS reparse points & native OS reads on Windows CI).
- **157/157** Rust unit & black-box tests (`cargo test --release --locked`, 65 unit + 92 integration, 0 Rust warnings), **181/181** `jq`, **30/30** `wintest.py`, **35/35** `job_control.py`, **5/5** standby, **16/16** `module-awk-sed` (0 diffs), and **38/38** unpacked `fl-bash-mcp-1.2.2` self-tests.

## [1.2.1] - 2026-12-27

### Added & Fixed
- **Issues #27 & #28 — File-loss prevention, `exec` redirection scoping, fd inheritance, process substitution, and Bash/GNU applet compatibility**:
  - **`cp`/`mv`/`ln` data safety & Windows file-lock hardening (`src/applets/fs_ops.rs`)**: Replaced pre-delete overwrite paths in `ln -f`/`-i`, `cp -b`/`-f`/hardlink/symlink, and `mv -b`/empty-dir target replacement with exclusive sibling staging + rollback so locked Windows files or failed symlink/copy operations never destroy existing destinations; unified backup suffix normalization (`-S ""` → `"~"`) and source/backup conflict checks across all operands (case-insensitive on Windows); refused overwriting real directories with `ln -f` or non-directories with `cp -b -T`; restricted `mv` copy-fallback strictly to true cross-device errors (`EXDEV` / Win32 `17`) and checked `remove_tree` errors; handled trailing `/.` paths (`cp -r s/. t1` copies contents directly; `mv s/. t2` fails cleanly leaving `s` and `t2` intact); synthesized `ls /dev/null` char-device metadata on Windows.
  - **Shell `exec` redirections, child fd >= 3 inheritance, `ERR` trap, redirection ordering, and output process substitution (`src/{shell,builtins,parser,expand,jobs,main,proc/win_spawn.rs,proc/win_spawn/command.rs}`)**:
    - Replaced thread-local `EXEC_IO` with versioned `Shell::exec_ver` + `RareShell::exec_ops` recording only fds mutated by bare `exec`, synced across top-level lines, `if`/`while`/`until`/`for`/`case`, `eval`, `source`, functions, `return`, and `lastpipe` (preserving `exec` redirections across scopes without leaking temporary redirections from single-statement functions).
    - Propagated open child fds `>= 3` across `flash-sh` self-invocations (`bash -c 'echo side >&3' 3>&1`) using deduplicated Windows `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` + `FLASH_SH_EXTRA_FDS` and stack-only async-signal-safe Unix `pre_exec`.
    - Fixed `ERR` trap double-firing when set inside a failing function and scoped inner `trap - ERR` so outer saved handlers are not clobbered.
    - Added `${!#}` indirect `#` expansion, `source /dev/stdin` / `/dev/fd/N`, left-to-right redirection error reporting to the active fd 2 (`cat 2>/dev/null < missing`), and live pipe output process substitution `N> >(cmd)` registered for `wait $!`.
  - **Built-in applet compatibility (`src/applets/{grep,sed,text,awk,sys_ops}.rs`)**: Normalized `{,n}` ERE/BRE intervals to `{0,n}` in `grep`/`sed`, clamped `sort -k1,1.3` end character to line length, fixed `sed '$a\'` newline append on unterminated vs terminated lines, accepted the `'` thousands-grouping flag in `awk` `printf`/`sprintf`, made `tail -f` ignore `-f` on non-regular stdin pipes while rejecting `-F` on stdin, and added 12-hour `am`/`pm` time parsing in `date -d`.
- **Issue #25 — Static fail-closed read-only & AST inspection CLI (`src/check.rs`, `src/main.rs`, `SECURITY.md`)**:
  - Added `--check=read-only` / `--check read-only` (exit `0` = read-only, `1` = denied, `2` = syntax/usage error), `--json` structured report output, and `--inspect` (always-JSON AST summary, exit `0` on valid syntax, `2` on syntax error) powered by the real `flash-sh` parser with zero execution and no `BASH_ENV` loading.
  - Explicitly rejected `--check=workspace-write` (exit `2`) and documented in [SECURITY.md](SECURITY.md) that `--check=read-only` is an advisory static classifier, not an OS sandbox.
- **Zero new Cargo crate dependencies** (`Cargo.lock` external crate set unchanged); Windows x64 Dist (`BUILD_STD=1`): **3,270,144 B** (3.12 MiB).

### Verification
- Added `check::tests::issue_25_acceptance_and_bypasses` in [src/check.rs](src/check.rs) plus `issues_27_28_regressions`, `issues_27_28_windows_regressions`, and `issue_25_static_readonly_and_inspect_cli` in [tests/compat_regressions.rs](tests/compat_regressions.rs).
- **155/155** Rust unit & black-box tests (`cargo test --release --locked`, 64 unit + 91 integration, 0 Rust warnings), **181/181** `jq`, **30/30** `wintest.py`, **35/35** `job_control.py`, **5/5** standby, **16/16** `module-awk-sed` (0 diffs), **908/908** `compat-edge --suite all` (2,680 checks, 0 regressions vs `v1.2.0`), and **38/38** unpacked `fl-bash-mcp-1.2.1` self-tests.

## [1.2.0] - 2026-12-27

### Added & Fixed
- **Built-in `jq` 1.7 CLI flags, formats, path expressions, and built-ins (`src/applets/jq.rs`)**:
  - **CLI options**: Added `-f FILE` / `--from-file FILE` (including attached `-fFILE` / `-rfFILE` and `-`/`/dev/stdin`, bypassed cleanly from `run_in_mem`), `-M` / `--monochrome-output`, `--unbuffered` (per-output immediate flush across all emit paths), `--raw-output0` (NUL-delimited output rejecting NUL-containing strings with exit status `5`), and `-a` / `--ascii-output` (`\uXXXX` & UTF-16 astral surrogate pair escaping for JSON outputs while keeping `-r` raw strings UTF-8).
  - **Built-ins & path expressions**: Added `path(expr)` (`path/1`, including `{"start": s, "end": e}` for slices), `@urid` (RFC 3986 percent-decoding with strict hex/UTF-8/type errors), `trimstr(s)`, `toboolean`, and extended `paths_inner` with `..` (`F::Recurse`), `recurse/0`, type-selector filters (`nulls`, `booleans`, `numbers`, `strings`, `arrays`, `objects`, `iterables`, `scalars`, `values`, `normals`, `finites`), and `if ... then ... else ... end` (unlocking `del(.. | nulls)`, `(.. | strings) |= ascii_upcase`, `del(if .flag then .a else .b end)`).
- **Bash 5.3, `readlink`, `awk`, and shell assignment fixes (`src/builtins.rs`, `src/applets/fs_ops.rs`, `src/applets/awk.rs`, `src/shell.rs`)**:
  - `printf '%()T'`: Empty time format inside `%(...)T` now defaults to `%X` (`%H:%M:%S` in C/POSIX locale), matching Bash 5.3.
  - `readlink -n` with multiple operands now emits `readlink: ignoring --no-newline with multiple arguments` to stderr even when `-q`/`-s` is set, matching GNU coreutils.
  - `awk`: Preserved `RT` (`"\n"` vs `""`) at EOF in `try_fast_scalar_agg` and `try_fast_group_agg`, unwrapped parenthesized expressions via `unwrap_grp`, and guarded empty filtered group-by runs so unmatched variables are not promoted to empty arrays before `END`.
  - `shell`: Fixed double-quoted literal `WordPart::SQ` matching inside `DQ` in assignment fast paths (accelerating `m[$k]="v$i"` and `k="k$((i%100))"`).

### Performance
- **6 rounds of targeted common-workload optimizations across `jq`, `awk`, `sed`, `shell`, `grep`, `fold`, and `wc` (all solo alternating A/B verified on Official GNU Dist vs immutable `v1.1.9` Dist with 100% SHA-256 parity and zero guard regressions; per-round target geomeans 1.58×–2.47×)**:
  - **`jq`**:
    - `jq -R` CSV/delimited `RawSplitPlan` supporting `@tsv`/`@csv` (`RawSplitBody::RowFmt`), compact `{...}` (`RawSplitBody::Obj`), optional `select(.[k] ==/!= "lit")`, negative indices, and zero-alloc `is_fast_tonumber_canonical` — **3.36×–5.79×** faster (`csv->sel|obj` **5.79×**, `csv->tsv` **5.10×**, `csv->obj` **3.36×**).
    - Streaming `SlurpFast` with `flatten_pipes` associativity normalization and optional `map(select(pred))` / `[.[] | select(pred)]` filtering across `SelectCount` (**2.82×–2.90×**), `Count` / `Index` (`length` **2.66×**, `.[-1]` **2.70×**), `SortByFieldSlice` + `reverse` (**2.95×–3.09×**), `MinMaxByField` (**2.87×–2.99×**), `UniqueByField` (**2.95×–3.06×**), `GroupByAgg` with `MapMax`/`MapMin` (**1.78×–3.19×**), and `MapFieldAdd`/`Avg`/`MinMax`/`UniqueLen` (**1.43×–2.88×**).
    - Zero-alloc NDJSON streaming fast paths: `.tags |= map(ascii_upcase/...)` via `PatchSlot::RawArrCase` (**3.32×**), `select(pred) | del(...)` (**3.20×**), `select(.tags | length > 1) | ...` via `FastAtomOp::LenCmp` (**2.16×–2.97×**), `to_entries[] | "\(.key)=\(.value)"` (**2.39×**), `.field | join("sep")` (**2.31×**), `. + {ntags: (.tags | length)}` / `. + {dbl: (.score * 2)}` via zero-alloc stack `skip_json_val_slice` (**2.20×–2.24×**), `select(pred)` single-`memcpy` pass-through (**1.70×–1.71×**), `{id, nt: (.tags | length)}` / `{id, t0: .tags[0]}` (**1.64×–1.70×**), `select(pred) | update_chain` (**1.66×**), `.field[]` (`RawMulti`, **1.37×**), `select(pred) | [...]` (**1.32×**), and `select(pred) | ObjProj / StrInterp` (**1.14×–1.18×**).
  - **`awk`**: Fused 2-statement `$k = expr; print` (**3.31×**), `split($k, arr, sep); print` (**3.13×**), and `sub`/`gsub(..., $k); print` (**2.22×**); group-by min/max (**2.80×**); `$3 + $1` (`FieldBinField`, **2.03×**) & `$3 * 2` (`FieldArith`, **2.10×**); `FastCond::FieldRegex` (`$2 ~ /re/`, `!~`, `/re/`, `!/re/`) with two-phase `split_fields_to` & 256 KiB `memmem` block prefilter (**1.50×–1.69×**); `NF >= N` (**1.64×**) & `length($0) > N` (**1.38×**); 2-file streaming `try_fast_hash_join` (**1.59×**); shared `FastRuleCond` filtered `try_fast_scalar_agg` & `try_fast_group_agg` (**1.34×–1.68×**); and compact `SimpleEmitOp` + `emit_fast_plain_int` (`printf %s:%d`, **1.04×**).
  - **`sed`**: `ChunkAnchoredTwo/ThreeClassDelimRest` (including capturing `(.*)` as `\3`/`\4`, **2.80×–3.03×**), `ChunkThreeClassDelimCap` (**2.65×**), `ChunkSingleClassCap` (`s/([0-9]+)/[\1]/g`, **2.24×**), and `TwoCapSameLen` in-place chunk patching + `memchr_iter` (**1.22×**).
  - **`shell`**: Outlined `#[inline(never)]` hot-loop fast paths preserving compact stack frames (`GUARD sh arith` 0.97×): `for x in "${a[@]}"` zero-clone register VM + `for ((...)); do a+=($i)` direct `BTreeMap` push (**2.09×**), `while read -r a b c` 64 KiB `drain_read_win_chunk` (**1.71×**), `m[$k]="v$i"` (**1.47×**) & `a+=("v$i")` (**1.25×**), `case` pre-compiled integer/literal dispatch (**1.20×**), and 256 B stack-buffered single-pass `FastPrintfBuf` (`printf -v`).
  - **`grep`, `wc`, `fold`**: `grep` `MultiLit::CommonPrefix` (2..=4096 shared-prefix patterns via `memmem` + 256-bucket longest-first, **1.17×**), improved `IcaseLit` anchor frequency ranking & stack decimal `whole_buf_mode` line numbers (**1.07×**); single-pass RFC 3629 SWAR `wc -m` (**1.16×**); and chunk-level control check + bounded SIMD `memchr(b'\t')` `fold` (**1.13×–1.14×**).
- **Zero new Cargo crate dependencies** (`Cargo.lock` external crate set unchanged); Windows x64 Dist (`BUILD_STD=1`): **3,219,456 B** (3.07 MiB).

### Verification
- Added 6 black-box regression suites (`v1110_goal_r1`..`r6`) in [tests/compat_regressions.rs](tests/compat_regressions.rs) plus exhaustive `wc_utf8_chars_only_matches_std_from_utf8` unit test.
- **151/151** Rust unit & black-box tests (`cargo test --release --locked`, 63 unit + 88 integration, 0 Rust warnings), **181/181** `jq`, **30/30** `wintest.py`, **35/35** `job_control.py`, **5/5** standby, **16/16** `module-awk-sed` (0 diffs), **908/908** `compat-edge --suite all` (2,680 checks, 0 regressions vs `v1.1.9`) & `--no-inproc` (886 checks, 0 regressions), and **38/38** unpacked `fl-bash-mcp-1.2.0` self-tests.

## [1.1.9] - 2026-12-26

### Added & Fixed
- **Built-in GNU `readlink` applet (`src/applets/fs_ops.rs`, `src/applets/mod.rs`, `src/fast.rs`, `src/expand.rs`, `src/applets/xargs.rs`)**:
  - Added full GNU `readlink` (`-f`/`--canonicalize`, `-e`/`--canonicalize-existing`, `-m`/`--canonicalize-missing`, `-n`/`--no-newline`, `-q`/`-s`, `-v`, `-z`/`--zero`) with in-process stateless dispatch, `xargs` in-process support, and zero-spawn `$(readlink ...)` command substitution.
- **Built-in `jq` 1.7 language, CLI, and stdlib expansion (`src/applets/jq.rs`, `tests/jq/run.py`)**:
  - **Language & CLI**: Added `--indent N` (`0..=7`), `--tab`, `--args` / `--jsonargs` (`$ARGS`), `try EXPR [catch HANDLER]`, `error` / `error(msg)` (preserving arbitrary JSON error values), `foreach expr as $var (init; update [; extract])`, `label $name | body` + `break $name` (propagating untouched through `try`), destructuring `as` patterns (`as [$a,$b]`, `as {$a,$b}`, `as {k:$v}`, nested) across `Bind`/`Reduce`/`Foreach`, and `halt` / `halt_error` / `halt_error(code)`.
  - **Regex, Path, Stream, Date & Math built-ins**: Added `test`, `match`, `capture`, `sub`, `gsub`, `scan`, `splits`, 2-arg `split(re; flags)`; `paths`, `paths(f)`, `leaf_paths`, `getpath`, `setpath`, `delpaths`, `walk`, `pick`; `map_values`, `IN/1..2`, `INDEX/1..2`, `JOIN/3..4`, `env`, `debug`/`stderr`, `input`/`inputs`, `tostream`/`fromstream`, `builtins`, `tojson`/`fromjson`, `in`, `index`/`rindex`/`indices`, `utf8bytelength`, `explode`/`implode`, `transpose`, `bsearch`, `combinations`, `repeat`, `skip`, `limit`, `isempty`, `first`/`last`/`nth`, `range(1..=3)`, `while`/`until`, `any/2`, `all/2`, `add/1`, `recurse/0..2`, `ltrim`/`rtrim`/`trim`; pure-Rust UTC `now`/`gmtime`/`mktime`/`todate`/`todateiso8601`/`fromdate`/`fromdateiso8601`/`strftime`/`strptime`; and math built-ins (`abs`, `floor`, `ceil`, `round`, `sqrt`, `fabs`, `trunc`, `nan`, `infinite`, `isnan`, `isinfinite`, `isfinite`, `isnormal`, `pow`, `log`, `log2`, `log10`, `exp`, `exp2`, `sin`, `cos`, `tan`, `asin`, `acos`, `atan`, `atan2`, `hypot`, `fmin`, `fmax`, `fmod`, `remainder`, `cbrt`).
  - Fixed a latent rewind bug in `extract_top_fields_eq` via `ExtractEqRes::{Matched, Skipped, Fallback}` so missing/duplicate key rewinds always re-evaluate predicates through `RunMode::Normal`.
- **Shell, `awk`, `grep`, and `expand` compatibility fixes (`src/expand.rs`, `src/pattern.rs`, `src/applets/{awk,grep,text,mod}.rs`, `src/fast.rs`)**:
  - Added writable temp-dir fallback chain (`TMPDIR`/`TEMP`/`TMP`/`temp_dir()`/`HOME`/`cwd`) and diagnostic reporting in `process_subst` (`<(cmd)` no longer silently expands to `""` under `env -i` / unwritable system temp dirs).
  - Enforced `FNM_PATHNAME` (`Pattern.pathname`) on `GLOBIGNORE` patterns so `*`/`?`/`[...]`/`!(...)` never cross `/` (matching Bash 5.3).
  - Added gawk `isarray(x)` (without vivifying untyped vars) and separated `typeof()` `"untyped"` vs `"unassigned"` (matching gawk 5.4).
  - Kept repeating alternating subgroups `(...|...)*`/`+`/`{...}` intact in `expand_alts_caps_rec`, fixing gawk CSV `FPAT="([^,]*)|(\"([^\"]|\"\")+\")"` on quoted commas and outer POSIX ERE leftmost-longest alternations.
  - Wired `LC_ALL=C` byte-column counting into `expand_with_locale`.

### Performance
- **6 rounds of targeted common-workload optimizations across `awk`, `sed`, `shell`, `jq`, `sort`, `uniq`, `cut`, `base64`, `expand`, `tr`, `paste`, `split`, and `diff` (all A/B verified on official GNU Dist vs `v1.1.8` Dist with 100% SHA-256 parity and zero guard regressions; per-round target geomeans 1.21×–1.65×)**:
  - **`awk`**: 256 KiB streaming fast paths for pattern-only default prints, `!seen[$k]++` dedup (`FxHashSet`), 1..=3 same-key group aggregations (`{ s[$2]+=$3; c[$2]++ }`), 1..=4 scalar aggregations (`sum`/`count`/`min`/`max`), and `NR`/`FNR` output/filtering/range (`{print NR, $2}`, `NR > 1`, `NR >= A && NR <= B`, `FNR > 1`, `printf`) — **1.24×–2.38×** faster vs `v1.1.8`.
  - **`sed`**: `DirectMode::AnchorDelimCap` 256 KiB streaming `memchr` delimited-prefix capture fast path (`sed -E 's/^([^,]*),([^,]*),.*/\2:\1/'`, **3.37×** faster) and `DirectMode::LitIcase` ASCII case-insensitive literal replacement.
  - **`shell`**: Fixed dead default-`IFS` checks waking up zero-alloc `[ $i -lt N ]` (**1.98×**) and `printf -v` (**1.64×**); added outlined zero-alloc stack-buffer parameter expansion (`${s:off:len}`, `${s,,}`/`${s^^}`, `${#s}`, **1.12×–1.19×**); and zero-alloc in-place associative/indexed array arithmetic writes in `ArithEnv::set_key` / `set_var` (**1.04×–1.09×**).
  - **`jq`**: Bounded thread-local regex compilation cache (**11.96×** on `test(re)`), literal `jq_sub_str` & `StrUpdateOp::SubLit` `memchr` fast paths, raw-slice streaming emitters for `to_entries` (**2.18×**), `. + {...}` (**2.15×**), `unique_by|length` & `sort_by|[:K]`/`[-K:]` (**2.50×–2.58×**), `map_values(. + 1)` (**1.75×** vs R5), `.f |= upcase/ltrimstr/gsub` (**1.68×–1.71×**), `.tags | map(...)` (**1.69×**), `group_by | map({g,n,sum,avg})` (**1.24×–1.28×**), `{id,grp,score}` with precomputed `ObjProjPlan` (**1.27×**), `select(startswith/contains/and)` (**1.09×–1.25×**), `@csv`/`@tsv` (**1.19×**), `.tags | length` (**1.17×**), and `-r` string interpolation with `StrInterpPlan` (**1.13×**).
  - **`text` & `diff`**: `sort -f` 24-byte SWAR `FoldRec` parallel sort (**1.54×–1.83×**), `sort -m`/`-c`/`-h`/`-u` & 14-digit exact decimal `sort -n` (**1.03×–1.11×**), `uniq`/`uniq -ic`/`uniq -c` 256 KiB raw SWAR (**1.39×–1.70×**), `tr -s` translating SIMD squeeze (**1.40×**), `expand` direct raw `&File` + pow2 bitmask (**1.29×**), `cut -f N-` / `--complement` (**1.20×–1.21×**), AVX2 `base64 -d` (**1.15×**), `diff -y` / `-i` / `-w` (**1.03×–1.14×**), and 256 KiB raw `paste` / `split -l` (**1.01×–1.04×**).
- **Zero new Cargo crate dependencies** (`Cargo.lock` external crate set unchanged); Windows x64 Dist (`BUILD_STD=1`): **3,047,936 B** (2.91 MiB).

### Verification
- Added 6 black-box regression suites (`v119_goal_r1`..`r6`) in [tests/compat_regressions.rs](tests/compat_regressions.rs) plus exhaustive AVX2 `base64 -d` and SWAR `fold8_ascii_upper` unit tests.
- **144/144** Rust unit & black-box tests (`cargo test --release --locked`, 62 unit + 82 integration, 0 Rust warnings), **181/181** `jq`, **30/30** `wintest.py`, **35/35** `job_control.py`, **5/5** standby, **16/16** `module-awk-sed` (0 diffs), **908/908** `compat-edge --suite all` (2,680 checks, 0 regressions vs `v1.1.8`) & `--no-inproc` (886 checks, 0 regressions), and **38/38** unpacked `fl-bash-mcp-1.1.9` self-tests.

## [1.1.8] - 2026-12-26

### Added & Fixed
- **Issues #20, #21, and #22 — Traps on `kill`/`timeout`, pipe stderr ordering, raw-byte `xargs`, builtin `expand`, DST `date`, Windows path lists, and Git Bash ergonomics**:
  - **Cross-process soft signals & traps on `kill`/`timeout` (`src/{proc,proc/win_spawn,jobs,shell,builtins}.rs`, #20)**: Added a zero-background-thread Windows soft-signal IPC channel (`Local\flash-sh-sig-<pid>` + `Local\flash-sh-evt-<pid>`) and Unix trap-aware signal delivery so `timeout` and `kill` run `TERM`/`EXIT` traps cleanly (while respecting `trap '' SIG` and keeping `SIGKILL` / non-`flash-sh` hard job termination intact).
  - **Pipe `stderr` flush ordering (`src/shell.rs`, #20)**: Flushed buffered stdout before direct raw fd-2 writes so errors never trail stdout in pipelines (`cat missing f 2>&1 | head -1`).
  - **Non-UTF-8 `xargs`, space-containing associative array keys, `sed` `a`/`i`/`c` escapes, `awk` `\xHH` & custom `PROCINFO["sorted_in"]`, builtin `expand`, and per-timestamp DST `date` (`src/{parser,applets/{xargs,sed,awk,text,sys_ops,mod},fast}.rs`, #20)**:
    - Preserved non-UTF-8 raw bytes end-to-end in `xargs` via reversible `encode_raw_bytes`.
    - Fixed compound associative array assignment with unquoted spaces in keys (`declare -A m=([a b]=1)`).
    - Decoded GNU escapes (`\xHH`/`\oNNN`/`\dNNN`/`\cX`) in `sed` `a`/`i`/`c` text and verified `\L\u&`/`\U\l&`.
    - Merged consecutive `\xHH`/`\OOO` escapes in `awk` into UTF-8/raw-byte sequences (`length("\xc3\xa9") == 1`) and added user-defined 4-argument comparator support for `PROCINFO["sorted_in"]` and `asort`/`asorti`.
    - Added streaming built-in `expand` (`-i`, `-t LIST`, `/N`, `+N`, obsolete `-N`) so `expand` does not fall through to Windows `expand.exe`.
    - Fixed local `date` UTC offsets to query per-timestamp DST rules (`GetTimeZoneInformationForYear` + `SystemTimeToTzSpecificLocalTime` on Windows, `localtime_r` on Unix).
  - **Descendant cleanup opt-out (`src/{proc,proc/win_spawn,shell}.rs`, `README*.md`, #21)**: Kept default foreground descendant-tree cleanup for safe `$(...)`/pipeline/MCP isolation, extended `FLASH_SH_KEEP_DESCENDANTS=1` to shell `export` and per-command prefix assignments (`FLASH_SH_KEEP_DESCENDANTS=1 ./start.cmd`), and documented it in `README.md` / `README.en.md`.
  - **Windows path lists, `MSYS_NO_PATHCONV=1` / `MSYS2_ARG_CONV_EXCL`, and 7 Git Bash features (`src/{path,shell,applets/{text,fs_ops,sys_ops,find,sed,awk,grep,diff,jq,sums,xargs}}.rs`, #22)**:
    - Converted colon-separated POSIX drive/tmp path lists in external Windows command args and strict env values (`/c/a:/d/b` → `C:\a;D:\b`, preserving non-path-list strings like `/c/src:/app`), with per-command/env `MSYS_NO_PATHCONV=1` and `MSYS2_ARG_CONV_EXCL` opt-out.
    - Added `/dev/stdin`, `/dev/stdout`, `/dev/stderr`, and `/dev/fd/N` file-path operand support across built-in applets (`sort`, `cp`, `cat`, `head`, `tail`, `grep`, `sed`, `awk`, `diff`, `jq`, `sha256sum`/`md5sum`, `xargs -a`, `tee`, etc.).
    - Added `tail -f` / `-F` / `--follow` / `--retry` / `-s`, `find -newermt` / `-newerXY` / `-perm` / `-readable` / `-writable` / `-executable`, Windows `/bin/*` & `/usr/bin/*` command fallback (`/bin/echo`, `/usr/bin/env`, `/bin/sh`), English month names & RFC 2822 in `date -d`, and `ls --full-time` / `--time-style` (with shell `TZ` forwarding).
    - Documented `sed`/`awk` Linux/GNU byte-exact CRLF policy in `README.md` / `README.en.md`.
- **PR #23 & PR #24 (`env`, `sed`, `awk`, `find`, `xargs` security & raw-byte audit fixes)**:
  - Stripped `FLASH_SH_APPLET` before spawning non-applet / self-shell commands in `env`, and resolved `FLASH_SH_NO_APPLETS`, `FLASH_SH_SELF_SH`, and `FLASH_SH_JQ` against the effective `env` child environment list (PR #23, PR #24).
  - Parsed `sed y///` transliteration sets as plain delimited strings rather than regex bracket expressions, forwarded exported shell env into `sed e` / `s///e` subcommands, and propagated `FLASH_SH_ENCODED=1` raw-byte/PUA encoding across `awk`/`find`/`xargs`/`sed` child spawns (PR #24).
- **13 rounds of deep Bash 5.3 & GNU coreutils/awk/sed/grep/jq differential bug fixes**:
  - **Shell / Parser / Builtins**: Fixed `[[ ... ]]` mid-word `]]` (`[[:digit:]]`, `[!]]`), `posix_alts` capture-group numbering across `[[ =~ ]]`/`sed -E`/`awk`, `LC_ALL=C` byte-mode param ops & `glob`, `shopt -u extglob`/`globskipdots`/`globstar`+`GLOBIGNORE`+`nocaseglob`, `[:ascii:]` and `nocase` preserving `[:upper:]`/`[:lower:]`, `+(|a)` empty alt, `\<newline>` inside keywords/param names, `+010`/`+08` octal & 64-bit `**` pow & brace `i64::MIN` overflow, `for ((;;))` trailing `;` & `break` exit status, empty `time`, `a[]=1` empty subscript, `break`/`continue`/`shift`/`eval`/`caller`/`trap -p`/`trap -- -p`/`DEBUG` trap on compounds, `declare -c`/strict option checks on `declare`/`readonly`/`export`/`shopt -s -u`/`cd` extra args, `declare -n` self/circular nameref checks, `read` option checks, and `declare +r`/`cd ''`/`builtin --`.
  - **Applets**: Fixed `jq` string interpolation `"\(...)"`, `del(.[a:b])`, slice assignment/update `.[a:b] =`/`|=`, and 1.7 edge cases; `awk` compile-time `return`/`break`/`continue` checks, array-in-scalar fatal errors, `%a`/`%A`/`%#.0o`, zero-width regex `FS`/`RS`/`split`, empty redirect targets, and `-F'\\'`; `sed` undefined `b`/`t`/`T` labels, `l N` wrapping, duplicate `!`, invalid `s`/`y` delimiters, GNU `v [ver]`, and EOF `a\`/`i\`/`c\`; `grep` conflicting matchers & `-d ACTION`; `diff` `--normal`/conflicting styles/excess `-L`; `xargs` `-n`/`-L`/`-I` precedence & `-d` validation; `find -printf` octal/`\c`/C escapes; `split -n` small files/`-e`/`--additional-suffix`; `join` multiple `-o`/clustered opts; `sort --output`/`-c`/`--check=`/`--files0-from`; `od` clustered opts; `fold -WIDTH`; `sha256sum -c` leading whitespace; `mv` trailing slash; `cp -T`/`-b`; `ln -t`; `du -S`; `rm -rfv`; `touch --time=`; `date` option clustering/validation; `env -C`/`-u` exit `125`; `timeout` POSIX signal names & clustered short opts.

### Performance
- **13 rounds of common-workload optimizations across `jq`, `awk`, `grep`, `xargs`, `diff`, and process substitution (zero guard regressions, 100% SHA-256 parity)**:
  - **`jq`**: Streaming top-level field pruning (`extract_top_field`/`extract_top_fields`/`extract_top_field_str_or_val`), `FastProg::{FieldPath, ArrProj, DelFields, RowFmt, StrInterp, TopKeys, TopLen}`, `SlurpFast::{MapFieldAdd, SelectEqFieldAdd, MapFieldUnique, GroupByCount}`, fused `to_entries|map(select)|from_entries` / `with_entries` and `split|join` (up to **3.42×** faster on 40k NDJSON workloads).
  - **`awk`**: 256 KiB chunk prefiltering, zero-split streaming `print`/`printf`/`substr`/`tolower`/`toupper`/`length`, `AwkPrefixClassCap` fast match/regex, `span_fs` cached fields, and zero-`Rc`-clone `add_num_array_field` (up to **2.66×** faster vs `v1.1.7`, **2.3×–7.8×** faster than gawk).
  - **`grep` / `diff` / `xargs` / Shell**: `MultiLit` SIMD (`memchr`/`memchr2`/`memchr3`) fast path for `-E "A|B"` / `-F -e A -e B` (up to **1.48×** faster), `-rl` literal fast hit, `walk` & `diff -rq` dir-entry size passthrough, in-process stateless `xargs` execution (**1.53×–1.57×** faster, **10×–11×** vs GNU), and `< <(cmd)` zero-clone pipe handoff.
- **Zero new Cargo crate dependencies** (`Cargo.lock` external crate set unchanged); Windows x64 Dist (`BUILD_STD=1`): **2,818,560 B** (2.69 MiB).

### Verification
- Added 12 black-box regression suites (`v118_goal_r1`..`r13`, `issues_20_21_22_regressions`, `issues_21_22_windows_regressions`) plus PR #23/#24 regression suites in [tests/compat_regressions.rs](tests/compat_regressions.rs).
- **136/136** Rust unit & black-box tests (`cargo test --release --locked`, 60 unit + 76 integration, 0 Rust warnings), **181/181** `jq`, **30/30** `wintest.py`, **35/35** `job_control.py`, **5/5** standby, **16/16** `module-awk-sed` (0 diffs), **908/908** `compat-edge --suite all` (0 regressions), and **38/38** unpacked `fl-bash-mcp-1.1.8` self-tests.

## [1.1.7] - 2026-12-25

### Fixed
- **Windows process tree isolation, handle whitelist, and console window suppression (`src/proc.rs`, `src/proc/win_spawn.rs`, `src/main.rs`, #13, PR #18)**:
  - Unified all Windows child launches through `CreateProcessW` + `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` + `PROC_THREAD_ATTRIBUTE_JOB_LIST` (with `CREATE_SUSPENDED` atomic-assignment fallback for older Windows), preventing stray inherited pipe handles, reaping foreground descendant trees cleanly (with `FLASH_SH_KEEP_DESCENDANTS=1` opt-out), and preserving outer Job Object compatibility.
  - Suppressed visible child console windows (`CREATE_NO_WINDOW`) when `flash-sh` has no attached console, and detached exclusively owned visible consoles via `kernel32::FreeConsole()` only when stdio is fully redirected and `GetStartupInfoW` does not specify `SW_HIDE` (keeping ConPTY, shared terminals, and isolated `CREATE_NEW_CONSOLE + SW_HIDE` `CTRL_C_EVENT` / `CTRL_BREAK_EVENT` delivery intact; zero `user32.dll` imports).
- **Reversible raw-byte tunneling & Windows CP936 path resolution (`src/shell.rs`, `src/path.rs`, `src/main.rs`, `src/parser.rs`, `src/expand.rs`, `src/builtins.rs`, `src/applets/{grep,sed,awk,text,fs_ops,sys_ops,xargs}.rs`, #15, #16, dsh-flash-presets #165/#166)**:
  - Preserved arbitrary non-UTF-8 raw bytes end-to-end across command substitution `$(...)`, built-in `grep` (CLI, `-F`, `-E`, `-P`, `-f file`, `-f -`, backreferences), and GNU BRE/ERE `\t`/`\n`/`\r`/`\f`/`\v`/`\a` literal semantics.
  - Made raw-byte tunneling strictly bijective using `RAW_BYTE_ESC` (`U+10FF7F`) prefix escaping for literal `U+10FF7F..=U+10FFFF` code points, eliminating collisions between valid Unicode `U+10FF80` (`f4 8f be 80`) and raw byte `0x80` across variables, `${#v}`/`${v:off:len}`, `read`/`mapfile`, `printf`/`$'...'`, `grep`/`sed`/`awk`/`expr`/`basename`, and child `flash-sh` inheritance (`FLASH_SH_ENCODED`).
  - Added strict Windows filesystem-boundary codepage decoding (`MultiByteToWideChar` with `MB_ERR_INVALID_CHARS` via `windows-sys` `Win32_Globalization`, deduplicating active non-UTF-8 `GetConsoleOutputCP`/`GetOEMCP`/`GetACP`) for paths carrying unescaped raw bytes (e.g. CP936 `合并.txt` from fixed bytes or `cmd.exe /d /c dir /b`), while leaving valid UTF-8 paths, variables, and pipe bytes untouched and rejecting undecodable byte sequences without substitution.
- **Regex `[!a]` negation leak, `grep -F` longest match, and `awk`/`sed` `[...]` escapes (`src/applets/{grep,sed,awk}.rs`, #17)**:
  - Stopped treating `[!a]` / `[!]` as bracket negation in regex parsers (`grep`, `sed`, `awk`, `[[ =~ ]]`, `BackrefRegex`, and `sed` delimited parsing) while preserving `[!...]` for shell globs.
  - Sorted and deduplicated multi-pattern `grep -F` patterns by decoded raw byte length descending for leftmost-longest matching (`-oF`, `-cwF -f`, `--color`), plus a shorter-prefix word-boundary fallback (`FixedWordFallback`) for `-wF`/`-iwF`.
  - Added dedicated `awk_ere_to_rust` decoding gawk escapes outside and inside `[...]` (`\a \b \f \n \r \t \v`, `\xHH`, `\OOO`, `\]`, `\-`, `\^`, `\\`, `\/`) plus `\xHH` in string literals and `-F`/`-v` unescaping.
  - Completed GNU `sed` escape decoding (`\a \f \n \r \t \v \xHH \oOOO \dDDD \cX`, including raw bytes `>= 0x80`) in regexes, `s///` replacements, and `y///`, and fixed `parse_delimited` so `\` inside `[...]` does not swallow closing `]`.
- **Clustered `-l`/`-i` invocation flags (`src/main.rs`, PR #19)**:
  - Accepted `-l` and `-i` inside clustered option flags (e.g. `flash-sh -lc '...'`, `-ilc`, `-cl`), matching Bash invocation conventions.

### Performance
- **AVX2 `base64` encode fast path (`src/applets/text.rs`, PR #19)**:
  - Added runtime-detected `x86_64` AVX2 base64 encoding (24 input bytes → 32 output bytes per iteration, including aligned `-w` wrapping with in-place newlines and scalar fallback for tails and non-AVX2 CPUs).
- **Zero new Cargo crate dependencies** (`Cargo.lock` external crate set unchanged; added `Win32_Globalization` feature to existing `windows-sys`); Windows x64 Dist (`BUILD_STD=1`): **2,546,176 B** (2.43 MiB).

### Verification
- Added `tests/windows/job_control.py` (**35/35**), `src/proc/win_spawn/tests.rs`, `src/shell.rs` raw-byte codec unit suite, `src/path.rs` CP936 path unit suite, and black-box integration suites `issues_13_15_16_regressions`, `issue_17_regex_grep_awk_sed_regressions`, `handoff_cp936_path_and_reversible_raw_bytes_regressions`, and `clustered_login_and_interactive_flags_are_accepted` in [tests/compat_regressions.rs](tests/compat_regressions.rs).
- **112/112** Rust unit & black-box tests (`cargo test --release --locked`, 59 unit + 53 integration, 0 Rust warnings), **181/181** `jq`, **30/30** `wintest.py`, **35/35** `job_control.py`, **21/21** `engine-regress.mjs`, **9/9** `fl-bash-extra.mjs`, **5/5** standby, **16/16** `module-awk-sed` (0 diffs), **908/908** `compat-edge --suite all` (0 regressions), and **38/38** unpacked `fl-bash-mcp-1.1.7` self-tests.

## [1.1.6] - 2026-12-24

### Fixed
- **Negative zero-padded brace sequence expansion (`src/expand.rs`)**:
  - Fixed zero-padded numeric brace sequences with negative bounds (e.g. `echo {-03..2}` → `-03 -02 -01 000 001 002`), matching GNU Bash 5.3.
- **Persistent scalar case-conversion attributes & `PATH` cache invalidation (`src/shell.rs`)**:
  - Preserved `declare -u`/`-l` full-string case conversion semantics on scalar `+=` in-place append and guarded `PATH` invalidation on fast-path variable writes.
- **`path_first` negative-lookup caching (`src/shell.rs`)**:
  - Upgraded `CmdCache` to `Vec<(String, Option<PathBuf>)>` so `path_first` applets (e.g. `jq`) that are absent from `PATH` cache `None` (invalidated automatically on `PATH` / relative `cwd` / `hash -r` changes), eliminating ~150 Windows filesystem probes per invocation (~3.6 ms/call).

### Performance
- **Seven rounds of empirical optimization across Shell, `awk`, `sed`, `grep`, `jq`, `sort`, `diff`, `join`, and in-memory multi-stage pipelines (40 targeted workloads accelerated `1.07×–87.59×` vs `v1.1.5` Dist in paired A/B with 0 diffs; 5 core guard workloads `0.95×–1.01×`)**:
  - **Zero-pipe / zero-thread in-memory multi-stage pipelines & `$(cat file)` (`src/{shell,expand}.rs`, `src/applets/{text,sed,awk,jq,grep}.rs`)**:
    - Generalized `command_subst` and `try_fuse_pipeline` to fuse **2..=8 stage** pipelines entirely in memory across `tr`, `wc`, `cut`, `base64`, `head`, `tail`, `sed` (with 16-slot TLS `SED_CMD_CACHE`), `awk` (with `AwkRd`/`AwkOut`), `jq` (`run_in_mem`), and `grep` (with 16-slot TLS `GREP_RE_CACHE`), preserving exact per-stage `PIPESTATUS`.
    - Added direct regular-file fast path for `$(cat file)` (`500×` `108.3 → 54.2 ms`, **2.00×**).
    - Paired 500-iteration pipeline speedups vs `v1.1.5` Dist: `$(printf | jq -r .a)` (`1,969.7 → 22.5 ms`, **87.59×**), 5-stage chain `tr|cut|sed|head|wc` (`357.7 → 19.7 ms`, **18.17×**), `sed` (`204.5 → 16.9 ms`, **12.12×**), 3-stage chain (`218.9 → 19.0 ms`, **11.54×**), `awk` (`192.6 → 21.1 ms`, **9.14×**), `head` (**8.14×**), `base64` (**7.87×**), `grep` (**7.78×**), `cut` (**7.74×**), `tr` (**7.69×**), `wc` (**7.13×**), `tail` (**6.22×**).
  - **Shell VM, zero-alloc builtins/conditionals, functions & associative arrays (`src/{arith,parser,shell,expand,builtins}.rs`)**:
    - Merged adjacent `WordPart::Lit` inside `parse_arith_until_close` and added an 8-register integer stack VM (`RegOp`/`RegLoop`) for `for ((...)); do ((...)); done` loops (`sh_arith_200k` `113.9 → 20.5 ms`, **5.55×**, `29.79×` Bash).
    - In-place scalar `s+="..."` append eliminating $O(N^2)$ cloning (`50k` `121.0 → 26.6 ms`, **4.55×**, `10.41×` Bash).
    - Zero-allocation `[ ... ]` / `test` / `[[ ... ]]` integer & unary evaluation (`[ "$i" -gt 50000 ]` 100k `137.7 → 43.6 ms`, **3.16×**, `10.88×` Bash; `[[ $i -gt 50000 ]]` 100k `72.5 → 40.5 ms`, **1.79×**, `8.95×` Bash).
    - Stack-buffered `try_fast_replace_into` for `${x//pat/rep}` (including `pre_${x//pat/rep}_suf` assignments, 50k `66.5 → 34.8 ms`, **1.91×**, `9.76×` Bash) and zero-parse `${#var}` in `try_param_as_i64` (50k `38.7 → 28.1 ms`, **1.38×**, `6.67×` Bash).
    - Lazy local frames (`Vec<Option<HashMap<String, Var>>>`), `pipestatus_zero` fast flag, single-statement function body shortcut, and `POS_POOL` string buffer reuse (`sh_func_50k` `65.7 → 36.8 ms`, **1.78×**, `9.61×` Bash); in-place `AMap::get_mut` + zero-parse param arithmetic (`sh_assoc_50k` `83.5 → 47.8 ms`, **1.75×**, `8.04×` Bash); stack-buffered `case` fast matching (**1.10×–1.44×**) and pre-compiled `for x in ...` `((...))` bodies.
  - **`sed`, `awk`, `grep`, `jq`, `sort`, `diff`, and `join` (`src/applets/{sed,awk,grep,jq,text,diff}.rs`)**:
    - **`sed`**: 256 B ASCII-class `+` LUT chunk substitution (`s/[0-9]+/N/g` 200k `126.7 → 30.3 ms`, **4.18×**, `11.20×` GNU), regex-free `PREFIX([class]+)SUFFIX` SIMD `memmem` + LUT capture substitution (`sed_1cap_re_200k` **1.64×**, `15.39×` GNU), and generalized 256 KiB ping-pong multi-`-e` pipeline (`sed_multi_re_200k` `75.2 → 31.2 ms`, **2.41×**, `16.71×` GNU).
    - **`awk`**: SIMD `memchr3` whitespace `FS` + zero-copy `count_nf` (`awk_fs_ws_200k` `66.5 → 33.8 ms`, **1.97×**, `3.33×` gawk), regex-free `AwkPrefixClassCap` SIMD capture path for `gensub`/`sub`/`gsub` (`awk_gensub_200k` `95.1 → 52.0 ms`, **1.83×**, `8.72×` gawk), lazy `$0` rebuild + in-place `try_sub_inplace` (`awk_gsub_200k` **1.42×**, `7.66×` gawk), pre-compiled `PrintfPart` `fmt_cache` + single-pass `try_printf_simple` (`awk_sprintf_200k` `98.7 → 67.0 ms`, **1.47×**, `3.00×` gawk), lazy `ENVIRON` enumeration, and incremental zero-copy `field_spans` (**1.07×–1.14×**).
    - **`grep`**: Whole-chunk SIMD `IcaseLit` (`memchr`/`memchr2` rarest-byte anchor with non-ASCII Unicode fallback) for `-i`/`-iw` (22 MB `34.1 → 18.9 ms` **1.81×** / `35.3 → 21.1 ms` **1.67×**), whole-chunk `memmem` + word-boundary check for `-w` (**1.54×**), and fixed multi-pattern `-F -f` chunk/parallel scanning (500 patterns × 22 MB `38.1 → 27.0 ms`, **1.41×**).
    - **`sort` / `diff` / `join`**: Compact 16-byte register-level `VerRec` parallel version sort (`sort -V` 300k `155.6 → 72.7 ms`, **2.14×**, `2.84×` GNU), parallel 2-key extraction & 64 KiB batched output; shift-tracked aligned-line short-circuit in `diff` `intern_lines` (`diff -u` 100k **1.10×**, `3.55×` GNU); 256 KiB reader + 64 KiB batched writer in `join`.
    - **`jq`**: Inline 4-slot `Small`/`Heap` `JObj` with `Rc<JObj>` pool recycling, direct-mapped key/short-string caches, single-pass UTF-8/number parsing, streaming zero-alloc `{k: leaf}` projection, in-place `Rc::try_unwrap` chained single-field updates, and fused `map(f) | add` (`jq_upd_50k` **1.52×**, `jq_sel_50k` **1.30×**, `jq_map_add_50k` **1.26×**, `jq_parse_50k` **1.20×**).
- **Zero new Cargo dependencies** (17 Windows crates / 18 external crates in `Cargo.lock`); Windows x64 Dist (`BUILD_STD=1`): **2,533,888 B** (2.42 MiB).

### Verification
- Added 7 integration regression suites (`v116_perf_and_compat_regressions` through `v116_r7_perf_and_compat_regressions`) in [tests/compat_regressions.rs](tests/compat_regressions.rs) plus 280 extra Bash/GNU differential compatibility probes across R6–R12.
- **97/97** Rust unit & black-box tests (`cargo test --release --locked`, 48 unit + 49 integration, 0 Rust warnings), **181/181** `jq`, **30/30** Windows special (`wintest.py`), **5/5** standby, **16/16** `module-awk-sed` (0 diffs), **908/908** `compat-edge --suite all` (`cli` **22/22 = 0 diffs**, `file` 2 Windows-only, `c`/`standby`/`--no-inproc` 3 Windows-only; 0 non-Windows behavior diffs), **463/490** local Windows Conformance (0 regressions), and **45/45** paired `v1.1.5` Dist vs `v1.1.6` Dist A/B workloads verified with **0 diffs** (40 targeted workloads `1.07×–87.59×`, 5 core guard workloads `0.95×–1.01×`).

## [1.1.5] - 2026-12-24

### Added & Fixed
- **Shell compatibility & edge-case fixes (`src/{shell,expand,builtins,arith}.rs`)**:
  - Fixed missing brace expansion inside indexed-array compound assignments (`a=({1..20000})`), matching Bash 5.3.
  - Fixed `type` / `command -v` / `command -V` alias resolution under `shopt -s expand_aliases`, `declare -A` mixed-subscript diagnostics, and negative-length indexed-array slice error reporting (`${a[@]:0:-1}`).
- **`awk` / gawk language extensions (`src/applets/awk.rs`)**:
  - Added gawk `switch`/`case`/`default` statements, indirect function calls `@fn(...)`, `typeof(x)` type introspection, `printf` positional argument specifiers `%n$`, `IGNORECASE` string comparisons, and `ERRNO` reporting on failed `getline`.
- **`grep -P` & `sed` GNU extensions (`src/applets/{grep,sed}.rs`)**:
  - Added PCRE `\K` match-reset (including pure-DFA fast rewrite for top-level `prefix\Ksuffix`), `\Q..\E` literal quoting, `\xHH` hex escapes, and `grep -f -` stdin pattern reading.
  - Added GNU `sed` replacement escapes `\xHH`, `\a`, `\f`, `\v`.
- **`jq`, `diff`, `cp`, `find`, and `env` GNU/1.7 additions (`src/applets/{jq,diff,fs_ops,find,sys_ops}.rs`)**:
  - **`jq`**: Added `-R`/`--raw-input`, `-S`/`--sort-keys`, `--slurpfile`, and `--rawfile` (preserving all `tests/jq/run.py` `UNSUPPORTED` / `OPT_UNSUPPORTED` guards, **181/181**).
  - **`diff`**: Added `--suppress-common-lines`, `--left-column`, and `-F RE`/`--show-function-line=RE`.
  - **`cp` / `find` / `env`**: Added `cp --parents`, `TZ`-aware `find -printf %T`, and `env -C DIR`.

### Performance
- **Five rounds of empirical optimization across Shell, `awk`, `sed`, `grep`, `jq`, `diff`, `cat`, `uniq`, `wc`, and `shuf` (32 targeted workloads accelerated up to `95.50×` vs `v1.1.4` Dist in 5-run paired A/B, 0 diffs; 5 core guard workloads flat `0.97×–1.01×`)**:
  - **Shell core (`src/{shell,expand,builtins,arith}.rs`)**:
    - Synchronous small-pipe heredocs/here-strings (avoiding worker thread spawn) plus zero-syscall inline `read_from_slice` for `read <<<` / `read <<` (`read <<<` 5k `376.8 → 22.0 ms`, **17.15×**, `15.98×` Bash; `read <<EOF` 2k `161.6 → 18.1 ms`, **8.92×**).
    - Direct indexed-array slicing `${a[@]:off:len}` (`136.8 → 41.4 ms`, **3.30×**, up to **150×** on large slices), zero-AST `try_expand_plain_brace` for plain `{a..b}`/`{a,b,c}`, and direct `BTreeMap` compound array construction.
    - Zero-allocation `printf -v` fast path (`74.9 → 32.3 ms`, **2.32×**, `8.42×` Bash), `ArithFor` pre-compiled single-`((...))` body + `:`/`true`/`false` no-alloc dispatch (200k `76.5 → 46.8 ms`, **1.63×**, `10.07×` Bash), `try_eval_fast` supporting scalar + `m[key]`/`a[idx]` subscripted reads (`declare -A` 20k `65.5 → 44.8 ms`, **1.46×**), `[[ =~ ]]` pure-DFA `fixed_cap1` + reusable `cap_locs` (20k `71.5 → 51.5 ms`, **1.39×**).
    - Zero-allocation stack-sliced `${x##*/}` / `${y%.*}` scalar assignment (50k `58.2 → 36.0 ms`, **1.62×**, `8.70×` Bash), TLS `PAT_SUB_CACHE` + stack `[char; 64]` buffer for `${x//glob/rep}` (20k `45.3 → 32.6 ms`, **1.39×**), `POS_POOL` + `has_funcnest` + single-lookup `local x=$1` (30k calls `55.3 → 43.9 ms`, **1.26×**, `6.83×` Bash), and SIMD `memchr` UTF-8 `mapfile -t` (200k `62.8 → 51.8 ms`, **1.21×**).
  - **`awk` (`src/applets/awk.rs`)**:
    - Per-stream `AwkInput` with `Rc<Regex>` `rs_cache` (`RS="---+"` 60k `2,769.4 → 30.0 ms`, **92.16×**, `3.54×` gawk), paragraph `RS=""` `memmem` (**1.26×–1.95×**), 64 KiB `getline` + `memchr`, cached `FIELDWIDTHS`, and generalized ASCII `[...]`/`[...]+` regex `FS`.
    - Zero-alloc LUT/OrdMap streaming `patsplit` (200k `492.0 → 80.0 ms`, **6.15×**, `16.12×` gawk), 4-arg `split(..., seps)` in-place reuse (200k `346.0 → 75.7 ms`, **4.57×**, `11.30×` gawk), `ascii_class_plus` LUT `gsub`/`sub` (200k `174.6 → 57.5 ms`, **3.04×**, `17.69×` gawk), in-place `s = gensub(...)` + `cap_locs` reuse (200k `165.3 → 94.0 ms`, **1.76×**), `fixed_cap2` pure-DFA + DFA-first `match(..., m)` (200k `128.6 → 108.4 ms`, **1.19×**, `9.26×` gawk), direct `@ind_*` `sorted_in` & pure-string `asort` (**1.15×–1.37×**), dense/concat assignment fast paths, and single-lookup / single-`return` user function calls (`44.5 → 40.1 ms`, **1.11×**).
  - **`sed`, `grep`, `diff`, `jq`, `shuf`, `wc`, `cat`, and `uniq` (`src/applets/{sed,grep,diff,jq,text}.rs`)**:
    - **`shuf`**: Zero-copy slicing & sparse reservoir `-i LO-HI -n K` (`shuf -i 1-10000000 -n 1000` `1,745.1 → 18.3 ms`, **95.50×**, `5.19×` GNU).
    - **`diff`**: `file_type()` $O(N)$ merge + parallel `std::thread::scope` recursive `diff -rq` (2×800 files `156.8 → 33.8 ms`, **4.63×**, `8.79×` GNU).
    - **`wc` / `cat` / `uniq`**: 8-byte SWAR `wc -L` (22 MB `79.6 → 21.2 ms`, **3.75×**, `9.17×` GNU); 64 KiB + SIMD `memchr` + SWAR `cat -n`/`-b`/`-s`/`-E`/`-A`/`-v`/`-T` (22 MB **2.06×–2.21×**, `3.79×–4.50×` GNU); zero-copy `uniq` buffer + cached key range.
    - **`sed` / `grep`**: Zero-alloc `\u`/`\U`/`\l`/`\L`/`\E` case replacement (200k `107.1 → 43.8 ms`, **2.44×**, `6.95×` GNU) and `two_fixed_delim_captures` pure-DFA 2-group substitution (200k `200.7 → 143.8 ms`, **1.40×**, `6.75×` GNU); `grep -P` top-level `prefix\Ksuffix` DFA rewrite, `BackrefRegex` `whole_only_mode`, precompiled `--include`/`--exclude`/`--exclude-dir` globs, and pre-resolved `walk()` paths for `grep -r` (**1.11×**).
    - **`jq`**: Zero-clone `to_entries`/`from_entries`/`with_entries` with TLS interned `"key"`/`"value"` keys (50k `94.4 → 72.6 ms`, **1.30×**), homogeneous `f64`/`&str` borrowed-key `sort_by`/`group_by`/`unique_by` (50k `60.5 → 54.3 ms`, **1.11×**), and single-field `.a = .b` update fast path.
- **Zero new Cargo dependencies** (17 Windows crates / 18 total in `Cargo.lock`); Windows x64 Dist (`BUILD_STD=1`): **2,429,952 B** (2.32 MiB).

### Verification
- Added integration test `v115_perf_and_compat_regressions` (11 sections covering all 5 rounds) in [tests/compat_regressions.rs](tests/compat_regressions.rs).
- **90/90** Rust unit & black-box tests (`cargo test --release --locked`, 48 unit + 42 integration, 0 Rust warnings), **181/181** `jq`, **30/30** Windows special (`wintest.py`), **5/5** standby, **16/16** `module-awk-sed` (0 diffs), **908/908** `compat-edge --suite all` (`cli` **22/22 = 0 diffs**, `file` 2 Windows-only, `c`/`standby`/`--no-inproc` 3 Windows-only; 0 non-Windows behavior diffs), **463/490** local Windows Conformance (0 regressions), **38/38** unpacked `fl-bash-mcp-1.1.5` self-test (`node test/mcp.mjs`), and **37/37** paired `v1.1.4` Dist vs `v1.1.5` Dist A/B workloads verified with **0 diffs** (32 targeted workloads up to **95.50×**, 5 core guard workloads `0.97×–1.01×`).

## [1.1.4] - 2026-12-23

### Added & Fixed
- **Incremental line-by-line parsing, `alias`/`unalias`/`BASH_ALIASES`, and streaming `-s` stdin (`src/{parser,shell,expand,builtins,main,ast}.rs`)**:
  - Switched top-level scripts, `eval`, and `source` to Bash's incremental logical-line parse-and-execute loop (`parse_next_line`), fixing same-line vs next-line syntax-error boundaries (`grammar/parse-incremental`) and mid-script `set -n`.
  - Implemented `shopt -s expand_aliases`, `alias` / `unalias` (`-p`, `-a`, `--`, trailing-space alias chaining, non-recursive expansion guard), and `BASH_ALIASES` associative-array access (`scope/alias-parse`).
  - Switched `-s` / bare stdin execution to line-by-line streaming (`run_stdin_stream`), allowing `read` inside piped scripts to consume subsequent stdin lines and supporting multi-line compound commands and heredocs (`cli/stdin-read`, `launch-env/cli-stdin-read-data-on-next-line`, bringing `compat-edge` `cli` to **22/22 zero diffs** and eliminating all remaining non-Windows behavior diffs in `compat-edge --suite all`).
- **`grep -P` lookbehind (`(?<=...)`/`(?<!...)`) & PCRE escapes (`src/applets/{sed,grep}.rs`)**:
  - Added fixed-width (O(1) offset) and variable-width positive/negative lookbehind assertions in `BackrefRegex` plus PCRE `\t`/`\n`/`\r`, wired into `grep -P`.
- **`awk` `PROCINFO["sorted_in"]` and gawk-exact `FPAT` empty-field handling (`src/applets/awk.rs`)**:
  - Added predefined `PROCINFO` array and `PROCINFO["sorted_in"]` across all 10 standard gawk sort orders (`@ind_str_*`, `@ind_num_*`, `@val_type_*`, `@val_str_*`, `@val_num_*`, `@unsorted`).
  - Fixed `FPAT` zero-length match skipping immediately after a non-empty match (`prev_nonempty`), matching `gawk` exactly on `([^,]*)|("[^"]+")`, `a,,b`, `,a,`, `,`, `""`, and `[a-z]*`.
- **`cmp`, `diff`, `sed`, `xargs`, and `declare` compatibility (`src/applets/{small,diff,sed,xargs,mod}.rs`, `src/{fast,builtins}.rs`)**:
  - **`cmp`**: Quoted EOF filenames locale-awarely (`'file'` under `LC_ALL=C`, `‘file’` in UTF-8), fixing the last remaining Linux Conformance case `p5-cmp-basic` (**490/490 = 100.0%** on Linux).
  - **`diff`**: Added `-x PAT`/`--exclude=PAT`, `-E`/`--ignore-tab-expansion`, `-Z`/`--ignore-trailing-space`, `-p`/`--show-c-function`, `-e`/`--ed` (including literal `.` escaping), and `-y`/`--side-by-side` + `-W N`/`--width=N` (matching GNU diffutils 8-column tab layout).
  - **`sed`**: Added optional numeric wrap-width argument to `l [WIDTH]` (default 70, `0` disables wrapping).
  - **`xargs`**: Fixed `-I` replacement mode to strip only leading blanks (`' '`/`'\t'`), preserving trailing spaces.
  - **`declare`**: Supported quoted compound array initialization (`declare -a a='(1 2 3)'`, `declare -A m='([x]=1 [y]="a b")'`).

### Performance
- **Targeted bottleneck speedups across 11 Shell/grep/awk/sed workloads (`1.57×–30.60×` vs `v1.1.3` Dist in paired 5-run A/B, 0 regressions across 7 core guard workloads)**:
  - **`grep -P` SIMD prefilter, TLS frame pool & parallel `-c` (`src/applets/{sed,grep}.rs`)**: Compiled required literal prefixes/substrings into `memchr::memmem::Finder` for `BackrefRegex`, pooled VM scratch frames per thread, and enabled whole-buffer scanning + multi-threaded `-c` (`grep -Pc 'ERROR(?=.*svc-05)'` 22 MB `669.7 → 21.9 ms`, **30.60×**, ~7× faster than GNU `grep`).
  - **`awk` hotpaths (`src/applets/awk.rs`)**: Zero-alloc `match($k, /re/, m)` with in-place `OrdMap` reuse (`match_ngroups`), cached group keys, `fixed_cap1`, and reusable `CaptureLocations` (300k `972.6 → 164.5 ms`, **5.91×**); cached `FPAT` + in-place field reuse + anchored POSIX alternations + fast CSV `memchr` scanner (150k `340.6 → 53.7 ms`, **6.35×**); cached regex `FS` + ASCII `[...]+` 256-byte LUT field hop (200k `243.3 → 39.3 ms`, **6.19×**); `OrdMap::del_gen`, in-place `for`-var reuse, and `forin_hint` direct index read (300k unique `c[$4]++` + `for (k in c)` `342.0 → 217.6 ms`, **1.57×**, faster than `gawk`).
  - **Shell core (`src/{shell,expand,builtins}.rs`)**: Read-only `set_pipestatus` check avoiding `Arc::make_mut` deep copies of global maps in subshells (5k assoc + 200 `( : )` `163.3 → 19.9 ms`, **8.21×**); fused `**/PAT` single-pass `globstar` using `DirEntry::file_type()` (2k files `177.4 → 32.4 ms`, **5.48×**); single-thread fast applet `$(...)` supporting `< file` redirection (500× `$(wc -l < file)` `129.4 → 67.1 ms`, **1.93×**); allocation-free plain `IFS=.. read` fast path avoiding temp `locals` frames (50k CSV rows `129.2 → 67.3 ms`, **1.92×**).
  - **`sed` streaming fast paths (`src/applets/sed.rs`)**: SIMD `memchr` chunk-skipping `try_fast_range_delete` for `A,Bd`/`Nd`/`A,$d` (22 MB `92.5 → 22.7 ms`, **4.08×**); self-synchronizing UTF-8 lead-byte 256-entry filter for chunked `y///` (12 MB `146.3 → 56.8 ms`, **2.58×**).
- **Zero new Cargo dependencies** (17 Windows crates / 18 total in `Cargo.lock`); Windows x64 Dist (`BUILD_STD=1`): **2,321,408 B** (2.21 MiB).

### Verification
- Added integration test `v114_perf_and_compat_regressions` in [tests/compat_regressions.rs](tests/compat_regressions.rs).
- **89/89** Rust unit & black-box tests (`cargo test --release --locked`, 48 unit + 41 integration, 0 warnings), **181/181** `jq`, **30/30** Windows special, **5/5** standby, **16/16** `module-awk-sed` (0 diffs), **908/908** `compat-edge --suite all` (`cli` **22/22 = 0 diffs**, `file` 2 Windows-only, `c`/`standby`/`--no-inproc` 3 Windows-only; 0 non-Windows behavior diffs), `conformance` `p5-cmp-basic` fixed (**+1**, 0 regressions), and **11/11** paired `v1.1.3` Dist vs `v1.1.4` Dist A/B workloads accelerated (**1.57×–30.60×**) with **7/7** core guard workloads flat (`0.94×–1.05×`).

## [1.1.3] - 2026-12-23

### Added & Fixed
- **Independent compatibility audit (`FL-01`–`FL-22`) & deep matrix mining (+1,800 newly passing GNU reference cases across 7 matrices)**:
  - **`grep` (`src/applets/grep.rs`, `src/applets/sed.rs`)**: Added PCRE non-capturing groups `(?:...)`, positive/negative lookaheads `(?=...)`/`(?!...)` (with capture undo trail), lazy quantifiers + backreferences (`(a+?)\1`), PCRE ASCII-only `\d`/`\w`/`\s` and word boundaries, POSIX ERE/BRE leftmost-longest `-o` with backreferences, and full-branch/backtracking `-w` matching for `-P -w` and `-E`/`-G -w` (`grep -c` audit matrix **2,490/2,490 = 100.0%**).
  - **`awk` (`src/applets/awk.rs`)**: Fixed redirected `getline < file` and `"cmd" | getline` to leave `NR`/`FNR` unchanged, made missing file operands fatal (skipping `END`), and aligned stdin-fallback `argv_idx` advancement with `gawk` so runtime `ARGV`/`ARGC` additions after stdin EOF are still visited (`awk-argv` vs `gawk` **316/316 = 100.0%**).
  - **Arithmetic & control-flow semantics (`src/arith.rs`, `src/shell.rs`, `src/expand.rs`, `src/builtins.rs`)**: Preserved partial comma/parenthesized LHS side effects on syntax errors (`(( (a=1)+ ))`), propagated indirect variable subscript errors (`x='a[+]=2'; $((x))`), separated `Flow::ArithAbort` (`$((1+))`, `${s:0:-9}`: continues under `set -e`, exits with `fatal_status()` under `set -o posix`) from `Flow::CmdAbort` (`readonly`/`failglob`/bad indirect still exit under `set -e`), and aligned `Flow::IntArith` (`declare -i` / bad array subscript: exits `1` in `-c`, skips current line and continues in script files even under `set -e`/`set -o posix`; `arith-flow` **1,456/1,456 = 100.0%** in both `-c` and `file` modes). Fixed `lastpipe` `ERR` trap & `set -e` `EXIT` `PIPESTATUS`, `mapfile` into `declare -ai`, and `read -a` / raw non-UTF-8 byte handling.
  - **`date` (`src/applets/sys_ops.rs`)**: Added `-f FILE` / `--file=FILE` / `-f -` batch mode (reusing a single `now`, reporting invalid lines with `rc=1` while continuing, C-string NUL truncation), `-rFILE`, `-d`/`-f`/`-r` mutual exclusion, `@12,03` / `@-12,03` comma fractional epochs, DST gap handling, `%::z`/`%:::z`, and negative sub-second rounding (`date -c` **857/885**, 100% on `calendar`/`batch`/`format`).
  - **`join` (`src/applets/text.rs`, `src/applets/mod.rs`, `src/fast.rs`)**: Added locale-aware `JoinDelim` (rejecting multi-character `-t '::'` and multibyte `-t` in `C` locale, supporting UTF-8 single-char `-t`), strict POSIX `isblank` default splitting, `-t ''` whole-line join, `-e` on empty key/field, single-empty-file `--header`, and GNU read-time disorder checks + post-advance `seen_unpairable` timing (`join -c` **2,028/2,112**, **100.0%** in `C`/`C.UTF-8`).
  - **`printf` (`src/builtins.rs`)**: Applied width/precision/padding in `%b` before `\c` early exit, preserved negative sign in `%#.3g` on `-0`, kept `\uXXXX`/`\UXXXXXXXX` (`>= 0x80`) literal uppercase under `LC_ALL=C`, added comma-decimal locale float parsing/formatting (`de_DE`), and fixed bare `%`, `%c ''`, and `%.0f` for integers `> 2^53` (`printf -c` **926/968**, 100% outside 80-bit `long double` `%a`/`-1e-400`).
  - **`seq` (`src/applets/text.rs`)**: Added exact decimal `-f` formatting (including `> 2^53` integers and `%Lf`), `-w` leading-zero preservation, `-0.0` sign preservation (with and without `-w`), and `inf`/`-inf` bounds (`seq -c` **1,515/1,632**).
  - **`sed`, `find`, `diff`, `xargs`, `split`, `sort`, `cut`, `paste`, `jq`, and `globstar`**: Fixed `sed` directory/missing exit codes (`4`/`2`) and multi-file unterminated empty lines; `find -L -maxdepth N` symlink loop detection before print and `-H`/`-L` root `-xtype`; `diff -i` isolation from `-I` and `-C N -I` change markers; `xargs -P` draining queued batches before failing on parse/`-s` errors; `split` mode-conflict rejection, count validation, and balanced `-n` remainders; `sort -nu` locale decimal/thousands; `cut` bare `-`; `paste -s` directory handling; `jq` `nth(-1)` / `any`/`all` short-circuit / nested `contains` type checks; and `globstar` non-existent prefixes.

### Performance
- **Common-scenario deep speedups across 20 workloads (geometric mean 1.61× vs `v1.1.2` Dist, up to 7.44×; 2.28×–12.02× vs Git Bash / GNU)**:
  - **`seq`, `od`, `wc`, and `find -exec` (`src/applets/{text,find}.rs`)**: Fast formatted integer/width `seq -f` loop (`seq -f 'item_%06g' 1 300000` `267.5 → 36.0 ms`, **7.44×**, `4.60×` GNU); chunked LUT `od -An -tx1` (5 MB `198.1 → 80.0 ms`, **2.48×**, `12.02×` GNU); multi-flag `wc -lwc` fused SIMD loop (30 MB `50.1 → 42.2 ms`, **1.19×**, `11.05×` GNU); parallel multi-file `wc` for `find -exec wc -l {} +` (800 files `106.4 → 65.9 ms`, **1.62×**, `7.89×` GNU).
  - **`awk`, `sed`, `grep -C`, and `jq` (`src/applets/{awk,sed,grep,jq}.rs`)**: `awk` `asort`/`asorti` fast paths (100k `299.5 → 90.0 ms`, **3.33×**, `2.70×` gawk), `gensub` fixed-capture direct emit (300k `315.1 → 162.7 ms`, **1.94×**, `5.35×` gawk), and `substr`/`tolower`/`print $1..$4` streaming fast paths (**1.09×–1.22×**); `sed` multi-`-e` fixed-capture & chunked batching (300k `228.4 → 142.7 ms`, **1.60×**, `6.97×` GNU); `grep -C/-B/-A` `whole_ctx_skip` chunked skip scanner across 24 MB logs (**1.41×–1.77×**, `3.50×–4.03×` GNU); `jq` `JSON_ESC_LUT`, NDJSON object pooling, and `select+bin` fast path (80k NDJSON filter **1.30×**, 30k pretty **1.11×**).
  - **Shell parameter expansion & glob matching (`src/expand.rs`, `src/shell.rs`)**: Fast ASCII `${s//a/b}` + `${t^^}` (`76.7 → 46.4 ms`, **1.65×**, `6.13×` Git Bash) and cached `[[ == glob ]]` / `case` pattern matching (30k `51.6–56.7 → 32.4–38.4 ms`, **1.48×–1.59×**, `5.54×–6.91×` Git Bash).
- **Zero new Cargo dependencies** (17 Windows crates / 18 total in `Cargo.lock`); Windows x64 Dist (`BUILD_STD=1`): **2,271,232 B** (2.17 MiB).

### Verification
- Added integration tests `v113_deep_common_perf_regressions`, `v113_compat_audit_fl01_fl22_regressions`, and `v113_deep_compat_wave2_regressions` in [tests/compat_regressions.rs](tests/compat_regressions.rs).
- **88/88** Rust unit & black-box tests (`cargo test --release --locked`, 48 unit + 40 integration, 0 warnings), **181/181** `jq`, **30/30** Windows special, **5/5** standby, **16/16** `module-awk-sed` (0 diffs), **908/908** `compat-edge --suite all` (0 regressions vs `v1.1.2` Dist), **886/886** `--no-inproc` (0 regressions), **462/490** local Windows Dist Conformance (0 regressions), **11,044/11,315** across the 7 GNU reference audit matrices (**+1,800** vs `7047d63`), and **20/20** paired `v1.1.2` Dist vs `v1.1.3` Dist A/B benchmarks (0 mismatches, **1.61×** geomean, up to **7.44×** faster; **2.28×–12.02×** vs Git Bash / GNU).

## [1.1.2] - 2026-12-22

### Added & Fixed
- **POSIX ERE leftmost-longest alternation across `[[ =~ ]]`, `grep`, `awk`, and `sed` (`src/applets/{grep,awk,sed}.rs`, `src/shell.rs`)**:
  - Added shared `expand_posix_alts` (expanding top-level and non-repeated parenthesized alternations while preserving capture group indices, zero overhead when patterns contain no `|`), fixing `compat-edge` cases `test/regex-longest`, `tools/grep-leftmost`, `par-awk/longest-regular-expression-alternative`, and `par-sed/longest-regular-expression-alternative` (lifting `module-awk-sed` to **16/16 exact**).
- **`read` readonly variable semantics (`src/builtins.rs`)**:
  - Aligned `read` error diagnostics and exit status on readonly variables with Bash 5.3: omits the `read: ` prefix (`NAME: readonly variable`) and returns **`2`** when a non-last variable is readonly (**`1`** on last/single variable or `-a`), fixing `vars/readonly-read`.
- **Unterminated here-document EOF warnings (`src/parser.rs`, `src/shell.rs`)**:
  - Added `parse_script_with_warnings` and emitted `line N: warning: here-document at line M delimited by end-of-file (wanted \`DELIM')` on stderr in both `-n` (noexec) and normal execution, fixing `parse/noexec-heredoc`.
- **Live streaming `< <(cmd)` input process substitution (`src/shell.rs`)**:
  - Switched `RedirOp::In` on `<(cmd)` to a live OS pipe + background writer thread instead of buffering to a temporary file, enabling true streaming and fixing `io/read-timeout-subst` (`read -r -t 0.05 x < <(sleep 0.3)` returns `142` immediately).
- **`awk` `-0.0` formatting and empty-match `gsub`/`gensub` fixes (`src/applets/awk.rs`)**:
  - Preserved negative zero sign (`v.is_sign_negative() && !v.is_nan()`) across `%.2f`/`%.0f`/`%.2e`/`%.2g` while keeping `%d` unsigned (`0`).
  - Fixed `gsub` / `gensub` empty-match skip logic via explicit `prev_nonempty` tracking (`gsub(/x*/, "-", "ab")` now yields `3 -a-b-` matching gawk).

### Performance
- **`awk` dense integer arrays, fixed-float formatting, field comparison, and string built-ins (`src/applets/awk.rs`)**:
  - Added dense integer array backing in `OrdMap` + `split()` slot reuse (`awk` 300k array insert/sum **3.86×**, `split()` **1.42×**), stack-buffered `push_float_fixed_fast` (`printf %.2f` 300k **2.78×**), zero-clone `with_expr_str` / `try_cmp_field` / `SimpleRe` ERE `gsub`/`~`/`/pat/` (`filter+proj` **1.43×**, `gsub` **1.39×**), lazy `get_field` + zero-clone `a[$1] = $2` hash join (**1.24×**), zero-alloc `length(toupper/tolower/substr)` (Unicode-safe for expansions like `ß -> SS`, **3.68×–3.77×**), and SIMD first-byte `index()` for short literals.
- **`sed` chunked pipelines & ASCII `y///` LUT (`src/applets/sed.rs`)**:
  - Added 256-byte ASCII `TransMap` LUT + chunked `try_fast_trans` (`sed y/a-z/A-Z/` 300k **8.60×**), chunked `/addr/s/pat/rep/[g]` (**3.00×**), whole-chunk `s/lit/rep/` 1st-match (**1.55×**), `s/^//` & `s/$//` (**1.45×**), chunk-safe regex `find_iter` (**1.51×**), and pure-DFA `single_fixed_capture_offsets` (**1.88×**).
- **Shell `$(...)`, `read`, `printf`, and `[[ =~ ]]` (`src/expand.rs`, `src/builtins.rs`, `src/shell.rs`)**:
  - Added in-memory pure `try_fast_cmdsub` for `$(echo/printf/basename/dirname/pwd)` (**5.11×–5.48×**), zero-alloc multi-var `read` (**1.88×**, `70×` vs Git Bash), `try_format_printf_fast` (**1.43×**), and in-place `BASH_REMATCH` reuse.
- **`grep -o`, `fold`, `cut`, `sort` 2-key, `tr -s`, `jq`, and `md5sum` (`src/applets/{grep,text,jq}.rs`, `Cargo.toml`)**:
  - Added 256 KiB chunked `whole_only_mode` for `grep -o` (**1.80×**), chunked SIMD `fold` (**1.82×**), chunked span-based UTF-8 `cut -c` (**1.82×** in UTF-8 locale) & `max_field` early-stop `cut -f` (**1.10×**), 32-byte inline parallel 2-key `Key2Rec` sort (**1.40×**), single-byte `tr -s` fast path (**1.03×**), `jq` leaf filter / `Rc::make_mut` / zero-clone `map`/`add`/`join` / `SortKey` optimizations (**1.10×–1.16×**), and `[profile.release.package.md-5] opt-level = 3`.
- **Zero new Cargo dependencies** (17 Windows crates / 18 total in `Cargo.lock`); Windows x64 Dist (`BUILD_STD=1`): **2,209,792 B** (2.11 MiB).

### Verification
- Added integration tests `v112_perf_goal_regressions` and `v112_perf_r2_and_compat_regressions` in [tests/compat_regressions.rs](tests/compat_regressions.rs).
- **85/85** Rust unit & black-box tests (`cargo test --release --locked`, 48 unit + 37 integration, 0 warnings), **181/181** `jq`, **30/30** Windows special, **5/5** standby, **16/16** `module-awk-sed` (0 diffs), **908/908** `compat-edge --suite all` (`exact: 867 → 872` **+5 fixed**, `stderr-presence: 1 → 0`, `behavior: 10 → 6`, **0 regressions**), **886/886** `--no-inproc` (`exact: 853 → 857` **+4 fixed**, **0 regressions**), **462/490** local Windows Dist Conformance (0 regressions), and **34/34** paired `v1.1.1` Dist vs `v1.1.2` Dist A/B benchmarks (0 mismatches, up to **8.60×** faster; **1.98×–70.41×** vs Git Bash / GNU).

## [1.1.1] - 2026-12-21

### Added & Fixed
- **Bash 5.3 arithmetic diagnostics (`src/arith.rs`)**:
  - Aligned arithmetic syntax error strings with Bash 5.3 (`arithmetic syntax error: operand expected`, `arithmetic syntax error in expression`, `arithmetic syntax error: invalid arithmetic operator`).
- **GNU `sed` extensions (`src/applets/sed.rs`)**:
  - Added `r /dev/stdin` (reading from live `io.fds[0]`), GNU `e [command]` (`Action::Exec`), GNU `s///e` evaluation flag, GNU `R filename` (line-by-line read), and GNU `W filename` (first-line write), fixing local Conformance cases `p4-defer-sed-r-stdin` and `p4-defer-sed-e`.
- **`grep` backreferences `\1`..`\9` (`src/applets/grep.rs`, `src/applets/sed.rs`)**:
  - Shared `sed`'s bounded iterative heap-stack `BackrefRegex` engine with `grep` (supporting BRE `\(.\)\1`, ERE `(.)\1`, PCRE `(.)\1`, `-i`, `-v`, `-o`, `-w`, `-x`, `-n`, `-c`, multiple `-e` independent capture groups, and exit `2` on invalid backreferences) with zero overhead on non-backreference patterns.
- **`awk` gawk time/bitwise built-ins, dynamic `ARGV`/`ARGC`, POSIX `FPAT` & `sub` escapes (`src/applets/awk.rs`)**:
  - Added `systime()`, `strftime([fmt [, ts [, utc]]])` (reusing `sys_ops` timezone/date engine with `ENVIRON["TZ"]`), `mktime(datespec [, utc])`, and bitwise `and`/`or`/`xor` (variadic 2+ args), `compl`, `lshift`, `rshift`.
  - Replaced static input file list with live `ARGV[1..ARGC]` iteration (supporting `ARGV[i] = ""`, `delete ARGV[i]`, dynamic `ARGC` mutation, `var=value` assignments, and single stdin fallback).
  - Fixed POSIX ERE leftmost-longest top-level `|` alternation in `FPAT` and `patsplit`, and aligned `sub`/`gsub` `\\` replacement rules with POSIX/gawk (`\\` collapses only before `&`).
- **`diff` `-s`, `-I RE`, and `-c` / `-C N` context format (`src/applets/diff.rs`)**:
  - Added `-s` / `--report-identical-files`, `-I RE` / `--ignore-matching-lines=RE` (multiple patterns, BRE + `-i`, integrated with `-q`/`-s`/`-u`/`-c`/normal), and POSIX context diff `-c` / `-C N` / `--context[=N]`.
- **Built-in `jq` high-frequency array & string filters (`src/applets/jq.rs`)**:
  - Added `sort`, `sort_by(f)`, `group_by(f)`, `unique`, `unique_by(f)`, `reverse`, `min`/`max`/`min_by(f)`/`max_by(f)`, `flatten`/`flatten(n)`, `any`/`all` (0-arg & 1-arg), `first`/`last`/`nth(n)`, `values`, `ascii_downcase`/`ascii_upcase`, `tonumber`, `startswith`/`endswith`, `ltrimstr`/`rtrimstr`, `split`/`join`, and `contains`/`inside` (preserving all 10 intentional `UNSUPPORTED` guardrails in `tests/jq/run.py`).

### Performance
- **`awk` `split()`, `printf`/`sprintf`, and associative accumulation (`src/applets/awk.rs`)**:
  - Added sequential slot reuse (`OrdMap::seq_len` + `Rc::get_mut` copy-on-write buffer reuse) and single-byte/`" "` fast path in `split()` (`awk split()` CSV 200k `392.9 → 97.6 ms`, **4.02×**, `0.14×` gawk).
  - Rewrote `sprintf_into` to borrow `&Val` (zero clones) and format integers/strings/floats directly via stack buffers, extended `try_printf_simple` to `%[-+ #0]*[0-9]*[diuxXo]` across both `printf` and `sprintf`, and reused `Interp::fmt_args` (`awk printf "%s:%04d\n"` 200k `186.2 → 62.1 ms`, **3.00×**; `awk sprintf("%s:%04d")` 200k `217.3 → 90.1 ms`, **2.41×**).
  - Added borrowed-key `a[$k] += x` accumulation (`awk` 50-group 200k `59.0 → 49.9 ms`, **1.18×**).
- **`sed` regex filters & multi-`-e` substitutions (`src/applets/sed.rs`)**:
  - Added `try_fast_regex_filter` for `/re/d`, `/re/!d`, `-n '/re/p'`, `-n '/re/!p'` with SIMD `memmem` for literal patterns (`sed '/ERROR/d'` 150k `60.9 → 33.1 ms`, **1.84×**; `sed -n '/ERROR/p'` 150k `52.6 → 30.8 ms`, **1.71×**).
  - Added 256 KiB whole-chunk SIMD ping-pong fast path for chained literal `s/a/b/g` (`sed -e 's/INFO/OK/g' -e 's/world/earth/g'` 150k `79.3 → 31.3 ms`, **2.53×**, `0.09×` GNU `sed`) and zero-allocation line-by-line ping-pong fast path for general multi-`-e` substitutions (multi-`-e` regex 150k `99.6 → 64.1 ms`, **1.55×**).
- **`sort`, `cut`, `head`, and `jq` hot paths (`src/applets/{text,jq}.rs`)**:
  - Switched `sort` delimited key scan to SIMD `memchr_iter` and added lossless 15-digit `leading_num_exact` tie-break bypass (`sort -u -t, -k3,3n` 200k `98.2 → 45.6 ms`, **2.15×**; `sort -t, -k3,3n` 200k `91.8 → 57.0 ms`, **1.61×**).
  - Added ASCII fast path for `cut -c` (`cut -c1-20` 150k `61.3 → 38.7 ms`, **1.58×**, `0.09×` GNU `cut`), reusable buffer across multi-file `head`, and in-place single-value `JObj` construction + slice-copy indent in `jq` (`jq -c '{id,score}'` 50k `115.0 → 99.8 ms`, **1.15×**).
- **Zero new Cargo dependencies** (17 Windows crates / 18 total in `Cargo.lock`); Windows x64 Dist (`BUILD_STD=1`): **2,131,456 B** (2.03 MiB).

### Verification
- Added integration tests `v111_compat_and_perf_regressions`, `v111_deep_compat_and_perf_regressions`, and `v111_r3_compat_and_perf_regressions` in [tests/compat_regressions.rs](tests/compat_regressions.rs).
- **83/83** Rust unit & black-box tests (`cargo test --release --locked`, 48 unit + 35 integration, 0 warnings), **181/181** `jq`, **30/30** Windows special, **5/5** standby, **908/908** `compat-edge --suite all` (`exact: 867`, **0 regressions**), **886/886** `--no-inproc` (`exact: 853`, **0 regressions**), **462/490** local Windows Dist Conformance (**+2 fixed** vs `v1.1.0` Dist, `new_fail: 0`), and **12/12** paired `v1.1.0` Dist vs `v1.1.1` Dist A/B benchmarks all accelerated (**1.15×–4.02×**, `0.09×–0.35×` vs Git Bash / GNU).

## [1.1.0] - 2026-12-21

### Added & Fixed
- **Real concurrency for `xargs -P` / `--max-procs` (`src/applets/xargs.rs`, `src/applets/find.rs`)**:
  - Replaced single-threaded `-P` acceptance with a scoped worker pool (`std::thread::scope`, up to 256 workers for `-P 0`), atomic batch claiming, mutex-serialized `-t` tracing, and standard GNU `xargs` exit-status aggregation (`127`/`126`/`255 → 124`/`123`, aborting remaining batches on `126`/`127`/`255`).
  - Flushed thread-local `OUTBUF` (`crate::shell::flush_out()`) after in-process `echo_direct` and stateless applet calls in `find::try_run_cmd_inproc` so worker threads never drop buffered stdout lines on exit.

### Performance
- **Dynamic regex fast paths & O(1) 2,048-entry cache (`src/applets/grep.rs`, `src/applets/awk.rs`, `src/shell.rs`, `src/expand.rs`)**:
  - Added shared `SimpleRe` (`Exact`/`Prefix`/`Suffix`/`Contains` zero-compile matcher with ASCII `icase` guard) and `BoundedReCache<V>` (2,048-entry O(1) `FxHashMap<Rc<str>, V>` + FIFO ring partitioned by case-sensitivity so cache hits never allocate).
  - Wired `awk` (`~`/`!~`/`match`/`sub`/`gsub`) and shell `[[ =~ ]]` (plus plain `$r` `expand_regex` fast path) to `SimpleRe` + `BoundedReCache(2048)` (`awk` 20k dynamic regex `526.3 → 37.5 ms`, **14.05×**; `shell` 20k dynamic regex `479.6 → 53.0 ms`, **9.05×**; 1,000-pattern complex regex cycles **6.3×–9.1×**).
- **`awk` function dispatch, call frames, pure in-place append & output fast paths (`src/applets/awk.rs`)**:
  - Replaced linear function-table scans and per-call `HashMap` frames with O(1) `Expr::Call` cached `Slot` + `Program::func_idx`, pooled flat `Frame::cells` indexed by `LOCAL_BIT | param_idx`, and fast paths for `length(...)` / `sprintf("%s", x)` (`awk` M=1024 hot-last × 200k `301.7 → 52.6 ms`, **5.73×**; recursive `fib(25)` **2.09×**).
  - Added fixed-point purity analysis (`compute_func_purity`) enabling in-place `Rc::make_mut` self-concatenation for `s = s f()`, `a[k] = a[k] f()`, and `s = s sprintf(...)` while preserving aliasing and side-effect ordering (`s = s f()` 200k appends `925.9 → 67.1 ms`, **13.81×**).
  - Rewrote `sprintf_into` on `&[u8]` with `memchr(b'%')` and bitmask flags, reused `Interp::fmt_buf`, added zero-split `push_expr_text` and `try_printf_simple` for literal `%s`/`%d`/`%i`/`%u`/`%%` formats, and streamed bare `print` directly (`awk printf` 200k rows `210.1 → 57.4 ms`, **3.66×**; `awk print $1, $3` 200k rows `143.3 → 50.8 ms`, **2.82×**).
- **Common CLI & Agent workload fast paths (`src/applets/{sed,text,jq}.rs`, `src/expand.rs`)**:
  - `sed`: added SIMD `memchr` chunked `try_fast_range_print` for `sed -n 'A,Bp'` / `'Np'` / `'A,+Np'` / `'A,$p'` with bulk writes, regular-file early stop, stdin EOF drain, and full multi-file/unterminated-line semantics (`sed -n '50000,60000p'` 150k lines `49.4 → 32.4 ms`, **1.53×**; `0.19×` GNU `sed`).
  - `base64 -d` & `tr`: added 128 KiB 4-byte block LUT decoding for `base64 -d` (`64.7 → 39.0 ms`, **1.66×**) with strict padding validation fallback, plus specialized branch-free/`memchr` loops for `tr` translate-only, single-byte `-d` (`-d '\r'` `50.3 → 36.2 ms`, **1.39×**; `a-z A-Z` `52.8 → 34.9 ms`, **1.51×**), multi-byte `-d`, and `-s` squeeze-only.
  - `jq`: added 2,048-entry bounded object-key interning (`Parser::key`), single-scan unescaped `Parser::string`, zero-alloc short-integer `Parser::number` (`<= 15` digits, exact in `f64`), and fast integer/unescaped-string output in `fmt_num`/`put_str`/`dump` (30k-object select+add `121.3 → 86.1 ms`, **1.41×**).
  - Shell `${var#pat}` / `${var##pat}` / `${var%pat}` / `${var%%pat}`: added zero-`Pattern` UTF-8 byte-boundary `memchr`/`memmem` in-place `drain`/`truncate` fast paths for literals and single-`*` globs (50k path-manipulation loop `174.0 → 135.2 ms`, **1.29×**; `0.01×` Git Bash).
- **Zero new Cargo dependencies** (17 Windows crates / 18 total in `Cargo.lock`); Windows x64 Dist (`BUILD_STD=1`): **2,076,672 B** (1.98 MiB).

### Verification
- Added integration tests `v1010_upstream_perf_and_compat_regressions` and `common_scenarios_fastpaths_regressions` in [tests/compat_regressions.rs](tests/compat_regressions.rs).
- **80/80** Rust unit & black-box tests (`cargo test --release --locked`, 48 unit + 32 integration, 0 warnings), **181/181** `jq`, **30/30** Windows special, **5/5** standby, **908/908** `compat-edge --suite all` (`exact: 867`, **0 regressions**, Dist == Stable 908/908 parity), **886/886** `--no-inproc` (`exact: 853`, **0 regressions**), **460/490** local Windows Conformance (`new_fail: 0`), **10/10** `repro_v1010` + **13/13** paired `v1.0.10` Dist vs `v1.1.0` Dist A/B benchmarks all passing (`0.01×–0.66×` vs Git Bash / GNU).


## [1.1.1-fork] - 2026-12-23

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

## [1.1.0-fork] - 2026-12-09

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
