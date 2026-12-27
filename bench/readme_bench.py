#!/usr/bin/env python3
"""Reproducible Windows x64 benchmark suite for fl-bash (flash-sh) README & charts.

Measures (with stdout parity verification across shells):
  1. Startup latency & process-tree peak memory (Job Object PeakJobMemoryUsed / PeakWorkingSet)
     across: flash-sh --standby, flash-sh, cmd.exe, gitbash -c, pwsh -NoProfile, gitbash -lc
  2. 12 classic single-call workloads (matching README format)
  3. 10 high-frequency CLI & AI Agent workloads (multi-stage pipelines, awk group-by,
     sed capture-rewrite, find+xargs, agent mix, 200x coreutils loop, diff -rq,
     while-read 50k, built-in jq 40k NDJSON vs Python/pwsh, jq -R CSV->TSV)
  4. --standby pre-warmed one-shot worker latency vs cold flash-sh / gitbash / pwsh

Usage:
  python bench/readme_bench.py --flash-sh path/to/flash-sh.exe --json out.json
"""
import argparse
import ctypes
from ctypes import wintypes
import json
import os
import platform
import random
import shutil
import statistics
import struct
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


# ---------------------------------------------------------------------------
# Win32 Job Object + PeakWorkingSet measurement (captures full process tree)
# ---------------------------------------------------------------------------
if os.name == "nt":
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    psapi = ctypes.WinDLL("psapi", use_last_error=True)

    CREATE_SUSPENDED = 0x00000004
    CREATE_NO_WINDOW = 0x08000000
    INFINITE = 0xFFFFFFFF
    JOB_OBJECT_EXTENDED_LIMIT_INFO = 9
    STARTF_USESTDHANDLES = 0x00000100
    INVALID_HANDLE_VALUE = wintypes.HANDLE(-1).value

    class STARTUPINFOW(ctypes.Structure):
        _fields_ = [
            ("cb", wintypes.DWORD),
            ("lpReserved", wintypes.LPWSTR),
            ("lpDesktop", wintypes.LPWSTR),
            ("lpTitle", wintypes.LPWSTR),
            ("dwX", wintypes.DWORD),
            ("dwY", wintypes.DWORD),
            ("dwXSize", wintypes.DWORD),
            ("dwYSize", wintypes.DWORD),
            ("dwXCountChars", wintypes.DWORD),
            ("dwYCountChars", wintypes.DWORD),
            ("dwFillAttribute", wintypes.DWORD),
            ("dwFlags", wintypes.DWORD),
            ("wShowWindow", wintypes.WORD),
            ("cbReserved2", wintypes.WORD),
            ("lpReserved2", ctypes.POINTER(wintypes.BYTE)),
            ("hStdInput", wintypes.HANDLE),
            ("hStdOutput", wintypes.HANDLE),
            ("hStdError", wintypes.HANDLE),
        ]

    class PROCESS_INFORMATION(ctypes.Structure):
        _fields_ = [
            ("hProcess", wintypes.HANDLE),
            ("hThread", wintypes.HANDLE),
            ("dwProcessId", wintypes.DWORD),
            ("dwThreadId", wintypes.DWORD),
        ]

    class IO_COUNTERS(ctypes.Structure):
        _fields_ = [
            ("ReadOperationCount", ctypes.c_uint64),
            ("WriteOperationCount", ctypes.c_uint64),
            ("OtherOperationCount", ctypes.c_uint64),
            ("ReadTransferCount", ctypes.c_uint64),
            ("WriteTransferCount", ctypes.c_uint64),
            ("OtherTransferCount", ctypes.c_uint64),
        ]

    class JOBOBJECT_BASIC_LIMIT_INFORMATION(ctypes.Structure):
        _fields_ = [
            ("PerProcessUserTimeLimit", ctypes.c_int64),
            ("PerJobUserTimeLimit", ctypes.c_int64),
            ("LimitFlags", wintypes.DWORD),
            ("MinimumWorkingSetSize", ctypes.c_size_t),
            ("MaximumWorkingSetSize", ctypes.c_size_t),
            ("ActiveProcessLimit", wintypes.DWORD),
            ("Affinity", ctypes.c_size_t),
            ("PriorityClass", wintypes.DWORD),
            ("SchedulingClass", wintypes.DWORD),
        ]

    class JOBOBJECT_EXTENDED_LIMIT_INFORMATION(ctypes.Structure):
        _fields_ = [
            ("BasicLimitInformation", JOBOBJECT_BASIC_LIMIT_INFORMATION),
            ("IoInfo", IO_COUNTERS),
            ("ProcessMemoryLimit", ctypes.c_size_t),
            ("JobMemoryLimit", ctypes.c_size_t),
            ("PeakProcessMemoryUsed", ctypes.c_size_t),
            ("PeakJobMemoryUsed", ctypes.c_size_t),
        ]

    class PROCESS_MEMORY_COUNTERS(ctypes.Structure):
        _fields_ = [
            ("cb", wintypes.DWORD),
            ("PageFaultCount", wintypes.DWORD),
            ("PeakWorkingSetSize", ctypes.c_size_t),
            ("WorkingSetSize", ctypes.c_size_t),
            ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
            ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
            ("PagefileUsage", ctypes.c_size_t),
            ("PeakPagefileUsage", ctypes.c_size_t),
        ]

    class SECURITY_ATTRIBUTES(ctypes.Structure):
        _fields_ = [
            ("nLength", wintypes.DWORD),
            ("lpSecurityDescriptor", ctypes.c_void_p),
            ("bInheritHandle", wintypes.BOOL),
        ]

    GENERIC_READ = 0x80000000
    GENERIC_WRITE = 0x40000000
    FILE_SHARE_READ_WRITE = 0x00000003
    OPEN_EXISTING = 3

    kernel32.CreateFileW.argtypes = [
        wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD,
        ctypes.POINTER(SECURITY_ATTRIBUTES), wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE,
    ]
    kernel32.CreateFileW.restype = wintypes.HANDLE
    kernel32.CreateJobObjectW.argtypes = [ctypes.c_void_p, wintypes.LPCWSTR]
    kernel32.CreateJobObjectW.restype = wintypes.HANDLE
    kernel32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
    kernel32.AssignProcessToJobObject.restype = wintypes.BOOL
    kernel32.QueryInformationJobObject.argtypes = [
        wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD, ctypes.POINTER(wintypes.DWORD)
    ]
    kernel32.QueryInformationJobObject.restype = wintypes.BOOL
    kernel32.CreateProcessW.argtypes = [
        wintypes.LPCWSTR, wintypes.LPWSTR, ctypes.c_void_p, ctypes.c_void_p,
        wintypes.BOOL, wintypes.DWORD, ctypes.c_void_p, wintypes.LPCWSTR,
        ctypes.POINTER(STARTUPINFOW), ctypes.POINTER(PROCESS_INFORMATION),
    ]
    kernel32.CreateProcessW.restype = wintypes.BOOL
    kernel32.ResumeThread.argtypes = [wintypes.HANDLE]
    kernel32.ResumeThread.restype = wintypes.DWORD
    kernel32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
    kernel32.WaitForSingleObject.restype = wintypes.DWORD
    kernel32.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
    kernel32.GetExitCodeProcess.restype = wintypes.BOOL
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    kernel32.CloseHandle.restype = wintypes.BOOL
    psapi.GetProcessMemoryInfo.argtypes = [wintypes.HANDLE, ctypes.POINTER(PROCESS_MEMORY_COUNTERS), wintypes.DWORD]
    psapi.GetProcessMemoryInfo.restype = wintypes.BOOL


def measure_peak_memory_mb(argv, cwd: Path, runs: int = 5):
    """Return median peak memory (MB) across `runs` via Win32 Job Object + PeakWorkingSet."""
    if os.name != "nt":
        return None
    cmdline = subprocess.list2cmdline(argv)
    job_peaks = []
    ws_peaks = []
    sa = SECURITY_ATTRIBUTES(ctypes.sizeof(SECURITY_ATTRIBUTES), None, True)
    nul = kernel32.CreateFileW(
        "NUL", GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ_WRITE,
        ctypes.byref(sa), OPEN_EXISTING, 0, None,
    )
    assert nul != INVALID_HANDLE_VALUE, f"CreateFileW(NUL) failed: {ctypes.get_last_error()}"
    try:
        for _ in range(runs):
            job = kernel32.CreateJobObjectW(None, None)
            assert job, f"CreateJobObjectW failed: {ctypes.get_last_error()}"
            si = STARTUPINFOW()
            si.cb = ctypes.sizeof(STARTUPINFOW)
            si.dwFlags = STARTF_USESTDHANDLES
            si.hStdInput = nul
            si.hStdOutput = nul
            si.hStdError = nul
            pi = PROCESS_INFORMATION()
            buf = ctypes.create_unicode_buffer(cmdline)
            ok = kernel32.CreateProcessW(
                None, buf, None, None, True,
                CREATE_SUSPENDED | CREATE_NO_WINDOW,
                None, str(cwd), ctypes.byref(si), ctypes.byref(pi),
            )
            if not ok:
                kernel32.CloseHandle(job)
                raise OSError(f"CreateProcessW failed: {ctypes.get_last_error()} for {cmdline}")
            try:
                kernel32.AssignProcessToJobObject(job, pi.hProcess)
                kernel32.ResumeThread(pi.hThread)
                kernel32.WaitForSingleObject(pi.hProcess, INFINITE)
                rc = wintypes.DWORD()
                kernel32.GetExitCodeProcess(pi.hProcess, ctypes.byref(rc))
                if rc.value != 0:
                    raise RuntimeError(f"Memory probe exited {rc.value} for {argv}")
                pmc = PROCESS_MEMORY_COUNTERS()
                pmc.cb = ctypes.sizeof(PROCESS_MEMORY_COUNTERS)
                if psapi.GetProcessMemoryInfo(pi.hProcess, ctypes.byref(pmc), pmc.cb):
                    ws_peaks.append(pmc.PeakWorkingSetSize / (1024.0 * 1024.0))
                jinfo = JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
                ret = wintypes.DWORD()
                if kernel32.QueryInformationJobObject(
                    job, JOB_OBJECT_EXTENDED_LIMIT_INFO, ctypes.byref(jinfo), ctypes.sizeof(jinfo), ctypes.byref(ret)
                ):
                    job_peaks.append(jinfo.PeakJobMemoryUsed / (1024.0 * 1024.0))
            finally:
                kernel32.CloseHandle(pi.hThread)
                kernel32.CloseHandle(pi.hProcess)
                kernel32.CloseHandle(job)
    finally:
        kernel32.CloseHandle(nul)
    # Report max(root PeakWorkingSet, whole-job PeakJobMemoryUsed) so child processes
    # (e.g. Git Bash spawning grep.exe) are never undercounted.
    ws_med = round(statistics.median(ws_peaks), 1) if ws_peaks else None
    job_med = round(statistics.median(job_peaks), 1) if job_peaks else None
    effective = round(max(ws_med or 0.0, job_med or 0.0), 1)
    return {"effective_mb": effective, "peak_ws_mb": ws_med, "peak_job_commit_mb": job_med}


# ---------------------------------------------------------------------------
# --standby (FSHR / FSH1) pre-warmed worker measurement
# ---------------------------------------------------------------------------
def encode_fsh1(script: str, work: Path, env: dict, timeout_ms: int = 30000) -> bytes:
    def field(text: str) -> bytes:
        raw = str(text).encode("utf-8")
        return struct.pack("<I", len(raw)) + raw
    return (
        b"FSH1"
        + struct.pack("<Q", timeout_ms)
        + field(str(work))
        + field(script)
        + struct.pack("<I", len(env))
        + b"".join(field(k) + field(v) for k, v in env.items())
    )


def bench_standby(flash_sh: str, script: str, cwd: Path, warmup: int, runs: int):
    """Measure pre-warmed --standby round-trip latency (after FSHR ready handshake)."""
    env = dict(os.environ)
    env["LC_ALL"] = "C.UTF-8"
    payload = encode_fsh1(script, cwd, env)
    ts = []
    last_out = ""
    total = warmup + runs
    with ThreadPoolExecutor(1) as pool:
        for idx in range(total):
            p = subprocess.Popen(
                [flash_sh, "--standby"],
                cwd=cwd,
                env=env,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                bufsize=0,
            )
            try:
                ready = pool.submit(p.stdout.read, 4).result(timeout=5)
                assert ready == b"FSHR", f"Unexpected standby handshake: {ready!r}"
                t0 = time.perf_counter()
                out, err = p.communicate(payload, timeout=60)
                dt = (time.perf_counter() - t0) * 1000.0
                if p.returncode != 0:
                    raise RuntimeError(f"standby rc={p.returncode}: {err.decode(errors='replace')}")
                last_out = out.decode("utf-8", errors="replace").strip()
                if idx >= warmup:
                    ts.append(dt)
            finally:
                if p.poll() is None:
                    p.kill()
                    p.communicate()
    return {
        "median_ms": round(statistics.median(ts), 2),
        "min_ms": round(min(ts), 2),
        "max_ms": round(max(ts), 2),
        "out": last_out[:80],
    }


# ---------------------------------------------------------------------------
# Standard command timing
# ---------------------------------------------------------------------------
def to_posix_path(p: Path) -> str:
    s = str(p.resolve())
    if len(s) >= 2 and s[1] == ":":
        return "/" + s[0].lower() + s[2:].replace("\\", "/")
    return s.replace("\\", "/")


def bench_cmd(argv, cwd: Path, warmup: int, runs: int, env=None):
    run_env = dict(os.environ)
    run_env["LC_ALL"] = "C.UTF-8"
    if env:
        run_env.update(env)
    ts = []
    last_out = ""
    for idx in range(warmup + runs):
        t0 = time.perf_counter()
        p = subprocess.run(
            argv,
            cwd=cwd,
            env=run_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=180,
        )
        dt = (time.perf_counter() - t0) * 1000.0
        if p.returncode != 0:
            raise RuntimeError(
                f"Command failed (rc={p.returncode}): {argv}\n"
                f"stdout={p.stdout[:200]!r}\nstderr={p.stderr[:400]!r}"
            )
        last_out = p.stdout.decode("utf-8", errors="replace").strip()
        if idx >= warmup:
            ts.append(dt)
    return {
        "median_ms": round(statistics.median(ts), 2),
        "min_ms": round(min(ts), 2),
        "max_ms": round(max(ts), 2),
        "out": last_out[:80],
    }


def make_fixtures(root: Path):
    print("Generating deterministic benchmark fixtures...", flush=True)
    # 1. big23m.txt (~23.7 MB, 300,000 lines, 10% ERROR, 90% INFO)
    big = root / "big23m.txt"
    lines = []
    for i in range(1, 300_001):
        lvl = "ERROR" if (i % 10 == 0) else "INFO "
        lines.append(f"2026-12-27T12:00:00Z [{lvl}] svc=api{i % 8} req={i:06d} lat={i % 97:02d}ms msg=payload_ok\n")
    big.write_bytes("".join(lines).encode("ascii"))
    print(f"  big23m.txt: {big.stat().st_size:,} B ({len(lines):,} lines)")

    # 2. data300k.csv & data50k.csv (300k rows: id,grp,val,tag)
    csv300 = root / "data300k.csv"
    csv_lines = [f"id{i:06d},g{i % 10:02d},{(i * 17 + 3) % 1000},tag{i % 5}\n" for i in range(1, 300_001)]
    csv300.write_bytes("".join(csv_lines).encode("ascii"))
    (root / "data50k.csv").write_bytes("".join(csv_lines[:50_000]).encode("ascii"))
    print(f"  data300k.csv: {csv300.stat().st_size:,} B (300,000 rows)")

    # 3. nums100k.txt (100,000 shuffled integers)
    rng = random.Random(42)
    nums = list(range(1, 100_001))
    rng.shuffle(nums)
    nums_p = root / "nums100k.txt"
    nums_p.write_bytes("".join(f"{n}\n" for n in nums).encode("ascii"))
    print(f"  nums100k.txt: {nums_p.stat().st_size:,} B (100,000 ints)")

    # 4. files_nested (10 x 10 x 30 = 3,000 files)
    nested = root / "files_nested"
    for i in range(10):
        for j in range(10):
            d = nested / f"d{i:02d}" / f"s{j:02d}"
            d.mkdir(parents=True, exist_ok=True)
            for k in range(30):
                (d / f"f{k:03d}.txt").write_bytes(f"item d{i:02d} s{j:02d} {k:03d}\n".encode("ascii"))
    print("  files_nested: 3,000 files (10x10x30)")

    # 5. tree_a & tree_b (1,000 files each, 5 modified in tree_b for diff -rq)
    for tname in ("tree_a", "tree_b"):
        tr = root / tname
        for i in range(10):
            d = tr / f"pkg{i:02d}"
            d.mkdir(parents=True, exist_ok=True)
            for j in range(100):
                body = f"module pkg{i:02d} file {j:03d}\n" + ("const payload = 1234567890;\n" * 12)
                if tname == "tree_b" and j == 42 and i < 5:
                    body += "// modified\n"
                (d / f"mod{j:03d}.txt").write_bytes(body.encode("ascii"))
    print("  tree_a & tree_b: 1,000 files each (5 diffs)")

    # 6. ndjson40k.jsonl (40,000 JSON objects)
    ndj = root / "ndjson40k.jsonl"
    jlines = [
        f'{{"id":{i},"grp":"g{i % 10:02d}","score":{(i * 29 + 7) % 100},"active":{"true" if i % 2 == 0 else "false"},"tags":["t{i % 4}","t{(i + 1) % 4}"]}}\n'
        for i in range(1, 40_001)
    ]
    ndj.write_bytes("".join(jlines).encode("ascii"))
    print(f"  ndjson40k.jsonl: {ndj.stat().st_size:,} B (40,000 objects)")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--flash-sh", required=True, help="Path to flash-sh.exe")
    ap.add_argument("--gitbash", default=r"C:\Program Files\Git\bin\bash.exe")
    ap.add_argument("--pwsh", default=shutil.which("pwsh") or "pwsh")
    ap.add_argument("--cmd", default=os.environ.get("COMSPEC", r"C:\Windows\System32\cmd.exe"))
    ap.add_argument("--repo", default=str(Path(__file__).resolve().parent.parent))
    ap.add_argument("--runs", type=int, default=7)
    ap.add_argument("--startup-runs", type=int, default=21)
    ap.add_argument("--warmup", type=int, default=2)
    ap.add_argument("--json", dest="json_out", required=True)
    args = ap.parse_args()

    fsh = str(Path(args.flash_sh).resolve())
    gbash = str(Path(args.gitbash).resolve())
    pwsh = args.pwsh
    cmd_exe = args.cmd
    repo_dir = Path(args.repo).resolve()
    py_exe = sys.executable

    fsh_ver = subprocess.run([fsh, "--version"], capture_output=True, text=True, check=True).stdout.strip()
    gb_ver = subprocess.run([gbash, "--version"], capture_output=True, text=True, check=True).stdout.splitlines()[0].strip()
    pw_ver = subprocess.run([pwsh, "--version"], capture_output=True, text=True, check=True).stdout.strip()
    git_ver = subprocess.run(["git", "--version"], capture_output=True, text=True, check=True).stdout.strip()
    py_ver = subprocess.run([py_exe, "--version"], capture_output=True, text=True, check=True).stdout.strip()

    td = Path(tempfile.mkdtemp(prefix="fsh-readme-bench-"))
    try:
        make_fixtures(td)
        td_posix = to_posix_path(td)
        repo_posix = to_posix_path(repo_dir)

        data = {
            "meta": {
                "flash_sh_version": fsh_ver,
                "gitbash_version": gb_ver,
                "pwsh_version": pw_ver,
                "git_version": git_ver,
                "python_version": py_ver,
                "os": platform.platform(),
                "runs": args.runs,
                "startup_runs": args.startup_runs,
                "warmup": args.warmup,
            },
            "startup_memory": {},
            "classic_12": [],
            "common_10": [],
            "standby_compare": [],
        }

        # ===================================================================
        # 1. Startup latency & peak memory
        # ===================================================================
        print("\n=== 1. Startup & Peak Memory ===", flush=True)
        startup_specs = [
            ("flash_sh_standby", "flash-sh --standby", None, None),
            ("flash_sh", "flash-sh", [fsh, "-c", ":"], [fsh, "-c", "grep -c ERROR big23m.txt"]),
            ("cmd", "cmd.exe", [cmd_exe, "/d", "/c", "exit 0"], None),
            ("gitbash_c", "gitbash -c", [gbash, "-c", ":"], [gbash, "-c", "grep -c ERROR big23m.txt"]),
            ("pwsh", "pwsh -NoProfile", [pwsh, "-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "exit"],
             [pwsh, "-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "(Select-String -SimpleMatch 'ERROR' big23m.txt).Count | Out-Null"]),
            ("gitbash_lc", "gitbash -lc", [gbash, "-lc", ":"], [gbash, "-lc", f"cd '{td_posix}' && grep -c ERROR big23m.txt"]),
        ]
        for key, label, st_argv, grep_argv in startup_specs:
            if key == "flash_sh_standby":
                t = bench_standby(fsh, ":", td, warmup=3, runs=args.startup_runs)
                st_mem = None
                gr_mem = None
            else:
                t = bench_cmd(st_argv, td, warmup=3, runs=args.startup_runs)
                st_mem = measure_peak_memory_mb(st_argv, td, runs=5)
                gr_mem = measure_peak_memory_mb(grep_argv, td, runs=3) if grep_argv else None
            entry = {
                "label": label,
                "median_ms": t["median_ms"],
                "min_ms": t["min_ms"],
                "startup_mem": st_mem,
                "grep23m_mem": gr_mem,
            }
            data["startup_memory"][key] = entry
            s_mb = f"{st_mem['effective_mb']:.1f} MB" if st_mem else "—"
            g_mb = f"{gr_mem['effective_mb']:.1f} MB" if gr_mem else "—"
            print(f"  {label:<20} med={t['median_ms']:>7.2f} ms  min={t['min_ms']:>7.2f} ms  start_mem={s_mb:<9} grep23m_mem={g_mb}", flush=True)

        # ===================================================================
        # 2. Classic 12 single-call workloads (matching README format)
        # ===================================================================
        print("\n=== 2. Classic 12 Single-Call Workloads ===", flush=True)
        classic_specs = [
            (
                "empty", "空命令", "Empty command", td,
                ":", ":", "exit", None
            ),
            (
                "grep_23m", "grep -c 22 MB", "grep -c 22 MB", td,
                "grep -c ERROR big23m.txt",
                "grep -c ERROR big23m.txt",
                "(Select-String -SimpleMatch 'ERROR' big23m.txt).Count",
                "30000"
            ),
            (
                "wc_23m", "wc -l 22 MB", "wc -l 22 MB", td,
                "wc -l < big23m.txt",
                "wc -l < big23m.txt",
                "(Get-Content big23m.txt | Measure-Object -Line).Lines",
                "300000"
            ),
            (
                "csv_sum_300k", "CSV 求和 30 万行", "CSV sum 300k rows", td,
                "awk -F, '{s+=$3} END{print s}' data300k.csv",
                "awk -F, '{s+=$3} END{print s}' data300k.csv",
                "$s=0; foreach($l in [IO.File]::ReadLines((Join-Path $PWD 'data300k.csv'))){$s+=[int]$l.Split(',')[2]}; $s",
                "149850000"
            ),
            (
                "sort_100k", "排序 10 万整数", "Sort 100k integers", td,
                "sort -n nums100k.txt | tail -1",
                "sort -n nums100k.txt | tail -1",
                "(Get-Content nums100k.txt | Sort-Object {[int]$_})[-1]",
                "100000"
            ),
            (
                "find_3000", "递归找 3000 文件", "Recursive find 3k files", td,
                "find files_nested -type f | wc -l",
                "find files_nested -type f | wc -l",
                "(Get-ChildItem -Recurse -File files_nested).Count",
                "3000"
            ),
            (
                "git_log_50", "git log 50 条", "git log 50 commits", repo_dir,
                "git log -n 50 --oneline | wc -l",
                "git log -n 50 --oneline | wc -l",
                "(git log -n 50 --oneline).Count",
                "50"
            ),
            (
                "shell_loop_10k", "Shell 循环 1 万次", "Shell loop 10k iters", td,
                "s=0; for ((i=1;i<=10000;i++)); do ((s+=i)); done; echo $s",
                "s=0; for ((i=1;i<=10000;i++)); do ((s+=i)); done; echo $s",
                "$s=0; for($i=1;$i -le 10000;$i++){$s+=$i}; $s",
                "50005000"
            ),
            (
                "base64_23m", "base64 22 MB", "base64 22 MB", td,
                "base64 big23m.txt > /dev/null",
                "base64 big23m.txt > /dev/null",
                "[Convert]::ToBase64String([IO.File]::ReadAllBytes((Join-Path $PWD 'big23m.txt'))) | Out-Null",
                ""
            ),
            (
                "cat_23m_bytes", "cat 22 MB 计字节", "cat 22 MB byte count", td,
                "cat big23m.txt | wc -c",
                "cat big23m.txt | wc -c",
                "[IO.File]::ReadAllBytes((Join-Path $PWD 'big23m.txt')).Length",
                str((td / "big23m.txt").stat().st_size)
            ),
            (
                "sed_300k", "sed 替换 30 万行", "sed replace 300k rows", td,
                "sed 's/INFO/WARN/g' big23m.txt > /dev/null",
                "sed 's/INFO/WARN/g' big23m.txt > /dev/null",
                "(Get-Content big23m.txt) -replace 'INFO','WARN' | Out-Null",
                ""
            ),
            (
                "spawn_python", "启动 Python 子进程", "Spawn Python child", td,
                'python -c "print(42)"',
                'python -c "print(42)"',
                'python -c "print(42)"',
                "42"
            ),
        ]
        for cid, zh, en, work, f_cmd, gb_cmd, pw_cmd, exp in classic_specs:
            p_cwd = repo_posix if work == repo_dir else td_posix
            r_f = bench_cmd([fsh, "-c", f_cmd], work, args.warmup, args.runs)
            r_gc = bench_cmd([gbash, "-c", gb_cmd], work, args.warmup, args.runs)
            r_gl = bench_cmd([gbash, "-lc", f"cd '{p_cwd}' && {gb_cmd}"], work, args.warmup, args.runs)
            r_pw = bench_cmd([pwsh, "-NoLogo", "-NoProfile", "-NonInteractive", "-Command", pw_cmd], work, args.warmup, args.runs)
            if exp is not None:
                for nm, rr in (("flash-sh", r_f), ("gitbash -c", r_gc), ("gitbash -lc", r_gl), ("pwsh", r_pw)):
                    got = rr["out"].strip()
                    assert got == exp, f"[{cid}] parity mismatch on {nm}: got={got!r}, expected={exp!r}"
            row = {
                "id": cid, "zh": zh, "en": en,
                "flash_sh_ms": r_f["median_ms"],
                "gitbash_c_ms": r_gc["median_ms"],
                "gitbash_lc_ms": r_gl["median_ms"],
                "pwsh_ms": r_pw["median_ms"],
                "vs_gitbash_c": round(r_gc["median_ms"] / r_f["median_ms"], 2),
                "vs_gitbash_lc": round(r_gl["median_ms"] / r_f["median_ms"], 2),
                "vs_pwsh": round(r_pw["median_ms"] / r_f["median_ms"], 2),
            }
            data["classic_12"].append(row)
            print(
                f"  {cid:<16} fl={row['flash_sh_ms']:>6.1f}  gb-c={row['gitbash_c_ms']:>6.1f}  "
                f"gb-lc={row['gitbash_lc_ms']:>6.1f}  pwsh={row['pwsh_ms']:>7.1f}  "
                f"(vs -c {row['vs_gitbash_c']:>4.1f}x | vs -lc {row['vs_gitbash_lc']:>4.1f}x | vs pwsh {row['vs_pwsh']:>4.1f}x)",
                flush=True,
            )

        # ===================================================================
        # 3. 10 High-Frequency CLI & AI Agent Common Workloads
        # ===================================================================
        print("\n=== 3. 10 High-Frequency CLI & AI Agent Common Workloads ===", flush=True)
        # Note: For built-in jq workloads, Git Bash on Windows does not bundle jq, so we compare
        # flash-sh's zero-dependency built-in jq against idiomatic Python (invoked via gitbash -c)
        # and PowerShell ConvertFrom-Json.
        common_specs = [
            (
                "pipe_5stage",
                "5 段日志过滤融合管道",
                "5-stage log filter pipeline",
                td,
                "grep ERROR big23m.txt | cut -d' ' -f3,4 | tr a-z A-Z | sort | uniq -c | wc -l",
                "grep ERROR big23m.txt | cut -d' ' -f3,4 | tr a-z A-Z | sort | uniq -c | wc -l",
                "gitbash -c",
                "30000"
            ),
            (
                "pipe_10stage",
                "10 级文本管道（10 万行）",
                "10-stage text pipeline (100k rows)",
                td,
                "seq 1 100000 | sed 's/1/one/' | grep -v 7 | awk '{print $1}' | tr a-z A-Z | cut -c1-6 | sort | uniq | head -n 50000 | tail -n 100 | wc -l",
                "seq 1 100000 | sed 's/1/one/' | grep -v 7 | awk '{print $1}' | tr a-z A-Z | cut -c1-6 | sort | uniq | head -n 50000 | tail -n 100 | wc -l",
                "gitbash -c",
                "100"
            ),
            (
                "agent_mix",
                "Agent 混合命令（建/搜/排/删）",
                "Agent mixed task (create/grep/sort/rm)",
                td,
                'mkdir -p d_mix && for i in $(seq 1 30); do echo "x $i" > d_mix/f$i.txt; done; a=$(grep -l 1 d_mix/*.txt | wc -l); b=$(ls d_mix | head -3 | wc -l); c=$(cat d_mix/f1.txt | sed s/x/y/); d=$(find d_mix -name "*.txt" | sort | tail -1); rm -rf d_mix; echo "$a|$b|$c|$d"',
                'mkdir -p d_mix && for i in $(seq 1 30); do echo "x $i" > d_mix/f$i.txt; done; a=$(grep -l 1 d_mix/*.txt | wc -l); b=$(ls d_mix | head -3 | wc -l); c=$(cat d_mix/f1.txt | sed s/x/y/); d=$(find d_mix -name "*.txt" | sort | tail -1); rm -rf d_mix; echo "$a|$b|$c|$d"',
                "gitbash -c",
                "12|3|y 1|d_mix/f9.txt"
            ),
            (
                "find_xargs_3k",
                "3000 文件 find | xargs grep",
                "find 3k files | xargs grep",
                td,
                "find files_nested -name '*.txt' | xargs -n 100 grep -c item | wc -l",
                "find files_nested -name '*.txt' | xargs -n 100 grep -c item | wc -l",
                "gitbash -c",
                "3000"
            ),
            (
                "coreutil_200",
                "循环内 200 次小命令（cat）",
                "200x in-loop coreutils (cat)",
                td,
                "for i in $(seq 1 200); do cat /dev/null; done; echo ok",
                "for i in $(seq 1 200); do cat /dev/null; done; echo ok",
                "gitbash -c",
                "ok"
            ),
            (
                "awk_groupby_300k",
                "awk 30 万行分组求和计数",
                "awk 300k group-by sum & count",
                td,
                "awk -F, '{s[$2]+=$3; c[$2]++} END{for(k in s) print k, c[k], s[k]}' data300k.csv | sort | head -1",
                "awk -F, '{s[$2]+=$3; c[$2]++} END{for(k in s) print k, c[k], s[k]}' data300k.csv | sort | head -1",
                "gitbash -c",
                "g00 30000 14940000"
            ),
            (
                "sed_capture_300k",
                "sed -E 30 万行捕获重组",
                "sed -E 300k capture rewrite",
                td,
                "sed -E 's/^([^,]*),([^,]*),([^,]*),.*/\\2:\\1=\\3/' data300k.csv > /dev/null",
                "sed -E 's/^([^,]*),([^,]*),([^,]*),.*/\\2:\\1=\\3/' data300k.csv > /dev/null",
                "gitbash -c",
                ""
            ),
            (
                "diff_rq_1k",
                "diff -rq 递归对比 1000 文件",
                "diff -rq recursive 1k-file trees",
                td,
                "diff -rq tree_a tree_b | wc -l",
                "diff -rq tree_a tree_b | wc -l",
                "gitbash -c",
                "5"
            ),
            (
                "while_read_50k",
                "while read 逐行解析 5 万行",
                "while read parse 50k CSV rows",
                td,
                "n=0; while IFS=, read -r a b c d; do ((n+=c)); done < data50k.csv; echo $n",
                "n=0; while IFS=, read -r a b c d; do ((n+=c)); done < data50k.csv; echo $n",
                "gitbash -c",
                "24975000"
            ),
            (
                "jq_ndjson_40k",
                "内置 jq 4 万行 NDJSON 过滤投影",
                "Built-in jq 40k NDJSON filter/project",
                td,
                "jq -c 'select(.score > 50) | {id, grp, score}' ndjson40k.jsonl | wc -l",
                """python -c 'import json; print(sum(1 for l in open("ndjson40k.jsonl") if (o:=json.loads(l))["score"]>50 and json.dumps({"id":o["id"],"grp":o["grp"],"score":o["score"]},separators=(",",":"))))'""",
                "gitbash -c + python",
                "19600"
            ),
        ]
        for cid, zh, en, work, f_cmd, ref_cmd, ref_kind, exp in common_specs:
            p_cwd = td_posix
            r_f = bench_cmd([fsh, "-c", f_cmd], work, args.warmup, args.runs)
            r_gc = bench_cmd([gbash, "-c", ref_cmd], work, args.warmup, args.runs)
            r_gl = bench_cmd([gbash, "-lc", f"cd '{p_cwd}' && {ref_cmd}"], work, args.warmup, args.runs)
            for nm, rr in (("flash-sh", r_f), (ref_kind, r_gc), ("gitbash -lc", r_gl)):
                got = rr["out"].strip()
                assert got == exp, f"[{cid}] parity mismatch on {nm}: got={got!r}, expected={exp!r}"
            row = {
                "id": cid, "zh": zh, "en": en, "ref_kind": ref_kind,
                "flash_sh_ms": r_f["median_ms"],
                "gitbash_c_ms": r_gc["median_ms"],
                "gitbash_lc_ms": r_gl["median_ms"],
                "vs_gitbash_c": round(r_gc["median_ms"] / r_f["median_ms"], 2),
                "vs_gitbash_lc": round(r_gl["median_ms"] / r_f["median_ms"], 2),
            }
            data["common_10"].append(row)
            print(
                f"  {cid:<18} fl={row['flash_sh_ms']:>6.1f}  ref({ref_kind})={row['gitbash_c_ms']:>7.1f}  "
                f"gb-lc={row['gitbash_lc_ms']:>7.1f}  (vs ref {row['vs_gitbash_c']:>5.1f}x | vs -lc {row['vs_gitbash_lc']:>5.1f}x)",
                flush=True,
            )

        # ===================================================================
        # 4. --standby pre-warmed one-shot worker comparison (end-to-end pipe)
        # ===================================================================
        print("\n=== 4. --standby Pre-Warmed Worker Latency ===", flush=True)
        standby_specs = [
            ("echo", "echo hi", "echo hi", td, "echo hi", "echo hi", "hi"),
            ("grep_23m", "grep -c 22 MB", "grep -c 22 MB", td, "grep -c ERROR big23m.txt", "(Select-String -SimpleMatch 'ERROR' big23m.txt).Count", "30000"),
            ("find_3000", "find 3000 文件", "find 3k files", td, "find files_nested -type f | wc -l", "(Get-ChildItem -Recurse -File files_nested).Count", "3000"),
            ("git_log_50", "git log 50 条", "git log 50 commits", repo_dir, "git log -n 50 --oneline | wc -l", "(git log -n 50 --oneline).Count", "50"),
            ("jq_40k", "内置 jq 4 万行", "Built-in jq 40k NDJSON", td, "jq -c 'select(.score > 50) | {id, grp, score}' ndjson40k.jsonl | wc -l", None, "19600"),
        ]
        for cid, zh, en, work, sh_cmd, pw_cmd, exp in standby_specs:
            p_cwd = repo_posix if work == repo_dir else td_posix
            r_sb = bench_standby(fsh, sh_cmd, work, warmup=3, runs=args.startup_runs if cid == "echo" else args.runs)
            r_fl = bench_cmd([fsh, "-c", sh_cmd], work, args.warmup, args.runs)
            if cid != "jq_40k":
                r_gc = bench_cmd([gbash, "-c", sh_cmd], work, args.warmup, args.runs)
                r_gl = bench_cmd([gbash, "-lc", f"cd '{p_cwd}' && {sh_cmd}"], work, args.warmup, args.runs)
                r_pw = bench_cmd([pwsh, "-NoLogo", "-NoProfile", "-NonInteractive", "-Command", pw_cmd], work, args.warmup, args.runs)
            else:
                py_ref = """python -c 'import json; print(sum(1 for l in open("ndjson40k.jsonl") if (o:=json.loads(l))["score"]>50 and json.dumps({"id":o["id"],"grp":o["grp"],"score":o["score"]},separators=(",",":"))))'"""
                r_gc = bench_cmd([gbash, "-c", py_ref], work, args.warmup, args.runs)
                r_gl = bench_cmd([gbash, "-lc", f"cd '{p_cwd}' && {py_ref}"], work, args.warmup, args.runs)
                r_pw = bench_cmd(
                    [pwsh, "-NoLogo", "-NoProfile", "-NonInteractive", "-Command",
                     "(Get-Content ndjson40k.jsonl | ConvertFrom-Json | Where-Object { $_.score -gt 50 } | Select-Object id,grp,score).Count"],
                    work, 1, 3,
                )
                assert r_pw["out"].strip() == exp, f"pwsh jq_40k mismatch: {r_pw['out']!r}"
            assert r_sb["out"].strip() == exp, f"standby parity mismatch on {cid}: {r_sb['out']!r} != {exp!r}"
            row = {
                "id": cid, "zh": zh, "en": en,
                "standby_ms": r_sb["median_ms"],
                "standby_min_ms": r_sb["min_ms"],
                "flash_sh_ms": r_fl["median_ms"],
                "gitbash_c_ms": r_gc["median_ms"],
                "gitbash_lc_ms": r_gl["median_ms"],
                "pwsh_ms": r_pw["median_ms"],
            }
            data["standby_compare"].append(row)
            print(
                f"  {cid:<12} standby={row['standby_ms']:>6.1f} (min {row['standby_min_ms']:>4.1f})  "
                f"cold={row['flash_sh_ms']:>6.1f}  gb-c={row['gitbash_c_ms']:>6.1f}  "
                f"gb-lc={row['gitbash_lc_ms']:>6.1f}  pwsh={row['pwsh_ms']:>7.1f}",
                flush=True,
            )

        out_p = Path(args.json_out)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        out_p.write_text(json.dumps(data, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        print(f"\nSaved full benchmark results to {out_p}")
    finally:
        shutil.rmtree(td, ignore_errors=True)


if __name__ == "__main__":
    main()
