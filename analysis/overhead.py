"""E8: ds3sm's own overhead, from the `overhead` table of one or more runs.

ds3sm logs running totals every 10 s: its own CPU time (user, kernel) and
memory, the whole system's CPU time (idle, kernel, user), Packet Monitor's
packet events, and whether the relay header reader was on. Between two
consecutive samples this gives:

- ds3sm CPU, as a percentage of one core (100 = one core fully busy);
- system busy share (all cores, everything running: the game, Steam, Windows,
  and the kernel-side cost of ds3sm's traces, Packet Monitor included);
- ds3sm working set and private bytes;
- Packet Monitor packet events per second.

Intervals are grouped by condition: the run's label, or the header reader's
state (`on`/`off`) if `--by header`. A baseline with no ds3sm running comes
from a Windows `typeperf` CSV of "\\Processor(_Total)\\% Processor Time"
(`--baseline file.csv`).

Usage:  python -I analysis/overhead.py runs/<a>.sqlite runs/<b>.sqlite [--baseline runs/e8_base.csv] [--by header]
"""

from __future__ import annotations

import argparse
import csv
import sqlite3
import statistics
import sys
from pathlib import Path


def pct(xs: list[float], q: float) -> float | None:
    if not xs:
        return None
    s = sorted(xs)
    return s[min(len(s) - 1, int(q * (len(s) - 1) + 0.5))]


def med(xs: list[float]) -> float | None:
    return statistics.median(xs) if xs else None


def intervals(path: str) -> tuple[str, list[dict]]:
    """Per-interval rates from one run's overhead rows."""
    # Read-only: a mistyped path fails instead of creating an empty database.
    db = sqlite3.connect(Path(path).resolve().as_uri() + "?mode=ro", uri=True)
    try:
        label = (db.execute("SELECT value FROM meta WHERE key = 'label'").fetchone() or [""])[0] or path
        rows = db.execute(
            "SELECT t_ns, cpu_user_ms, cpu_kernel_ms, working_set, private_bytes, sys_idle_ms, sys_kernel_ms, "
            "sys_user_ms, pktmon_events, header_reading FROM overhead ORDER BY t_ns"
        ).fetchall()
    finally:
        db.close()
    out = []
    for a, b in zip(rows, rows[1:]):
        wall_ms = (b[0] - a[0]) / 1e6
        if wall_ms <= 0 or None in (a[1], a[2], b[1], b[2], a[5], b[5]):
            continue
        me_ms = (b[1] - a[1]) + (b[2] - a[2])
        idle, kern, user = b[5] - a[5], b[6] - a[6], b[7] - a[7]
        total = kern + user  # kernel time includes idle time on Windows
        out.append({
            "cpu_core_pct": 100.0 * me_ms / wall_ms,
            "sys_busy_pct": 100.0 * (1 - idle / total) if total > 0 else None,
            "cores": total / wall_ms if wall_ms > 0 else None,
            "working_set_mb": b[3] / 2**20 if b[3] is not None else None,
            "private_mb": b[4] / 2**20 if b[4] is not None else None,
            "pktmon_eps": (b[8] - a[8]) * 1000.0 / wall_ms if b[8] is not None and a[8] is not None else None,
            "header": b[9],
        })
    return label, out


def baseline(path: str) -> list[float]:
    """System busy % samples from a typeperf CSV (second column)."""
    xs = []
    with open(path, newline="", encoding="utf-8-sig") as f:
        r = csv.reader(f)
        next(r, None)
        for row in r:
            try:
                xs.append(float(row[1]))
            except (IndexError, ValueError):
                continue
    return xs


def summarise(groups: dict[str, list[dict]]) -> list[dict]:
    out = []
    for name, iv in groups.items():
        def col(k):
            return [x[k] for x in iv if x.get(k) is not None]
        out.append({
            "condition": name,
            "intervals": len(iv),
            "cpu_core_pct_med": med(col("cpu_core_pct")),
            "cpu_core_pct_p95": pct(col("cpu_core_pct"), 0.95),
            "sys_busy_pct_med": med(col("sys_busy_pct")),
            "working_set_mb_max": max(col("working_set_mb"), default=None),
            "private_mb_max": max(col("private_mb"), default=None),
            "pktmon_eps_med": med(col("pktmon_eps")),
            "cores": med(col("cores")),
        })
    return out


def _f(x, nd=2):
    return "-" if x is None else f"{x:.{nd}f}"


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("runs", nargs="+")
    ap.add_argument("--baseline", help="typeperf CSV of system CPU with no ds3sm running")
    ap.add_argument("--by", choices=["label", "header"], default="label")
    a = ap.parse_args(argv)
    groups: dict[str, list[dict]] = {}
    for path in a.runs:
        label, iv = intervals(path)
        for x in iv:
            key = label if a.by == "label" else f"header {x['header']}"
            groups.setdefault(key, []).append(x)
    print(f"{'condition':<28} {'n':>4} {'cpu%core':>9} {'p95':>6} {'sys busy%':>9} {'WS MB':>7} {'priv MB':>8} {'pktmon/s':>9}")
    for s in summarise(groups):
        print(f"{s['condition'][:28]:<28} {s['intervals']:>4} {_f(s['cpu_core_pct_med']):>9} {_f(s['cpu_core_pct_p95']):>6} "
              f"{_f(s['sys_busy_pct_med']):>9} {_f(s['working_set_mb_max'], 1):>7} {_f(s['private_mb_max'], 1):>8} "
              f"{_f(s['pktmon_eps_med'], 0):>9}")
    if a.baseline:
        xs = baseline(a.baseline)
        print(f"{'baseline (no ds3sm)':<28} {len(xs):>4} {'':>9} {'':>6} {_f(med(xs)):>9}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
