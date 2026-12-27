# How SipQL works

This follows one query from text to answer, with the decisions that shaped each step.

## The engine does no I/O

A browser can only fetch asynchronously, and WebAssembly cannot block while it waits. So the engine never reads anything itself. When an operator needs bytes, it asks the [store](../engine/src/store.rs):

- If the range is there, the operator carries on.
- If not, the store queues a request and the operator returns `Pending`.

The host fetches the queued ranges, hands over the bytes and calls `step` again. In the browser the host is a web worker using `fetch` with `Range` headers. On the command line it reads files. The engine is the same code in both, which is why the native fuzzer can test what the site runs.

The store merges requests that are less than 48 KB apart, because a round trip costs more than a few extra kilobytes. The scan also looks up to six windows of rows ahead, so requests overlap instead of queueing behind each other.

## Two ways to count bytes

*Read* is the number of distinct bytes the query used. *Downloaded* is what travelled over the network. Downloaded can be larger, because merged requests carry the gaps between ranges, and because the engine fetches the last 64 KB of a file before it knows how long the footer is. It can also be smaller, when an earlier query left bytes in the cache. For the first example the numbers are 172 KB and 228 KB. The site shows both.

The Delta logs are not in either number. The page loads them once, at the start.

## From SQL to a plan

The lexer and parser are written by hand. The binder resolves names and types, and suggests the closest name after a typo. The result is a tree of plan nodes.

The optimizer applies its rules to that tree. Each can be switched off, which makes it possible to measure a rule, and to test that it never changes an answer.

| Rule | What it does |
|---|---|
| `filter_pushdown` | Moves conditions down to the scan |
| `column_pruning` | Drops columns nobody uses |
| `file_skipping` | Checks conditions against the Delta log |
| `row_group_skipping` | Checks them against the Parquet footer |
| `page_skipping` | Checks them against the page index |
| `late_materialization` | Loads the filter columns first and the others only where rows survive |
| `join_filters` | Sends the keys of a join's small side to the scan of the large side |
| `limit_pushdown` | Stops early, and keeps only the best rows for `ORDER BY ... LIMIT` |
| `metadata_answers` | Answers `count(*)`, `min` and `max` from statistics |

Conditions are also rewritten so that statistics can be used. `year(pickup_at) = 2025` says nothing about a minimum and a maximum, but `pickup_at >= '2025-01-01' and pickup_at < '2026-01-01'` does.

## Skipping must be conservative

The question asked of every file, row group and page is "could any row in here match?" A wrong *yes* wastes a download. A wrong *no* loses rows silently. So anything uncertain has to be a yes: missing statistics, unknown types, NULLs.

This is the easiest place to write a bug that nobody notices, and the reason the fuzzer runs each query twice, with a random set of rules off the second time.

## Scanning

For each row group that survives:

1. The page index turns the conditions into a list of row ranges.
2. The filter columns are fetched and decoded for those ranges only.
3. The filter gives the rows that match.
4. The other columns are fetched, but only the pages that contain a matching row.

Parquet pages in different columns do not start at the same rows. The scan therefore works in row numbers and translates to pages separately for each column.

![Comparing two months: two files are read in part, sixteen are never opened](images/two-months.png)

## Executing

Operators pass batches of columns to each other. Expressions work on whole columns, so the cost of deciding what to do is paid once per batch and not once per row. Text columns stay dictionary-encoded for as long as possible. Joins are hash joins built on the right side.

`step` takes a time budget and returns when it runs out. The worker uses that to report progress and to let Stop work in the middle of a long query.

## Layout decides what can be skipped

The trips are written one commit per month, sorted by pickup time, in row groups of about a million rows with 20,000 rows per page. Timestamps are stored as differences between neighbours, which cut that column from 1.95 MB to 0.49 MB per million rows.

`air_quality` shows the other side of it. Version 0 has the rows in the order they arrived, with all cities mixed together. Version 1 has the same rows sorted by city. The query for Lahore reads 779 KB from the first and 293 KB from the second. No engine can skip a page that contains a bit of everything.

## What I would do next

- Faster Zstandard. Decompression is a large part of a full scan, and the pure Rust decoder is slower than the C one.
- Threads, using shared memory and several workers. GitHub Pages cannot send the headers this needs, so it would also mean moving the site.
- Join ordering based on the statistics that are already loaded.
