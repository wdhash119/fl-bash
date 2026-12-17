#!/usr/bin/env python3
"""Compare a compat-edge JSON run against a saved baseline (or another run).

Usage:
  python3 tests/compat-edge/diff_baseline.py docs/compat/logs/v1.0.5/compat-edge-all-diffs.json target/edge-new.json

Supports both:
  - Compact baseline files (`schema == "fl-bash-compat-edge-baseline-v1"`, with `all_ids`)
  - Raw `tests/compat-edge/run.py --json` outputs (with `cases`)

Exit status:
  0 if no behavioral or stderr-presence regressions were found
  1 if any behavioral or stderr-presence regression was found
"""

from __future__ import annotations

import argparse
import errno
import json
import sys
from pathlib import Path

SEVERITY = {
    "exact": 0,
    "stderr-text": 1,
    "stderr-presence": 2,
    "behavior": 3,
}


def classify_diffs(diff_list: list[str]) -> str:
    s = set(diff_list)
    if any(x not in ("stderr-text", "stderr-presence") for x in s):
        return "behavior"
    if "stderr-presence" in s:
        return "stderr-presence"
    if "stderr-text" in s:
        return "stderr-text"
    return "exact"


def load_statuses(path: Path) -> tuple[dict, dict[str, dict]]:
    data = json.loads(path.read_text(encoding="utf8"))
    meta = {
        "path": str(path),
        "platform": data.get("platform", "?"),
        "bash": data.get("bash", "?"),
        "flash": data.get("flash", "?"),
        "suite": data.get("suite", "?"),
        "no_inproc": data.get("no_inproc", False),
    }
    out: dict[str, dict] = {}
    if "all_ids" in data:
        for cid, entry in data["all_ids"].items():
            modes = {m: list(ds) for m, ds in entry.get("modes", {}).items()}
            all_ds = [d for ds in modes.values() for d in ds]
            out[cid] = {
                "class": entry.get("class") or classify_diffs(all_ds),
                "modes": modes,
            }
    elif "cases" in data:
        for c in data["cases"]:
            cid = c["id"]
            modes = {m: list(res.get("diff", [])) for m, res in c.get("modes", {}).items()}
            all_ds = [d for ds in modes.values() for d in ds]
            out[cid] = {
                "class": classify_diffs(all_ds),
                "modes": modes,
            }
    else:
        raise ValueError(f"Unrecognized JSON format in {path}")
    return meta, out


def summarize(statuses: dict[str, dict]) -> dict[str, int]:
    counts = {"total": len(statuses), "exact": 0, "stderr-text": 0, "stderr-presence": 0, "behavior": 0}
    for v in statuses.values():
        counts[v["class"]] += 1
    return counts


def fmt_modes(modes: dict[str, list[str]]) -> str:
    parts = [f"{m}:{','.join(ds)}" for m, ds in modes.items() if ds]
    return " ".join(parts) if parts else "exact"


def main() -> int:
    ap = argparse.ArgumentParser(description="Diff a compat-edge run against a saved baseline JSON.")
    ap.add_argument("baseline", type=Path, help="Baseline JSON (saved baseline or raw run.py output)")
    ap.add_argument("current", type=Path, help="Current run JSON (raw run.py output or baseline)")
    ap.add_argument("--show-stderr-text", action="store_true", help="Also list stderr-text-only transitions")
    args = ap.parse_args()

    b_meta, b_map = load_statuses(args.baseline)
    c_meta, c_map = load_statuses(args.current)

    print(f"Baseline: {b_meta['flash']} on {b_meta['platform']} (ref: {b_meta['bash']}, suite={b_meta['suite']}, no_inproc={b_meta['no_inproc']})")
    print(f"Current : {c_meta['flash']} on {c_meta['platform']} (ref: {c_meta['bash']}, suite={c_meta['suite']}, no_inproc={c_meta['no_inproc']})")
    print(f"Counts baseline: {summarize(b_map)}")
    print(f"Counts current : {summarize(c_map)}")

    common = sorted(set(b_map) & set(c_map))
    added = sorted(set(c_map) - set(b_map))
    missing = sorted(set(b_map) - set(c_map))

    regressions = []
    improved = []
    same_class_changed = []
    stderr_text_changes = []

    for cid in common:
        bc = b_map[cid]["class"]
        cc = c_map[cid]["class"]
        bm = b_map[cid]["modes"]
        cm = c_map[cid]["modes"]
        if SEVERITY[cc] > SEVERITY[bc]:
            if cc == "stderr-text":
                stderr_text_changes.append((cid, bc, cc, bm, cm))
            else:
                regressions.append((cid, bc, cc, bm, cm))
        elif SEVERITY[cc] < SEVERITY[bc]:
            if bc == "stderr-text" and cc == "exact":
                stderr_text_changes.append((cid, bc, cc, bm, cm))
            else:
                improved.append((cid, bc, cc, bm, cm))
        elif bc in ("behavior", "stderr-presence") and bm != cm:
            same_class_changed.append((cid, bc, cc, bm, cm))

    if regressions:
        print(f"\n[REGRESSIONS] ({len(regressions)}):")
        for cid, bc, cc, bm, cm in regressions:
            print(f"  - {cid}: {bc} -> {cc} | base=({fmt_modes(bm)}) cur=({fmt_modes(cm)})")
    else:
        print("\n[REGRESSIONS] 0")

    if improved:
        print(f"\n[IMPROVED / FIXED] ({len(improved)}):")
        for cid, bc, cc, bm, cm in improved:
            print(f"  + {cid}: {bc} -> {cc} | base=({fmt_modes(bm)}) cur=({fmt_modes(cm)})")

    if same_class_changed:
        print(f"\n[CHANGED DIFF DETAILS] ({len(same_class_changed)}):")
        for cid, bc, cc, bm, cm in same_class_changed:
            print(f"  ~ {cid}: {bc} | base=({fmt_modes(bm)}) cur=({fmt_modes(cm)})")

    if stderr_text_changes:
        print(f"\n[STDERR-TEXT TRANSITIONS] ({len(stderr_text_changes)}):")
        if args.show_stderr_text:
            for cid, bc, cc, bm, cm in stderr_text_changes:
                print(f"  . {cid}: {bc} -> {cc}")
        else:
            print("  (pass --show-stderr-text to list)")

    if added:
        added_behav = [cid for cid in added if c_map[cid]["class"] in ("behavior", "stderr-presence")]
        print(f"\n[NEW IDS IN CURRENT] ({len(added)} total, {len(added_behav)} behavior/stderr-presence):")
        for cid in added_behav:
            print(f"  * {cid}: {c_map[cid]['class']} ({fmt_modes(c_map[cid]['modes'])})")

    if missing:
        print(f"\n[IDS ONLY IN BASELINE] ({len(missing)}): {', '.join(missing[:15])}" + (" ..." if len(missing) > 15 else ""))

    return 1 if regressions else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except BrokenPipeError:
        sys.exit(0)
    except OSError as e:
        if e.errno in (errno.EPIPE, errno.EINVAL):
            sys.exit(0)
        raise
