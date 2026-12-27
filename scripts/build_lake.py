"""Build the demo lake: three Delta tables written by delta-rs.

    trips        NYC yellow taxi trips, one commit per month, sorted by pickup time
    zones        the 265 taxi zones
    air_quality  hourly smog readings for ten Pakistani cities. Version 0 is in arrival order.
                 Version 1 is the same data clustered by city, to show what layout is worth.

Usage: python scripts/build_lake.py <out dir> [first month] [last month]
"""

import json
import shutil
import sys
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import duckdb
from deltalake import ColumnProperties, DeltaTable, WriterProperties, write_deltalake

ROOT = Path(__file__).resolve().parent.parent
RAW = ROOT / "data" / "raw"
TLC = "https://d37ci6vzurychx.cloudfront.net"
FIRST, LAST = "2024-01", "2025-06"


def months(first, last):
    y, m = map(int, first.split("-"))
    while f"{y}-{m:02}" <= last:
        yield f"{y}-{m:02}"
        y, m = (y + 1, 1) if m == 12 else (y, m + 1)


def fetch(url, path):
    if not path.exists():
        path.parent.mkdir(parents=True, exist_ok=True)
        tmp = path.with_suffix(".part")
        urllib.request.urlretrieve(url, tmp)
        tmp.rename(path)
    return path.as_posix()


def props(rows_per_group, rows_per_page=20_000, **columns):
    return WriterProperties(
        compression="ZSTD",
        compression_level=9,
        max_row_group_size=rows_per_group,
        data_page_row_count_limit=rows_per_page,
        write_batch_size=1024,
        # The default of 1 MB makes high-cardinality columns fall back to plain values too late.
        dictionary_page_size_limit=512 * 1024,
        column_properties=columns or None,
    )


def commit(path, table, properties, mode="append", **kw):
    write_deltalake(path.as_posix(), table, mode=mode, writer_properties=properties, target_file_size=1 << 30, **kw)


def read_month(db, month):
    src = fetch(f"{TLC}/trip-data/yellow_tripdata_{month}.parquet", RAW / f"yellow_{month}.parquet")
    names = [c[0] for c in db.sql(f"select * from '{src}' limit 0").description]
    # The congestion pricing fee only exists since January 2025.
    fee = "coalesce(cbd_congestion_fee, 0)" if "cbd_congestion_fee" in names else "0"
    return month, db.sql(f"""
        select tpep_pickup_datetime::timestamp as pickup_at,
               date_diff('second', tpep_pickup_datetime, tpep_dropoff_datetime)::int as duration_s,
               PULocationID::int as pickup_zone,
               DOLocationID::int as dropoff_zone,
               passenger_count::int as passengers,
               trip_distance::double as distance_mi,
               payment_type::int as payment_type,
               fare_amount::double as fare,
               tip_amount::double as tip,
               tolls_amount::double as tolls,
               {fee}::double as congestion_fee
        from '{src}'
        -- A few rows per month carry a date from another year. They would widen the file's
        -- min/max and make it impossible to skip.
        where strftime(tpep_pickup_datetime, '%Y-%m') = '{month}'
        order by 1, 3
    """).to_arrow_table()


def trips(db, out, first, last):
    todo = iter(months(first, last))
    # Read the next month while the current one is being compressed. Commits stay in order.
    with ThreadPoolExecutor(1) as pool:
        ahead = pool.submit(read_month, db.cursor(), next(todo))
        while ahead:
            month, table = ahead.result()
            following = next(todo, None)
            ahead = pool.submit(read_month, db.cursor(), following) if following else None
            # Sorted timestamps: storing differences takes a quarter of the space.
            delta = ColumnProperties(dictionary_enabled=False, encoding="DELTA_BINARY_PACKED")
            commit(out / "trips", table, props(1 << 20, pickup_at=delta))
            print(month, f"{table.num_rows:,}", flush=True)


def zones(db, out):
    src = fetch(f"{TLC}/misc/taxi_zone_lookup.csv", RAW / "zones.csv")
    table = db.sql(f"""
        select LocationID::int as zone_id, Zone as zone, Borough as borough, service_zone
        from read_csv('{src}', header = true, nullstr = '') order by 1
    """).to_arrow_table()
    commit(out / "zones", table, props(1 << 20))


def air_quality(db, out):
    src = RAW / "air.parquet"
    if not src.exists():
        print("skipping air_quality: export fct_air_quality_hourly from the smog pipeline to", src)
        return
    select = f"""
        select c.city_name as city, c.province, observed_at_local as observed_at, pm2_5, pm10,
               nitrogen_dioxide, ozone, temperature_c, humidity_pct, wind_speed_kmh
        from '{src.as_posix()}' join '{(RAW / "city.parquet").as_posix()}' c using (city_id)
    """
    path = out / "air_quality"
    commit(path, db.sql(select + " order by observed_at, city").to_arrow_table(), props(1 << 17, 4096))
    commit(path, db.sql(select + " order by city, observed_at").to_arrow_table(), props(1 << 17, 4096), mode="overwrite")


def main():
    out = Path(sys.argv[1])
    first, last = (sys.argv[2:4] + [FIRST, LAST][len(sys.argv[2:4]):])
    if out.exists():
        if not (out / "catalog.json").exists() and any(out.iterdir()):
            sys.exit(f"{out} exists and was not made by this script")
        shutil.rmtree(out)
    out.mkdir(parents=True)
    (out / "catalog.json").write_text("{}")
    db = duckdb.connect()
    zones(db, out)
    air_quality(db, out)
    trips(db, out, first, last)
    tables = {}
    for t in sorted(p.name for p in out.iterdir() if p.is_dir()):
        dt = DeltaTable((out / t).as_posix())
        # A static host cannot list a folder, so the site needs to know how many commits exist.
        tables[t] = {"commits": dt.version() + 1}
    (out / "catalog.json").write_text(json.dumps(tables, indent=1))
    size = sum(f.stat().st_size for f in out.rglob("*") if f.is_file())
    print(f"{size / 1e6:.0f} MB in {out}")


if __name__ == "__main__":
    main()
