"""Files from different writers, with every encoding and codec, must read back exactly."""

import datetime as dt
import decimal
import itertools
import random

import duckdb
import pyarrow as pa
import pyarrow.parquet as pq
import pytest
from harness import Sip, difference

N = 3000


def table(nulls=0.15, seed=1):
    r = random.Random(seed)
    col = lambda f, t: pa.array([None if r.random() < nulls else f(i) for i in range(N)], t)  # noqa: E731
    day = dt.datetime(1990, 1, 1)
    return pa.table({
        "i8": col(lambda i: r.randrange(-128, 128), pa.int8()),
        "u16": col(lambda i: r.randrange(1 << 16), pa.uint16()),
        "i32": col(lambda i: r.randrange(-(1 << 31), 1 << 31), pa.int32()),
        "u32": col(lambda i: r.randrange(1 << 32), pa.uint32()),
        "i64": col(lambda i: r.randrange(-(1 << 63), 1 << 63), pa.int64()),
        "seq": col(lambda i: i * 3, pa.int64()),
        "f32": col(lambda i: r.randrange(-1000, 1000) / 8, pa.float32()),
        "f64": col(lambda i: r.gauss(0, 1e6), pa.float64()),
        "b": col(lambda i: i % 7 < 3, pa.bool_()),
        "s": col(lambda i: r.choice(["", "héllo", "日本", "x" * 300, str(i)]), pa.string()),
        "prefix": col(lambda i: f"https://example.com/items/{i:06}", pa.string()),
        "d": col(lambda i: (day + dt.timedelta(days=r.randrange(20000))).date(), pa.date32()),
        "ms": col(lambda i: day + dt.timedelta(milliseconds=r.randrange(10**12)), pa.timestamp("ms")),
        "us": col(lambda i: day + dt.timedelta(microseconds=r.randrange(10**15)), pa.timestamp("us")),
        "dec": col(lambda i: decimal.Decimal(r.randrange(-(10**8), 10**8)) / 100, pa.decimal128(12, 2)),
        "big": col(lambda i: decimal.Decimal(r.randrange(-(10**14), 10**14)) / 1000, pa.decimal128(30, 3)),
    })


def check(path, t):
    sip = Sip(path)
    try:
        got = sip.query(f"select * from {path.stem}")
        assert "error" not in got, got.get("error")
        want = [list(r.values()) for r in t.to_pylist()]
        # Integers beyond 2^53 travel as text.
        for row in want:
            row[:] = [str(v) if isinstance(v, int) and not isinstance(v, bool) and abs(v) > 1 << 53 else v for v in row]
        assert difference(got["rows"], want, ordered=True) is None
    finally:
        sip.close()


@pytest.mark.parametrize("codec,version", list(itertools.product(["none", "snappy", "gzip", "zstd", "lz4"], ["1.0", "2.0"])))
def test_codecs(tmp_path, codec, version):
    t = table()
    pq.write_table(t, tmp_path / "t.parquet", compression=codec, data_page_version=version, row_group_size=1100, data_page_size=4000)
    check(tmp_path / "t.parquet", t)


ENCODINGS = {
    "PLAIN": table().column_names,
    "DELTA_BINARY_PACKED": ["i8", "u16", "i32", "u32", "i64", "seq", "d", "ms", "us"],
    "DELTA_LENGTH_BYTE_ARRAY": ["s", "prefix"],
    "DELTA_BYTE_ARRAY": ["s", "prefix"],
    "BYTE_STREAM_SPLIT": ["f32", "f64", "i32", "i64"],
    "RLE": ["b"],
}


@pytest.mark.parametrize("encoding,version", list(itertools.product(ENCODINGS, ["1.0", "2.0"])))
@pytest.mark.parametrize("nulls", [0, 0.3, 1])
def test_encodings(tmp_path, encoding, version, nulls):
    t = table(nulls).select(ENCODINGS[encoding])
    pq.write_table(
        t, tmp_path / "t.parquet", use_dictionary=False, column_encoding=dict.fromkeys(t.column_names, encoding),
        data_page_version=version, data_page_size=3000,
    )
    check(tmp_path / "t.parquet", t)


def test_written_by_duckdb(tmp_path):
    t = table().drop_columns(["dec", "big"])
    path = (tmp_path / "t.parquet").as_posix()
    duckdb.connect().execute(f"copy t to '{path}' (format parquet, row_group_size 2048, parquet_version v2)")
    check(tmp_path / "t.parquet", t)


def test_legacy_int96_timestamps(tmp_path):
    t = table().select(["us"])
    pq.write_table(t, tmp_path / "t.parquet", use_deprecated_int96_timestamps=True)
    check(tmp_path / "t.parquet", t)


def test_nested_columns(tmp_path):
    t = pa.table({
        "id": [1, 2, 3],
        "tags": pa.array([["a"], [], None]),
        "pos": pa.array([{"x": 1, "y": None}, None, {"x": 3, "y": 4.5}], pa.struct([("x", pa.int64()), ("y", pa.float64())])),
        "last": ["p", "q", None],
    })
    pq.write_table(t, tmp_path / "t.parquet")
    sip = Sip(tmp_path / "t.parquet")
    # Struct members become dotted columns. Lists are left out.
    got = sip.query('select id, "pos.x", "pos.y", last from t')
    assert got["rows"] == [[1, 1, None, "p"], [2, None, None, "q"], [3, 3, 4.5, None]]
    assert "no column tags" in sip.query("select tags from t")["error"]
    sip.close()


def test_empty_file(tmp_path):
    pq.write_table(table().slice(0, 0), tmp_path / "t.parquet")
    sip = Sip(tmp_path / "t.parquet")
    assert sip.query("select count(*), sum(i32), max(s) from t")["rows"] == [[0, None, None]]
    assert sip.query("select * from t")["rows"] == []
    sip.close()


def test_damaged_files_give_errors(tmp_path):
    """Corrupt bytes must produce an error or a result, never a crash."""
    r = random.Random(5)
    pq.write_table(table(), tmp_path / "ok.parquet", compression="snappy", data_page_size=2000)
    good = (tmp_path / "ok.parquet").read_bytes()
    (tmp_path / "ok.parquet").unlink()
    for i in range(60):
        bad = bytearray(good)
        # Half the time aim at the footer, where most of the structure is.
        for _ in range(r.choice([1, 5, 50])):
            bad[r.randrange(len(bad) - 6000, len(bad) - 8) if i % 2 else r.randrange(4, len(bad) - 8)] = r.randrange(256)
        (tmp_path / "t.parquet").write_bytes(bad)
        try:
            sip = Sip(tmp_path)
            sip.query("select * from t")
            sip.close()
        except (RuntimeError, OSError):
            # The CLI exits cleanly with code 1 if the table cannot be opened. A panic is 101 or more.
            sip.p.wait()
            assert sip.p.returncode == 1, f"case {i}: exit code {sip.p.returncode}"
