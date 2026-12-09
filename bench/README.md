# Benchmarks

One command reproduces every number in the main README and the design document.

```bash
bench/run.sh                    # build, generate 10M orders, run cube-db, then DuckDB if installed
ROWS=1000000 bench/run.sh       # smaller dataset
PYTHON=.venv/bin/python bench/run.sh   # use a Python that has `pip install duckdb`
```

Results are printed and also saved to `bench/results/cube-db-<time>.txt` and
`bench/results/duckdb-<time>.txt`.

Environment variables

| Variable | Default | Meaning |
|---|---|---|
| `ROWS` | `10000000` | Orders in the generated dataset. The dataset is regenerated when the row count differs. |
| `DATA` | `sample/` | Dataset and model directory |
| `ITERATIONS` | `20` | Timed runs per query |
| `DURATION` | `4` | Seconds per throughput test |
| `PYTHON` | `python3` | Interpreter for the DuckDB comparison. Skipped if it cannot import `duckdb`. |

## What is measured

**Dataset.** `cube-db sample` generates a deterministic e-commerce star schema.

- `orders` is the fact table, sorted by `created_at`, with NULLs in `channel` and `discount`.
- `users` (100K rows) and `products` (1K rows) are joined many-to-one.

At 10M orders the CSV is 645 MB.

**Latency.** `cube-db bench` runs each query once to warm up, then `ITERATIONS` times with the
result cache bypassed (`renewQuery`). It reports min, p50 and p95 wall time inside the engine,
covering planning, execution and building the result.

**Throughput.** 8 client threads run the query mix for `DURATION` seconds. This happens twice,
first with the result cache bypassed and then with it on (repeated dashboard queries).

**DuckDB reference.** `duckdb_compare.py` loads the same CSVs into in-memory DuckDB tables and
runs equivalent SQL with `SET threads = 8`. Times include fetching results into Python.

| Query | What it exercises |
|---|---|
| `count_all` | Global aggregate, no dimensions |
| `revenue_by_status` | Low-cardinality string group-by, count + sum |
| `monthly_revenue` | Month buckets, sum + avg |
| `daily_2024_filtered` | Date range (zone-map pruning) + `equals` filter on 2 values |
| `join_country_category` | Group by two joined dimensions |
| `weekly_tz_by_channel` | Week buckets in `America/Los_Angeles`, formula measure with a filtered count |
| `distinct_customers_by_country` | `count_distinct` grouped by a joined dimension |
| `top_users_high_card` | 100K groups, ordered by revenue, top 10 |
| `contains_filter_having` | `contains` on a joined string, measure filter (HAVING), limit |
| `ungrouped_recent` | Raw rows after a date, ordered by amount, limit 10 |

## Reference results

Apple M3, 8 cores, 24 GB, macOS. p50 latency in ms, 10M orders.

| Query | cube-db | DuckDB 1.4.5 |
|---|---:|---:|
| count_all | 0.25 | 0.23 |
| revenue_by_status | 4.6 | 17.4 |
| monthly_revenue | 8.1 | 26.8 |
| daily_2024_filtered | 0.61 | 3.7 |
| join_country_category | 6.8 | 69.5 |
| weekly_tz_by_channel | 12.5 | 379 |
| distinct_customers_by_country | 9.0 | 108 |
| top_users_high_card | 11.4 | 57.0 |
| contains_filter_having | 2.5 | 9.1 |
| ungrouped_recent | 2.6 | 1.1 |

Throughput is about 170 queries/s with the result cache bypassed and about 190,000 queries/s with
it on.

On a laptop, results vary by up to about 30% between runs because of heat and background load.
Compare min and p50 across repeated runs, and run both engines back to back.

## Your own queries

```bash
cube-db bench -m your/model.yml --queries my_queries.json
```

`my_queries.json` maps a name to a Cube query.

```json
{
  "by_status": { "measures": ["orders.count"], "dimensions": ["orders.status"] },
  "last_week": { "measures": ["orders.revenue"],
                 "timeDimensions": [{ "dimension": "orders.created_at", "granularity": "day", "dateRange": "last 7 days" }] }
}
```
