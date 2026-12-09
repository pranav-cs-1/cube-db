//! The engine ties model, planner, executor and result cache together and produces responses in
//! Cube's REST API format.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::Utc;
use serde::Serialize;
use serde_json::{json, Value};

use crate::error::{Error, Result};
use crate::exec::{self, DataRows, ExecStats, ResultSet};
use crate::model::{DimType, Model};
use crate::query::plan::DimKind;
use crate::query::{plan, Query, TimeDimension};
use crate::query::{Plan, PlanOptions};

#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Row limit applied when a query does not set one (Cube's default is 10,000).
    pub default_limit: usize,
    /// Upper bound for `limit`.
    pub max_limit: usize,
    /// Number of results kept in the LRU result cache (0 disables caching).
    pub cache_entries: usize,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self { default_limit: 10_000, max_limit: 1_000_000, cache_entries: 512 }
    }
}

/// The outcome of one query.
pub struct QueryOutput {
    pub normalized: Value,
    pub annotation: Value,
    pub result: Arc<ResultSet>,
    pub stats: ExecStats,
}

pub struct Engine {
    model: Arc<Model>,
    config: EngineConfig,
    cache: Mutex<ResultCache>,
}

struct CachedResult {
    normalized: Value,
    annotation: Value,
    result: Arc<ResultSet>,
}

impl Engine {
    pub fn new(model: Model, config: EngineConfig) -> Self {
        let cache = Mutex::new(ResultCache::new(config.cache_entries));
        Self { model: Arc::new(model), config, cache }
    }

    pub fn model(&self) -> &Model {
        &self.model
    }

    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    pub fn plan(&self, q: &Query) -> Result<Plan> {
        let opts = PlanOptions { default_limit: self.config.default_limit, max_limit: self.config.max_limit, now: Utc::now() };
        plan(&self.model, q, &opts)
    }

    /// Plans and runs a single query, consulting the result cache.
    pub fn query(&self, q: &Query) -> Result<QueryOutput> {
        let t0 = Instant::now();
        let plan = self.plan(q)?;
        let plan_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let cache_key = (plan.cacheable && !q.renew_query && self.config.cache_entries > 0)
            .then(|| serde_json::to_string(q).unwrap_or_default());

        if let Some(key) = &cache_key {
            if let Some(hit) = self.cache.lock().unwrap().get(key) {
                let mut stats = hit.result.stats.clone();
                stats.cached = true;
                stats.plan_ms = plan_ms;
                stats.exec_ms = 0.0;
                return Ok(QueryOutput {
                    normalized: hit.normalized.clone(),
                    annotation: hit.annotation.clone(),
                    result: hit.result.clone(),
                    stats,
                });
            }
        }

        let mut result = exec::execute(&plan);
        result.stats.plan_ms = plan_ms;
        let result = Arc::new(result);
        let out = QueryOutput {
            stats: result.stats.clone(),
            normalized: plan.normalized,
            annotation: plan.annotation,
            result,
        };
        if let Some(key) = cache_key {
            let entry = CachedResult {
                normalized: out.normalized.clone(),
                annotation: out.annotation.clone(),
                result: out.result.clone(),
            };
            self.cache.lock().unwrap().put(key, entry);
        }
        Ok(out)
    }

    /// Handles a `/load` request body (the value of `query`), which is a query object, an array
    /// of queries (data blending) or a query with `compareDateRange`. Returns the JSON response.
    pub fn load(&self, body: &Value) -> Result<Vec<u8>> {
        match body {
            Value::Array(items) => {
                let outputs = items.iter().map(|i| self.query(&parse_query(i)?)).collect::<Result<Vec<_>>>()?;
                to_json(&MultiResponse { query_type: "blendingQuery", results: outputs.iter().map(LoadResponse::from).collect() })
            }
            _ => {
                let q = parse_query(body)?;
                match expand_compare_date_range(&q)? {
                    Some(queries) => {
                        let outputs = queries.iter().map(|q| self.query(q)).collect::<Result<Vec<_>>>()?;
                        to_json(&MultiResponse {
                            query_type: "compareDateRangeQuery",
                            results: outputs.iter().map(LoadResponse::from).collect(),
                        })
                    }
                    None => to_json(&LoadResponse::from(&self.query(&q)?)),
                }
            }
        }
    }

    /// Describes how a query would execute without running it.
    pub fn explain(&self, body: &Value) -> Result<Value> {
        let q = parse_query(body)?;
        let plan = self.plan(&q)?;
        let model = &self.model;
        let parts: Vec<_> = plan.dims.iter().map(|d| crate::exec::keys::KeyPart::new(d, &plan.tz)).collect();
        let bounds: Vec<Value> = parts.iter().map(|p| p.bound.map_or(json!("unbounded"), |b| json!(b))).collect();
        Ok(json!({
            "rootCube": model.cubes[plan.root].name,
            "rowsInRoot": plan.num_rows,
            "joinedCubes": plan.joined_cubes,
            "filter": plan.filter.as_ref().map(|f| f.describe()),
            "groupBy": plan.dims.iter().zip(&bounds).map(|(d, b)| json!({
                "key": d.key,
                "kind": match d.kind { DimKind::Plain => "value".to_string(), DimKind::RawTime => "timestamp".into(), DimKind::Bucket(g) => format!("bucket:{}", g.as_str()) },
                "keyBound": b,
                "viaJoin": d.src.index.is_some(),
            })).collect::<Vec<_>>(),
            "aggregates": plan.aggs.iter().map(|a| json!({
                "measure": a.name,
                "kind": format!("{:?}", a.kind),
                "filter": a.filter.as_ref().map(|f| f.describe()),
            })).collect::<Vec<_>>(),
            "having": plan.having.as_ref().map(|h| format!("{h:?}")),
            "order": plan.order.iter().map(|o| json!([o.member, if o.desc { "desc" } else { "asc" }])).collect::<Vec<_>>(),
            "limit": plan.limit,
            "offset": plan.offset,
            "ungrouped": plan.ungrouped,
            "cacheable": plan.cacheable,
            "normalizedQuery": plan.normalized,
        }))
    }

    /// The `/meta` response, listing cubes and their members.
    pub fn meta(&self) -> Value {
        let cubes: Vec<Value> = self
            .model
            .cubes
            .iter()
            .enumerate()
            .filter(|(_, c)| c.public)
            .map(|(ci, c)| {
                let measures: Vec<Value> = c
                    .measures
                    .iter()
                    .filter(|m| m.public)
                    .map(|m| {
                        let mut v = json!({
                            "name": m.full_name,
                            "title": m.title,
                            "shortTitle": m.short_title,
                            "type": if matches!(m.agg, crate::model::AggType::Min | crate::model::AggType::Max) && m.column.as_ref().is_some_and(|c| c.col_type() == crate::storage::ColumnType::Time) { "time" } else { "number" },
                            "aggType": m.agg.meta_name(),
                            "cumulative": false,
                            "drillMembers": [],
                            "isVisible": true,
                            "public": true,
                        });
                        if let Some(d) = &m.description {
                            v["description"] = json!(d);
                        }
                        if let Some(f) = &m.format {
                            v["format"] = json!(f);
                        }
                        v
                    })
                    .collect();
                let dimensions: Vec<Value> = c
                    .dimensions
                    .iter()
                    .filter(|d| d.public)
                    .map(|d| {
                        let mut v = json!({
                            "name": d.full_name,
                            "title": d.title,
                            "shortTitle": d.short_title,
                            "type": d.dtype.as_str(),
                            "suggestFilterValues": true,
                            "isVisible": true,
                            "public": true,
                            "primaryKey": d.primary_key,
                        });
                        if d.dtype == DimType::Time {
                            v["granularities"] = json!(crate::query::time::Granularity::ALL
                                .iter()
                                .map(|g| json!({"name": g.as_str(), "title": crate::model::titleize(g.as_str()), "interval": format!("1 {}", g.as_str())}))
                                .collect::<Vec<_>>());
                        }
                        if let Some(desc) = &d.description {
                            v["description"] = json!(desc);
                        }
                        v
                    })
                    .collect();
                let segments: Vec<Value> = c
                    .segments
                    .iter()
                    .map(|s| json!({"name": s.full_name, "title": s.title, "shortTitle": s.title, "public": true}))
                    .collect();
                let mut v = json!({
                    "name": c.name,
                    "title": c.title,
                    "type": "cube",
                    "isVisible": true,
                    "public": true,
                    "rowCount": c.table.num_rows,
                    "joins": self.model.joins_of(ci),
                    "measures": measures,
                    "dimensions": dimensions,
                    "segments": segments,
                });
                if let Some(d) = &c.description {
                    v["description"] = json!(d);
                }
                v
            })
            .collect();
        json!({ "cubes": cubes })
    }
}

/// Parses a query object, accepting both the bare query and `{"query": {...}}`.
pub fn parse_query(v: &Value) -> Result<Query> {
    let v = v.get("query").filter(|_| v.get("measures").is_none() && v.get("dimensions").is_none()).unwrap_or(v);
    if !v.is_object() {
        return Err(Error::query(format!("A query must be a JSON object, got {v}")));
    }
    serde_json::from_value(v.clone()).map_err(|e| Error::query(format!("Invalid query: {e}")))
}

/// Expands a `compareDateRange` time dimension into one query per range.
fn expand_compare_date_range(q: &Query) -> Result<Option<Vec<Query>>> {
    let Some(pos) = q.time_dimensions.iter().position(|t| t.compare_date_range.is_some()) else {
        return Ok(None);
    };
    let ranges = q.time_dimensions[pos].compare_date_range.clone().unwrap_or_default();
    if ranges.is_empty() {
        return Err(Error::query("compareDateRange must contain at least one date range"));
    }
    Ok(Some(
        ranges
            .into_iter()
            .map(|range| {
                let mut copy = q.clone();
                let td = &copy.time_dimensions[pos];
                copy.time_dimensions[pos] = TimeDimension {
                    dimension: td.dimension.clone(),
                    granularity: td.granularity.clone(),
                    date_range: Some(range),
                    compare_date_range: None,
                };
                copy
            })
            .collect(),
    ))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LoadResponse<'a> {
    query: &'a Value,
    data: DataRows<'a>,
    annotation: &'a Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<u64>,
    last_refresh_time: String,
    slow_query: bool,
    db_type: &'static str,
    external: bool,
    stats: &'a ExecStats,
}

impl<'a> From<&'a QueryOutput> for LoadResponse<'a> {
    fn from(o: &'a QueryOutput) -> Self {
        LoadResponse {
            query: &o.normalized,
            data: DataRows(&o.result),
            annotation: &o.annotation,
            total: o.result.total,
            last_refresh_time: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            slow_query: o.stats.exec_ms > 10_000.0,
            db_type: "cube-db",
            external: false,
            stats: &o.stats,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MultiResponse<'a> {
    query_type: &'static str,
    results: Vec<LoadResponse<'a>>,
}

fn to_json<T: Serialize>(v: &T) -> Result<Vec<u8>> {
    serde_json::to_vec(v).map_err(|e| Error::data(format!("serialization failed: {e}")))
}

/// A small LRU cache of query results.
struct ResultCache {
    capacity: usize,
    tick: u64,
    entries: HashMap<String, (u64, Arc<CachedResult>)>,
}

impl ResultCache {
    fn new(capacity: usize) -> Self {
        Self { capacity, tick: 0, entries: HashMap::new() }
    }

    fn get(&mut self, key: &str) -> Option<Arc<CachedResult>> {
        self.tick += 1;
        let tick = self.tick;
        self.entries.get_mut(key).map(|(t, v)| {
            *t = tick;
            v.clone()
        })
    }

    fn put(&mut self, key: String, value: CachedResult) {
        if self.capacity == 0 {
            return;
        }
        if self.entries.len() >= self.capacity && !self.entries.contains_key(&key) {
            if let Some(oldest) = self.entries.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) {
                self.entries.remove(&oldest);
            }
        }
        self.tick += 1;
        self.entries.insert(key, (self.tick, Arc::new(value)));
    }
}
