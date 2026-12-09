//! Generates a synthetic e-commerce dataset (orders, users, products) and a matching data model,
//! for demos, tests and benchmarks.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use crate::error::Result;
use crate::timeutil::{days_from_civil, format_ms, MS_PER_DAY};

pub struct SampleOptions {
    pub orders: usize,
    pub users: usize,
    pub products: usize,
    pub seed: u64,
}

impl Default for SampleOptions {
    fn default() -> Self {
        Self { orders: 1_000_000, users: 100_000, products: 1_000, seed: 42 }
    }
}

/// Small, fast, deterministic PRNG (SplitMix64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn weighted<'a, T>(&mut self, items: &'a [(T, u32)]) -> &'a T {
        let total: u32 = items.iter().map(|i| i.1).sum();
        let mut x = self.below(total as u64) as u32;
        for (item, w) in items {
            if x < *w {
                return item;
            }
            x -= w;
        }
        &items[items.len() - 1].0
    }
}

const COUNTRIES: &[(&str, &[&str], u32)] = &[
    ("United States", &["New York", "San Francisco", "Chicago", "Austin"], 30),
    ("India", &["Bengaluru", "Mumbai", "Delhi"], 15),
    ("Germany", &["Berlin", "Munich", "Hamburg"], 10),
    ("United Kingdom", &["London", "Manchester", "Edinburgh"], 10),
    ("France", &["Paris", "Lyon"], 7),
    ("Brazil", &["São Paulo", "Rio de Janeiro"], 7),
    ("Canada", &["Toronto", "Vancouver"], 6),
    ("Japan", &["Tokyo", "Osaka"], 6),
    ("Australia", &["Sydney", "Melbourne"], 5),
    ("Spain", &["Madrid", "Barcelona"], 4),
];
const CATEGORIES: &[&str] =
    &["Electronics", "Books", "Clothing", "Home", "Toys", "Sports", "Beauty", "Grocery", "Garden", "Automotive"];
const STATUSES: &[(&str, u32)] =
    &[("completed", 70), ("shipped", 12), ("processing", 10), ("cancelled", 5), ("returned", 3)];
const CHANNELS: &[(&str, u32)] = &[("web", 55), ("mobile", 35), ("store", 10)];
const PLANS: &[(&str, u32)] = &[("free", 70), ("pro", 25), ("enterprise", 5)];

pub fn generate(dir: &Path, opts: &SampleOptions) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut rng = Rng(opts.seed);

    // products.csv
    let mut prices = Vec::with_capacity(opts.products);
    let mut w = BufWriter::with_capacity(1 << 20, File::create(dir.join("products.csv"))?);
    writeln!(w, "id,name,category,brand,price")?;
    for id in 1..=opts.products {
        let category = CATEGORIES[rng.below(CATEGORIES.len() as u64) as usize];
        let price = ((5.0 + rng.unit().powi(2) * 495.0) * 100.0).round() / 100.0;
        prices.push(price);
        writeln!(w, "{id},{category} item {id},{category},Brand {},{price:.2}", rng.below(50) + 1)?;
    }
    w.flush()?;

    // users.csv
    let signup_start = days_from_civil(2019, 1, 1) * MS_PER_DAY;
    let signup_span = (days_from_civil(2024, 12, 31) * MS_PER_DAY - signup_start) as u64;
    let weights: Vec<(usize, u32)> = COUNTRIES.iter().enumerate().map(|(i, c)| (i, c.2)).collect();
    let mut w = BufWriter::with_capacity(1 << 20, File::create(dir.join("users.csv"))?);
    writeln!(w, "id,country,city,age,plan,is_active,signed_up_at")?;
    for id in 1..=opts.users {
        let (country, cities, _) = COUNTRIES[*rng.weighted(&weights)];
        let city = cities[rng.below(cities.len() as u64) as usize];
        let signed = format_ms(signup_start + rng.below(signup_span) as i64);
        writeln!(
            w,
            "{id},{country},{city},{},{},{},{}",
            18 + rng.below(60),
            rng.weighted(PLANS),
            rng.below(10) < 8,
            &signed[..19]
        )?;
    }
    w.flush()?;

    // orders.csv, sorted by created_at so zone maps can skip blocks for date filters.
    let start = days_from_civil(2021, 1, 1) * MS_PER_DAY;
    let span = days_from_civil(2025, 1, 1) * MS_PER_DAY - start;
    let step = (span as f64 / opts.orders.max(1) as f64).max(1.0);
    let mut w = BufWriter::with_capacity(1 << 22, File::create(dir.join("orders.csv"))?);
    writeln!(w, "id,user_id,product_id,status,channel,quantity,discount,amount,created_at")?;
    for id in 0..opts.orders {
        let t = start + (id as f64 * step + rng.unit() * step * 0.99) as i64;
        let product = rng.below(opts.products as u64) as usize;
        let quantity = 1 + (rng.unit().powi(3) * 5.0) as u64;
        let discount = [0.0, 0.0, 0.0, 0.05, 0.1, 0.2][rng.below(6) as usize];
        let amount = prices[product] * quantity as f64 * (1.0 - discount);
        // A sprinkle of NULLs exercises NULL handling.
        let channel = if rng.below(100) == 0 { "" } else { rng.weighted(CHANNELS) };
        let discount_text = if rng.below(50) == 0 { String::new() } else { format!("{discount}") };
        let created = format_ms(t);
        writeln!(
            w,
            "{},{},{},{},{channel},{quantity},{discount_text},{amount:.2},{}",
            id + 1,
            1 + rng.below(opts.users as u64),
            product + 1,
            rng.weighted(STATUSES),
            &created[..19].replace('T', " ")
        )?;
    }
    w.flush()?;

    std::fs::write(dir.join("model.yml"), SAMPLE_MODEL)?;
    Ok(())
}

pub const SAMPLE_MODEL: &str = r#"# Sample data model (Cube-style YAML). See README.md for the full reference.
cubes:
  - name: orders
    sql_table: orders.csv
    title: Orders
    joins:
      - name: users
        relationship: many_to_one
        sql: "{CUBE}.user_id = {users}.id"
      - name: products
        relationship: many_to_one
        sql: "{CUBE}.product_id = {products.id}"
    dimensions:
      - name: id
        sql: id
        type: number
        primary_key: true
      - name: user_id
        sql: user_id
        type: number
      - name: status
        sql: status
        type: string
      - name: channel
        sql: channel
        type: string
      - name: quantity
        sql: quantity
        type: number
      - name: amount
        sql: amount
        type: number
      - name: created_at
        sql: created_at
        type: time
      - name: size
        type: string
        case:
          when:
            - sql: "{CUBE}.quantity >= 4"
              label: bulk
            - sql: "{CUBE}.quantity >= 2"
              label: multi
          else:
            label: single
    measures:
      - name: count
        type: count
      - name: revenue
        sql: amount
        type: sum
        format: currency
      - name: avg_order_value
        sql: amount
        type: avg
        format: currency
      - name: units
        sql: quantity
        type: sum
      - name: max_amount
        sql: amount
        type: max
      - name: min_amount
        sql: amount
        type: min
      - name: avg_unit_price
        sql: "{CUBE}.amount / {CUBE}.quantity"
        type: avg
      - name: completed_count
        type: count
        filters:
          - sql: "{CUBE}.status = 'completed'"
      - name: completion_rate
        type: number
        sql: "100.0 * {completed_count} / {count}"
        format: percent
      - name: unique_customers
        sql: user_id
        type: count_distinct
      - name: unique_customers_approx
        sql: user_id
        type: count_distinct_approx
      - name: first_order_at
        sql: created_at
        type: min
      - name: last_order_at
        sql: created_at
        type: max
    segments:
      - name: completed
        sql: "{CUBE}.status = 'completed'"
      - name: high_value
        sql: "{CUBE}.amount > 500"

  - name: users
    sql_table: users.csv
    dimensions:
      - name: id
        sql: id
        type: number
        primary_key: true
      - name: country
        sql: country
        type: string
      - name: city
        sql: city
        type: string
      - name: age
        sql: age
        type: number
      - name: plan
        sql: plan
        type: string
      - name: is_active
        sql: is_active
        type: boolean
      - name: signed_up_at
        sql: signed_up_at
        type: time
    measures:
      - name: count
        type: count
      - name: avg_age
        sql: age
        type: avg
    segments:
      - name: paying
        sql: "{CUBE}.plan IN ('pro', 'enterprise')"

  - name: products
    sql_table: products.csv
    dimensions:
      - name: id
        sql: id
        type: number
        primary_key: true
      - name: name
        sql: name
        type: string
      - name: category
        sql: category
        type: string
      - name: brand
        sql: brand
        type: string
      - name: price
        sql: price
        type: number
    measures:
      - name: count
        type: count
      - name: avg_price
        sql: price
        type: avg
"#;
