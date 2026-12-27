"""Shared helpers: run queries through the SipQL CLI and compare them with DuckDB."""

import datetime as dt
import decimal
import json
import math
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OPTIONS = [
    "filter_pushdown", "column_pruning", "file_skipping", "row_group_skipping", "page_skipping",
    "late_materialization", "join_filters", "limit_pushdown", "metadata_answers",
]


def binary():
    for name in ("sipql.exe", "sipql"):
        p = ROOT / "target" / "release" / name
        if p.exists():
            return str(p)
    raise SystemExit("Build the CLI first: cargo build --release")


class Sip:
    def __init__(self, lake):
        self.p = subprocess.Popen(
            [binary(), str(lake), "--batch"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, encoding="utf-8"
        )

    def query(self, sql, **kw):
        self.p.stdin.write(json.dumps({"sql": sql, **kw}) + "\n")
        self.p.stdin.flush()
        line = self.p.stdout.readline()
        if not line:
            raise RuntimeError(f"SipQL crashed on: {sql}")
        return json.loads(line)

    def close(self):
        self.p.stdin.close()
        self.p.wait()


def norm(v):
    """One spelling per value, whichever engine it came from."""
    if isinstance(v, bool) or v is None:
        return v
    if isinstance(v, decimal.Decimal):
        return float(v)
    if isinstance(v, float) and math.isnan(v):
        return "NaN"
    if isinstance(v, dt.datetime):
        v = v.isoformat(sep=" ")
        if "." in v:
            v = v.rstrip("0")
    elif isinstance(v, dt.date):
        v = v.isoformat()
    if isinstance(v, str) and v.endswith(" 00:00:00"):
        v = v[:-9]
    return v


def close(a, b):
    if a == b:
        return True
    if isinstance(a, (int, float)) and isinstance(b, (int, float)) and not isinstance(a, bool) and not isinstance(b, bool):
        return math.isclose(a, b, rel_tol=1e-9, abs_tol=1e-6)
    return False


def sort_key(row):
    # Exact values first, so that rounding noise in floats cannot change the order.
    exact = [str(v) for v in row if not isinstance(v, float)]
    return exact, [float(f"{v:.9g}") if isinstance(v, float) else 0.0 for v in row]


def difference(ours, theirs, ordered=False):
    """None if the results match, otherwise a short description."""
    a = [[norm(v) for v in r] for r in ours]
    b = [[norm(v) for v in r] for r in theirs]
    if len(a) != len(b):
        return f"{len(a)} rows, expected {len(b)}"
    if not ordered:
        a.sort(key=sort_key)
        b.sort(key=sort_key)
    for i, (x, y) in enumerate(zip(a, b)):
        if len(x) != len(y) or not all(close(p, q) for p, q in zip(x, y)):
            return f"row {i}: {x}, expected {y}"
    return None
