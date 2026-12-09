//! `cube-db` command-line interface.

use std::io::{BufRead, IsTerminal, Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::Value;

use cube_db::bench::{self, BenchOptions};
use cube_db::engine::parse_query;
use cube_db::sample::{self, SampleOptions};
use cube_db::{Engine, EngineConfig, LoadOptions, Model};

#[derive(Parser)]
#[command(name = "cube-db", version, about = "A high-performance local analytical database with a Cube-style JSON query API")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the Cube-compatible REST API and the browser playground.
    Serve {
        #[command(flatten)]
        engine: EngineArgs,
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(short, long, default_value_t = 4000)]
        port: u16,
    },
    /// Run one query and print the result.
    Query {
        #[command(flatten)]
        engine: EngineArgs,
        /// Query JSON. Use `-` (or omit and pipe) to read from stdin.
        query: Option<String>,
        /// Read the query from a file.
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,
        #[arg(long, value_enum, default_value_t = Format::Table)]
        format: Format,
        /// Print the execution plan instead of running the query.
        #[arg(long)]
        explain: bool,
    },
    /// Interactive shell. Type JSON queries and get tables back.
    Shell {
        #[command(flatten)]
        engine: EngineArgs,
    },
    /// List cubes and their members.
    Meta {
        #[command(flatten)]
        engine: EngineArgs,
        /// Print Cube's /meta JSON instead of a summary.
        #[arg(long)]
        json: bool,
    },
    /// Load the model and build the binary table caches, then print table statistics.
    Ingest {
        #[command(flatten)]
        engine: EngineArgs,
    },
    /// Generate a sample e-commerce dataset and data model.
    Sample {
        #[arg(short, long, default_value = "sample")]
        out: PathBuf,
        /// Number of orders (the fact table).
        #[arg(long, default_value_t = 1_000_000)]
        rows: usize,
        #[arg(long, default_value_t = 100_000)]
        users: usize,
        #[arg(long, default_value_t = 1_000)]
        products: usize,
    },
    /// Measure query latency and throughput.
    Bench {
        #[command(flatten)]
        engine: EngineArgs,
        /// JSON file with named queries. Defaults to a suite for the sample model.
        #[arg(long)]
        queries: Option<PathBuf>,
        #[arg(long, default_value_t = 20)]
        iterations: usize,
        /// Concurrent clients for the throughput test (0 skips it).
        #[arg(long, default_value_t = 8)]
        concurrency: usize,
        /// Seconds per throughput test.
        #[arg(long, default_value_t = 5)]
        duration: u64,
    },
}

#[derive(Args)]
struct EngineArgs {
    /// Data model, as a YAML/JSON file or a directory of them.
    #[arg(short, long, default_value = "model.yml", env = "CUBE_DB_MODEL")]
    model: PathBuf,
    /// Worker threads (defaults to the number of CPU cores).
    #[arg(long, env = "CUBE_DB_THREADS")]
    threads: Option<usize>,
    /// Row limit when a query sets none.
    #[arg(long, default_value_t = 10_000)]
    default_limit: usize,
    /// Maximum allowed row limit.
    #[arg(long, default_value_t = 1_000_000)]
    max_limit: usize,
    /// Result-cache entries (0 disables the cache).
    #[arg(long, default_value_t = 512)]
    cache_entries: usize,
    /// Do not read or write the binary table cache.
    #[arg(long)]
    no_table_cache: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Table,
    Json,
    Csv,
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn load_engine(args: &EngineArgs, verbose: bool) -> cube_db::Result<Engine> {
    if let Some(n) = args.threads {
        // Fails only if the pool was already built, which cannot happen here.
        let _ = rayon::ThreadPoolBuilder::new().num_threads(n).build_global();
    }
    let started = Instant::now();
    let model = Model::load(&args.model, &LoadOptions { use_cache: !args.no_table_cache })?;
    if verbose {
        eprintln!(
            "loaded {} cube(s), {} rows from {} in {:.2}s",
            model.cubes.len(),
            model.total_rows(),
            args.model.display(),
            started.elapsed().as_secs_f64()
        );
    }
    let config = EngineConfig {
        default_limit: args.default_limit,
        max_limit: args.max_limit,
        cache_entries: args.cache_entries,
    };
    Ok(Engine::new(model, config))
}

fn run(cli: Cli) -> cube_db::Result<()> {
    match cli.command {
        Command::Serve { engine, host, port } => {
            let engine = Arc::new(load_engine(&engine, true)?);
            let addr: SocketAddr = format!("{host}:{port}")
                .parse()
                .map_err(|e| cube_db::Error::query(format!("invalid address {host}:{port}: {e}")))?;
            eprintln!("cube-db listening on http://{addr}  (playground: http://{addr}/, API: /cubejs-api/v1/load)");
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
            rt.block_on(cube_db::server::serve(engine, addr))?;
            Ok(())
        }
        Command::Query { engine, query, file, format, explain } => {
            let text = match (file, query.as_deref()) {
                (Some(f), _) => std::fs::read_to_string(f)?,
                (None, Some("-")) | (None, None) => {
                    let mut s = String::new();
                    std::io::stdin().read_to_string(&mut s)?;
                    s
                }
                (None, Some(q)) => q.to_string(),
            };
            let value: Value =
                serde_json::from_str(&text).map_err(|e| cube_db::Error::query(format!("invalid query JSON: {e}")))?;
            let engine = load_engine(&engine, false)?;
            if explain {
                println!("{}", serde_json::to_string_pretty(&engine.explain(&value)?).unwrap());
                return Ok(());
            }
            match format {
                Format::Json => {
                    let bytes = engine.load(&value)?;
                    let pretty: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                    println!("{}", serde_json::to_string_pretty(&pretty).unwrap());
                }
                Format::Table | Format::Csv => {
                    let out = engine.query(&parse_query(&value)?)?;
                    if matches!(format, Format::Csv) {
                        print!("{}", out.result.to_csv());
                    } else {
                        print!("{}", out.result.to_table());
                        print_summary(&out);
                    }
                }
            }
            Ok(())
        }
        Command::Shell { engine } => shell(&load_engine(&engine, true)?),
        Command::Meta { engine, json } => {
            let engine = load_engine(&engine, false)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&engine.meta()).unwrap());
            } else {
                print_meta(&engine);
            }
            Ok(())
        }
        Command::Ingest { engine } => {
            let engine = load_engine(&engine, true)?;
            for cube in &engine.model().cubes {
                let t = &cube.table;
                println!(
                    "{:<20} {:>12} rows  {:>3} columns  {:>8.1} MiB  ({})",
                    cube.name,
                    t.num_rows,
                    t.columns.len(),
                    t.memory_bytes() as f64 / (1 << 20) as f64,
                    cube.source.display()
                );
                for c in &t.columns {
                    println!("    {:<24} {:<7} nulls={}", c.name, c.col_type().as_str(), c.stats.null_count);
                }
            }
            Ok(())
        }
        Command::Sample { out, rows, users, products } => {
            let started = Instant::now();
            sample::generate(&out, &SampleOptions { orders: rows, users, products, ..Default::default() })?;
            eprintln!("wrote {rows} orders, {users} users, {products} products to {} in {:.1}s", out.display(), started.elapsed().as_secs_f64());
            eprintln!("try:  cube-db serve --model {}", out.join("model.yml").display());
            Ok(())
        }
        Command::Bench { engine, queries, iterations, concurrency, duration } => {
            let engine = load_engine(&engine, true)?;
            let queries = match queries {
                Some(p) => bench::load_queries(&p)?,
                None => bench::sample_queries(),
            };
            let opts = BenchOptions { iterations: iterations.max(1), concurrency, duration: Duration::from_secs(duration) };
            bench::run(&engine, &queries, &opts)
        }
    }
}

fn print_summary(out: &cube_db::engine::QueryOutput) {
    let s = &out.stats;
    let total = out.result.total.map(|t| format!(", total {t}")).unwrap_or_default();
    eprintln!(
        "{} row(s){total} in {:.2} ms  [strategy {}, {} of {} rows matched, {}/{} blocks skipped{}]",
        out.result.rows.len(),
        s.plan_ms + s.exec_ms,
        s.strategy,
        s.rows_matched,
        s.rows_total,
        s.blocks_skipped,
        s.blocks_total,
        if s.cached { ", cached" } else { "" }
    );
}

fn print_meta(engine: &Engine) {
    for cube in &engine.model().cubes {
        let joins = engine.model().joins_of(engine.model().cube_by_name(&cube.name).unwrap());
        let joins = if joins.is_empty() { String::new() } else { format!("  joins -> {}", joins.join(", ")) };
        println!("{}  ({} rows){joins}", cube.name, cube.table.num_rows);
        for d in &cube.dimensions {
            println!("  dimension  {:<36} {}", d.full_name, d.dtype.as_str());
        }
        for m in &cube.measures {
            println!("  measure    {:<36} {}", m.full_name, m.agg.meta_name());
        }
        for s in &cube.segments {
            println!("  segment    {}", s.full_name);
        }
    }
}

/// A small REPL. Queries may span lines, and input is executed once it parses as JSON.
fn shell(engine: &Engine) -> cube_db::Result<()> {
    let interactive = std::io::stdin().is_terminal();
    if interactive {
        eprintln!("Enter a JSON query (multi-line is fine). Commands: \\meta, \\explain <json>, \\json <json>, \\q");
    }
    let prompt = |cont: bool| {
        if interactive {
            print!("{}", if cont { "....> " } else { "cube-db> " });
            let _ = std::io::stdout().flush();
        }
    };
    let mut buffer = String::new();
    prompt(false);
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if buffer.is_empty() {
            match trimmed {
                "" => {
                    prompt(false);
                    continue;
                }
                "\\q" | "exit" | "quit" => break,
                "\\meta" => {
                    print_meta(engine);
                    prompt(false);
                    continue;
                }
                _ => {}
            }
        }
        buffer.push_str(&line);
        buffer.push('\n');
        let (mode, body) = match buffer.trim_start() {
            b if b.starts_with("\\explain") => ("explain", &b["\\explain".len()..]),
            b if b.starts_with("\\json") => ("json", &b["\\json".len()..]),
            b => ("table", b),
        };
        let value: Value = match serde_json::from_str(body) {
            Ok(v) => v,
            Err(e) if e.is_eof() => {
                prompt(true);
                continue;
            }
            Err(e) => {
                eprintln!("error: invalid JSON: {e}");
                buffer.clear();
                prompt(false);
                continue;
            }
        };
        buffer.clear();
        let result = match mode {
            "explain" => engine.explain(&value).map(|v| println!("{}", serde_json::to_string_pretty(&v).unwrap())),
            "json" => engine.load(&value).map(|b| println!("{}", String::from_utf8_lossy(&b))),
            _ => parse_query(&value).and_then(|q| engine.query(&q)).map(|out| {
                print!("{}", out.result.to_table());
                print_summary(&out);
            }),
        };
        if let Err(e) = result {
            eprintln!("error: {e}");
        }
        prompt(false);
    }
    Ok(())
}
