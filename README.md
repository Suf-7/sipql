# SipQL

A SQL engine for Delta Lake and Parquet, written from scratch in Rust, that runs in a browser tab and downloads only the parts of the files a query needs.

**[Try it: suf-7.github.io/sipql](https://suf-7.github.io/sipql/)**

[![CI](https://github.com/Suf-7/sipql/actions/workflows/ci.yml/badge.svg)](https://github.com/Suf-7/sipql/actions/workflows/ci.yml)
[![Deploy](https://github.com/Suf-7/sipql/actions/workflows/deploy.yml/badge.svg)](https://github.com/Suf-7/sipql/actions/workflows/deploy.yml)

![The SipQL page after its first query: 172 KB read of 534 MB, in 12 requests](docs/images/first-query.png)

The demo table holds 65,252,547 New York taxi trips in 18 Parquet files, 534 MB in total. The files sit on GitHub Pages. There is no server, no database and no API. The query above joins the trips to the zones twice and uses 172 KB. With request overhead, 228 KB travelled over the network.

The grey blocks are the files. Orange marks the bytes the query used. You can switch off any optimizer rule, run the query again and see what that rule was saving.

## Why it exists

Spark, Databricks and DuckDB all depend on the same idea: most of the speed of an analytical query comes from the data it does not read. I use those tools to build pipelines and wanted to know exactly how that part works, so I built it.

I wrote the Delta log reader, the Parquet reader, the SQL parser, the optimizer and the execution engine. The only borrowed parts are a JSON parser and the four decompression algorithms. The engine is about 8,700 lines of Rust and compiles to 1 MB of WebAssembly, or 350 KB compressed.

## How a query skips data

```mermaid
flowchart LR
  SQL --> Parser --> Binder --> Optimizer --> Scan
  subgraph Scan
    direction LR
    A["Delta log<br/>rules out files"] --> B["Parquet footer<br/>rules out row groups"] --> C["Page index<br/>rules out pages"] --> D["Filter columns<br/>rule out rows"] --> E["Other columns,<br/>matching pages only"]
  end
  Scan --> Ops["Join, aggregate,<br/>window, sort"] --> Result
```

Each rule is worth something different, depending on the query. This table shows megabytes used as the rules are switched on from left to right:

| Query | None | + files | + row groups | + pages | + late materialization | + join filters |
|---|---:|---:|---:|---:|---:|---:|
| Trips in one 20 second window | 204 | 11 | 3.29 | 0.12 | 0.12 | 0.12 |
| One day of JFK pickups, through a join | 149 | 7.96 | 2.50 | 0.36 | 0.36 | 0.36 |
| Fares of exactly $123.40 | 282 | 282 | 282 | 282 | 141 | 141 |
| Newark Airport pickups, all 18 months | 292 | 292 | 292 | 292 | 292 | 241 |
| Lahore smog, clustered by city | 1.61 | 1.61 | 0.55 | 0.29 | 0.29 | 0.29 |

The trips are sorted by pickup time, so filters on time skip almost everything. Filters on fare or zone cannot, because every page contains nearly every value. Skipping is a property of how the data is laid out as much as of the engine. The two Lahore examples on the site show this: the same rows, sorted by city in version 1 of the table, need 293 KB instead of 779 KB.

[docs/how-it-works.md](docs/how-it-works.md) goes through the design in more detail.

## How it is tested

**Against DuckDB, with random queries.** [`tests/fuzz.py`](tests/fuzz.py) writes awkward Parquet and Delta files with tiny pages, NULLs and several writers. It then runs random queries on both engines and compares every row. Each query runs twice in SipQL, the second time with random optimizer rules off. If a rule skips something it should not, the answers differ. CI runs 5,000 queries with a new seed on every push.

**Against other writers.** Files from pyarrow, DuckDB and delta-rs, across encodings, compression formats and types.

**In a real browser.** After each deployment, Chrome runs every example on the live site.

Bugs the comparison with DuckDB found, all now fixed:

- `round(10.95, 1)` gave 11.0, because the scaled value was itself rounded up first.
- Delta-encoded 32-bit integers have to wrap at 32 bits. Mine wrapped at 64.
- `date_diff('week', ...)` counted calendar weeks where DuckDB counts whole elapsed ones.

## How fast it is

DuckDB is faster. This is full-table work over all 65 million rows, on one thread, with the files already in the operating system's cache. Times are the median of three runs, in milliseconds, on my laptop with DuckDB 2.0.1.

| Query | SipQL | DuckDB |
|---|---:|---:|
| Count by zone | 1,149 | 420 |
| Trips per hour of the week | 2,162 | 1,873 |
| Fares over $50 | 2,728 | 704 |
| Average fare by borough, with a join | 4,423 | 1,411 |

Part of the gap is decompression. In a separate test, scanning one column took 85 ms from a Zstandard file and 51 ms from the same data uncompressed. By default DuckDB would also use every core, while SipQL has one thread.

`python scripts/measure.py data/lake` reproduces both tables.

## What SQL it supports

`SELECT` with joins (inner, left, cross), `GROUP BY`, `HAVING`, `DISTINCT`, `UNION ALL`, CTEs, subqueries in `FROM`, `CASE`, window functions, aggregate `FILTER`, and date and text functions. `VERSION AS OF` reads an older version of a Delta table. `EXPLAIN` shows the optimized plan.

It does not support:

- Writing data
- `IN (SELECT ...)` and correlated subqueries
- Custom window frames
- Partitioned Delta tables, deletion vectors and log checkpoints
- Lists, maps and structs
- Exact decimals, which are read as doubles
- More than one thread, or data larger than memory in joins and sorts

Joins run in the order they are written. Comparing text with a number is an error instead of a silent cast, and dividing by zero gives NULL.

## Run it yourself

You need Rust, Node 22 and Python 3.12.

```sh
git clone https://github.com/Suf-7/sipql && cd sipql

# Get the demo tables (542 MB)
mkdir -p data
curl -L https://github.com/Suf-7/sipql/releases/download/lake-v1/lake.tar | tar -x -C data

# Query them from the command line
cargo run --release -- data/lake "select count(*), avg(tip) from trips where pickup_at >= '2025-06-30'"

# Or in the browser
rustup target add wasm32-unknown-unknown
cd web && npm install && npm run wasm && npm run dev
```

Tests:

```sh
cargo test && cargo build --release
pip install -r requirements-dev.txt
python -m pytest -q tests
python tests/fuzz.py --queries 2000
```

## Where things are

| Path | What it does |
|---|---|
| `engine/src/delta.rs` | Replays the Delta log, with time travel and file statistics |
| `engine/src/parquet/` | Reads Parquet: Thrift metadata, page index, encodings |
| `engine/src/sql/` | Lexer, parser, and binder with types and error hints |
| `engine/src/optimize.rs` | The rules, each with a switch |
| `engine/src/exec/` | Scan, join, aggregate, window, sort |
| `engine/src/store.rs` | Tracks which bytes are present and merges requests for the rest |
| `engine/src/wasm.rs` | The boundary to JavaScript |
| `web/` | The site |
| `scripts/build_lake.py` | Builds the demo tables from the public data |

## Data

- Trips and zones: [NYC Taxi and Limousine Commission](https://www.nyc.gov/site/tlc/about/tlc-trip-record-data.page)
- Air quality: [Open-Meteo](https://open-meteo.com/) (CC BY 4.0), using data from the Copernicus Atmosphere Monitoring Service, collected by my [Pakistan Air Quality Pipeline](https://github.com/Suf-7/pakistan-air-quality-pipeline)

The code is under the [MIT licence](LICENSE).
