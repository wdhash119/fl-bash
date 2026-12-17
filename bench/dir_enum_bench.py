#!/usr/bin/env python3
"""Directory-enumeration performance regression benchmark (flat 3,000 files + nested 10x10x30).

Reproduces the metadata-heavy directory benchmark fixture and compares median fresh-process wall time
across `ls`, `find`, `find -type f`, `find -size`, `ls -R`, and `du -s`.

Usage:
  python bench/dir_enum_bench.py target/release/flash-sh.exe [--ref /path/to/bash] [--n 15] [--json out.json]
"""
import argparse, json, os, shutil, statistics, subprocess, sys, tempfile, time
from pathlib import Path


def make_fixture(root: Path):
    flat = root / "files"
    flat.mkdir(parents=True, exist_ok=True)
    for i in range(3000):
        (flat / f"f{i:04d}.txt").write_bytes(f"item {i}\r\n".encode())
    nested = root / "files_nested"
    for i in range(10):
        for j in range(10):
            d = nested / f"d{i:02d}" / f"s{j:02d}"
            d.mkdir(parents=True, exist_ok=True)
            for k in range(30):
                (d / f"f{k:03d}.txt").write_bytes(b"x")


def measure(sh: str, cmd: str, cwd: Path, warmup: int, n: int):
    for _ in range(warmup):
        r = subprocess.run([sh, "-c", cmd], cwd=cwd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        if r.returncode != 0:
            raise RuntimeError(f"{sh} -c {cmd!r} failed ({r.returncode}): {r.stderr.decode(errors='replace')}")
    samples = []
    for _ in range(n):
        t0 = time.perf_counter()
        r = subprocess.run([sh, "-c", cmd], cwd=cwd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        dt = (time.perf_counter() - t0) * 1000.0
        if r.returncode != 0:
            raise RuntimeError(f"{sh} -c {cmd!r} failed ({r.returncode}): {r.stderr.decode(errors='replace')}")
        samples.append(dt)
    return {
        "median_ms": round(statistics.median(samples), 2),
        "min_ms": round(min(samples), 2),
        "max_ms": round(max(samples), 2),
    }


CASES = [
    ("ls_flat_3000", "ls files > /dev/null"),
    ("ls_l_flat_3000", "ls -l files > /dev/null"),
    ("ls_F_flat_3000", "ls -F files > /dev/null"),
    ("ls_R_nested_3000", "ls -R files_nested > /dev/null"),
    ("find_flat_3000", "find files > /dev/null"),
    ("find_type_f_flat_3000", "find files -type f > /dev/null"),
    ("find_type_d_flat_3000", "find files -type d > /dev/null"),
    ("find_type_f_maxdepth1", "find files -type f -maxdepth 1 > /dev/null"),
    ("find_name_flat_3000", "find files -name '*.txt' > /dev/null"),
    ("find_type_f_size_flat_3000", "find files -type f -size +0c > /dev/null"),
    ("find_nested_3000", "find files_nested > /dev/null"),
    ("find_type_f_nested_3000", "find files_nested -type f > /dev/null"),
    ("du_s_flat_3000", "du -s files > /dev/null"),
]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("shell", help="Path to flash-sh binary")
    ap.add_argument("--ref", help="Optional reference shell (e.g. Git Bash or older flash-sh)")
    ap.add_argument("--warmup", type=int, default=2)
    ap.add_argument("--n", type=int, default=15)
    ap.add_argument("--json", dest="json_out", help="Optional JSON output path")
    args = ap.parse_args()

    sh = os.path.abspath(args.shell)
    ref = os.path.abspath(args.ref) if args.ref else None
    td = Path(tempfile.mkdtemp(prefix="fsh-dir-bench-"))
    results = {}
    try:
        make_fixture(td)
        hdr = f"{'Case':<28} {'flash-sh':>11}"
        if ref:
            hdr += f" {'ref':>11} {'ratio':>9}"
        print(hdr)
        print("-" * len(hdr))
        for name, cmd in CASES:
            cur = measure(sh, cmd, td, args.warmup, args.n)
            row = f"{name:<28} {cur['median_ms']:>8.2f} ms"
            entry = {"flash_sh": cur}
            if ref:
                rm = measure(ref, cmd, td, args.warmup, args.n)
                ratio = cur["median_ms"] / rm["median_ms"] if rm["median_ms"] > 0 else 0.0
                row += f" {rm['median_ms']:>8.2f} ms {ratio:>8.2f}x"
                entry["ref"] = rm
                entry["ratio"] = round(ratio, 3)
            print(row, flush=True)
            results[name] = entry
        if args.json_out:
            Path(args.json_out).write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")
    finally:
        shutil.rmtree(td, ignore_errors=True)


if __name__ == "__main__":
    main()
