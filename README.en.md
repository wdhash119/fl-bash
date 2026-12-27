# fl-bash (`flash-sh`)

[![CI](https://github.com/LarryE135/fl-bash/actions/workflows/ci.yml/badge.svg)](https://github.com/LarryE135/fl-bash/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/LarryE135/fl-bash)](https://github.com/LarryE135/fl-bash/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](./LICENSE)

[简体中文](./README.md) | **English**

A small, self-contained, **Windows-first Bash-compatible shell** (`flash-sh`) written in Rust for non-interactive CLI & AI agent tool execution — with **no Git Bash, WSL, or MSYS2 dependency**.

Built as the open-source native shell interpreter behind the `fl-bash` plugin in [LarryE135/dsh-flash-presets](https://github.com/LarryE135/dsh-flash-presets) (DeepSeek Harness).

---

## Highlights

- **Single static binary (~3.12 MiB)**: Only **17** normal Rust crate dependencies on `x86_64-pc-windows-gnu` (all permissive MIT / Apache-2.0 / Unlicense; zero uutils, ICU4X, MinGW runtime DLLs, or network DLLs).
  - Standard stable release build (`cargo build --release`): ~3.7 MB
  - Nightly `build-std` size-optimized build (`BUILD_STD=1 ./build-dist.sh`): **3.12 MiB** (`3,276,800 B` in `v1.2.3`)
- **Bash-compatible subset**: incremental line-by-line parsing, pipelines, redirections, heredocs & here-strings, process substitution `<(cmd)`, command substitution `$(...)`, parameter expansion (`${var:-x}`, `${#v}`, `${v%x}`, `${v//a/b}`, `${v:1:2}`, `${v@a}`), arithmetic `$((...))`, indexed & associative arrays, functions & `local` / `readonly -f` / `export -f`, `alias` / `unalias` / `BASH_ALIASES`, `[[ ]]` with `=~`, `trap`, `set -euo pipefail`, `shopt`, `read` (peek + deferred-drain without over-reading pipes/files), `mapfile` / `readarray`, `eval`, `source`, `getopts`, `time`, and streaming `-s` stdin.
- **All-in-process built-in applets** (zero subprocess overhead for standard text/file pipelines, including in-process fast paths for `xargs` / `find -exec`):
  - Text & stream: `sed` (`regex::bytes` + iterative heap-stack backref VM, GNU `F`/`R`/`W`/`e`/`s///e`/`r /dev/stdin`/`l [WIDTH]`, `\u`/`\U`/`\l`/`\L`/`\E`, `\xHH`, chunked UTF-8 `y///`, SIMD `A,Bd`, GBK/raw-byte safe), `awk` / `gawk` (POSIX + common gawk extensions `BEGINFILE`/`ENDFILE`/`ERRNO`/`gensub`/`strtonum`/`patsplit`/`asort`/`asorti`/`PROCINFO["sorted_in"]`/`switch`/`@fn()`/`typeof`/`%n$`/`systime`/`strftime`/`mktime`/bitwise/`IGNORECASE`/dynamic `ARGV`, linear in-place string append, raw-byte / GBK safe), `grep` / `egrep` / `fgrep` (with `\1..\9` backreferences, `-P` lookahead/lookbehind, `\K`/`\Q..\E`/`\xHH` & SIMD prefiltering), `jq` (1.7 subset with `-f`/`--from-file`/`-M`/`-a`/`--raw-output0`/`--unbuffered`/`-R`/`-S`/`--indent`/`--tab`/`--args`/`--jsonargs`/`--slurpfile`/`--rawfile`, `try`/`catch`/`error`, `foreach`/`label`/`break`, destructuring `as`, regex `test`/`match`/`capture`/`sub`/`gsub`/`scan`/`splits`, path ops `path`/`paths`/`getpath`/`setpath`/`delpaths`/`walk`/`pick`, `@urid`/`trimstr`/`toboolean`/`map_values`/`IN`/`INDEX`/`JOIN`/`tostream`/`fromstream`/`input`/`inputs`, UTC date & math built-ins, streaming aggregations, and hash-indexed wide objects, 181/181 tests), `diff` (linear-space Myers, parallel `-rq`, `-u`/`-c`/`-e`/`-y`/`-W`/`-p`/`-F`/`--suppress-common-lines`/`--left-column`/`-q`/`-s`/`-r`/`-N`/`-x`/`-E`/`-Z`/`-I`), `sort` (parallel merge & min-heap streaming `-m`), `uniq`, `cut`, `tr`, `wc`, `head`, `tail` (including `-f`/`-F`), `tac`, `paste`, `comm`, `nl`, `fold`, `expand`, `join`, `split`, `od`, `shuf`, `cat`, `tee`, `seq`, `expr`, `yes`.
  - Filesystem & system: `ls`, `find`, `xargs` (Windows UTF-16 command-line length budget batching + `-P` parallel worker pool), `cp` (with `--parents`), `mv` (with `--backup`), `rm`, `mkdir`, `rmdir`, `touch`, `ln`, `readlink`, `realpath`, `basename`, `dirname`, `cygpath`, `mktemp`, `du`, `cmp`, `base64`, `md5sum`, `sha256sum`, `date` (GNU `-d` & IANA `TZ`), `sleep`, `env` (with `-C`), `printenv`, `uname`, `whoami`, `nproc`, `timeout`.
- **Windows-first ergonomics & process isolation**:
  - Automatic POSIX/Windows path bridging (`/c/x` ↔ `C:\x`, colon-separated path lists `/c/a:/d/b` → `C:\a;D:\b`, `~`, `/tmp`, `/dev/null`, `/dev/zero`, `/dev/urandom`, `/dev/stdin`/`/dev/stdout`/`/dev/stderr`), with `MSYS_NO_PATHCONV=1` / `MSYS2_ARG_CONV_EXCL` opt-out and `/bin/*` / `/usr/bin/*` fallback mapping.
  - Windows Job Object process-tree cleanup on foreground command exit, `--timeout`, Ctrl+C, or parent death to prevent orphaned grandchildren from hanging `$(...)` or pipelines. To keep detached descendants started by a foreground script (e.g. `start /b` inside a `.cmd` wrapper), set `FLASH_SH_KEEP_DESCENDANTS=1` (via parent env, `export`, or per-command `FLASH_SH_KEEP_DESCENDANTS=1 ./start.cmd`), or launch directly with Bash background syntax `cmd &`.
  - **CRLF line endings**: `sed` and `awk` intentionally follow Linux/GNU byte-exact semantics (`\r` is kept as part of the line so `sed -i` never silently rewrites CRLF source files to LF and cross-platform behavior stays identical); for CRLF input, strip explicitly with `tr -d '\r'`, `sed 's/\r$//'`, or `awk -v RS='\r?\n'`.
  - Pre-warmed one-shot worker mode (`--standby`, with `FSHR` readiness handshake + `FSH1` frame protocol and stdin redirected to `NUL` / `/dev/null`) to cut repeated Windows cold-start latency while preserving full per-command OS process isolation.
  - Static fail-closed read-only & AST inspection (`--check=read-only [--json]`, `--inspect`): uses the real `flash-sh` parser without executing commands to emit read-only verdicts and structured JSON AST summaries for agent approval layers (advisory classifier only, not an OS sandbox; see [SECURITY.md](./SECURITY.md)).

---

## Encoding & Compatibility Notes

- **`/tmp` mapping and argument rewriting**: inside the shell `/tmp` maps to `%TEMP%` on Windows; `/tmp/...` and `--opt=/tmp/...` arguments passed to native Windows programs are rewritten to that local directory by default. To pass POSIX remote paths (e.g. ssh/scp/remote-script arguments) literally, set `MSYS_NO_PATHCONV=1` (or prefix the command with `MSYS_NO_PATHCONV=1`), or use `//tmp/...`, which keeps the literal `/tmp/...`.
- **Byte-transparent direct output**: bytes written by native Windows programs to pipes/files pass through untouched (POSIX / Git Bash semantics, binary-safe). If a native program prints text in the system ANSI code page (GBK on Chinese Windows) and looks garbled in a UTF-8 terminal or caller, make the program emit UTF-8: for Python use `python -X utf8`, `PYTHONIOENCODING=utf-8` or export `PYTHONUTF8=1`; other tools provide their own UTF-8/code-page switches.
- **Command substitution & variable capture**: `$(...)` / backticks preserve non-UTF-8 raw bytes (GBK or binary are not replaced with U+FFFD) so they round-trip byte-identically through pipes and output. On Windows only the trailing newline is stripped: a trailing CRLF pair loses both bytes like a `\n` does, while internal CRLF sequences are kept verbatim (same as Git Bash). Data-stream applets (`sed`, `awk`, `mapfile -t`, `cut`, `uniq`, `sort`, ...) follow Linux/GNU byte-exact semantics and keep in-line `\r` as data (strip explicitly with `tr -d '\r'` or `sed 's/\r$//'`; `sed -i` therefore preserves the file's line endings naturally), while `read` and `grep` still treat CRLF line ends as LF in Windows text mode (`grep -U` keeps raw CR).
- **`ls` quoting styles**: `-b` / `--escape` (spaces and control characters escaped; printable UTF-8 kept as is) and `-Q` / `--quote-name` are supported; when both are given the last one wins.

## Performance (Windows x64)

Measured on Windows 11 x64 (Intel Core Ultra 5 125H / 24 GB RAM) using the official **`v1.2.1`** size-optimized Dist binary (`3,270,144 B`; `v1.2.2`–`v1.2.3` only add compatibility and safety fixes with identical engine performance) against `cmd.exe`, `Git Bash 5.3.9` (`-c` & `-lc`), and `PowerShell 7.6.4` (`-NoProfile`). Every workload verifies byte-for-byte output parity across shells; reproduce with [bench/readme_bench.py](./bench/readme_bench.py) and re-render charts with [bench/render_readme_charts.py](./bench/render_readme_charts.py).

### Startup Latency & Process-Tree Peak Memory

![Startup Latency & Process-Tree Peak Memory](./docs/images/bench-startup-memory-en.webp)

| Shell | Median Startup | Min | Startup Peak RAM | `grep 22 MB` Tree Peak | vs `gitbash -lc` |
|---|---:|---:|---:|---:|---:|
| **`flash-sh --standby`** | **2.3 ms** | **2.1 ms** | Pre-warmed | — | **160× faster** |
| **`flash-sh` (cold)** | **22.9 ms** | **21.8 ms** | **5.4 MB** | **7.8 MB** | **16.3× faster** |
| `cmd.exe` | 16.5 ms | 15.5 ms | 5.4 MB | — | 22.6× faster |
| `gitbash -c` | 63.1 ms | 61.6 ms | 9.0 MB | 14.4 MB | 5.9× faster |
| `pwsh -NoProfile` | 331.7 ms | 322.7 ms | 74.3 MB | 103.6 MB | 1.1× faster |
| `gitbash -lc` | 373.6 ms | 358.5 ms | 54.5 MB | 54.5 MB | 1.0× |

> Startup is the median of 21 runs (3 warmup). Memory reports Win32 `max(PeakWorkingSet, Job PeakJobMemoryUsed)` across the entire process tree, accounting for `gitbash` child processes (`grep.exe` and `/etc/profile` helpers).

### 12 Classic Single-Call Workloads (Median ms)

![12 Classic Single-Call Workloads](./docs/images/bench-12-workloads-en.webp)

| Workload | `flash-sh` | `gitbash -c` | `gitbash -lc` | `pwsh` | vs `-c` | vs `-lc` | vs `pwsh` |
|---|---:|---:|---:|---:|---:|---:|---:|
| Empty command | **22.4** | 66.6 | 376.5 | 336.2 | **3.0×** | **16.8×** | **15.0×** |
| `grep -c` 22 MB | **26.3** | 100.0 | 414.2 | 1,149.4 | **3.8×** | **15.8×** | **43.7×** |
| `wc -l` 22 MB | **28.4** | 117.6 | 430.0 | 1,613.0 | **4.2×** | **15.2×** | **56.9×** |
| CSV sum 300k rows | **31.7** | 146.4 | 455.6 | 1,100.6 | **4.6×** | **14.4×** | **34.7×** |
| Sort 100k integers | **35.4** | 143.2 | 469.2 | 2,475.4 | **4.0×** | **13.3×** | **70.0×** |
| Recursive `find` 3k files | **33.2** | 145.9 | 464.5 | 513.1 | **4.4×** | **14.0×** | **15.4×** |
| `git log` 50 commits | **86.3** | 154.7 | 478.3 | 506.0 | **1.8×** | **5.5×** | **5.9×** |
| Shell loop 10k iters | **24.0** | 102.3 | 420.0 | 376.3 | **4.3×** | **17.5×** | **15.7×** |
| `base64` 22 MB | **32.6** | 154.4 | 476.0 | 509.9 | **4.7×** | **14.6×** | **15.7×** |
| `cat` 22 MB byte count | **30.4** | 171.0 | 484.3 | 484.1 | **5.6×** | **15.9×** | **15.9×** |
| `sed` replace 300k rows | **33.9** | 333.0 | 648.8 | 3,134.8 | **9.8×** | **19.2×** | **92.6×** |
| Spawn Python child | **62.9** | 107.6 | 412.5 | 467.0 | **1.7×** | **6.6×** | **7.4×** |

> 12/12 wins across all baselines. Geometric mean speedup: **3.9×** vs `gitbash -c`, **13.3×** vs `gitbash -lc`, **23.0×** vs `pwsh`. The 22 MB file is 300k lines (`21,900,000 B`).

### High-Frequency CLI & AI Agent Workloads (Median ms)

Real-world AI agent and CLI patterns highlighting in-process applets, pipeline fusion, `find`/`xargs` in-process dispatch, chunked `while read`, streaming `awk`/`sed`, parallel `diff -rq`, and zero-dependency built-in `jq` (10/10 wins; geometric mean **19.5×** vs `gitbash -c`, **31.1×** vs `gitbash -lc`):

![High-Frequency CLI & AI Agent Workloads](./docs/images/bench-common-scenarios-en.webp)

| Workload | `flash-sh` | `gitbash -c` | `gitbash -lc` | vs `-c` | vs `-lc` |
|---|---:|---:|---:|---:|---:|
| 200× in-loop coreutils (`cat /dev/null`) | **25.6** | 8,092.7 | 9,013.2 | **316.4×** | **352.4×** |
| `while read` parse 50k CSV rows | **28.3** | 5,430.5 | 5,745.4 | **191.8×** | **202.9×** |
| `sed -E` 300k capture rewrite | **39.3** | 1,087.2 | 1,460.4 | **27.6×** | **37.1×** |
| `find` 3k files `\| xargs grep` | **106.5** | 1,791.7 | 2,136.2 | **16.8×** | **20.1×** |
| Agent mixed ops (create 30 files / grep / sort / rm) | **52.4** | 672.3 | 1,027.2 | **12.8×** | **19.6×** |
| 10-stage text pipeline (100k rows) | **35.8** | 387.6 | 704.6 | **10.8×** | **19.7×** |
| `diff -rq` recursive 1k-file trees | **65.8** | 535.5 | 841.9 | **8.1×** | **12.8×** |
| Built-in `jq` 40k NDJSON filter/project¹ | **34.1** | 253.3 | 566.0 | **7.4×** | **16.6×** |
| 5-stage log filter pipeline (300k rows) | **42.0** | 261.3 | 577.4 | **6.2×** | **13.7×** |
| `awk` 300k group-by sum & count | **36.6** | 202.3 | 519.9 | **5.5×** | **14.2×** |

> ¹ Git Bash on Windows does not bundle `jq`, so the `jq` row compares `flash-sh`'s built-in `jq` against `gitbash` + `Python 3.13 json`; PowerShell `ConvertFrom-Json` takes **2,016.7 ms** (**59×** slower).

### `--standby` Pre-Warmed One-Shot Worker Latency (Median ms)

End-to-end round-trip over the `FSHR` + `FSH1` pipe frame protocol (same per-command isolated OS process & Job Object model used by MCP and DSH `StandbyPool`):

| Task | `flash-sh --standby` (min) | `flash-sh` cold | `gitbash -c` | `gitbash -lc` | `pwsh` |
|---|---:|---:|---:|---:|---:|
| `echo hi` | **2.4** (**2.2**) | 22.8 | 64.4 | 373.6 | 448.0 |
| `grep -c` 22 MB | **5.6** (**5.4**) | 25.3 | 100.1 | 419.9 | 1,145.3 |
| `find` 3k files | **11.7** (**11.5**) | 31.9 | 149.2 | 469.5 | 518.6 |
| Built-in `jq` 40k NDJSON | **13.9** (**13.6**) | 35.6 | 249.2¹ | 565.0¹ | 2,016.7 |
| `git log` 50 commits | **65.4** (**64.5**) | 82.8 | 140.6 | 483.0 | 502.6 |

---

## Quick Start

### Download Prebuilt Binary (Windows x64)

For MCP clients, download `fl-bash-mcp-1.2.3-win32-x64.zip` from [GitHub Releases](https://github.com/LarryE135/fl-bash/releases) and follow the included README (Node.js 22.15+). For standalone use, no Node.js runtime is needed.

Download `flash-sh.exe` or `flash-sh-1.2.3-win32-x64.zip` from [GitHub Releases](https://github.com/LarryE135/fl-bash/releases), verify the SHA-256 checksum (`SHA256SUMS.txt`), and run directly:

```powershell
.\flash-sh.exe --version
.\flash-sh.exe -c 'echo "hello from $(uname -s)" | tr a-z A-Z'
.\flash-sh.exe --timeout 5 -c 'seq 1 5 | awk "{s+=\$1} END{print s}"'
.\flash-sh.exe --check=read-only --json -c 'git status && grep -rn foo src | head -n 20'
```

### Use Inside DeepSeek Harness (DSH)

The DSH plugin wrapper (`fl-bash`, including the command approval classifier, `StandbyPool`, and output spill management) is maintained and distributed in [LarryE135/dsh-flash-presets](https://github.com/LarryE135/dsh-flash-presets) (`plugins/flash-sh/`).

---

## Building from Source

### Standard Build (Stable Rust)

```bash
# Native host build
cargo build --release --locked

# Windows x64 GNU build (~3.3 MB)
cargo build --release --locked --target x86_64-pc-windows-gnu
```

### Size-Optimized Release Build (Nightly + `rust-src`, ~3.12 MiB)

```bash
# Requires: rustup toolchain install nightly-x86_64-pc-windows-gnu --component rust-src
BUILD_STD=1 ./build-dist.sh x86_64-pc-windows-gnu
```

See [build-dist.sh](./build-dist.sh) and [env.sh.example](./env.sh.example) for cross-compilation flags and path-remapping (`--remap-path-prefix`) options that strip host paths from the final binary.

---

## Testing

See the [edge-case suite](tests/compat-edge/README.md) for differential tests of script files, `-c`, CLI flags and the one-shot standby protocol, and [docs/compat/README.md](docs/compat/README.md) for the `v1.2.3` compatibility status, sanitized baseline logs, remaining diffs, and cross-device testing guide.

```bash
# Rust unit & regression tests
cargo test --release --locked

# Built-in jq test suite (181 cases)
python tests/jq/run.py target/release/flash-sh

# Windows-specific tests (path conversion, PATHEXT, Job Object kill tree)
python tests/windows/wintest.py target/release/flash-sh.exe

# Linux process-isolation & timeout tests
bash tests/process/run.sh ./target/release/flash-sh

# Bash conformance suite (vs bash / Git Bash)
python tests/conformance/run.py target/release/flash-sh --ref /bin/bash

# Full Windows differential suite & benchmarks (PowerShell 5.1 / 7)
pwsh -File winsuite/run.ps1 -FlashSh target/release/flash-sh.exe -NoBench
```

---

## Directory Layout

- `src/` — Rust shell engine (`shell.rs`, `parser.rs`, `ast.rs`, `check.rs`, `expand.rs`, `pattern.rs`, `builtins.rs`, `arith.rs`, `path.rs`, `proc.rs`, `proc/win_spawn.rs`, `fast.rs`, `jobs.rs`, `timeout.rs`, `umask.rs`, `main.rs`, `tests.rs`) and in-process built-in applets (`src/applets/`)
- `tests/` — conformance, `jq`, Windows, `awk`, arithmetic, process-tree, and `read`-fuzz test suites
- `winsuite/` & `winsuite-src/` — Windows differential test corpus and benchmark runner
- `bench/` — benchmark suites, chart renderer, and binary-size profiling scripts (`readme_bench.py`, `render_readme_charts.py`, `dir_enum_bench.py`, `size_by_crate.py`)
- `docs/` — architecture notes, compatibility baselines (`docs/compat/`), and README benchmark charts (`docs/images/`)
- `.github/workflows/ci.yml` — Linux & Windows CI build and test matrix

---

## License & Third-Party Notices

- `flash-sh` is licensed under the [MIT License](./LICENSE).
- See [NOTICE](./NOTICE), [THIRD_PARTY_LICENSES.md](./THIRD_PARTY_LICENSES.md), and [THIRD_PARTY_LICENSE_TEXTS.txt](./THIRD_PARTY_LICENSE_TEXTS.txt) for the complete list and license texts of all 17 third-party crates statically linked in the Windows x64 binary (18 total in `Cargo.lock`, including Unix-only `libc`).
- See [SECURITY.md](./SECURITY.md) for the process-isolation model and vulnerability reporting, and [CHANGELOG.md](./CHANGELOG.md) for release history.
