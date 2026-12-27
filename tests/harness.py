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


def number(v):
    return isinstance(v, (int, float)) and not isinstance(v, bool)


def close(a, b):
    if a == b:
        return True
    return number(a) and number(b) and math.isclose(a, b, rel_tol=1e-11, abs_tol=1e-6)


def same(x, y):
    return len(x) == len(y) and all(close(p, q) for p, q in zip(x, y))


def unmatched(ours, theirs):
    """Pair every row with a different row of the other side. Returns the first without a partner.

    Sorting both sides and comparing line by line is not enough: rounding noise in one number
    can change the order, and rounding before sorting makes ties between rows that differ.
    """
    groups = {}
    for row in theirs:
        groups.setdefault(tuple(None if number(v) else str(v) for v in row), []).append(row)
    numbers = lambda row: [v for v in row if number(v)]  # noqa: E731
    for rows in groups.values():
        rows.sort(key=numbers, reverse=True)
    for row in sorted(ours, key=numbers):
        rows = groups.get(tuple(None if number(v) else str(v) for v in row), [])
        # The partner is nearly always the last one left.
        at = next((i for i in range(len(rows) - 1, -1, -1) if same(row, rows[i])), None)
        if at is None:
            return row, rows[-1] if rows else "no such row"
        del rows[at]
    return None


def difference(ours, theirs, ordered=False):
    """None if the results match, otherwise a short description."""
    a = [[norm(v) for v in r] for r in ours]
    b = [[norm(v) for v in r] for r in theirs]
    if len(a) != len(b):
        return f"{len(a)} rows, expected {len(b)}"
    if ordered:
        bad = next(((x, y) for x, y in zip(a, b) if not same(x, y)), None)
    else:
        bad = unmatched(a, b)
    return f"{bad[0]}, expected {bad[1]}" if bad else None


if __name__ == "__main__":
    # The comparison is what every other test rests on, so check that it can fail.
    assert difference([[1e9 + 2], [1e9 + 5]], [[1e9 + 5], [1e9 + 2]]) is None
    assert difference([[1e9 + 2]], [[1e9 + 3]])
    assert difference([[1.0], [1.0]], [[1.0], [2.0]])
    assert difference([[0.1 + 0.2, "a"], [0.3, "b"]], [[0.3, "b"], [0.3, "a"]]) is None
    assert difference([[None]], [[0]])
