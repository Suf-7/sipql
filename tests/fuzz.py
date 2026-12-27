"""Differential fuzzing against DuckDB.

Random queries run on both engines over the same files, which are written to be awkward:
tiny row groups, tiny pages, NULLs everywhere, clustered and random columns, several writers.
Every query then runs again with a random set of optimizer rules switched off. All three
answers must agree, so a rule that skips data it should not have skipped is caught even
where DuckDB and SipQL would otherwise share a blind spot.

Usage: python tests/fuzz.py [--queries 2000] [--seed 1] [--jobs 4]
"""

import argparse
import datetime as dt
import os
import random
import sys
import tempfile
import time
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from harness import OPTIONS, Sip, difference  # noqa: E402

WORDS = ["", "a", "ab", "abc", "b", "Brooklyn", "JFK Airport", "zürich", "لاہور", "x_y", "50%", "zz"]


def make_lake(root, seed):
    import pyarrow as pa
    import pyarrow.parquet as pq
    from deltalake import WriterProperties, write_deltalake

    r = random.Random(seed)
    n = 6000
    base = dt.datetime(2024, 12, 20)

    def maybe(v, p=0.1):
        return None if r.random() < p else v

    def rows(n, start):
        return pa.table({
            "id": pa.array(range(start, start + n), pa.int64()),
            "k": pa.array([maybe(r.randrange(40)) for _ in range(n)], pa.int32()),
            "grp": pa.array([maybe((start + i) // 700) for i in range(n)], pa.int64()),
            "x": pa.array([maybe(round(r.gauss(10, 25), 2)) for _ in range(n)], pa.float64()),
            "y": pa.array([maybe(r.choice([0.0, 0.5, 1.25, -3.0, 1e9])) for _ in range(n)], pa.float32()),
            "s": pa.array([maybe(r.choice(WORDS)) for _ in range(n)], pa.string()),
            "u": pa.array([maybe(f"id-{(start + i) // 3:05}") for i in range(n)], pa.string()),
            "b": pa.array([maybe(r.random() < 0.3) for _ in range(n)], pa.bool_()),
            "ts": pa.array([maybe(base + dt.timedelta(seconds=(start + i) * 191), 0.02) for i in range(n)], pa.timestamp("us")),
            "d": pa.array([maybe((base + dt.timedelta(days=r.randrange(60))).date()) for _ in range(n)], pa.date32()),
        })

    # A plain Parquet file with a random mix of format options.
    t = rows(n, 0)
    pq.write_table(
        t, root / "t.parquet",
        row_group_size=r.choice([500, 1300, n]),
        data_page_size=r.choice([200, 2000, 1 << 20]),
        max_rows_per_page=r.choice([50, 333, 20_000]),
        write_batch_size=r.choice([16, 100]),
        write_page_index=r.random() < 0.8,
        use_dictionary=r.choice([True, False, ["s", "k"]]),
        compression=r.choice(["snappy", "zstd", "gzip", "none", "lz4"]),
        data_page_version=r.choice(["1.0", "2.0"]),
    )
    # A Delta table with several files.
    props = WriterProperties(max_row_group_size=700, data_page_row_count_limit=100, write_batch_size=50, compression="ZSTD")
    delta = []
    for i in range(4):
        part = rows(1500, i * 1500)
        delta.append(part)
        write_deltalake(str(root / "f"), part, mode="append", writer_properties=props)
    dim = pa.table({
        "k": pa.array([*range(0, 50, 2), None, 7, 7], pa.int64()),
        "name": pa.array([maybe(r.choice(WORDS)) for _ in range(28)], pa.string()),
        "w": pa.array([maybe(r.uniform(-1, 1)) for _ in range(28)], pa.float64()),
    })
    pq.write_table(dim, root / "dim.parquet")
    return {"t": t, "f": pa.concat_tables(delta), "f1": pa.concat_tables(delta[:2]), "dim": dim}


class Gen:
    NUM = ["id", "k", "grp", "x", "y"]

    def __init__(self, r):
        self.r = r

    def pick(self, *options):
        return self.r.choice(options)

    def num(self, q, depth=0):
        r = self.r
        if depth > 2 or r.random() < 0.5:
            return f"{q}{r.choice(self.NUM)}"
        # Every option below is built before one is picked, so depth must rise on every path.
        a, b = self.num(q, depth + 1), self.num(q, depth + 1)
        return self.pick(
            f"({a} + {b})", f"({a} - {b})", f"({a} * {r.randint(-3, 9)})", f"({a} / nullif({b}, 0))",
            f"abs({a})", f"coalesce({a}, {r.randint(-5, 5)})", f"-{a}", f"round({q}x, {r.randint(0, 1)})", f"floor({q}x)",
            f"({q}id % {r.randint(2, 9)})", f"case when {self.pred(q, depth + 1)} then {a} else {b} end",
            f"greatest({a}, {b})", f"length({q}s)", f"{self.pick('hour', 'month', 'day', 'dayofweek', 'week', 'year')}({q}ts)",
            f"date_diff('{self.pick('hour', 'day', 'month', 'week')}', {q}d::timestamp, {q}ts)", f"cast({q}x as int)", f"({q}d - date '2025-01-01')",
        )

    def text(self, q):
        return self.pick(f"{q}s", f"{q}s", f"{q}u", f"upper({q}s)", f"substr({q}u, {self.r.randint(1, 5)}, 3)", f"{q}s || '-' || {q}u",
                         f"coalesce({q}s, 'none')", f"replace({q}s, 'a', 'oo')", f"dayname({q}ts)")

    def when(self, q):
        return self.pick(f"{q}ts", f"{q}d", f"date_trunc('{self.pick('day', 'month', 'week', 'hour', 'year')}', {q}ts)", f"{q}ts::date",
                         f"{q}ts + interval {self.r.randint(1, 40)} {self.pick('day', 'month', 'hour')}")

    def day(self):
        return (dt.date(2024, 12, 20) + dt.timedelta(days=self.r.randrange(20))).isoformat()

    def pred(self, q, depth=0):
        r = self.r
        op = self.pick("=", "<>", "<", "<=", ">", ">=")
        if depth < 2 and r.random() < 0.35:
            a, b = self.pred(q, depth + 1), self.pred(q, depth + 1)
            return self.pick(f"({a} and {b})", f"({a} or {b})", f"not ({a})", f"({a} and {b})")
        lo = r.randrange(6000)
        if depth > 2:
            return f"{q}id {op} {lo}"
        return self.pick(
            f"{q}id {op} {lo}", f"{q}id between {lo} and {lo + r.randrange(900)}", f"{q}grp {op} {r.randrange(9)}",
            f"{q}k in ({', '.join(str(r.randrange(45)) for _ in range(3))})", f"{q}k not in (1, 2, {self.pick('3', 'null')})",
            f"{q}x {op} {round(r.uniform(-60, 80), 2)}", f"{r.randint(-20, 60)} {op} {q}x", f"{q}y = {self.pick('0.5', '1.25', '0', '-3')}",
            f"{q}s {op} '{self.pick('a', 'ab', 'b', 'zz', 'JFK Airport')}'", f"{q}s like '{self.pick('a%', '%b%', '_b', 'J%t', '%', 'x%y')}'",
            f"{q}s not like 'a%'", f"{q}u {op} 'id-{r.randrange(2000):05}'", f"{q}u like 'id-0{r.randrange(3)}%'",
            f"{q}{self.pick('k', 'x', 's', 'b', 'ts', 'grp')} is {self.pick('', 'not ')}null", f"{q}b", f"not {q}b", f"{q}b is true",
            f"{q}ts {op} '{self.day()}'", f"{q}ts::date {op} date '{self.day()}'", f"{q}d {op} date '{self.day()}'",
            f"date_trunc('{self.pick('day', 'month')}', {q}ts) {op} timestamp '{self.pick(self.day(), '2025-01-01')}'",
            f"year({q}ts) {op} {self.pick(2024, 2025)}", f"{q}ts >= timestamp '{self.day()}' - interval 3 day",
            f"{self.num(q, depth + 1)} {op} {self.num(q, depth + 1)}", f"{q}id = {lo} or {q}id = {r.randrange(6000)}", f"{q}k = {q}grp", f"{q}id < 0",
        )

    def expr(self, q):
        return self.pick(self.num, self.num, self.text, self.when)(q)

    def agg(self, q):
        n = self.num(q, 1)
        f = self.pick(
            "count(*)", f"count({q}{self.pick('k', 's', 'x')})", f"sum({n})", f"avg({n})", f"min({self.expr(q)})", f"max({self.expr(q)})",
            f"count(distinct {self.pick(q + 'k', q + 's', q + 'grp', q + 'd')})", f"median({q}x)", f"stddev({q}x)", f"sum({q}k)",
            f"count(*) filter (where {self.pred(q, 1)})", f"min({q}s)", f"max({q}u)", f"quantile_cont({q}x, 0.9)", f"max({q}b::int)",
        )
        return f

    def query(self):
        """Returns (query for SipQL, query for DuckDB, whether row order matters)."""
        r = self.r
        kind = r.random()
        table = self.pick("t", "f", "f", "f version as of 1")
        q = ""
        frm = table
        if kind < 0.3:
            q = "a."
            frm = self.pick(
                f"{table} a join dim z on a.k = z.k", f"{table} a left join dim z on a.k = z.k", f"{table} a, dim z where a.k = z.k",
                f"dim z join {table} a on z.k = a.k and z.w > 0", f"{table} a join (select k, max(w) w, min(name) name from dim group by k) z on a.k = z.k",
                f"{table} a left join dim z on a.k = z.k and z.name > 'a'", f"{table} a join t z0 on a.id = z0.id join dim z on z0.k = z.k",
            )
        elif kind < 0.4:
            inner = self.pred("", 1)
            frm = f"(select *, k + 1 as k1 from {table} where {inner}) sub"
        elif kind < 0.45:
            frm = f"(select * from t where {self.pred('')} union all select * from f where {self.pred('')}) sub"
        conds = [self.pred(q) for _ in range(self.pick(0, 1, 1, 2))]
        if q and r.random() < 0.6:
            conds.append(self.pick("z.name like '%b%'", "z.w > 0.3", "z.k = 7", "z.name is null", "z.k in (2, 4, 6)", "a.id > z.k * 100", "z.w is not null"))
        where = ""
        if conds:
            where = (" and " if " where " in frm and not frm.startswith("(") else " where ") + " and ".join(conds)
        shape = r.random()
        ordered = False
        if shape < 0.45:
            keys = [self.pick(f"{q}k", f"{q}grp", f"{q}s", f"{q}b", self.when(q), f"{q}k % 3", *(["z.name"] if q else []))
                    for _ in range(self.pick(0, 1, 1, 2))]
            aggs = [self.agg(q) for _ in range(r.randint(1, 3))]
            cols = [f"{e} as c{i}" for i, e in enumerate(keys + aggs)]
            sql = f"select {', '.join(cols)} from {frm}{where}"
            if keys:
                sql += " group by " + ", ".join(str(i + 1) for i in range(len(keys)))
                if r.random() < 0.3:
                    sql += f" having {self.pick('count(*) > 20', f'min({q}id) < 3000', f'sum({q}x) > 0')}"
                if r.random() < 0.4:
                    sql += " order by " + ", ".join(f"{i + 1}{self.pick('', ' desc', ' nulls first')}" for i in range(len(keys)))
                    ordered = True
                    if r.random() < 0.5:
                        sql += f" limit {r.randint(0, 12)}"
        elif shape < 0.6:
            spec = f"partition by {self.pick(f'{q}grp', f'{q}k', f'{q}s, {q}b')}"
            # id is unique within a table, but joins can repeat it, so use functions that do not depend on ties.
            f = self.pick("rank()", "dense_rank()", f"sum({q}k)", "count(*)", f"max({q}x)", f"min({q}s)", f"avg({q}k)")
            over = f"{f} over ({spec} order by {q}id{self.pick('', ' desc')})"
            if "min(" not in f and r.random() < 0.3:
                over = f"{self.pick(f'sum({q}k)', 'count(*)', f'max({q}x)')} over ({spec})"
            inner = f"select {q}id as id, {q}grp as grp, {over} as w0 from {frm}{where}"
            sql = f"select * from ({inner}) o where {self.pick('w0 is not null', 'w0 = 1' if 'min(' not in f else 'w0 > ' + chr(39) + 'a' + chr(39), 'grp = 3', 'id < 900')}" if r.random() < 0.6 else inner
        else:
            distinct = r.random() < 0.15
            exprs = [self.expr(q) for _ in range(r.randint(1, 4))]
            cols = [f"{e} as c{i}" for i, e in enumerate(exprs)]
            sql = f"select {'distinct ' if distinct else ''}{', '.join(cols)} from {frm}{where}"
            if r.random() < 0.5:
                # Sorting by every column makes any prefix well defined.
                sql += " order by " + ", ".join(f"{i + 1}{self.pick('', ' desc', ' desc nulls first')}" for i in range(len(exprs)))
                ordered = True
                if r.random() < 0.7:
                    sql += f" limit {r.randint(1, 60)}" + (f" offset {r.randrange(50)}" if r.random() < 0.3 else "")
        return sql, sql.replace("f version as of 1", "f1"), ordered


def run(job):
    import duckdb

    seed, count, budget = job
    r = random.Random(seed)
    stats = {"queries": 0, "rows": 0, "rejected": 0, "failures": [], "skipped_bytes": 0, "all_bytes": 0}
    end = time.time() + budget
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        root = Path(tmp)
        tables = make_lake(root, seed)
        db = duckdb.connect()
        db.execute("set threads = 1")
        for name, t in tables.items():
            db.register(f"_{name}", t)
            # SipQL computes in 64 bits. DuckDB would keep FLOAT columns in 32.
            wide = " replace (y::double as y)" if "y" in t.column_names else ""
            db.execute(f"create table {name} as select *{wide} from _{name}")
        sip = Sip(root)
        gen = Gen(r)
        while stats["queries"] < count and time.time() < end:
            sql, duck, ordered = gen.query()
            try:
                want = db.execute(duck).fetchall()
            except duckdb.Error:
                stats["rejected"] += 1
                continue
            stats["queries"] += 1
            stats["rows"] += len(want)
            off = {o: False for o in r.sample(OPTIONS, r.randint(1, len(OPTIONS)))}
            for options in ({}, off):
                got = sip.query(sql, options=options)
                bad = got.get("error") or difference(got["rows"], want, ordered)
                if bad:
                    stats["failures"].append((seed, sql, sorted(options), bad))
                    break
        sip.close()
    return stats


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--queries", type=int, default=2000)
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--jobs", type=int, default=min(4, os.cpu_count() or 1))
    ap.add_argument("--seconds", type=float, default=600, help="stop after this long")
    a = ap.parse_args()
    # Each batch gets its own files, so more batches means more file layouts.
    per = 100
    jobs = [(a.seed * 100_000 + i, per, a.seconds) for i in range(max(1, a.queries // per))]
    start = time.time()
    total, rows, rejected, failures = 0, 0, 0, []
    with ProcessPoolExecutor(a.jobs) as pool:
        for s in pool.map(run, jobs):
            total += s["queries"]
            rows += s["rows"]
            rejected += s["rejected"]
            failures += s["failures"]
    for seed, sql, options, why in failures[:15]:
        print(f"\nseed {seed}, off: {', '.join(options) or 'nothing'}\n  {sql}\n  {why[:600]}")
    print(f"\n{total} queries over {len(jobs)} file layouts, {rows:,} rows compared, {len(failures)} mismatches, "
          f"{rejected} rejected by DuckDB, {time.time() - start:.0f} s")
    sys.exit(bool(failures))


if __name__ == "__main__":
    main()
