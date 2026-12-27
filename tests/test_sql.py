"""Behaviour that random queries do not pin down: messages, pruning, time travel."""

import datetime as dt

import pyarrow as pa
import pyarrow.parquet as pq
import pytest
from deltalake import ColumnProperties, WriterProperties, write_deltalake
from harness import Sip


@pytest.fixture(scope="module")
def sip(tmp_path_factory):
    root = tmp_path_factory.mktemp("lake")
    # Without dictionaries, bytes read depend on pages alone and are easy to reason about.
    plain = ColumnProperties(dictionary_enabled=False)
    props = WriterProperties(
        max_row_group_size=10_000, data_page_row_count_limit=1000, write_batch_size=500, default_column_properties=plain
    )
    for i in range(4):
        n = 40_000
        ids = range(i * n, (i + 1) * n)
        t = pa.table({
            "id": pa.array(ids, pa.int64()),
            "at": pa.array([dt.datetime(2025, 1 + i, 1) + dt.timedelta(seconds=k * 60) for k in range(n)], pa.timestamp("us")),
            "zone": pa.array([k * 7919 % 263 for k in ids], pa.int32()),
            "note": pa.array([f"note {k}" for k in ids]),
        })
        write_deltalake(str(root / "ev"), t, mode="append", writer_properties=props, target_file_size=1 << 30)
    pq.write_table(pa.table({"zone": list(range(263)), "name": [f"Z{i}" for i in range(263)]}), root / "zones.parquet")
    s = Sip(root)
    yield s
    s.close()


def ok(r):
    assert "error" not in r, r.get("error")
    return r


def groups(r, state):
    return sum(g["state"] == state for f in r["trace"] for g in f["groups"])


def test_count_reads_nothing(sip):
    r = ok(sip.query("select count(*), min(id), max(id) from ev", cold=True))
    assert r["rows"] == [[160_000, 0, 159_999]]
    assert r["bytes_read"] == 0


def test_every_level_of_skipping(sip):
    sql = "select note from ev where id = 71234"
    r = ok(sip.query(sql, trace=True, cold=True))
    assert r["rows"] == [["note 71234"]]
    assert [f["state"] for f in r["trace"]].count("skipped_by_log") == 3
    assert groups(r, "skipped_by_footer") == 3
    reads = [x for f in r["trace"] for g in f["groups"] for x in g["reads"]]
    assert all(b - a <= 1000 for _, _, ranges in reads for a, b in ranges)
    everything = ok(sip.query(sql, options={o: False for o in ("file_skipping", "row_group_skipping", "page_skipping")}))
    assert everything["rows"] == r["rows"]
    assert everything["bytes_read"] > 20 * r["bytes_read"]


def test_join_filter_reaches_the_scan(sip):
    sql = "select count(*) from ev join zones z on ev.id = z.zone where z.name = 'Z5' and note <> ''"
    on = ok(sip.query(sql))
    off = ok(sip.query(sql, options={"join_filters": False}))
    assert on["rows"] == off["rows"]
    assert on["bytes_read"] * 10 < off["bytes_read"]
    assert "join filter on id" in on["plan"]


def test_limit_stops_early(sip):
    r = ok(sip.query("select * from ev limit 5"))
    assert len(r["rows"]) == 5
    assert r["bytes_read"] < 60_000


def test_time_travel(sip):
    assert ok(sip.query("select count(*) from ev version as of 1"))["rows"] == [[80_000]]
    assert "latest version is 3" in sip.query("select * from ev version as of 9")["error"]


@pytest.mark.parametrize("where", [
    "at::date = '2025-02-03'", "date_trunc('month', at) = '2025-02-01'", "at >= '2025-02-01' and at < '2025-02-02'",
])
def test_date_functions_still_skip_files(sip, where):
    r = ok(sip.query(f"select count(*) from ev where {where}", trace=True))
    assert r["rows"][0][0] > 0
    assert [f["state"] for f in r["trace"]].count("skipped_by_log") >= 2


@pytest.mark.parametrize("sql,message", [
    ("select nme from zones", "Did you mean name?"),
    ("select * from zone", "Did you mean zones?"),
    ("select id, count(*) from ev", "must be in GROUP BY"),
    ("select * from ev where count(*) > 1", "Use HAVING"),
    ("select zone from ev join zones z on ev.zone = z.zone", "ambiguous"),
    ("select id + note from ev", "Cannot use + on BIGINT and VARCHAR"),
    ("select id from ev where at > 'yesterday'", "'yesterday' is not a valid timestamp"),
    ("select foo(id) from ev", "There is no function foo"),
    ("select sum(id) over (order by id rows 3 preceding) from ev", "window frames are not supported"),
    ("select 9223372036854775807 + id from ev", "Integer overflow"),
    ("", "Expected SELECT"),
])
def test_errors_help(sip, sql, message):
    assert message in sip.query(sql)["error"]


def test_nothing_from(sip):
    assert ok(sip.query("select 1 + 1 as two, 'a' || 'b', null is null"))["rows"] == [[2, "ab", True]]
    assert ok(sip.query("with a as (select 1 as x union all select 2) select sum(x) from a"))["rows"] == [[3]]
    assert ok(sip.query("select 1/0, 5 % 0"))["rows"] == [[None, None]]
