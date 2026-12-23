# fl-bash (`flash-sh`)

[![CI](https://github.com/LarryE135/fl-bash/actions/workflows/ci.yml/badge.svg)](https://github.com/LarryE135/fl-bash/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/LarryE135/fl-bash)](https://github.com/LarryE135/fl-bash/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](./LICENSE)

[简体中文](./README.md) | **English**

A small, self-contained, **Windows-first Bash-compatible shell** (`flash-sh`) written in Rust for non-interactive CLI & AI agent tool execution — with **no Git Bash, WSL, or MSYS2 dependency**.

Built as the open-source native shell interpreter behind the `fl-bash` plugin in [LarryE135/dsh-flash-presets](https://github.com/LarryE135/dsh-flash-presets) (DeepSeek Harness).

---

## Highlights

- **Single static binary (~1.94 MiB)**: Only **17** normal Rust crate dependencies on `x86_64-pc-windows-gnu` (all permissive MIT / Apache-2.0 / Unlicense; zero uutils, ICU4X, MinGW runtime DLLs, or network DLLs).
  - Standard stable release build (`cargo build --release`): ~2.4 MB
  - Nightly `build-std` size-optimized build (`BUILD_STD=1 ./build-dist.sh`): **1.94 MiB** (`2,038,272 B` in `v1.0.10`)
- **Bash-compatible subset**: pipelines, redirections, heredocs & here-strings, process substitution `<(cmd)`, command substitution `$(...)`, parameter expansion (`${var:-x}`, `${#v}`, `${v%x}`, `${v//a/b}`, `${v:1:2}`, `${v@a}`), arithmetic `$((...))`, indexed & associative arrays, functions & `local` / `readonly -f` / `export -f`, `[[ ]]` with `=~`, `trap`, `set -euo pipefail`, `shopt`, `read` (peek + deferred-drain without over-reading pipes/files), `mapfile` / `readarray`, `eval`, `source`, `getopts`, `time`.
- **All-in-process built-in applets** (zero subprocess overhead for standard text/file pipelines, including in-process fast paths for `xargs` / `find -exec`):
  - Text & stream: `sed` (`regex::bytes` + iterative heap-stack backref VM, GNU `F`, GBK/raw-byte safe), `awk` / `gawk` (POSIX + common gawk extensions `BEGINFILE`/`ENDFILE`/`ERRNO`/`gensub`/`strtonum`/`patsplit`/`asort`/`asorti`/`IGNORECASE`, linear in-place string append, raw-byte / GBK safe), `grep` / `egrep` / `fgrep`, `jq` (1.7 subset with hash-indexed wide objects, 181/181 tests), `diff` (linear-space Myers), `sort` (parallel merge & min-heap streaming `-m`), `uniq`, `cut`, `tr`, `wc`, `head`, `tail`, `tac`, `paste`, `comm`, `nl`, `fold`, `join`, `split`, `od`, `shuf`, `cat`, `tee`, `seq`, `expr`, `yes`.
  - Filesystem & system: `ls`, `find`, `xargs` (Windows UTF-16 command-line length budget batching), `cp`, `mv` (with `--backup`), `rm`, `mkdir`, `rmdir`, `touch`, `ln`, `realpath`, `basename`, `dirname`, `cygpath`, `mktemp`, `du`, `cmp`, `base64`, `md5sum`, `sha256sum`, `date` (GNU `-d` & IANA `TZ`), `sleep`, `env`, `printenv`, `uname`, `whoami`, `nproc`, `timeout`.
- **Windows-first ergonomics & process isolation**:
  - Automatic POSIX/Windows path bridging (`/c/x` ↔ `C:\x`, `~`, `/tmp`, `/dev/null`, `/dev/zero`, `/dev/urandom`). Argument path conversion for native programs honours `MSYS_NO_PATHCONV=1` (disable all) and `MSYS2_ARG_CONV_EXCL` (`;`-separated prefixes or `*` for all, trailing `*` wildcard such as `--opt=*`), including `MSYS_NO_PATHCONV=1 cmd ...` prefix assignments and `env MSYS_NO_PATHCONV=1 cmd ...`; `//tmp/...` keeps the MSYS escape as `/tmp/...`.
  - Windows Job Object process-tree cleanup on `--timeout`, Ctrl+C, or parent death (zero orphan grandchildren).
  - Pre-warmed one-shot worker mode (`--standby`, with `FSHR` readiness handshake + `FSH1` frame protocol and stdin redirected to `NUL` / `/dev/null`) to cut repeated Windows cold-start latency while preserving full per-command OS process isolation.

---

## Encoding & Compatibility Notes

- **`/tmp` mapping and argument rewriting**: inside the shell `/tmp` maps to `%TEMP%` on Windows; `/tmp/...` and `--opt=/tmp/...` arguments passed to native Windows programs are rewritten to that local directory by default. To pass POSIX remote paths (e.g. ssh/scp/remote-script arguments) literally, set `MSYS_NO_PATHCONV=1` (or prefix the command with `MSYS_NO_PATHCONV=1`), or use `//tmp/...`, which keeps the literal `/tmp/...`.
- **Byte-transparent direct output**: bytes written by native Windows programs to pipes/files pass through untouched (POSIX / Git Bash semantics, binary-safe). If a native program prints text in the system ANSI code page (GBK on Chinese Windows) and looks garbled in a UTF-8 terminal or caller, make the program emit UTF-8: for Python use `python -X utf8`, `PYTHONIOENCODING=utf-8` or export `PYTHONUTF8=1`; other tools provide their own UTF-8/code-page switches.
- **Command substitution & variable capture**: `$(...)` / backticks preserve non-UTF-8 raw bytes (GBK or binary are not replaced with U+FFFD) so they round-trip byte-identically through pipes and output. On Windows only the trailing newline is stripped: a trailing CRLF pair loses both bytes like a `\n` does, while internal CRLF sequences are kept verbatim (same as Git Bash). Text applets (`mapfile -t`, `sed`, `awk`, `grep`, `cut`, ...) still treat CRLF line ends as LF in Windows text mode (`sed -b` / `grep -U` keep raw CR; `sed -i` preserves the file's dominant line ending on write-back).
- **`ls` quoting styles**: `-b` / `--quoting-style=escape` (spaces and control characters escaped; printable UTF-8 kept as is) and `-Q` / `--quoting-style=c` are supported; when both are given the last one wins.

## Performance (Windows x64)

Measured on Windows x64 comparing standalone `flash-sh.exe` (`1.0.0` / `0.1.9` engine) against `cmd.exe`, `gitbash -c`, `gitbash -lc`, and `pwsh -NoProfile`:

### Startup & Memory

| Shell | Cold Start | Min | Startup RAM | `grep 23MB` Peak RAM |
|---|---:|---:|---:|---:|
| **`flash-sh`** | **14.4 ms** | **12.5 ms** | **5.3 MB** | **5.6 MB** |
| `cmd.exe` | 14.3 ms | 13.0 ms | — | — |
| `gitbash -c` | 49.5 ms | 44.6 ms | 11.1 MB | — |
| `pwsh -NoProfile` | 350.6 ms | 335.3 ms | 80.7 MB | 265.2 MB |
| `gitbash -lc` | 385.4 ms | 354.5 ms | 13.2 MB | 13.3 MB |

### Single-Call Workloads (Median ms)

| Workload | `flash-sh` | `gitbash -c` | `gitbash -lc` | `pwsh` | vs `gitbash -lc` | vs `pwsh` |
|---|---:|---:|---:|---:|---:|---:|
| Empty command | **14.4** | 49.5 | 385.4 | 350.6 | 26.8× | 24.3× |
| `grep -c` 23 MB | **33.8** | 84.0 | 410.3 | 1499.6 | 12.1× | 44.4× |
| `wc -l` 23 MB | **33.2** | 99.2 | 424.8 | 2543.4 | 12.8× | 76.6× |
| CSV sum 300k rows | **102.1** | 110.7 | 476.8 | 1631.1 | 4.7× | 16.0× |
| Sort 100k integers | **30.4** | 138.6 | 469.6 | 844.4 | 15.4× | 27.8× |
| Recursive `find` 3k files | 121.0 | 113.9 | 466.6 | 379.9 | 3.9× | 3.1× |
| `git log` 50 commits | **72.3** | 126.9 | 496.5 | 419.5 | 6.9× | 5.8× |
| Shell loop 10k iters | **18.4** | 98.5 | 418.6 | 301.9 | 22.8× | 16.4× |
| `base64` 23 MB | **80.4** | 122.9 | 454.3 | 305.5 | 5.7× | 3.8× |
| `cat` 23 MB byte count | **23.3** | 101.7 | 475.6 | 364.5 | 20.4× | 15.6× |
| `sed` replace 300k rows | **45.8** | 259.2 | 570.1 | 3145.0 | 12.4× | 68.7× |
| Spawn Python child | **60.0** | 94.5 | 431.7 | 364.5 | 7.2× | 6.1× |

### End-to-End DSH Tool Wait Time (with `--standby` warm pool in `fl-bash`)

| Task | `fl_bash` tool | `gitbash` (via pwsh tool) | `pwsh` tool |
|---|---:|---:|---:|
| `echo` | **39 ms** (min **3 ms**) | 871 ms | 559 ms |
| `grep 23MB` | **24 ms** | 886 ms | 1679 ms |
| `find 3000` | **114 ms** | 937 ms | 607 ms |
| `git log 50` | **61 ms** | 964 ms | 666 ms |

---

## Quick Start

### Download Prebuilt Binary (Windows x64)

For MCP clients, download `fl-bash-mcp-1.0.10-win32-x64.zip` from [GitHub Releases](https://github.com/LarryE135/fl-bash/releases) and follow the included README (Node.js 22.15+). For standalone use, no Node.js runtime is needed.

Download `flash-sh.exe` or `flash-sh-1.0.10-win32-x64.zip` from [GitHub Releases](https://github.com/LarryE135/fl-bash/releases), verify the SHA-256 checksum (`SHA256SUMS.txt`), and run directly:

```powershell
.\flash-sh.exe --version
.\flash-sh.exe -c 'echo "hello from $(uname -s)" | tr a-z A-Z'
.\flash-sh.exe --timeout 5 -c 'seq 1 5 | awk "{s+=\$1} END{print s}"'
```

### Use Inside DeepSeek Harness (DSH)

The DSH plugin wrapper (`fl-bash`, including the command approval classifier, `StandbyPool`, and output spill management) is maintained and distributed in [LarryE135/dsh-flash-presets](https://github.com/LarryE135/dsh-flash-presets) (`plugins/flash-sh/`).

---

## Building from Source

### Standard Build (Stable Rust)

```bash
# Native host build
cargo build --release --locked

# Windows x64 GNU build (~2.4 MB)
cargo build --release --locked --target x86_64-pc-windows-gnu
```

### Size-Optimized Release Build (Nightly + `rust-src`, ~1.94 MiB)

```bash
# Requires: rustup toolchain install nightly-x86_64-pc-windows-gnu --component rust-src
BUILD_STD=1 ./build-dist.sh x86_64-pc-windows-gnu
```

See [build-dist.sh](./build-dist.sh) and [env.sh.example](./env.sh.example) for cross-compilation flags and path-remapping (`--remap-path-prefix`) options that strip host paths from the final binary.

---

## Testing

See the [edge-case suite](tests/compat-edge/README.md) for differential tests of script files, `-c`, CLI flags and the one-shot standby protocol, and [docs/compat/README.md](docs/compat/README.md) for the `v1.0.10` compatibility status, sanitized baseline logs, remaining diffs, and cross-device testing guide.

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

- `src/` — Rust shell engine (`shell.rs`, `parser.rs`, `ast.rs`, `expand.rs`, `pattern.rs`, `builtins.rs`, `arith.rs`, `path.rs`, `proc.rs`, `fast.rs`, `jobs.rs`, `timeout.rs`, `main.rs`, `tests.rs`) and in-process built-in applets (`src/applets/`)
- `tests/` — conformance, `jq`, Windows, `awk`, arithmetic, process-tree, and `read`-fuzz test suites
- `winsuite/` & `winsuite-src/` — Windows differential test corpus and benchmark runner
- `bench/` — startup, throughput, and binary-size profiling scripts
- `docs/` — architecture and optimization notes (note: Stage 1 doc describes the initial design before `0.1.7` replaced uutils with self-written applets)
- `.github/workflows/ci.yml` — Linux & Windows CI build and test matrix

---

## License & Third-Party Notices

- `flash-sh` is licensed under the [MIT License](./LICENSE).
- See [NOTICE](./NOTICE), [THIRD_PARTY_LICENSES.md](./THIRD_PARTY_LICENSES.md), and [THIRD_PARTY_LICENSE_TEXTS.txt](./THIRD_PARTY_LICENSE_TEXTS.txt) for the complete list and license texts of all 18 statically linked crates in the Windows x64 binary.
- See [SECURITY.md](./SECURITY.md) for the process-isolation model and vulnerability reporting, and [CHANGELOG.md](./CHANGELOG.md) for release history.
