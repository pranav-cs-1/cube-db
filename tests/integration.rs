//! End-to-end tests through the public engine API.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{DateTime, Datelike, Offset, TimeZone};
use serde_json::{json, Value};

use cube_db::engine::parse_query;
use cube_db::{Engine, EngineConfig, LoadOptions, Model};

fn temp_dir(name: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!("cube-db-test-{}-{name}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn engine_for(dir: &Path) -> Engine {
    let model = Model::load(&dir.join("model.yml"), &LoadOptions { use_cache: false }).unwrap();
    Engine::new(model, EngineConfig { cache_entries: 0, ..Default::default() })
}

/// Runs a query through the full `/load` path and returns the parsed response.
fn load(engine: &Engine, q: Value) -> Value {
    serde_json::from_slice(&engine.load(&q).unwrap_or_else(|e| panic!("query failed: {e}\n{q}"))).unwrap()
}

fn data(engine: &Engine, q: Value) -> Vec<Value> {
    load(engine, q)["data"].as_array().unwrap().clone()
}

fn err(engine: &Engine, q: Value) -> String {
    match engine.load(&q) {
        Ok(_) => panic!("expected an error for {q}"),
        Err(e) => e.to_string(),
    }
}

// ---- hand-checked fixture ---------------------------------------------------------------------

const SMALL_MODEL: &str = r#"
cubes:
  - name: orders
    sql_table: orders.csv
    joins:
      - name: users
        relationship: many_to_one
        sql: "{CUBE}.user_id = {users.id}"
    dimensions:
      - { name: id, sql: id, type: number, primary_key: true }
      - { name: status, sql: status, type: string }
      - { name: amount, sql: amount, type: number }
      - { name: created_at, sql: created_at, type: time }
      - { name: zip, sql: zip, type: string }
      - name: bucket
        type: string
        case:
          when:
            - { sql: "{CUBE}.amount >= 100", label: big }
          else: { label: small }
    measures:
      - { name: count, type: count }
      - { name: revenue, sql: amount, type: sum }
      - { name: avg_amount, sql: amount, type: avg }
      - { name: max_amount, sql: amount, type: max }
      - { name: users, sql: user_id, type: count_distinct }
      - { name: paid_count, type: count, filters: [ { sql: "{CUBE}.status = 'paid'" } ] }
      - { name: paid_share, type: number, sql: "{paid_count} / {count}" }
      - { name: double_revenue, sql: "{CUBE}.amount * 2", type: sum }
      - { name: last_order, sql: created_at, type: max }
    segments:
      - { name: paid, sql: "{CUBE}.status = 'paid'" }
      - { name: from_vips, sql: "{users}.vip = true" }
  - name: users
    sql_table: users.csv
    dimensions:
      - { name: id, sql: id, type: number, primary_key: true }
      - { name: name, sql: name, type: string }
      - { name: country, sql: country, type: string }
      - { name: vip, sql: vip, type: boolean }
    measures:
      - { name: count, type: count }
"#;

fn small() -> Engine {
    let dir = temp_dir("small");
    std::fs::write(dir.join("model.yml"), SMALL_MODEL).unwrap();
    std::fs::write(
        dir.join("orders.csv"),
        "id,user_id,status,amount,created_at,zip\n\
         1,1,paid,100.5,2024-01-15 10:00:00,02139\n\
         2,1,paid,50,2024-01-20 23:30:00,10001\n\
         3,2,refunded,20,2024-02-01 00:00:00,\n\
         4,3,paid,,2024-02-10 12:00:00,02139\n\
         5,9,pending,300,2024-03-05 08:00:00,94110\n\
         6,2,paid,75.25,2024-03-31 23:59:59,10001\n",
    )
    .unwrap();
    std::fs::write(dir.join("users.csv"), "id,name,country,vip\n1,Ann,US,true\n2,Bob,DE,false\n3,Cy,US,\n").unwrap();
    engine_for(&dir)
}

#[test]
fn groups_and_aggregates() {
    let e = small();
    let rows = data(
        &e,
        json!({"measures": ["orders.count", "orders.revenue", "orders.avg_amount", "orders.max_amount", "orders.users"],
               "dimensions": ["orders.status"], "order": {"orders.status": "asc"}}),
    );
    assert_eq!(
        rows,
        vec![
            json!({"orders.status": "paid", "orders.count": 4, "orders.revenue": 225.75, "orders.avg_amount": 75.25, "orders.max_amount": 100.5, "orders.users": 3}),
            json!({"orders.status": "pending", "orders.count": 1, "orders.revenue": 300.0, "orders.avg_amount": 300.0, "orders.max_amount": 300.0, "orders.users": 1}),
            json!({"orders.status": "refunded", "orders.count": 1, "orders.revenue": 20.0, "orders.avg_amount": 20.0, "orders.max_amount": 20.0, "orders.users": 1}),
        ]
    );
}

#[test]
fn global_aggregate_returns_one_row_even_when_empty() {
    let e = small();
    let rows = data(&e, json!({"measures": ["orders.count", "orders.revenue"],
        "filters": [{"member": "orders.status", "operator": "equals", "values": ["nope"]}]}));
    assert_eq!(rows, vec![json!({"orders.count": 0, "orders.revenue": null})]);
}

#[test]
fn measure_filters_formulas_and_derived_columns() {
    let e = small();
    let rows = data(&e, json!({"measures": ["orders.paid_count", "orders.paid_share", "orders.double_revenue", "orders.count"]}));
    assert_eq!(rows[0]["orders.paid_count"], 4);
    assert!((rows[0]["orders.paid_share"].as_f64().unwrap() - 4.0 / 6.0).abs() < 1e-9);
    assert_eq!(rows[0]["orders.double_revenue"], 1091.5);
}

#[test]
fn case_dimension() {
    let e = small();
    let rows = data(&e, json!({"measures": ["orders.count"], "dimensions": ["orders.bucket"], "order": [["orders.bucket", "asc"]]}));
    // amount NULL falls to the else branch.
    assert_eq!(rows, vec![json!({"orders.bucket": "big", "orders.count": 2}), json!({"orders.bucket": "small", "orders.count": 4})]);
}

#[test]
fn string_dimensions_keep_leading_zeros_and_nulls() {
    let e = small();
    let rows = data(&e, json!({"measures": ["orders.count"], "dimensions": ["orders.zip"], "order": {"orders.zip": "asc"}}));
    let zips: Vec<Value> = rows.iter().map(|r| r["orders.zip"].clone()).collect();
    assert_eq!(zips, vec![json!("02139"), json!("10001"), json!("94110"), Value::Null]);
}

#[test]
fn filter_operators() {
    let e = small();
    let count = |filters: Value| -> i64 {
        data(&e, json!({"measures": ["orders.count"], "filters": filters}))[0]["orders.count"].as_i64().unwrap()
    };
    let f = |member: &str, op: &str, values: Value| json!([{"member": member, "operator": op, "values": values}]);
    assert_eq!(count(f("orders.status", "equals", json!(["paid", "pending"]))), 5);
    assert_eq!(count(f("orders.status", "notEquals", json!(["paid"]))), 2);
    assert_eq!(count(f("orders.status", "contains", json!(["AI"]))), 4);
    assert_eq!(count(f("orders.status", "startsWith", json!(["ref", "pen"]))), 2);
    assert_eq!(count(f("orders.status", "endsWith", json!(["ed"]))), 1);
    assert_eq!(count(f("orders.status", "notStartsWith", json!(["p"]))), 1);
    assert_eq!(count(f("orders.amount", "gt", json!(["75.25"]))), 2);
    assert_eq!(count(f("orders.amount", "gte", json!([75.25]))), 3);
    assert_eq!(count(f("orders.amount", "lt", json!(["50"]))), 1);
    assert_eq!(count(f("orders.amount", "lte", json!(["50"]))), 2);
    assert_eq!(count(f("orders.amount", "equals", json!(["100.5", "20"]))), 2);
    assert_eq!(count(json!([{"member": "orders.amount", "operator": "set"}])), 5);
    assert_eq!(count(json!([{"member": "orders.amount", "operator": "notSet"}])), 1);
    // not* operators keep NULLs unless null is listed (Cube semantics).
    assert_eq!(count(f("orders.zip", "notEquals", json!(["02139"]))), 4);
    assert_eq!(count(f("orders.zip", "notEquals", json!(["02139", null]))), 3);
    assert_eq!(count(f("orders.zip", "notContains", json!(["021"]))), 4);
    assert_eq!(count(f("orders.zip", "equals", json!([null]))), 1);
    assert_eq!(count(f("orders.created_at", "inDateRange", json!(["2024-01-01", "2024-01-31"]))), 2);
    assert_eq!(count(f("orders.created_at", "notInDateRange", json!(["2024-01-01", "2024-01-31"]))), 4);
    assert_eq!(count(f("orders.created_at", "beforeDate", json!(["2024-02-01"]))), 2);
    assert_eq!(count(f("orders.created_at", "beforeOrOnDate", json!(["2024-02-01"]))), 3);
    assert_eq!(count(f("orders.created_at", "afterDate", json!(["2024-03-05"]))), 1);
    assert_eq!(count(f("orders.created_at", "afterOrOnDate", json!(["2024-03-05"]))), 2);
    assert_eq!(count(f("orders.created_at", "onTheDate", json!(["2024-01-20"]))), 1);
    assert_eq!(count(f("users.vip", "equals", json!(["true"]))), 2);
    assert_eq!(
        count(json!([{"or": [
            {"member": "orders.status", "operator": "equals", "values": ["pending"]},
            {"and": [{"member": "orders.status", "operator": "equals", "values": ["paid"]},
                     {"member": "orders.amount", "operator": "gt", "values": ["80"]}]}]}])),
        2
    );
}

#[test]
fn joins_are_left_joins_and_filters_lift_through_them() {
    let e = small();
    let rows = data(&e, json!({"measures": ["orders.count"], "dimensions": ["users.country"], "order": {"users.country": "asc"}}));
    // Order 5 references user 9, which does not exist, so it groups under NULL.
    assert_eq!(
        rows,
        vec![json!({"users.country": "DE", "orders.count": 2}), json!({"users.country": "US", "orders.count": 3}), json!({"users.country": null, "orders.count": 1})]
    );
    let rows = data(&e, json!({"measures": ["orders.revenue"], "segments": ["orders.from_vips"]}));
    assert_eq!(rows[0]["orders.revenue"], 150.5);
    let rows = data(&e, json!({"measures": ["orders.count"],
        "filters": [{"member": "users.country", "operator": "notSet"}]}));
    assert_eq!(rows[0]["orders.count"], 1);
    // Dimension-only query rooted on the joined cube.
    let rows = data(&e, json!({"dimensions": ["users.name"], "order": {"users.name": "desc"}}));
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["users.name"], "Cy");
}

#[test]
fn time_dimensions_granularities_and_timezones() {
    let e = small();
    let rows = data(&e, json!({"measures": ["orders.count"],
        "timeDimensions": [{"dimension": "orders.created_at", "granularity": "month", "dateRange": ["2024-01-01", "2024-03-31"]}]}));
    assert_eq!(
        rows,
        vec![
            json!({"orders.created_at.month": "2024-01-01T00:00:00.000", "orders.created_at": "2024-01-01T00:00:00.000", "orders.count": 2}),
            json!({"orders.created_at.month": "2024-02-01T00:00:00.000", "orders.created_at": "2024-02-01T00:00:00.000", "orders.count": 2}),
            json!({"orders.created_at.month": "2024-03-01T00:00:00.000", "orders.created_at": "2024-03-01T00:00:00.000", "orders.count": 2}),
        ]
    );
    // In Tokyo (UTC+9) order 2 (Jan 20 23.30Z) falls on Jan 21 and order 6 (Mar 31 23.59Z) moves to April.
    let rows = data(&e, json!({"measures": ["orders.count"], "timezone": "Asia/Tokyo",
        "timeDimensions": [{"dimension": "orders.created_at", "granularity": "month"}]}));
    let months: Vec<(String, i64)> =
        rows.iter().map(|r| (r["orders.created_at.month"].as_str().unwrap().to_string(), r["orders.count"].as_i64().unwrap())).collect();
    assert_eq!(months.last().unwrap(), &("2024-04-01T00:00:00.000".to_string(), 1));
    // Date ranges are interpreted in the query time zone.
    let rows = data(&e, json!({"measures": ["orders.count"], "timezone": "Asia/Tokyo",
        "timeDimensions": [{"dimension": "orders.created_at", "dateRange": ["2024-01-21", "2024-01-21"]}]}));
    assert_eq!(rows[0]["orders.count"], 1);
    // Inline granularity in `dimensions` and time measures rendered in the query zone.
    let rows = data(&e, json!({"measures": ["orders.last_order"], "dimensions": ["orders.created_at.year"], "timezone": "Asia/Tokyo"}));
    assert_eq!(rows[0]["orders.last_order"], "2024-04-01T08:59:59.000");
}

#[test]
fn having_order_limit_offset_total() {
    let e = small();
    let resp = load(&e, json!({"measures": ["orders.count"], "dimensions": ["orders.id"],
        "filters": [{"member": "orders.count", "operator": "gte", "values": ["1"]}],
        "order": [["orders.id", "desc"]], "limit": 2, "offset": 1, "total": true}));
    assert_eq!(resp["total"], 6);
    let ids: Vec<i64> = resp["data"].as_array().unwrap().iter().map(|r| r["orders.id"].as_i64().unwrap()).collect();
    assert_eq!(ids, vec![5, 4]);
    let rows = data(&e, json!({"measures": ["orders.revenue"], "dimensions": ["orders.status"],
        "filters": [{"member": "orders.revenue", "operator": "gt", "values": ["100"]}]}));
    // The default order is the first measure descending.
    assert_eq!(rows.iter().map(|r| r["orders.status"].clone()).collect::<Vec<_>>(), vec![json!("pending"), json!("paid")]);
    // Measure filters may reference measures that are not selected.
    let rows = data(&e, json!({"dimensions": ["orders.status"], "measures": ["orders.count"],
        "filters": [{"member": "orders.revenue", "operator": "lt", "values": ["100"]}]}));
    assert_eq!(rows, vec![json!({"orders.status": "refunded", "orders.count": 1})]);
}

#[test]
fn ungrouped_queries() {
    let e = small();
    let rows = data(&e, json!({"dimensions": ["orders.id", "orders.status"], "measures": ["orders.revenue"],
        "ungrouped": true, "order": {"orders.revenue": "desc"}, "limit": 2}));
    // NULLs sort first in descending order (PostgreSQL convention), as in grouped queries.
    assert_eq!(rows, vec![json!({"orders.id": 4, "orders.status": "paid", "orders.revenue": null}),
                          json!({"orders.id": 5, "orders.status": "pending", "orders.revenue": 300.0})]);
    let rows = data(&e, json!({"dimensions": ["orders.id"], "ungrouped": true, "limit": 3}));
    assert_eq!(rows.iter().map(|r| r["orders.id"].as_i64().unwrap()).collect::<Vec<_>>(), vec![1, 2, 3]);
}

#[test]
fn compare_date_range_and_blending() {
    let e = small();
    let resp = load(&e, json!({"measures": ["orders.count"], "timeDimensions": [{"dimension": "orders.created_at",
        "compareDateRange": [["2024-01-01", "2024-01-31"], ["2024-02-01", "2024-02-29"]]}]}));
    assert_eq!(resp["queryType"], "compareDateRangeQuery");
    assert_eq!(resp["results"][0]["data"][0]["orders.count"], 2);
    assert_eq!(resp["results"][1]["data"][0]["orders.count"], 2);
    let resp = load(&e, json!([{"measures": ["orders.count"]}, {"measures": ["users.count"]}]));
    assert_eq!(resp["queryType"], "blendingQuery");
    assert_eq!(resp["results"][1]["data"][0]["users.count"], 3);
}

#[test]
fn response_shape_matches_cube() {
    let e = small();
    let resp = load(&e, json!({"query": {"measures": ["orders.count"], "timeDimensions": [{"dimension": "orders.created_at", "granularity": "day"}]}}));
    assert_eq!(resp["annotation"]["measures"]["orders.count"]["title"], "Orders Count");
    assert_eq!(resp["annotation"]["timeDimensions"]["orders.created_at.day"]["granularity"]["name"], "day");
    assert_eq!(resp["query"]["order"], json!([["orders.created_at.day", "asc"]]));
    assert_eq!(resp["query"]["limit"], 10000);
    assert!(resp["lastRefreshTime"].is_string());
    let meta = e.meta();
    assert_eq!(meta["cubes"][0]["name"], "orders");
    assert!(meta["cubes"][0]["measures"].as_array().unwrap().iter().any(|m| m["name"] == "orders.paid_share"));
}

#[test]
fn helpful_errors() {
    let e = small();
    assert!(err(&e, json!({"measures": ["orders.cuont"]})).contains("Did you mean 'orders.count'"));
    assert!(err(&e, json!({"measures": ["orders.count"], "filters": [{"member": "orders.amount", "operator": "gt", "values": ["+5"]}]}))
        .contains("decimal numbers"));
    assert!(err(&e, json!({"measures": ["orders.count"], "filters": [{"member": "orders.amount", "operator": "contains", "values": ["5"]}]}))
        .contains("not supported for number dimension"));
    assert!(err(&e, json!({"measures": ["orders.count"], "filters": [{"or": [
        {"member": "orders.count", "operator": "gt", "values": ["1"]},
        {"member": "orders.status", "operator": "equals", "values": ["paid"]}]}]})).contains("can not mix"));
    assert!(err(&e, json!({"measures": ["orders.count", "users.count"]})).contains("multiple cubes"));
    assert!(err(&e, json!({"measures": ["orders.count"], "timezone": "Mars/Base"})).contains("Unknown timezone"));
    assert!(err(&e, json!({"measures": ["orders.count"], "order": {"orders.status": "asc"}})).contains("Cannot order by"));
    assert!(err(&e, json!({})).contains("at least one measure"));
}

#[test]
fn table_cache_round_trips() {
    let dir = temp_dir("cache");
    std::fs::write(dir.join("model.yml"), SMALL_MODEL).unwrap();
    std::fs::write(dir.join("orders.csv"), "id,user_id,status,amount,created_at,zip\n1,1,paid,1.5,2024-01-01,007\n").unwrap();
    std::fs::write(dir.join("users.csv"), "id,name,country,vip\n1,Ann,US,true\n").unwrap();
    let q = json!({"measures": ["orders.revenue"], "dimensions": ["orders.zip", "users.country"]});
    let run = || {
        let model = Model::load(&dir.join("model.yml"), &LoadOptions { use_cache: true }).unwrap();
        let e = Engine::new(model, EngineConfig::default());
        data(&e, q.clone())
    };
    let first = run();
    assert!(dir.join(".cube-db/orders.csv.cdb").exists());
    assert_eq!(run(), first);
    assert_eq!(first, vec![json!({"orders.zip": "007", "users.country": "US", "orders.revenue": 1.5})]);
}

// ---- differential test against a naive implementation -----------------------------------------

struct Order {
    user: i64,
    product: i64,
    status: String,
    channel: Option<String>,
    amount: f64,
    created: i64,
}

fn read_csv(path: &Path) -> Vec<HashMap<String, String>> {
    let mut r = csv::Reader::from_path(path).unwrap();
    let headers: Vec<String> = r.headers().unwrap().iter().map(String::from).collect();
    r.records().map(|rec| headers.iter().cloned().zip(rec.unwrap().iter().map(String::from)).collect()).collect()
}

fn parse_ts(s: &str) -> i64 {
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap().and_utc().timestamp_millis()
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-6 * a.abs().max(b.abs()).max(1.0)
}

#[test]
fn differential_against_naive_reference() {
    let dir = temp_dir("diff");
    cube_db::sample::generate(&dir, &cube_db::sample::SampleOptions { orders: 300_000, users: 5_000, products: 200, seed: 7 }).unwrap();
    let e = engine_for(&dir);

    let orders: Vec<Order> = read_csv(&dir.join("orders.csv"))
        .into_iter()
        .map(|r| Order {
            user: r["user_id"].parse().unwrap(),
            product: r["product_id"].parse().unwrap(),
            status: r["status"].clone(),
            channel: Some(r["channel"].clone()).filter(|c| !c.is_empty()),
            amount: r["amount"].parse().unwrap(),
            created: parse_ts(&r["created_at"]),
        })
        .collect();
    let countries: HashMap<i64, String> =
        read_csv(&dir.join("users.csv")).into_iter().map(|r| (r["id"].parse().unwrap(), r["country"].clone())).collect();
    let categories: HashMap<i64, String> =
        read_csv(&dir.join("products.csv")).into_iter().map(|r| (r["id"].parse().unwrap(), r["category"].clone())).collect();

    // 1. Revenue, count and distinct customers by channel (with a NULL group).
    let mut expected: HashMap<Option<String>, (i64, f64, HashSet<i64>)> = HashMap::new();
    for o in &orders {
        let e = expected.entry(o.channel.clone()).or_default();
        e.0 += 1;
        e.1 += o.amount;
        e.2.insert(o.user);
    }
    let rows = data(&e, json!({"measures": ["orders.count", "orders.revenue", "orders.unique_customers"], "dimensions": ["orders.channel"]}));
    assert_eq!(rows.len(), expected.len());
    for r in &rows {
        let key = r["orders.channel"].as_str().map(String::from);
        let (c, s, u) = &expected[&key];
        assert_eq!(r["orders.count"].as_i64().unwrap(), *c);
        assert!(close(r["orders.revenue"].as_f64().unwrap(), *s), "{r}");
        assert_eq!(r["orders.unique_customers"].as_i64().unwrap(), u.len() as i64);
    }

    // 2. Monthly counts for completed/shipped orders in 2023 (zone maps skip blocks).
    let (lo, hi) = (parse_ts("2023-01-01 00:00:00"), parse_ts("2023-12-31 23:59:59") + 999);
    let mut expected: HashMap<String, i64> = HashMap::new();
    for o in orders.iter().filter(|o| o.created >= lo && o.created <= hi && (o.status == "completed" || o.status == "shipped")) {
        let d = DateTime::from_timestamp_millis(o.created).unwrap();
        *expected.entry(format!("{:04}-{:02}-01T00:00:00.000", d.year(), d.month())).or_default() += 1;
    }
    let resp = load(&e, json!({"measures": ["orders.count"],
        "timeDimensions": [{"dimension": "orders.created_at", "granularity": "month", "dateRange": ["2023-01-01", "2023-12-31"]}],
        "filters": [{"member": "orders.status", "operator": "equals", "values": ["completed", "shipped"]}]}));
    assert!(resp["stats"]["blocksSkipped"].as_u64().unwrap() > 0, "zone maps should skip blocks");
    let rows = resp["data"].as_array().unwrap();
    assert_eq!(rows.len(), 12);
    for r in rows {
        assert_eq!(r["orders.count"].as_i64().unwrap(), expected[r["orders.created_at.month"].as_str().unwrap()]);
    }

    // 3. Joins on both dimension tables, filtered through a join.
    let mut expected: HashMap<(String, String), f64> = HashMap::new();
    for o in orders.iter().filter(|o| countries[&o.user].starts_with("United")) {
        *expected.entry((countries[&o.user].clone(), categories[&o.product].clone())).or_default() += o.amount;
    }
    let rows = data(&e, json!({"measures": ["orders.revenue"], "dimensions": ["users.country", "products.category"],
        "filters": [{"member": "users.country", "operator": "startsWith", "values": ["united"]}]}));
    assert_eq!(rows.len(), expected.len());
    for r in &rows {
        let k = (r["users.country"].as_str().unwrap().to_string(), r["products.category"].as_str().unwrap().to_string());
        assert!(close(r["orders.revenue"].as_f64().unwrap(), expected[&k]));
    }

    // 4. Daily counts in a DST time zone around the March change.
    let tz: chrono_tz::Tz = "America/New_York".parse().unwrap();
    let mut expected: HashMap<String, i64> = HashMap::new();
    for o in &orders {
        let utc = DateTime::from_timestamp_millis(o.created).unwrap().naive_utc();
        let local = utc + chrono::Duration::seconds(tz.offset_from_utc_datetime(&utc).fix().local_minus_utc() as i64);
        let day = local.format("%Y-%m-%d").to_string();
        if ("2024-03-08".."2024-03-13").contains(&day.as_str()) {
            *expected.entry(format!("{day}T00:00:00.000")).or_default() += 1;
        }
    }
    let rows = data(&e, json!({"measures": ["orders.count"], "timezone": "America/New_York",
        "timeDimensions": [{"dimension": "orders.created_at", "granularity": "day", "dateRange": ["2024-03-08", "2024-03-12"]}]}));
    assert_eq!(rows.len(), 5);
    for r in &rows {
        assert_eq!(r["orders.count"].as_i64().unwrap(), expected[r["orders.created_at.day"].as_str().unwrap()], "{r}");
    }

    // 5. High-cardinality grouping (hash strategy) with top-K ordering.
    let mut by_user: HashMap<i64, f64> = HashMap::new();
    for o in &orders {
        *by_user.entry(o.user).or_default() += o.amount;
    }
    let mut top: Vec<(i64, f64)> = by_user.into_iter().collect();
    top.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    let resp = load(&e, json!({"measures": ["orders.revenue"], "dimensions": ["orders.user_id"], "limit": 10, "total": true}));
    assert_eq!(resp["total"].as_u64().unwrap() as usize, top.len());
    for (r, (user, rev)) in resp["data"].as_array().unwrap().iter().zip(&top) {
        assert_eq!(r["orders.user_id"].as_i64().unwrap(), *user);
        assert!(close(r["orders.revenue"].as_f64().unwrap(), *rev));
    }

    // 6. Wide keys (float dimension) take the hash-wide path and agree with the reference.
    let mut expected: HashMap<u64, i64> = HashMap::new();
    for o in orders.iter().filter(|o| o.amount > 2000.0) {
        *expected.entry(o.amount.to_bits()).or_default() += 1;
    }
    let resp = load(&e, json!({"measures": ["orders.count"], "dimensions": ["orders.amount"],
        "filters": [{"member": "orders.amount", "operator": "gt", "values": ["2000"]}], "limit": 100000}));
    assert_eq!(resp["stats"]["strategy"], "hash-wide");
    let rows = resp["data"].as_array().unwrap();
    assert_eq!(rows.len(), expected.len());
    for r in rows {
        assert_eq!(r["orders.count"].as_i64().unwrap(), expected[&r["orders.amount"].as_f64().unwrap().to_bits()]);
    }

    // 7. Approximate distinct count is within HLL error.
    let exact = orders.iter().map(|o| o.user).collect::<HashSet<_>>().len() as f64;
    let rows = data(&e, json!({"measures": ["orders.unique_customers_approx"]}));
    let approx = rows[0]["orders.unique_customers_approx"].as_f64().unwrap();
    assert!((approx - exact).abs() / exact < 0.05, "approx {approx} vs exact {exact}");

    // 8. The same query answered from the result cache is identical.
    let cached = Engine::new(Model::load(&dir.join("model.yml"), &LoadOptions { use_cache: false }).unwrap(), EngineConfig::default());
    let q = parse_query(&json!({"measures": ["orders.count"], "dimensions": ["orders.status"]})).unwrap();
    let a = cached.query(&q).unwrap();
    let b = cached.query(&q).unwrap();
    assert!(!a.stats.cached && b.stats.cached);
    assert_eq!(a.result.rows, b.result.rows);
}
