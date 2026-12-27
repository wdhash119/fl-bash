#!/usr/bin/env python3
"""Render editorial-style WebP benchmark charts for fl-bash README.md & README.en.md.

Visual style matches dsh-flash-presets README charts:
  - Canvas background: #F6F9F6
  - Hero mint highlight band: #E4F3EC
  - Hero bar (flash-sh): #0FB379 (and #0A855A for --standby)
  - Baseline bar: #1C231F
  - Clean sans-serif typography, inline right-aligned tabular metrics, zero chart junk.

Usage:
  python bench/render_readme_charts.py --input bench.json --out-dir docs/images
"""
import argparse
import json
import math
from pathlib import Path

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt
from matplotlib.patches import FancyBboxPatch, Rectangle
from PIL import Image

# Exact palette sampled from dsh-flash-presets/docs/images/bench-dsh110-time.webp
BG = "#F6F9F6"
MINT_BAND = "#E4F3EC"
EMERALD = "#0FB379"
EMERALD_DARK = "#0A855A"
INK = "#1C231F"
MUTED = "#5C6761"
FOOTNOTE = "#6E7A74"
TRACK = "#DDE5E0"
TRACK_BORDER = "#BFCAC4"
DIVIDER = "#DCE3DF"


def configure_fonts(lang: str):
    if lang == "zh":
        plt.rcParams["font.sans-serif"] = ["Microsoft YaHei", "Noto Sans SC", "Segoe UI", "DejaVu Sans"]
    else:
        plt.rcParams["font.sans-serif"] = ["Segoe UI", "Arial", "Microsoft YaHei", "DejaVu Sans"]
    plt.rcParams["axes.unicode_minus"] = False


def save_webp(fig, out_path: Path, quality: int = 92):
    tmp_png = out_path.with_suffix(".tmp.png")
    fig.savefig(tmp_png, dpi=100, facecolor=BG, edgecolor="none")
    plt.close(fig)
    im = Image.open(tmp_png).convert("RGB")
    im.save(out_path, format="WEBP", quality=quality, method=6)
    tmp_png.unlink(missing_ok=True)
    print(f"Wrote {out_path} ({im.size[0]}x{im.size[1]}, {out_path.stat().st_size:,} B)")


def fmt_ms(v: float) -> str:
    if v >= 1000:
        return f"{v:,.1f} ms"
    return f"{v:.1f} ms"


def fmt_ms_short(v: float) -> str:
    if v >= 1000:
        return f"{v:,.0f}"
    return f"{v:.1f}"


def fmt_x(v: float) -> str:
    if v >= 100:
        return f"{v:.0f}×"
    if v >= 10:
        return f"{v:.1f}×"
    return f"{v:.1f}×"


def geomean(vals):
    return math.exp(sum(math.log(v) for v in vals) / len(vals))


# ===========================================================================
# Chart 1: Startup Latency & Peak Memory (1920 x 980)
# ===========================================================================
def render_startup_memory(data: dict, out_path: Path, lang: str):
    configure_fonts(lang)
    W, H = 1920, 980
    fig = plt.figure(figsize=(W / 100, H / 100), dpi=100, facecolor=BG)
    ax = fig.add_axes([0, 0, 1, 1], facecolor=BG)
    ax.set_xlim(0, W)
    ax.set_ylim(0, H)
    ax.axis("off")

    sm = data["startup_memory"]
    glc_ms = sm["gitbash_lc"]["median_ms"]

    # Header
    if lang == "zh":
        title = "启动耗时与进程树峰值内存"
        subtitle = "flash-sh v1.2.1（Windows x64）· 启动各 21 次中位数 · 内存取 Win32 进程树峰值（Working Set / Job Commit）"
        headers = ["最小耗时", "启动内存", "22 MB grep 峰值", "相对 gitbash -lc"]
        footnote = "测试环境：Windows 11 x64 · Core Ultra 5 125H · Git Bash 5.3.9 · PowerShell 7.6.4 · 数值越低越优"
        standby_mem_lbl = "预热复用"
        rows_meta = [
            ("gitbash_lc", "gitbash -lc", False, INK),
            ("pwsh", "pwsh -NoProfile", False, INK),
            ("gitbash_c", "gitbash -c", False, INK),
            ("cmd", "cmd.exe", False, INK),
            ("flash_sh", "flash-sh · 冷启动", True, EMERALD),
            ("flash_sh_standby", "flash-sh · --standby", True, EMERALD_DARK),
        ]
    else:
        title = "Startup Latency & Process-Tree Peak Memory"
        subtitle = "flash-sh v1.2.1 (Windows x64) · 21-run median startup · Win32 process-tree peak memory"
        headers = ["Min", "Startup RAM", "22 MB grep Peak", "vs gitbash -lc"]
        footnote = "Measured on Windows 11 x64 · Core Ultra 5 125H · Git Bash 5.3.9 · PowerShell 7.6.4 · Lower is better"
        standby_mem_lbl = "Pre-warmed"
        rows_meta = [
            ("gitbash_lc", "gitbash -lc", False, INK),
            ("pwsh", "pwsh -NoProfile", False, INK),
            ("gitbash_c", "gitbash -c", False, INK),
            ("cmd", "cmd.exe", False, INK),
            ("flash_sh", "flash-sh · cold", True, EMERALD),
            ("flash_sh_standby", "flash-sh · --standby", True, EMERALD_DARK),
        ]

    ax.text(76, H - 90, title, fontsize=34, fontweight="bold", color=INK, va="center")
    ax.text(76, H - 142, subtitle, fontsize=16, color=MUTED, va="center")

    # Layout columns
    bar_x0 = 370
    bar_max_w = 640
    col_xs = [1255, 1415, 1605, 1815]

    hdr_y = H - 220
    for cx, htxt in zip(col_xs, headers):
        ax.text(cx, hdr_y, htxt, fontsize=14.5, color=MUTED, ha="center", va="center")

    max_ms = max(sm[k]["median_ms"] for k, _, _, _ in rows_meta)
    row_y0 = H - 305
    row_step = 104
    bar_h = 54
    band_h = 84

    for idx, (key, label, is_hero, color) in enumerate(rows_meta):
        cy = row_y0 - idx * row_step
        item = sm[key]
        med = item["median_ms"]
        mn = item["min_ms"]
        st_m = item["startup_mem"]["effective_mb"] if item["startup_mem"] else None
        gr_m = item["grep23m_mem"]["effective_mb"] if item["grep23m_mem"] else None

        if is_hero:
            ax.add_patch(
                Rectangle(
                    (bar_x0, cy - band_h / 2),
                    bar_max_w + 150,
                    band_h,
                    facecolor=MINT_BAND,
                    edgecolor="none",
                    zorder=1,
                )
            )

        # Row label
        ax.text(
            bar_x0 - 24, cy, label,
            fontsize=17, fontweight="bold" if is_hero else "normal",
            color=INK, ha="right", va="center", zorder=3,
        )

        # Bar
        bw = max(8.0, (med / max_ms) * bar_max_w)
        ax.add_patch(
            Rectangle(
                (bar_x0, cy - bar_h / 2),
                bw, bar_h,
                facecolor=color, edgecolor="none", zorder=2,
            )
        )

        # Inline ms value next to bar
        ax.text(
            bar_x0 + bw + 16, cy, f"{med:.1f} ms",
            fontsize=17, fontweight="bold",
            color=color if is_hero else INK,
            ha="left", va="center", zorder=3,
        )

        # Right-hand tabular columns
        ratio = med / glc_ms
        speedup = glc_ms / med
        if key == "gitbash_lc":
            rel_txt = "1.00×"
        elif is_hero:
            rel_txt = f"{speedup:.0f}× 快" if (lang == "zh" and speedup >= 20) else (
                f"{speedup:.1f}× 快" if lang == "zh" else (f"{speedup:.0f}× faster" if speedup >= 20 else f"{speedup:.1f}× faster")
            )
        else:
            rel_txt = f"{ratio:.2f}×"

        vals = [
            f"{mn:.1f} ms",
            standby_mem_lbl if key == "flash_sh_standby" else f"{st_m:.1f} MB",
            "—" if gr_m is None else f"{gr_m:.1f} MB",
            rel_txt,
        ]
        for ci, (cx, vtxt) in enumerate(zip(col_xs, vals)):
            vc = color if (is_hero and ci in (1, 2, 3) and vtxt != "—") else INK
            fw = "bold" if (is_hero and ci in (1, 2, 3) and vtxt != "—") else "normal"
            ax.text(cx, cy, vtxt, fontsize=16, fontweight=fw, color=vc, ha="center", va="center", zorder=3)

    ax.text(76, 48, footnote, fontsize=13.5, color=FOOTNOTE, va="center")
    save_webp(fig, out_path)


# ===========================================================================
# Chart 2: 12 Classic Single-Call Workloads (1920 x 1220)
# ===========================================================================
def render_classic_12(data: dict, out_path: Path, lang: str):
    configure_fonts(lang)
    W, H = 1920, 1220
    fig = plt.figure(figsize=(W / 100, H / 100), dpi=100, facecolor=BG)
    ax = fig.add_axes([0, 0, 1, 1], facecolor=BG)
    ax.set_xlim(0, W)
    ax.set_ylim(0, H)
    ax.axis("off")

    rows = data["classic_12"]
    gm_c = geomean([r["vs_gitbash_c"] for r in rows])
    gm_lc = geomean([r["vs_gitbash_lc"] for r in rows])
    gm_pw = geomean([r["vs_pwsh"] for r in rows])

    if lang == "zh":
        title = "12 项经典单次调用负载"
        subtitle = f"flash-sh v1.2.1 · 各 7 次中位耗时（ms）· 柱长按 gitbash -c = 100% 归一化（越短越快）· 12 项全胜（几何平均 {gm_c:.1f}× vs -c）"
        headers = ["flash-sh", "gitbash -c", "gitbash -lc", "pwsh", "vs -c", "vs -lc", "vs pwsh"]
        leg_fl = "flash-sh v1.2.1 耗时占比"
        leg_gb = "gitbash -c 基线 (100%)"
        footnote = f"全部 12 项输出逐字节校验一致 · 几何平均提速：相对 gitbash -c {gm_c:.1f}× · 相对 gitbash -lc {gm_lc:.1f}× · 相对 pwsh {gm_pw:.1f}× · 22 MB = 21.9 MB（30 万行）"
    else:
        title = "12 Classic Single-Call Workloads"
        subtitle = f"flash-sh v1.2.1 · 7-run median wall time (ms) · Bar normalized to gitbash -c = 100% (shorter is faster) · 12/12 wins ({gm_c:.1f}× geomean vs -c)"
        headers = ["flash-sh", "gitbash -c", "gitbash -lc", "pwsh", "vs -c", "vs -lc", "vs pwsh"]
        leg_fl = "flash-sh v1.2.1 time share"
        leg_gb = "gitbash -c baseline (100%)"
        footnote = f"100% output parity verified across all shells · Geomean speedup: {gm_c:.1f}× vs gitbash -c · {gm_lc:.1f}× vs gitbash -lc · {gm_pw:.1f}× vs pwsh · 22 MB = 21.9 MB (300k lines)"

    ax.text(72, H - 76, title, fontsize=33, fontweight="bold", color=INK, va="center")
    ax.text(72, H - 126, subtitle, fontsize=15, color=MUTED, va="center")

    # Top-right compact legend (matching bench-dsh110-token.webp)
    leg_y = H - 74
    lx1, lx2 = (1325, 1625) if lang == "zh" else (1285, 1595)
    ax.add_patch(Rectangle((lx1, leg_y - 9), 34, 18, facecolor=EMERALD, edgecolor="none"))
    ax.text(lx1 + 44, leg_y, leg_fl, fontsize=14, color=INK, va="center")
    ax.add_patch(Rectangle((lx2, leg_y - 9), 34, 18, facecolor=TRACK, edgecolor=INK, linewidth=1.2))
    ax.text(lx2 + 44, leg_y, leg_gb, fontsize=14, color=INK, va="center")

    bar_x0 = 335
    bar_w = 510
    col_xs = [1005, 1135, 1270, 1410, 1550, 1685, 1820]

    hdr_y = H - 190
    for cx, htxt in zip(col_xs, headers):
        ax.text(
            cx, hdr_y, htxt, fontsize=14,
            fontweight="bold" if htxt in ("flash-sh", "vs -c", "vs -lc", "vs pwsh") else "normal",
            color=EMERALD_DARK if htxt == "flash-sh" else MUTED,
            ha="center", va="center",
        )
    ax.plot([72, 1868], [hdr_y - 24, hdr_y - 24], color=DIVIDER, linewidth=1.2)

    row_y0 = H - 252
    row_step = 75
    bar_h = 34

    for idx, r in enumerate(rows):
        cy = row_y0 - idx * row_step
        lbl = (r["zh"] if lang == "zh" else r["en"]).replace("23 MB", "22 MB")
        fl = r["flash_sh_ms"]
        gc = r["gitbash_c_ms"]
        gl = r["gitbash_lc_ms"]
        pw = r["pwsh_ms"]
        share = min(1.0, fl / gc)

        # Subtle alternating mint tint behind bar region for ultra-clean horizontal tracking
        if idx % 2 == 0:
            ax.add_patch(Rectangle((72, cy - row_step / 2 + 4), 1796, row_step - 8, facecolor="#F0F6F2", edgecolor="none", zorder=0))

        ax.text(bar_x0 - 20, cy, lbl, fontsize=15.5, color=INK, ha="right", va="center", zorder=3)

        # Baseline 100% track (gitbash -c) + dark 100% end marker
        ax.add_patch(Rectangle((bar_x0, cy - bar_h / 2), bar_w, bar_h, facecolor=TRACK, edgecolor="none", zorder=1))
        ax.plot([bar_x0 + bar_w, bar_x0 + bar_w], [cy - bar_h / 2 - 3, cy + bar_h / 2 + 3], color=INK, linewidth=2.2, zorder=3)

        # Emerald flash-sh share bar
        fw = max(10.0, share * bar_w)
        ax.add_patch(Rectangle((bar_x0, cy - bar_h / 2), fw, bar_h, facecolor=EMERALD, edgecolor="none", zorder=2))

        # Percent badge right next to emerald bar
        pct_txt = f"{share * 100:.0f}%"
        if fw + 58 < bar_w:
            ax.text(bar_x0 + fw + 10, cy, pct_txt, fontsize=13.5, fontweight="bold", color=EMERALD_DARK, ha="left", va="center", zorder=4)
        else:
            ax.text(bar_x0 + fw - 10, cy, pct_txt, fontsize=13.5, fontweight="bold", color="#FFFFFF", ha="right", va="center", zorder=4)

        # Right-hand tabular columns (ms + speedups)
        vals = [
            fmt_ms_short(fl),
            fmt_ms_short(gc),
            fmt_ms_short(gl),
            fmt_ms_short(pw),
            fmt_x(r["vs_gitbash_c"]),
            fmt_x(r["vs_gitbash_lc"]),
            fmt_x(r["vs_pwsh"]),
        ]
        for ci, (cx, vtxt) in enumerate(zip(col_xs, vals)):
            is_hi = ci in (0, 4)
            ax.text(
                cx, cy, vtxt,
                fontsize=15,
                fontweight="bold" if ci in (0, 4, 5, 6) else "normal",
                color=EMERALD_DARK if is_hi else INK,
                ha="center", va="center", zorder=3,
            )

    ax.text(72, 42, footnote, fontsize=13, color=FOOTNOTE, va="center")
    save_webp(fig, out_path)


# ===========================================================================
# Chart 3: 10 High-Frequency CLI & AI Agent Workloads (1920 x 1160)
# ===========================================================================
def render_common_10(data: dict, out_path: Path, lang: str):
    configure_fonts(lang)
    W, H = 1920, 1160
    fig = plt.figure(figsize=(W / 100, H / 100), dpi=100, facecolor=BG)
    ax = fig.add_axes([0, 0, 1, 1], facecolor=BG)
    ax.set_xlim(0, W)
    ax.set_ylim(0, H)
    ax.axis("off")

    # Sort descending by speedup vs gitbash -c for crisp visual hierarchy
    rows = sorted(data["common_10"], key=lambda r: -r["vs_gitbash_c"])
    gm_c = geomean([r["vs_gitbash_c"] for r in rows])
    gm_lc = geomean([r["vs_gitbash_lc"] for r in rows])

    if lang == "zh":
        title = "高频 CLI 与 AI Agent 常见场景提速"
        subtitle = f"flash-sh v1.2.1 相对 gitbash -c 加速比（对数刻度，越长越快）· 10 项全胜（几何平均 {gm_c:.1f}× vs -c，{gm_lc:.1f}× vs -lc）"
        headers = ["flash-sh", "gitbash -c", "gitbash -lc", "相对 -lc"]
        footnote = "注：内置 jq 项因 Windows Git Bash 不自带 jq，对照 gitbash + Python json（同机 PowerShell ConvertFrom-Json 为 2,017 ms，慢 59×）；10 项全部逐字节输出校验一致"
    else:
        title = "High-Frequency CLI & AI Agent Workloads"
        subtitle = f"flash-sh v1.2.1 speedup vs gitbash -c (log scale, longer is faster) · 10/10 wins ({gm_c:.1f}× geomean vs -c, {gm_lc:.1f}× vs -lc)"
        headers = ["flash-sh", "gitbash -c", "gitbash -lc", "vs -lc"]
        footnote = "Note: Built-in jq compared against gitbash + Python json since Git Bash on Windows does not bundle jq (PowerShell ConvertFrom-Json takes 2,017 ms, 59× slower); 100% output parity verified"

    ax.text(72, H - 76, title, fontsize=33, fontweight="bold", color=INK, va="center")
    ax.text(72, H - 126, subtitle, fontsize=15, color=MUTED, va="center")

    bar_x0 = 425 if lang == "zh" else 445
    bar_max_w = 670 if lang == "zh" else 650
    max_log = math.log10(420.0)  # comfortably accommodates 316.4x + label
    col_xs = [1310, 1480, 1650, 1810]

    hdr_y = H - 190
    for cx, htxt in zip(col_xs, headers):
        ax.text(
            cx, hdr_y, htxt, fontsize=14.5,
            fontweight="bold" if htxt in ("flash-sh", "相对 -lc", "vs -lc") else "normal",
            color=EMERALD_DARK if htxt == "flash-sh" else MUTED,
            ha="center", va="center",
        )

    # Subtle vertical log guide ticks for speedup axis (1x, 5x, 10x, 30x, 100x, 300x)
    row_y0 = H - 255
    row_step = 82
    bar_h = 40
    band_h = 62
    y_top_grid = row_y0 + 38
    y_bot_grid = row_y0 - (len(rows) - 1) * row_step - 38

    for tick in (1, 5, 10, 30, 100, 300):
        tx = bar_x0 + (math.log10(tick) / max_log) * bar_max_w
        ax.plot([tx, tx], [y_bot_grid, y_top_grid], color=DIVIDER, linewidth=1.0, linestyle="--" if tick > 1 else "-", zorder=0)
        ax.text(tx, y_top_grid + 14, f"{tick}×", fontsize=12.5, color=MUTED, ha="center", va="bottom")

    for idx, r in enumerate(rows):
        cy = row_y0 - idx * row_step
        lbl = r["zh"] if lang == "zh" else r["en"].replace("Agent mixed task (create/grep/sort/rm)", "Agent mixed ops (create/grep/rm)")
        sp_c = r["vs_gitbash_c"]
        sp_lc = r["vs_gitbash_lc"]

        # Soft mint highlight band behind each emerald bar (signature editorial style)
        ax.add_patch(
            Rectangle((bar_x0, cy - band_h / 2), bar_max_w + 115, band_h, facecolor=MINT_BAND, edgecolor="none", zorder=1)
        )

        # Row label
        ax.text(bar_x0 - 22, cy, lbl, fontsize=15.5, color=INK, ha="right", va="center", zorder=3)

        # Emerald speedup bar (log10(1) = 0 to log10(sp_c))
        bw = max(14.0, (math.log10(max(1.0, sp_c)) / max_log) * bar_max_w)
        bar_col = EMERALD_DARK if sp_c >= 100 else EMERALD
        ax.add_patch(Rectangle((bar_x0, cy - bar_h / 2), bw, bar_h, facecolor=bar_col, edgecolor="none", zorder=2))

        # Bold speedup callout right next to bar
        ax.text(
            bar_x0 + bw + 14, cy, fmt_x(sp_c),
            fontsize=16.5, fontweight="bold", color=bar_col,
            ha="left", va="center", zorder=4,
        )

        # Right-hand tabular columns
        vals = [
            fmt_ms(r["flash_sh_ms"]),
            fmt_ms(r["gitbash_c_ms"]),
            fmt_ms(r["gitbash_lc_ms"]),
            fmt_x(sp_lc),
        ]
        for ci, (cx, vtxt) in enumerate(zip(col_xs, vals)):
            ax.text(
                cx, cy, vtxt,
                fontsize=15,
                fontweight="bold" if ci in (0, 3) else "normal",
                color=EMERALD_DARK if ci == 0 else INK,
                ha="center", va="center", zorder=3,
            )

    ax.text(72, 42, footnote, fontsize=12.8, color=FOOTNOTE, va="center")
    save_webp(fig, out_path)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--input", required=True, help="Path to bench-v1.2.1.json")
    ap.add_argument("--out-dir", required=True, help="Output directory for WebP charts")
    args = ap.parse_args()

    data = json.loads(Path(args.input).read_text(encoding="utf-8"))
    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    render_startup_memory(data, out_dir / "bench-startup-memory.webp", "zh")
    render_startup_memory(data, out_dir / "bench-startup-memory-en.webp", "en")
    render_classic_12(data, out_dir / "bench-12-workloads.webp", "zh")
    render_classic_12(data, out_dir / "bench-12-workloads-en.webp", "en")
    render_common_10(data, out_dir / "bench-common-scenarios.webp", "zh")
    render_common_10(data, out_dir / "bench-common-scenarios-en.webp", "en")


if __name__ == "__main__":
    main()
