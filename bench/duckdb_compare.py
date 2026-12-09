"""Runs the `cube-db bench` sample suite as equivalent SQL on DuckDB, for a reference point.

Usage is `python bench/duckdb_compare.py sample/` (needs `pip install duckdb`).
"""
import statistics
import sys
import time

import duckdb

QUERIES = {
    "count_all": "SELECT count(*) FROM orders",
    "revenue_by_status": "SELECT status, count(*), sum(amount) FROM orders GROUP BY 1 ORDER BY 2 DESC",
    "monthly_revenue": "SELECT date_trunc('month', created_at) m, sum(amount), avg(amount) FROM orders GROUP BY 1 ORDER BY 1",
    "daily_2024_filtered": """SELECT date_trunc('day', created_at), count(*) FROM orders
        WHERE created_at BETWEEN TIMESTAMP '2024-01-01' AND TIMESTAMP '2024-03-31 23:59:59.999'
          AND status IN ('completed', 'shipped') GROUP BY 1 ORDER BY 1""",
    "join_country_category": """SELECT u.country, p.category, sum(o.amount) FROM orders o
        LEFT JOIN users u ON o.user_id = u.id LEFT JOIN products p ON o.product_id = p.id
        GROUP BY 1, 2 ORDER BY 3 DESC""",
    "weekly_tz_by_channel": """SELECT channel,
          date_trunc('week', timezone('America/Los_Angeles', timezone('UTC', created_at))) w,
          count(*), 100.0 * count(*) FILTER (WHERE status = 'completed') / count(*)
        FROM orders GROUP BY 1, 2 ORDER BY 2""",
    "distinct_customers_by_country": """SELECT u.country, count(DISTINCT o.user_id) FROM orders o
        LEFT JOIN users u ON o.user_id = u.id GROUP BY 1 ORDER BY 2 DESC""",
    "top_users_high_card": "SELECT user_id, sum(amount) FROM orders GROUP BY 1 ORDER BY 2 DESC LIMIT 10",
    "contains_filter_having": """SELECT p.name, sum(o.amount) FROM orders o LEFT JOIN products p ON o.product_id = p.id
        WHERE p.name ILIKE '%electronics%' GROUP BY 1 HAVING sum(o.amount) > 10000 ORDER BY 2 DESC LIMIT 20""",
    "ungrouped_recent": """SELECT id, amount, created_at FROM orders
        WHERE created_at > TIMESTAMP '2024-12-01 23:59:59.999' ORDER BY amount DESC LIMIT 10""",
}


def main(data_dir: str, iterations: int = 20) -> None:
    con = duckdb.connect()
    con.execute("SET threads = 8")
    t = time.perf_counter()
    for table in ("orders", "users", "products"):
        con.execute(f"CREATE TABLE {table} AS SELECT * FROM read_csv_auto('{data_dir}/{table}.csv')")
    print(f"DuckDB {duckdb.__version__}: loaded CSVs in {time.perf_counter() - t:.2f}s\n")
    print(f"{'query':<32} {'rows':>6} {'min ms':>9} {'p50 ms':>9} {'p95 ms':>9}")
    for name, sql in QUERIES.items():
        rows = con.execute(sql).fetchall()
        times = []
        for _ in range(iterations):
            t = time.perf_counter()
            con.execute(sql).fetchall()
            times.append((time.perf_counter() - t) * 1000)
        times.sort()
        p95 = times[round((len(times) - 1) * 0.95)]
        print(f"{name:<32} {len(rows):>6} {times[0]:>9.2f} {statistics.median(times):>9.2f} {p95:>9.2f}")


if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else "sample")
