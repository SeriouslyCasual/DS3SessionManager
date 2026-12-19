"""Unit tests for overhead.py on a synthetic run database.

Run from the repo root:  python -I analysis/test_overhead.py
"""

import os
import sqlite3
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import overhead  # noqa: E402

S = 1_000_000_000


def make_run(path: str, label: str, header: str, me_ms_per_10s: float, pktmon_per_s: float) -> None:
    db = sqlite3.connect(path)
    db.executescript(
        "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);"
        "CREATE TABLE overhead (t_ns INTEGER, cpu_user_ms REAL, cpu_kernel_ms REAL, working_set INTEGER, "
        "private_bytes INTEGER, sys_idle_ms REAL, sys_kernel_ms REAL, sys_user_ms REAL, pktmon_events INTEGER, "
        "header_reading TEXT);"
    )
    db.execute("INSERT INTO meta VALUES ('label', ?)", (label,))
    # 8 cores, 25 % busy: per 10 s, 80,000 ms of core time, 60,000 idle.
    for i in range(7):
        db.execute(
            "INSERT INTO overhead VALUES (?,?,?,?,?,?,?,?,?,?)",
            (i * 10 * S, i * me_ms_per_10s * 0.75, i * me_ms_per_10s * 0.25, (20 + i) * 2**20, 12 * 2**20,
             i * 60_000.0, i * 70_000.0, i * 10_000.0, int(i * 10 * pktmon_per_s), header),
        )
    db.commit()
    db.close()


class OverheadTests(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.mkdtemp()

    def test_rates_from_running_totals(self):
        p = os.path.join(self.dir, "a.sqlite")
        make_run(p, "E8 on", "on", me_ms_per_10s=50.0, pktmon_per_s=300.0)
        label, iv = overhead.intervals(p)
        self.assertEqual(label, "E8 on")
        self.assertEqual(len(iv), 6)
        x = iv[0]
        self.assertAlmostEqual(x["cpu_core_pct"], 0.5)  # 50 ms per 10 s = 0.5 % of one core
        self.assertAlmostEqual(x["sys_busy_pct"], 25.0)
        self.assertAlmostEqual(x["cores"], 8.0)
        self.assertAlmostEqual(x["pktmon_eps"], 300.0)
        self.assertEqual(x["header"], "on")

    def test_groups_and_baseline(self):
        a, b = os.path.join(self.dir, "a.sqlite"), os.path.join(self.dir, "b.sqlite")
        make_run(a, "E8 on", "on", 50.0, 300.0)
        make_run(b, "E8 off", "off", 20.0, 0.0)
        groups = {}
        for path in (a, b):
            label, iv = overhead.intervals(path)
            groups[label] = iv
        s = {r["condition"]: r for r in overhead.summarise(groups)}
        self.assertAlmostEqual(s["E8 on"]["cpu_core_pct_med"], 0.5)
        self.assertAlmostEqual(s["E8 off"]["cpu_core_pct_med"], 0.2)
        self.assertAlmostEqual(s["E8 on"]["working_set_mb_max"], 26.0)
        base = os.path.join(self.dir, "base.csv")
        with open(base, "w", encoding="utf-8") as f:
            f.write('"(PDH-CSV 4.0)","\\\\PC\\Processor(_Total)\\% Processor Time"\n')
            f.write('"11/27/2026 10:00:00.000","24.5"\n"11/27/2026 10:00:10.000","25.5"\n"x"," "\n')
        self.assertEqual(overhead.baseline(base), [24.5, 25.5])

    def test_opened_read_only(self):
        # A mistyped path fails and leaves no empty database behind.
        missing = os.path.join(self.dir, "typo.sqlite")
        with self.assertRaises(sqlite3.OperationalError):
            overhead.intervals(missing)
        self.assertFalse(os.path.exists(missing))
        # A folder name with URI characters still opens the right file.
        odd = os.path.join(self.dir, "a#b %c")
        os.mkdir(odd)
        p = os.path.join(odd, "r.sqlite")
        make_run(p, "odd", "on", 50.0, 300.0)
        self.assertEqual(overhead.intervals(p)[0], "odd")


if __name__ == "__main__":
    unittest.main()
