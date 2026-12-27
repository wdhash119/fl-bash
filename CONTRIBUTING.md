# Contributing to fl-bash (`flash-sh`)

Thank you for your interest in contributing!

## Development Setup

- **Rust**: stable toolchain (`rustc` / `cargo`, Edition 2021).
- **Python 3**: required for running the `jq`, Windows, and Bash conformance test suites.
- **Line endings**: this repository enforces LF for source files and `-text` for `winsuite/` fixtures (which contain deliberate CRLF test cases). Please respect [.gitattributes](./.gitattributes).

## Running Checks Before Opening a PR

```bash
# 1. Build & Rust unit tests
cargo test --release --locked

# 2. Built-in jq test suite (181 cases)
python tests/jq/run.py target/release/flash-sh

# 3. Platform tests
# On Windows:
python tests/windows/wintest.py target/release/flash-sh.exe
# On Linux:
bash tests/process/run.sh ./target/release/flash-sh
```

## Dependency Policy

A core goal of `flash-sh` is staying tiny, fast to compile, and easy to audit (17 normal third-party crates on `x86_64-pc-windows-gnu`, 18 total in `Cargo.lock` including Unix-only `libc`; all permissive MIT / Apache-2.0 / Unlicense). Please avoid adding new crate dependencies unless strictly justified, and keep `THIRD_PARTY_LICENSES.md` and `THIRD_PARTY_LICENSE_TEXTS.txt` in sync whenever `Cargo.lock` changes.
