# cube-db Design Document

## Overview

cube-db is a single-binary analytical database written in Rust. It answers Cube-format JSON
queries over local CSV files in single-digit milliseconds at 10M rows, with p50 latencies of
0.25–12.5 ms across a 10-query suite on an 8-core laptop.

For more details about the features, please check the [README](README.md).

To see cube-db in action, please watch the [demo video](https://github.com/user-attachments/assets/99528bb7-d96e-4413-bb16-fe9cbd7ff453).

**Goals**

- Implement the full Cube REST query format, so existing Cube clients and habits carry over.
- Answer typical dashboard queries over tens of millions of rows interactively, on one machine.
- Need nothing but the binary, a model file and the data files.

## Product decisions

The core product decision is to be a semantic-layer database. Users ask for named measures and
dimensions, and a YAML model maps those names to columns. Every other product choice follows
from making that model and that query format feel native.

| Decision | Choice | Why |
| --- | --- | --- |
| Query language | All of the Cube REST JSON format, including every filter operator, nested and/or, relative date ranges, compareDateRange, timezone, ungrouped, total and both order forms | A documented standard that dashboards and Cube clients already speak. JSON is trivial to generate and validate. |
| Data model | Cube-style YAML with cubes, dimensions, measures, segments, joins, `case` dimensions, measure filters and formula measures | Existing Cube models load nearly unchanged. Unknown keys are ignored rather than rejected. |
| Data source | CSV and TSV files, with types inferred or pinned by the model | The most common local data format, with no import step |
| Startup | Load everything into memory, then cache a binary columnar copy next to each file | First load of 10M rows takes about 3 s and later loads about 0.45 s. The cache rebuilds itself when the file or the model's type hints change. |
| Interfaces | One binary with `serve` (HTTP API + playground), `query`, `shell`, `meta`, `ingest`, `sample` and `bench` | Covers scripting, exploration, app integration and evaluation without extra tools |
| Responses | Cube's shape (`query`, `data`, `annotation`, `total`) plus a `stats` extension | Drop-in for Cube clients. `stats` makes performance visible (strategy, rows scanned, blocks skipped, ms). |
| Semantics | Cube's SQL semantics, so negated operators match NULLs, NULL comparisons never match and NULLs sort last ascending and first descending | Results match what the same query would return from Cube on PostgreSQL |

## Architecture

cube-db is split into a load path, which runs once, and a query path, which runs per request. All
expensive preparation happens on the load path, so a query is a plan plus one parallel scan.

<img src="docs/cube-db-architecture.png" alt="cube-db architecture, with the load path that runs once and the query path that runs per request" width="600">

The editable source of this diagram is [docs/architecture.excalidraw](docs/architecture.excalidraw).

A query goes in from any interface. The engine checks the result cache. The planner turns
member names into columns, filters and a group-by strategy. The executor then scans the root
table once, and the response goes back in Cube's format.

| Module | Responsibility | Size |
| --- | --- | --- |
| `storage/` | Column types, CSV ingestion and type inference, binary cache format | 7 files |
| `model/` | YAML schema, SQL-expression parser, members, join indices | 3 files |
| `query/` | Request parsing, logical conditions, physical predicates, time and time zones, relative dates, planner | 7 files |
| `exec/` | Block scan, group keys, aggregate states, group-by strategies, sorting, result sets | 6 files |
| `engine.rs`, `server.rs`, `main.rs` | Query entry point and cache, HTTP server, CLI | 3 files |

The code is about 10,600 lines of Rust, including tests. Dependencies are standard crates. They
are rayon for parallelism, axum and tokio for HTTP, chrono-tz for time zones, serde for JSON and
YAML and hashbrown with ahash for hashing.

## Storage

Data lives in memory as one typed array per column, processed in 64K-row blocks. Analytical
queries read a few columns of many rows, so a columnar layout reads only the columns a query
touches. Each block fits the CPU caches.

| Column type | Layout | NULL representation |
| --- | --- | --- |
| String | `u32` codes into a sorted dictionary | Code 0 |
| Integer, time | `i64`, with times as epoch milliseconds in UTC | Validity bitmap, only if the column has NULLs |
| Float | `f64`, plus a detected decimal scale (0–4 places) | Validity bitmap, only if the column has NULLs |
| Boolean | `u8` | Value 2 |

**Dictionary encoding.** A string test such as `equals`, `contains`, `startsWith` or `LIKE`
runs once per distinct value, not once per row. The result is a bitset of matching codes, so the
row loop is a single bit lookup. Because the dictionary is sorted, code order is string order,
which makes string sorting and min/max cheap.

**Cheap NULLs.** NULL handling costs nothing unless a column actually contains NULLs. Strings and
booleans use sentinel values. Numbers carry a validity bitmap only when needed, and every hot
loop is specialised for the no-NULL case.

**Zone maps.** Each 64K-row block records min and max for numeric and time columns. A range
filter such as a date range skips whole blocks without reading them. Data that arrives sorted by
time, which is typical for event logs, prunes best.

**Type inference.** CSV columns are typed from their values, trying integer, then float, then
string. Values like `00123` stay strings, so IDs keep their leading zeros. The model's dimension
types are used as hints and override inference. Times are parsed from ISO 8601 and common
variants.

**Binary cache.** After the first parse, each table is written to `.cube-db/<file>.cdb` in a
versioned binary format. The format stores column arrays, dictionaries and statistics, so loading
is mostly bulk reads. The cache key is a fingerprint of the file's size and mtime, the type hints
and the format version, so stale caches are rebuilt automatically.

**Load-time derivation.** Arithmetic dimension and measure expressions, for example
`{CUBE}.amount / {CUBE}.quantity`, are computed once at load into derived columns. `case`
dimensions become dictionary-encoded string columns. Queries then see only plain columns.

## Query planning

The planner turns a JSON query into a fixed-shape plan, which is one filter, a list of group keys
and a list of aggregates over one root table. A Cube query always has the shape filter → group →
aggregate → having → order → limit, so cube-db needs no general optimizer, and planning takes
about 0.05 ms.

**Root cube and joins.** The root is the cube every other requested cube can be reached from
through many-to-one joins, typically the fact table. At load time, each join is turned into a
lookup index with one `u32` per root row, holding the matching row number in the other table.
Join keys must be unique, and cube-db checks this at load. Multi-hop paths such as orders → users
→ regions are composed into one index and cached. At query time a join is an array lookup, never
a hash probe.

**Filters.** Filters are compiled in two stages.

1. Cube filters, segments and measure filters become one logical condition tree. NOT is pushed
   down to the leaves, and Cube's NULL rules are applied, so `notEquals` and the other negated
   operators also match NULL.
2. The tree is compiled into physical tests on columns.
   - String tests become code bitsets.
   - Number and time tests become integer ranges or sets.
   - Several range tests on one column are merged into one.
   - Constant branches are folded away.

   Number literals are converted to the column's type once, at planning.

**Filters on joined cubes.** A filter on `products.category` is evaluated once over the
1,000-row products table. The result is a row bitmap, which the scan probes through the join
index. The fact table never compares strings.

**Measure filters and HAVING.** A filter on a measure becomes a HAVING test on the aggregated
groups. A measure's own `filters` become a per-measure mask, so `completed_count` and `count` are
computed in the same pass.

**Time.** Time dimensions become bucket keys at a chosen granularity, from second to year, with
weeks starting on Monday.

- *Time zones* are converted with the IANA database (chrono-tz) through an hourly offset table.
  Bulk conversion is then a lookup, and DST changes stay correct.
- *Date ranges* are absolute, or relative as in Cube (`last 7 days`, `this quarter`,
  `from 3 months ago to now`). They are resolved in the query's time zone and become a UTC range
  on the stored column, so zone maps still prune.
- *compareDateRange* runs one plan per range and returns Cube's multi-result response.

## Execution

Execution is a parallel block scan that filters, computes group keys and aggregates in one pass
over each 64K-row block. Each worker keeps private state, and the workers' states are merged at
the end, so threads never share a lock or a cache line while scanning.

**Morsel-driven parallelism.** Worker threads, from rayon, claim block numbers from a shared
atomic counter until none are left. A thread that hits cheap blocks, for example ones skipped by
zone maps, just takes more blocks, so load balances itself with no partitioning step.

**Per block**

1. Skip the block if zone maps rule it out.
2. Evaluate the filter into a byte mask and compact it into a selection vector of row numbers,
   without branches.
3. Compute each selected row's group key as a mixed-radix number. Every dimension contributes its
   ordinal (a dictionary code, an integer offset or a time bucket) times the product of the
   earlier dimensions' sizes.
4. Update the aggregate states for each row's group.

**Group-by strategies.** The strategy is chosen from the key space, which is known exactly before
scanning because every dimension has a bounded number of values.

| Strategy | When | How |
| --- | --- | --- |
| Single group | No dimensions | Accumulate in CPU registers, with no per-row memory writes |
| Dense | Key space up to 256K groups | The key is the array index into aggregate arrays. With at most 1,024 groups, each group is spread over 4 interleaved accumulator lanes, so consecutive rows of the same group do not wait on each other's stores. |
| Hash | Larger key spaces | Keys are packed into a `u64` (or wide keys for many dimensions) in per-worker hash tables, followed by a parallel merge partitioned by key hash |

**Aggregate states.**

- `count` without a filter keeps no state at all, because it is the group's row count.
- `sum` and `avg` skip their non-NULL counter when the column has no NULLs and no filter.
- Float columns with a fixed number of decimals are summed exactly as scaled 64-bit integers.
  Revenue totals therefore have no floating-point noise, and the answer does not depend on thread
  scheduling.
- `count_distinct` uses a bitset per group when the values come from a small domain (dictionary
  codes, or an integer range of up to 4M values within a 64 MB budget), and a hash set otherwise.
- `count_distinct_approx` uses HyperLogLog with 2,048 registers, about 2% error. Each group starts as a short exact list of hashes and only grows into the 2 KB register array past 128 values, so queries with millions of small groups stay cheap.
- Day-or-coarser time buckets are looked up in a per-day table, so a month bucket is one array
  read rather than a calendar calculation.

**After aggregation.** Formula measures such as `100.0 * {completed_count} / {count}` are computed
per group. HAVING filters groups. With a limit, ordering uses top-K selection
(`select_nth_unstable`, then a sort of only K rows) instead of a full sort. Ungrouped queries stop
scanning once enough rows are found when no order is requested.

**Result cache.** An LRU cache of 512 serialized responses, keyed by the normalized query, serves
repeated dashboard queries in microseconds. It is skipped for relative date ranges, which change
meaning over time, and when the query sets `renewQuery`. Data is read-only while the process
runs, so cached results never go stale.

## Performance

On 10M rows, every query in the suite answers in at most 12.5 ms at p50. The result cache serves
about 190,000 queries per second.

**Method.** `cube-db sample --rows 10000000` generates a deterministic dataset with 10M orders,
100K users and 1K products. Orders are sorted by time, with NULLs in some columns. `cube-db bench`
runs 10 dashboard-style queries. Each query is timed over 20 runs with the result cache bypassed,
and min, p50 and p95 are reported. Throughput is then measured with 8 concurrent clients running
a mix of the queries for 4 seconds, once uncached and once cached. `bench/duckdb_compare.py` runs
equivalent SQL on DuckDB 1.4.5 with 8 threads, using in-memory tables loaded from the same CSV
files. The machine is an Apple M3 with 8 cores and 24 GB of RAM. See
[bench/README.md](bench/README.md).

cube-db is 3–30× faster than DuckDB on 8 of the 10 queries. The table shows p50 latency in ms,
sorted by speedup.

| Query | cube-db | DuckDB 1.4.5 | cube-db vs DuckDB |
| --- | ---: | ---: | --- |
| weekly_tz_by_channel | 12.5 | 379 | 30.3× faster |
| distinct_customers_by_country | 9.0 | 108 | 12.0× faster |
| join_country_category | 6.8 | 69.5 | 10.2× faster |
| daily_2024_filtered | 0.61 | 3.7 | 6.1× faster |
| top_users_high_card | 11.4 | 57.0 | 5.0× faster |
| revenue_by_status | 4.6 | 17.4 | 3.8× faster |
| contains_filter_having | 2.5 | 9.1 | 3.6× faster |
| monthly_revenue | 8.1 | 26.8 | 3.3× faster |
| count_all | 0.25 | 0.23 | 1.1× slower |
| ungrouped_recent | 2.6 | 1.1 | 2.4× slower |

The largest gains come from work done at load time.

- *Time-zone bucketing (30×)* uses an offset table plus a per-day bucket table.
- *Distinct count over a join (12×)* uses a bitset per group plus a pre-built join index.
- *Two-way join (10×)* uses array lookups, with no hash join.

DuckDB wins on raw-row retrieval (`ungrouped_recent`) and ties on a bare count, where there is no
aggregation to specialise.

| Throughput (8 concurrent clients) | Queries per second |
| --- | --- |
| Result cache bypassed | 170 |
| Result cache on | 190,000 |

**Optimizations that moved the numbers.**

| Change | Query | p50 before | p50 after |
| --- | --- | --- | --- |
| Per-day lookup table for month buckets | monthly_revenue | 21 ms | 8.1 ms |
| Dense grouping up to 256K groups (was 64K) | top_users_high_card | 35.5 ms | 11.4 ms |
| Bitset count_distinct | distinct_customers_by_country | 17.8 ms | 9.0 ms |
| Accumulator lanes plus skipping redundant counters | revenue_by_status | 11.3 ms | 4.6 ms |
| Register accumulation with no dimensions | count_all | 4.4 ms | 0.25 ms |

The comparison favours cube-db's design point. DuckDB is a general SQL engine that plans each query
from scratch. cube-db is specialised for one query shape and spends load time on dictionaries,
join indices and zone maps. Reproduce the numbers with `bench/run.sh`.

## Trade-offs, limitations and future work

The design deliberately accepts memory use and a narrower query language in exchange for
simplicity and speed.

| Trade-off | What we gain | What it costs | Next step |
| --- | --- | --- | --- |
| Everything in memory | No I/O on the query path and simple code | Data must fit in RAM. The 10M-row sample takes about 600 MB. | Memory-map the binary cache and add compression (bit-packing, run-length) |
| Read-only data loaded from files | No locking or versioning, and cached results never go stale | New data needs a reload, which takes about 0.5 s from the cache | Append-only ingestion plus a file watcher that reloads and clears the cache |
| Many-to-one join indices built at load | A join costs one array read per row | Join keys must be unique. One-to-many joins as the root are not fanned out. | Fan-out joins, with Cube's deduplication of measures |
| Cube query format, not SQL | A small, predictable planner and a stable API | No ad-hoc SQL, window functions or subqueries | Rolling-window measures and `pre_aggregations` as materialized rollups |
| Single process | Zero setup | One machine's cores and memory | Partitioning by time across processes, if ever needed |
| Loose CSV type inference | Works on messy files without configuration | A column with one stray value widens to string | Already mitigated, since model types pin column types |

**Testing.** 25 unit tests cover parsers, time arithmetic, expression parsing and predicates. 15
integration tests cover every filter operator, joins, time zones, NULL semantics, paging,
blending and errors on hand-checked fixtures. A differential test generates a seeded 300K-row
dataset, runs grouped, filtered, joined and time-bucketed queries over it and compares every
result with a naive row-by-row reference implementation.
