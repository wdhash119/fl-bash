# Built-in jq boundary comparisons

This opt-in differential suite compares the built-in applet with a real jq process. It does not change `run.py` or the historical 181-case baseline. The reference results are version-sensitive; the focused set was checked against jq 1.7 and 1.7.1 on Linux.

```bash
cargo build --release --locked
python3 tests/jq/edge_run.py --flash target/release/flash-sh --jq /usr/bin/jq --focused tests/jq/edge_cases.json --json target/jq-edge-focused.json
```

The runner forces the built-in implementation with `FLASH_SH_JQ=builtin`. It records output bytes, stderr, and exit status; stderr wording alone is not a mismatch. Focused mode exits nonzero on a mismatch. For the larger generated matrix, omit `--focused` and pass an optional `--seed`. Matrix mode reports the count and saves all results without returning failure solely for observed differences.
