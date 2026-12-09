# cube-db

A fast, local, in-memory analytical database whose query language is the
[Cube REST API JSON query format](https://docs.cube.dev/reference/core-data-apis/rest-api/query-format),
with measures, dimensions, filters, time dimensions, segments, ordering and paging. You describe
your CSV files with a Cube-style YAML data model, then query them from the CLI, an interactive
shell, a browser playground or the HTTP API. Cube clients such as `@cubejs-client/core` can talk
to the HTTP API.

For more details of the design, please check the [design document](DESIGN.md).

## Demo

GitHub's video player starts muted, so press the speaker icon in the bottom right corner of the video to turn on the sound.

https://github.com/user-attachments/assets/99528bb7-d96e-4413-bb16-fe9cbd7ff453

## Quick start

```bash
cargo build --release
./target/release/cube-db sample --rows 10000000          # 10M-row e-commerce dataset + model in ./sample
export CUBE_DB_MODEL=sample/model.yml

./target/release/cube-db query '{"measures":["orders.revenue","orders.count"],"dimensions":["orders.status"]}'
./target/release/cube-db serve                           # http://127.0.0.1:4000 (playground + API)
```

```
┌───────────────┬────────────────┬──────────────┐
│ orders.status │ orders.revenue │ orders.count │
├───────────────┼────────────────┼──────────────┤
│ completed     │  2204732627.25 │      6998746 │
│ shipped       │    378176914.8 │      1201373 │
│ processing    │   315594759.88 │      1001002 │
│ cancelled     │   157537888.69 │       499659 │
│ returned      │    94381288.73 │       299220 │
└───────────────┴────────────────┴──────────────┘
5 row(s) in 4.78 ms  [strategy dense, 10000000 of 10000000 rows matched, 0/153 blocks skipped]
```

## Contents

- [Demo](#demo)
- [Quick start](#quick-start)
- [Commands](#commands)
- [Data model](#data-model)
- [Query language](#query-language)
- [HTTP API](#http-api)
- [Architecture](#architecture)
- [Performance](#performance)
- [Development](#development)

The design rationale (product and architecture decisions, trade-offs) is in [DESIGN.md](DESIGN.md).

## Commands

| Command | Purpose |
|---|---|
| `cube-db serve [-p 4000] [--host 127.0.0.1]` | REST API and browser playground |
| `cube-db query [JSON \| -f file \| stdin] [--format table\|json\|csv] [--explain]` | Run one query |
| `cube-db shell` | REPL that takes pasted JSON queries and prints tables (`\meta`, `\explain <json>`, `\json <json>`, `\q`) |
| `cube-db meta [--json]` | List cubes, measures, dimensions and segments |
| `cube-db ingest` | Load everything, build the binary caches and print per-column stats |
| `cube-db sample [--rows N]` | Generate a deterministic sample dataset and model |
| `cube-db bench [--queries file.json]` | Latency (min/p50/p95) and throughput, uncached and cached |

Options shared by every command

| Option | Meaning |
|---|---|
| `-m, --model` / `CUBE_DB_MODEL` | Model YAML or JSON file, or a directory of them |
| `--threads` / `CUBE_DB_THREADS` | Worker threads (all cores by default) |
| `--default-limit` | Row limit when a query sets none (10000 by default, as in Cube) |
| `--max-limit` | Largest limit a query may ask for |
| `--cache-entries` | Result-cache size, where 0 disables it |
| `--no-table-cache` | Neither read nor write the `.cube-db/` binary cache |

The first load parses the CSV files, which takes about 3 s for a 645 MB, 10M-row file. It then
writes a binary columnar copy to `.cube-db/` next to each file. Later loads read that copy (about
0.45 s). The cache is rebuilt automatically when the source file's size or mtime changes, or when
the model's type hints change.

## Data model

The model follows Cube's YAML schema. Keys cube-db does not use (`description`, `meta`,
`shown`, `pre_aggregations` and so on) are accepted and ignored, so existing Cube models mostly
load unchanged once `sql_table` points to a file.

```yaml
cubes:
  - name: orders
    sql_table: orders.csv            # CSV or TSV, relative to the model file (aliases data and file)
    joins:
      - name: users
        relationship: many_to_one    # also one_to_one, one_to_many / belongs_to, has_many, has_one
        sql: "{CUBE}.user_id = {users}.id"
    dimensions:
      - { name: status,     sql: status,     type: string }
      - { name: amount,     sql: amount,     type: number }
      - { name: created_at, sql: created_at, type: time }
      - name: size                   # computed dimension
        type: string
        case:
          when:
            - { sql: "{CUBE}.quantity >= 4", label: bulk }
          else: { label: single }
    measures:
      - { name: count,   type: count }
      - { name: revenue, sql: amount, type: sum, format: currency }
      - name: completed_count
        type: count
        filters: [ { sql: "{CUBE}.status = 'completed'" } ]
      - name: completion_rate        # formula over other measures
        type: number
        sql: "100.0 * {completed_count} / {count}"
      - { name: avg_unit_price, sql: "{CUBE}.amount / {CUBE}.quantity", type: avg }
    segments:
      - { name: high_value, sql: "{CUBE}.amount > 500" }
```

- **Measure types** are `count`, `count_distinct`, `count_distinct_approx` (HyperLogLog, about 2%
  error), `sum`, `avg`, `min`, `max` and `number` (an arithmetic formula over other measures).
  Measures can carry `filters`.
- **Dimension types** are `string`, `number`, `time` and `boolean`. Type hints pin a column's
  type. Without hints, types are inferred from the CSV. Values like `00123` stay strings.
- **Expressions** in `sql`, segments and `case` conditions can use
  - column references such as `col`, `{CUBE}.col`, `{other_cube}.col`, `{other_cube.col}` and `{member}`
  - arithmetic with `+ - * /`
  - comparisons with `= <> != < <= > >=`
  - logic with `AND OR NOT`, `IN (...)`, `LIKE`, `ILIKE`, `BETWEEN` and `IS [NOT] NULL`

  Arithmetic over columns is computed once at load time into a derived column.
- **Joins** are many-to-one lookups on a unique key, which cube-db checks at load time. A query
  may use members from any cube reachable through joins. The query's root cube is the one that
  can reach all the others. Multi-hop paths are composed and cached.
- **NULLs** come from empty CSV fields and from `NULL`, `null` and `\N`.

## Query language

All of the Cube query format is supported.

| Field | Notes |
|---|---|
| `measures`, `dimensions` | Members from one cube or from cubes joined to it |
| `filters` | Every operator (`equals`, `notEquals`, `contains`, `notContains`, `startsWith`, `notStartsWith`, `endsWith`, `notEndsWith`, `gt`, `gte`, `lt`, `lte`, `set`, `notSet`, `inDateRange`, `notInDateRange`, `beforeDate`, `beforeOrOnDate`, `afterDate`, `afterOrOnDate` and `measureFilter`). Nested `and`/`or` groups. A filter on a measure becomes a HAVING clause. |
| `timeDimensions` | `granularity` from second through year. Weeks start on Monday. `dateRange` is absolute or relative (`today`, `last 7 days`, `this quarter`, `from 3 months ago to now` and more). `compareDateRange` returns one result set per range. |
| `segments` | Named filters from the model |
| `order` | Object form or array form, on any requested member. The default is the first time dimension ascending, else the first measure descending, else the first dimension ascending. |
| `limit`, `offset`, `total` | `total` reports the row count before the limit |
| `timezone` | Any IANA zone. Buckets and date ranges use local time, including DST changes. |
| `ungrouped` | Returns raw rows without aggregation. Stops early once the limit is reached. |
| `joinHints` | Accepted. There is one join path per cube pair, so the hints are not needed. |

Filter semantics match Cube's SQL. `notEquals`, `notContains` and the other negated operators
also match NULLs. Comparisons with NULL never match. Values are compared using the member's
type.

The response format matches Cube's, with `query`, `data`, `annotation`, `total` and
`lastRefreshTime`. It adds a `stats` field with execution details. Numbers are returned as JSON
strings, as Cube does, unless they are safe to represent as JSON numbers. An array of queries
returns `{"queryType":"blendingQuery","results":[...]}`.

## HTTP API

| Endpoint | |
|---|---|
| `POST /cubejs-api/v1/load` | Body `{"query": {...}}` (or a bare query). Also accepts `GET ?query=<json>`. |
| `GET /cubejs-api/v1/meta` | Cubes and their members, in Cube's format |
| `POST /cubejs-api/v1/explain` | The physical plan, with filters, block pruning and the group-by strategy |
| `GET /` | Playground with a clickable data model, a JSON query editor, the execution plan and table or JSON results |
| `GET /readyz`, `/livez` | Health checks |

User errors return `400 {"error": "..."}` and suggest close matches, for example
`Unknown member 'orders.revnue'. Did you mean 'orders.revenue'?`. CORS is enabled.

## Architecture

<img src="docs/cube-db-architecture.png" alt="cube-db architecture, with the load path that runs once and the query path that runs per request" width="600">

All expensive preparation happens once at load time, so each query is a plan plus one parallel
scan. The editable source of this diagram is [docs/architecture.excalidraw](docs/architecture.excalidraw).

```
src/
  storage/   columnar tables, CSV ingestion + type inference, binary cache format
  model/     YAML schema, expression parser, members, joins
  query/     request parsing, filters → logical conditions → physical predicates, time, planner
  exec/      block scans, group keys, aggregate states, group-by strategies, sorting
  engine.rs  query entry point, result cache, compareDateRange / blending
  server.rs  axum HTTP server          main.rs  CLI          bench.rs  benchmark
```

- **Storage.** Each column is a typed array in memory.
  - Strings are dictionary-encoded with a sorted dictionary, so `equals`, `contains`, `LIKE` and
    range tests are evaluated once per distinct value, not once per row.
  - Times are epoch milliseconds stored as `i64`.
  - NULLs use sentinel codes, or a validity bitmap only when a column contains NULLs.
  - Every block of 64K rows has min/max statistics, so range filters skip blocks.
- **Predicates.** Filters compile into a tree of typed tests, namely dictionary-code bitsets,
  integer ranges and integer sets. Conditions on the same column are merged, which turns a date
  range into a single range test. A filter on a joined cube is evaluated once over that cube's
  table and then probed per row through the join index.
- **Execution.** Worker threads take 64K-row blocks from a shared counter (morsel-driven
  parallelism). Each block is filtered into a selection vector, then group keys are computed as
  mixed-radix ordinals.
  - The **dense** strategy is used when the key space is small (≤ 256K) and indexes arrays
    directly. Groups with few rows are spread over 4 accumulator lanes to break dependency
    chains. Queries without dimensions accumulate in registers.
  - The **hash** strategy is used otherwise, with packed `u64` keys or wide keys and a
    partitioned parallel merge.
- **Aggregates.**
  - Float columns with a fixed number of decimal places are summed exactly as scaled integers,
    so revenue never shows rounding noise.
  - `count_distinct` over a small domain (dictionary codes or a narrow integer range) uses
    bitsets, otherwise hash sets.
  - Day-or-coarser time buckets are looked up in a per-day table instead of recomputing the
    calendar for each row.
- **Ordering.** Top-K selection (`select_nth_unstable`) is used when there is a limit. NULLs sort
  last ascending and first descending, as in PostgreSQL.
- **Result cache.** An LRU cache is keyed by the normalized query. It is bypassed for relative
  date ranges and when `renewQuery` is set.

## Performance

These numbers come from an Apple M3 (8 cores) with 10M orders × 100K users × 1K products
(`cube-db sample --rows 10000000`), measured with `cube-db bench`. DuckDB 1.4.5 ran equivalent
SQL on the same CSVs in memory, also with 8 threads (`bench/duckdb_compare.py`). Reproduce
everything with `bench/run.sh`. The method, the query list and the options are in
[bench/README.md](bench/README.md). Times are p50 latencies in milliseconds.

| Query | cube-db | DuckDB |
|---|---:|---:|
| count_all | 0.25 | 0.23 |
| revenue_by_status (5 groups) | 4.6 | 17.4 |
| monthly_revenue (sum + avg by month) | 8.1 | 26.8 |
| daily_2024_filtered (date range + IN) | 0.61 | 3.7 |
| join_country_category (2 joins) | 6.8 | 69.5 |
| weekly_tz_by_channel (time zone + filtered measure) | 12.5 | 379 |
| distinct_customers_by_country (join + count distinct) | 9.0 | 108 |
| top_users_high_card (100K groups, top 10) | 11.4 | 57.0 |
| contains_filter_having (join + contains + having) | 2.5 | 9.1 |
| ungrouped_recent (raw rows, order by, limit) | 2.6 | 1.1 |

With 8 concurrent clients running a mix of these queries, throughput is about 170 queries/s with
the result cache bypassed and about 190,000 queries/s when results are cached.

## Development

```bash
cargo test --release      # unit tests + integration tests
cargo clippy --all-targets
```

The integration tests have two parts.

- Small hand-checked fixtures cover every operator, joins, time zones, NULL semantics, paging,
  blending and errors.
- A differential test on a seeded 300K-row dataset checks results against a naive reference
  implementation.
