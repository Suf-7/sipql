"""The measurements in the README.

    python scripts/measure.py data/lake

1. Bytes read by each example query as the skipping rules are switched on one by one.
2. Time against DuckDB on one thread. Both have the files in the operating system's cache.
"""

import re
import statistics
import sys
import time
from pathlib import Path

import duckdb
from deltalake import DeltaTable

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "tests"))
from harness import Sip, difference  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
LAKE = Path(sys.argv[1] if len(sys.argv) > 1 else ROOT / "data" / "lake")
SKIPPING = ["file_skipping", "row_group_skipping", "page_skipping", "late_materialization", "join_filters"]

SELECTIVE = {
    "Trips in one 20 second window": """select pickup_at, distance_mi, fare from trips
        where pickup_at between '2025-01-05 00:00:00' and '2025-01-05 00:00:20'""",
    "One day of JFK pickups, through a join": """select count(*), avg(tip) from trips join zones on pickup_zone = zone_id
        where zone = 'JFK Airport' and pickup_at >= '2025-01-10' and pickup_at < '2025-01-11'""",
    "Fares of exactly $123.40": "select pickup_at, distance_mi, tip, tolls from trips where fare = 123.4",
    "Newark Airport pickups, all 18 months": """select count(*), avg(fare), avg(tip), avg(distance_mi) from trips
        join zones on pickup_zone = zone_id where zone = 'Newark Airport'""",
    "Lahore smog, clustered by city": """select date_trunc('month', observed_at) m, avg(pm2_5) from air_quality
        where city = 'Lahore' group by 1""",
}
HEAVY = {
    "Count by zone": "select pickup_zone, count(*) from trips group by 1",
    "Trips per hour of the week": "select dayofweek(pickup_at), hour(pickup_at), count(*) from trips group by 1, 2",
    "Fares over $50": "select count(*), avg(tip) from trips where fare > 50",
    "Average fare by borough, with a join": """select borough, avg(fare), count(*) from trips join zones on pickup_zone = zone_id
        group by 1""",
}


def mb(n):
    return f"{n / 1e6:.2f}" if n < 1e7 else f"{n / 1e6:.0f}"


def main():
    sip = Sip(LAKE)
    print("Bytes read (MB), adding one rule at a time from left to right\n")
    print("| Query | none | + " + " | + ".join(s.replace("_", " ") for s in SKIPPING) + " |")
    print("|---|" + "---:|" * (len(SKIPPING) + 1))
    for name, sql in SELECTIVE.items():
        cells = []
        rows = None
        for n in range(len(SKIPPING) + 1):
            r = sip.query(sql, options={s: i < n for i, s in enumerate(SKIPPING)})
            assert "error" not in r, r
            assert rows is None or difference(r["rows"], rows) is None
            rows = r["rows"]
            cells.append(mb(r["bytes_read"]))
        print(f"| {name} | " + " | ".join(cells) + " |", flush=True)

    db = duckdb.connect()
    db.execute("set threads = 1")
    for t in ("trips", "zones"):
        files = [p.replace("\\", "/") for p in DeltaTable((LAKE / t).as_posix()).file_uris()]
        files = [re.sub(r"^file://+(?=[A-Za-z]:)", "", f) for f in files]
        db.execute(f"create view {t} as select * from read_parquet({files})")
    print(f"\nTime in ms, one thread, median of 3, DuckDB {duckdb.__version__}\n")
    print("| Query | SipQL | DuckDB |\n|---|---:|---:|")
    for name, sql in HEAVY.items():
        ours, theirs = [], []
        for _ in range(3):
            r = sip.query(sql, cold=True)
            ours.append(r["ms"])
            t = time.perf_counter()
            want = db.execute(sql).fetchall()
            theirs.append((time.perf_counter() - t) * 1000)
        assert difference(r["rows"], want) is None, name
        print(f"| {name} | {statistics.median(ours):,.0f} | {statistics.median(theirs):,.0f} |", flush=True)
    sip.close()


if __name__ == "__main__":
    main()
