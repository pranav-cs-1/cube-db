//! Query planning validates a [`Query`] against the model and produces an executable [`Plan`].
//!
//! The planner resolves members, translates Cube filters into conditions (dimension filters)
//! and HAVING tests (measure filters), picks the root cube (the cube the measures belong to,
//! from which every other referenced cube is reachable via many-to-one joins), compiles row
//! predicates against that root and resolves ordering, limits and response annotations.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};

use super::cond::{CmpOp, ColRef, Cond, Leaf, Lit, Test};
use super::predicate::{self, Pred};
use super::request::Query;
use super::time::{resolve_date, resolve_date_range, Granularity, TzInfo};
use crate::error::{Error, Result};
use crate::model::expr::BinOp;
use crate::model::{AggType, DimType, Dimension, Formula, Measure, MeasureId, Member, Model};
use crate::storage::parse::{is_json_number, parse_bool_lenient};
use crate::storage::{Column, ColumnType};
use crate::timeutil::parse_datetime;

#[derive(Debug, Clone)]
pub struct PlanOptions {
    pub default_limit: usize,
    pub max_limit: usize,
    pub now: DateTime<Utc>,
}

impl Default for PlanOptions {
    fn default() -> Self {
        Self { default_limit: 10_000, max_limit: 1_000_000, now: Utc::now() }
    }
}

/// A column as seen from the root cube. `index` maps root rows to rows of the column's table.
#[derive(Debug, Clone)]
pub struct ColSrc {
    pub column: Arc<Column>,
    pub index: Option<Arc<Vec<u32>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DimKind {
    Plain,
    /// A time dimension truncated to a granularity.
    Bucket(Granularity),
    /// A time dimension without granularity, giving raw timestamps.
    RawTime,
}

#[derive(Debug)]
pub struct PlanDim {
    /// Output key, e.g. `orders.created_at.month`.
    pub key: String,
    /// Additional output key carrying the same value (`orders.created_at` for time buckets).
    pub alias: Option<String>,
    pub src: ColSrc,
    pub kind: DimKind,
    pub cube: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggKind {
    Count,
    CountValid,
    Sum,
    Avg,
    Min,
    Max,
    CountDistinct,
    CountDistinctApprox,
}

#[derive(Debug)]
pub struct AggSpec {
    pub name: String,
    pub kind: AggKind,
    pub column: Option<Arc<Column>>,
    pub filter: Option<Pred>,
}

/// How a measure value is computed from the aggregates.
#[derive(Debug, Clone)]
pub enum SlotExpr {
    Agg(usize),
    Const(f64),
    Neg(Box<SlotExpr>),
    Bin(BinOp, Box<SlotExpr>, Box<SlotExpr>),
}

#[derive(Debug)]
pub struct Slot {
    pub key: String,
    pub expr: SlotExpr,
    /// min/max over a time column, whose value is a timestamp.
    pub is_time: bool,
}

#[derive(Debug, Clone)]
pub enum Having {
    Const(bool),
    And(Vec<Having>),
    Or(Vec<Having>),
    Leaf { slot: usize, test: NumTest, negated: bool },
}

#[derive(Debug, Clone)]
pub enum NumTest {
    Cmp(CmpOp, f64),
    In(Vec<f64>),
    IsNull,
}

impl Having {
    /// SQL semantics. Tests on NULL are false except `IS NULL`, and `negated` applies to non-NULLs.
    pub fn eval(&self, value: &dyn Fn(usize) -> Option<f64>) -> bool {
        match self {
            Having::Const(b) => *b,
            Having::And(items) => items.iter().all(|h| h.eval(value)),
            Having::Or(items) => items.iter().any(|h| h.eval(value)),
            Having::Leaf { slot, test, negated } => match (value(*slot), test) {
                (v, NumTest::IsNull) => v.is_none() != *negated,
                (None, _) => false,
                (Some(v), NumTest::Cmp(op, x)) => op.eval(v, *x) != *negated,
                (Some(v), NumTest::In(xs)) => xs.contains(&v) != *negated,
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum OrderTarget {
    Dim(usize),
    Slot(usize),
}

#[derive(Debug, Clone)]
pub struct OrderItem {
    pub member: String,
    pub target: OrderTarget,
    pub desc: bool,
}

#[derive(Debug)]
pub struct Plan {
    pub root: usize,
    pub num_rows: usize,
    pub tz: TzInfo,
    pub dims: Vec<PlanDim>,
    pub aggs: Vec<AggSpec>,
    pub slots: Vec<Slot>,
    /// `slots[..output_slots]` are the requested measures. The rest only feed measure filters.
    pub output_slots: usize,
    pub filter: Option<Pred>,
    pub having: Option<Having>,
    pub order: Vec<OrderItem>,
    pub limit: usize,
    pub offset: usize,
    pub total: bool,
    pub ungrouped: bool,
    /// False when the result depends on the current time (relative date ranges).
    pub cacheable: bool,
    pub joined_cubes: Vec<String>,
    pub annotation: Value,
    pub normalized: Value,
}

pub const MAX_DIMENSIONS: usize = 63;

pub fn plan(model: &Model, q: &Query, opts: &PlanOptions) -> Result<Plan> {
    Planner::new(model, q, opts)?.build()
}

enum FilterOut {
    Dim(Cond),
    Measure(Having),
}

struct PreDim<'a> {
    key: String,
    alias: Option<String>,
    cube: usize,
    dim: &'a Dimension,
    kind: DimKind,
}

struct Planner<'a> {
    model: &'a Model,
    q: &'a Query,
    opts: &'a PlanOptions,
    tz: TzInfo,
    relative: bool,
    aggs: Vec<(AggSpec, Option<Cond>, usize)>,
    agg_ids: HashMap<MeasureId, usize>,
    slots: Vec<Slot>,
    slot_ids: HashMap<MeasureId, usize>,
}

impl<'a> Planner<'a> {
    fn new(model: &'a Model, q: &'a Query, opts: &'a PlanOptions) -> Result<Self> {
        Ok(Planner {
            model,
            q,
            opts,
            tz: TzInfo::parse(q.timezone.as_deref())?,
            relative: false,
            aggs: Vec::new(),
            agg_ids: HashMap::new(),
            slots: Vec::new(),
            slot_ids: HashMap::new(),
        })
    }

    fn build(mut self) -> Result<Plan> {
        let model = self.model;
        let q = self.q;

        // Measures.
        for name in &q.measures {
            match model.resolve(name)? {
                Member::Measure(id) => {
                    self.slot_for(id);
                }
                _ => bail_query!("'{name}' is not a measure. Put dimensions in 'dimensions' and segments in 'segments'."),
            }
        }
        let output_slots = self.slots.len();

        // Dimensions, then time dimensions with a granularity.
        let mut dims: Vec<PreDim> = Vec::new();
        let mut push_dim = |d: PreDim<'a>| {
            if !dims.iter().any(|x| x.key == d.key) {
                dims.push(d);
            }
        };
        for name in &q.dimensions {
            match model.resolve(name)? {
                Member::Dimension { cube, dim, granularity } => {
                    let kind = match (granularity, dim.dtype) {
                        (Some(g), _) => DimKind::Bucket(g),
                        (None, DimType::Time) => DimKind::RawTime,
                        _ => DimKind::Plain,
                    };
                    let alias = granularity.map(|_| dim.full_name.clone());
                    push_dim(PreDim { key: name.clone(), alias, cube, dim, kind });
                }
                _ => bail_query!("'{name}' is not a dimension"),
            }
        }
        let mut conds: Vec<Cond> = Vec::new();
        for td in &q.time_dimensions {
            let (cube, dim) = match model.resolve(&td.dimension)? {
                Member::Dimension { cube, dim, granularity: None } if dim.dtype == DimType::Time => (cube, dim),
                _ => bail_query!("timeDimensions: '{}' is not a time dimension", td.dimension),
            };
            if td.compare_date_range.is_some() {
                bail_query!("compareDateRange queries must be sent through the load API");
            }
            if let Some(g) = &td.granularity {
                let g = Granularity::parse(g)
                    .ok_or_else(|| Error::query(format!("Unknown granularity '{g}'. {}", Granularity::help())))?;
                let key = format!("{}.{}", dim.full_name, g.as_str());
                push_dim(PreDim { key, alias: Some(dim.full_name.clone()), cube, dim, kind: DimKind::Bucket(g) });
            }
            if let Some(range) = &td.date_range {
                let (r, rel) = resolve_date_range(range, &self.tz, self.opts.now)?;
                self.relative |= rel;
                let col = ColRef { cube, column: dim.column.clone() };
                conds.push(Cond::and(vec![
                    Cond::leaf(col.clone(), Test::Cmp(CmpOp::Ge, Lit::Time(r.start))),
                    Cond::leaf(col, Test::Cmp(CmpOp::Le, Lit::Time(r.end))),
                ]));
            }
        }
        if dims.len() > MAX_DIMENSIONS {
            bail_query!("A query can group by at most {MAX_DIMENSIONS} dimensions");
        }

        // Segments and filters.
        for name in &q.segments {
            match model.resolve(name)? {
                Member::Segment { segment, .. } => conds.push(segment.cond.clone()),
                _ => bail_query!("'{name}' is not a segment"),
            }
        }
        let mut havings = Vec::new();
        for f in &q.filters {
            match self.filter(f)? {
                FilterOut::Dim(c) => conds.push(c),
                FilterOut::Measure(h) => havings.push(h),
            }
        }

        if output_slots == 0 && dims.is_empty() {
            bail_query!("Query should contain at least one measure, dimension or time dimension with a granularity");
        }

        // Root cube and join paths.
        let mut measure_cubes: Vec<usize> = Vec::new();
        for (_, _, cube) in &self.aggs {
            if !measure_cubes.contains(cube) {
                measure_cubes.push(*cube);
            }
        }
        let mut referenced = measure_cubes.clone();
        let mut add = |c: usize| {
            if !referenced.contains(&c) {
                referenced.push(c);
            }
        };
        dims.iter().for_each(|d| add(d.cube));
        conds.iter().for_each(|c| c.visit_cubes(&mut add));
        let name = |c: usize| model.cubes[c].name.clone();
        let root = match measure_cubes.as_slice() {
            [single] => *single,
            [] => *referenced
                .iter()
                .find(|&&c| referenced.iter().all(|&o| model.reachable(c, o)))
                .ok_or_else(|| {
                    let names: Vec<_> = referenced.iter().map(|&c| name(c)).collect();
                    Error::query(format!("Can't find a cube that joins to all of: {}", names.join(", ")))
                })?,
            many => {
                let names: Vec<_> = many.iter().map(|&c| name(c)).collect();
                bail_query!(
                    "Measures from multiple cubes ({}) in one query are not supported; send separate queries (an array of queries is accepted) or define the measures on one cube",
                    names.join(", ")
                )
            }
        };
        let joins = |from: usize, to: usize| model.join_index(from, to);
        let mut joined_cubes = Vec::new();
        for &c in &referenced {
            if c != root {
                joins(root, c)?;
                joined_cubes.push(name(c));
            }
        }

        // Physical plan pieces.
        let plan_dims = dims
            .iter()
            .map(|d| {
                let index = if d.cube == root { None } else { Some(joins(root, d.cube)?) };
                Ok(PlanDim {
                    key: d.key.clone(),
                    alias: d.alias.clone(),
                    src: ColSrc { column: d.dim.column.clone(), index },
                    kind: d.kind,
                    cube: d.cube,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let filter = match predicate::compile(&Cond::and(conds), root, &joins)? {
            Pred::Const(true) => None,
            p => Some(p),
        };
        let aggs = std::mem::take(&mut self.aggs)
            .into_iter()
            .map(|(mut spec, cond, _)| {
                if let Some(c) = cond {
                    spec.filter = match predicate::compile(&c, root, &joins)? {
                        Pred::Const(true) => None,
                        p => Some(p),
                    };
                }
                Ok(spec)
            })
            .collect::<Result<Vec<_>>>()?;
        let having = match havings.len() {
            0 => None,
            1 => havings.pop(),
            _ => Some(Having::And(havings)),
        };

        let order = self.order(&plan_dims, output_slots)?;
        let limit = (q.limit.map_or(self.opts.default_limit, |l| l as usize)).min(self.opts.max_limit);
        let offset = q.offset.unwrap_or(0) as usize;

        let annotation = self.annotation(&dims, output_slots);
        let mut normalized = serde_json::to_value(q).unwrap_or(Value::Null);
        if let Value::Object(obj) = &mut normalized {
            obj.insert("limit".into(), json!(limit));
            obj.insert("timezone".into(), json!(self.tz.name));
            let ord: Vec<Value> = order.iter().map(|o| json!([o.member, if o.desc { "desc" } else { "asc" }])).collect();
            obj.insert("order".into(), Value::Array(ord));
            if offset > 0 {
                obj.insert("offset".into(), json!(offset));
            }
        }

        Ok(Plan {
            root,
            num_rows: model.cubes[root].table.num_rows,
            tz: self.tz,
            dims: plan_dims,
            aggs,
            slots: self.slots,
            output_slots,
            filter,
            having,
            order,
            limit,
            offset,
            total: q.total,
            ungrouped: q.ungrouped,
            cacheable: !self.relative,
            joined_cubes,
            annotation,
            normalized,
        })
    }

    // ---- measures -------------------------------------------------------------------------

    fn slot_for(&mut self, id: MeasureId) -> usize {
        if let Some(&s) = self.slot_ids.get(&id) {
            return s;
        }
        let m = self.model.measure(id);
        let expr = self.slot_expr(id);
        let is_time = matches!(m.agg, AggType::Min | AggType::Max)
            && m.column.as_ref().is_some_and(|c| c.col_type() == ColumnType::Time);
        self.slots.push(Slot { key: m.full_name.clone(), expr, is_time });
        self.slot_ids.insert(id, self.slots.len() - 1);
        self.slots.len() - 1
    }

    fn slot_expr(&mut self, id: MeasureId) -> SlotExpr {
        let model = self.model;
        match &model.measure(id).formula {
            Some(f) => self.formula_expr(f),
            None => SlotExpr::Agg(self.agg_for(id)),
        }
    }

    fn formula_expr(&mut self, f: &Formula) -> SlotExpr {
        match f {
            Formula::Const(c) => SlotExpr::Const(*c),
            Formula::Measure(id) => self.slot_expr(*id),
            Formula::Neg(inner) => SlotExpr::Neg(Box::new(self.formula_expr(inner))),
            Formula::Bin(op, a, b) => SlotExpr::Bin(*op, Box::new(self.formula_expr(a)), Box::new(self.formula_expr(b))),
        }
    }

    fn agg_for(&mut self, id: MeasureId) -> usize {
        if let Some(&a) = self.agg_ids.get(&id) {
            return a;
        }
        let m: &Measure = self.model.measure(id);
        let kind = match m.agg {
            AggType::Count => AggKind::Count,
            AggType::CountColumn => AggKind::CountValid,
            AggType::Sum => AggKind::Sum,
            AggType::Avg => AggKind::Avg,
            AggType::Min => AggKind::Min,
            AggType::Max => AggKind::Max,
            AggType::CountDistinct => AggKind::CountDistinct,
            AggType::CountDistinctApprox => AggKind::CountDistinctApprox,
            AggType::Number => unreachable!("number measures are formulas"),
        };
        let spec = AggSpec { name: m.full_name.clone(), kind, column: m.column.clone(), filter: None };
        self.aggs.push((spec, m.filter.clone(), id.cube));
        self.agg_ids.insert(id, self.aggs.len() - 1);
        self.aggs.len() - 1
    }

    // ---- filters --------------------------------------------------------------------------

    fn filter(&mut self, v: &Value) -> Result<FilterOut> {
        let obj = v.as_object().ok_or_else(|| Error::query(format!("Each filter must be an object, got {v}")))?;
        let logical = obj.get("or").map(|i| (true, i)).or_else(|| obj.get("and").map(|i| (false, i)));
        if let Some((is_or, items)) = logical {
            let items =
                items.as_array().ok_or_else(|| Error::query("'or'/'and' must contain an array of filters"))?;
            let parsed = items.iter().map(|i| self.filter(i)).collect::<Result<Vec<_>>>()?;
            let all_dims = parsed.iter().all(|p| matches!(p, FilterOut::Dim(_)));
            let all_measures = parsed.iter().all(|p| matches!(p, FilterOut::Measure(_)));
            return if all_dims {
                let conds = parsed.into_iter().map(|p| if let FilterOut::Dim(c) = p { c } else { unreachable!() });
                let conds: Vec<Cond> = conds.collect();
                Ok(FilterOut::Dim(if is_or { Cond::or(conds) } else { Cond::and(conds) }))
            } else if all_measures {
                let hs = parsed.into_iter().map(|p| if let FilterOut::Measure(h) = p { h } else { unreachable!() });
                let hs: Vec<Having> = hs.collect();
                Ok(FilterOut::Measure(if is_or { Having::Or(hs) } else { Having::And(hs) }))
            } else {
                Err(Error::query(
                    "You can not mix dimension and measure filters in the same logical operator: dimension filters apply before aggregation, measure filters after",
                ))
            };
        }
        let member = obj
            .get("member")
            .or_else(|| obj.get("dimension"))
            .and_then(Value::as_str)
            .ok_or_else(|| Error::query(format!("Filter must have a 'member' (or 'or'/'and'): {v}")))?;
        let op = obj
            .get("operator")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::query(format!("Filter on '{member}' must have an 'operator'")))?;
        let values: Vec<Option<String>> = match obj.get("values") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|i| match i {
                    Value::Null => Ok(None),
                    Value::String(s) => Ok(Some(s.clone())),
                    Value::Number(n) => Ok(Some(n.to_string())),
                    Value::Bool(b) => Ok(Some(b.to_string())),
                    other => Err(Error::query(format!("Invalid filter value {other} for '{member}'"))),
                })
                .collect::<Result<_>>()?,
            Some(other) => bail_query!("Filter 'values' for '{member}' must be an array, got {other}"),
        };
        match self.model.resolve(member)? {
            Member::Dimension { cube, dim, .. } => Ok(FilterOut::Dim(self.dim_filter(cube, dim, member, op, &values)?)),
            Member::Measure(id) => {
                let slot = self.slot_for(id);
                Ok(FilterOut::Measure(self.measure_filter(slot, member, op, &values)?))
            }
            Member::Segment { .. } => bail_query!("'{member}' is a segment; use the 'segments' property"),
        }
    }

    /// An exact instant for comparisons. Dates mean the start of the day in the query zone.
    fn time_point(&self, s: &str, member: &str) -> Result<i64> {
        let p = parse_datetime(s).ok_or_else(|| {
            Error::query(format!("Invalid timestamp '{s}' for '{member}'. Use YYYY-MM-DD or YYYY-MM-DDTHH:mm:ss.SSS."))
        })?;
        Ok(match p.offset_ms {
            Some(_) => p.utc_ms(),
            None => self.tz.to_utc(p.wall_ms),
        })
    }

    fn dim_filter(
        &mut self,
        cube: usize,
        dim: &Dimension,
        member: &str,
        op: &str,
        values: &[Option<String>],
    ) -> Result<Cond> {
        let col = ColRef { cube, column: dim.column.clone() };
        let leaf = |test: Test, negated: bool| Cond::Leaf(Leaf { col: col.clone(), test, negated });
        let is_null = || leaf(Test::IsNull, false);
        let not_null = || leaf(Test::IsNull, true);
        let has_null = values.iter().any(Option::is_none);
        let vals: Vec<&str> = values.iter().flatten().map(String::as_str).collect();
        let require = |types: &[DimType]| -> Result<()> {
            if types.contains(&dim.dtype) {
                Ok(())
            } else {
                Err(Error::query(format!(
                    "Operator '{op}' is not supported for {} dimension '{member}'",
                    dim.dtype.as_str()
                )))
            }
        };
        let need_values = || -> Result<()> {
            if vals.is_empty() {
                Err(Error::query(format!("Operator '{op}' on '{member}' requires at least one value in 'values'")))
            } else {
                Ok(())
            }
        };
        let lit = |s: &str| -> Result<Lit> {
            Ok(match dim.dtype {
                DimType::Number => {
                    if !is_json_number(s) {
                        bail_query!(
                            "Invalid number '{s}' in filter on '{member}': values for number members must be decimal numbers such as 42, -1.5 or 1e3"
                        );
                    }
                    Lit::Num(s.parse().unwrap())
                }
                DimType::String => Lit::Str(s.to_string()),
                DimType::Time => Lit::Time(self.time_point(s, member)?),
                DimType::Boolean => Lit::Bool(
                    parse_bool_lenient(s)
                        .ok_or_else(|| Error::query(format!("Invalid boolean '{s}' in filter on '{member}'")))?,
                ),
            })
        };
        let lits = || vals.iter().map(|s| lit(s)).collect::<Result<Vec<_>>>();

        Ok(match op {
            "equals" => {
                if vals.is_empty() && !has_null {
                    need_values()?;
                }
                let mut parts = Vec::new();
                if !vals.is_empty() {
                    parts.push(leaf(Test::In(lits()?), false));
                }
                if has_null {
                    parts.push(is_null());
                }
                Cond::or(parts)
            }
            "notEquals" => {
                if vals.is_empty() {
                    if !has_null {
                        need_values()?;
                    }
                    not_null()
                } else if has_null {
                    leaf(Test::In(lits()?), true)
                } else {
                    // Cube's not* operators keep NULL rows unless null is listed.
                    Cond::or(vec![leaf(Test::In(lits()?), true), is_null()])
                }
            }
            "contains" | "startsWith" | "endsWith" | "notContains" | "notStartsWith" | "notEndsWith" => {
                require(&[DimType::String])?;
                let negated = op.starts_with("not");
                if vals.is_empty() {
                    if !has_null {
                        need_values()?;
                    }
                    return Ok(if negated { not_null() } else { is_null() });
                }
                let make = |v: &str| match op {
                    "contains" | "notContains" => Test::Contains(v.to_string()),
                    "startsWith" | "notStartsWith" => Test::StartsWith(v.to_string()),
                    _ => Test::EndsWith(v.to_string()),
                };
                if negated {
                    let all = Cond::and(vals.iter().map(|v| leaf(make(v), true)).collect());
                    if has_null {
                        all
                    } else {
                        Cond::or(vec![all, is_null()])
                    }
                } else {
                    let mut any: Vec<Cond> = vals.iter().map(|v| leaf(make(v), false)).collect();
                    if has_null {
                        any.push(is_null());
                    }
                    Cond::or(any)
                }
            }
            "gt" | "gte" | "lt" | "lte" => {
                require(&[DimType::Number, DimType::Time])?;
                need_values()?;
                let cmp = match op {
                    "gt" => CmpOp::Gt,
                    "gte" => CmpOp::Ge,
                    "lt" => CmpOp::Lt,
                    _ => CmpOp::Le,
                };
                leaf(Test::Cmp(cmp, lit(vals[0])?), false)
            }
            "set" => not_null(),
            "notSet" => is_null(),
            "inDateRange" | "notInDateRange" | "onTheDate" | "beforeDate" | "beforeOrOnDate" | "afterDate"
            | "afterOrOnDate" => {
                require(&[DimType::Time])?;
                need_values()?;
                let mut resolve = |s: &str| -> Result<super::time::UtcRange> {
                    let (r, rel) = resolve_date(s, &self.tz, self.opts.now)?;
                    self.relative |= rel;
                    Ok(r)
                };
                let range = match vals.as_slice() {
                    [a] => resolve(a)?,
                    [a, b, ..] if matches!(op, "inDateRange" | "notInDateRange") => {
                        let (ra, rb) = (resolve(a)?, resolve(b)?);
                        super::time::UtcRange { start: ra.start, end: rb.end }
                    }
                    _ => bail_query!("Operator '{op}' on '{member}' expects a single date"),
                };
                let cmp = |op: CmpOp, t: i64| leaf(Test::Cmp(op, Lit::Time(t)), false);
                match op {
                    "inDateRange" | "onTheDate" => Cond::and(vec![cmp(CmpOp::Ge, range.start), cmp(CmpOp::Le, range.end)]),
                    "notInDateRange" => Cond::or(vec![
                        Cond::and(vec![cmp(CmpOp::Ge, range.start), cmp(CmpOp::Le, range.end)]).negate(),
                        is_null(),
                    ]),
                    "beforeDate" => cmp(CmpOp::Lt, range.start),
                    "beforeOrOnDate" => cmp(CmpOp::Le, range.end),
                    "afterDate" => cmp(CmpOp::Gt, range.end),
                    _ => cmp(CmpOp::Ge, range.start),
                }
            }
            "measureFilter" => bail_query!("Operator 'measureFilter' applies to measures, but '{member}' is a dimension"),
            other => bail_query!(
                "Unknown filter operator '{other}'. Supported: equals, notEquals, contains, notContains, startsWith, notStartsWith, endsWith, notEndsWith, gt, gte, lt, lte, set, notSet, inDateRange, notInDateRange, beforeDate, beforeOrOnDate, afterDate, afterOrOnDate, onTheDate, measureFilter"
            ),
        })
    }

    fn measure_filter(&mut self, slot: usize, member: &str, op: &str, values: &[Option<String>]) -> Result<Having> {
        let is_time = self.slots[slot].is_time;
        let has_null = values.iter().any(Option::is_none);
        let vals: Vec<&str> = values.iter().flatten().map(String::as_str).collect();
        let num = |s: &str| -> Result<f64> {
            if is_time {
                return self.time_point(s, member).map(|t| t as f64);
            }
            if !is_json_number(s) {
                bail_query!("Invalid number '{s}' in filter on measure '{member}': values must be decimal numbers");
            }
            Ok(s.parse().unwrap())
        };
        let nums = || vals.iter().map(|s| num(s)).collect::<Result<Vec<_>>>();
        let leaf = |test: NumTest, negated: bool| Having::Leaf { slot, test, negated };
        let need = || -> Result<()> {
            if vals.is_empty() && !has_null {
                Err(Error::query(format!("Operator '{op}' on '{member}' requires at least one value")))
            } else {
                Ok(())
            }
        };
        Ok(match op {
            "equals" => {
                need()?;
                let mut parts = Vec::new();
                if !vals.is_empty() {
                    parts.push(leaf(NumTest::In(nums()?), false));
                }
                if has_null {
                    parts.push(leaf(NumTest::IsNull, false));
                }
                Having::Or(parts)
            }
            "notEquals" => {
                need()?;
                if vals.is_empty() {
                    leaf(NumTest::IsNull, true)
                } else if has_null {
                    leaf(NumTest::In(nums()?), true)
                } else {
                    Having::Or(vec![leaf(NumTest::In(nums()?), true), leaf(NumTest::IsNull, false)])
                }
            }
            "gt" | "gte" | "lt" | "lte" => {
                if vals.is_empty() {
                    bail_query!("Operator '{op}' on '{member}' requires a value");
                }
                let cmp = match op {
                    "gt" => CmpOp::Gt,
                    "gte" => CmpOp::Ge,
                    "lt" => CmpOp::Lt,
                    _ => CmpOp::Le,
                };
                leaf(NumTest::Cmp(cmp, num(vals[0])?), false)
            }
            "set" => leaf(NumTest::IsNull, true),
            "notSet" => leaf(NumTest::IsNull, false),
            // Measure-level filters are always applied as part of the measure itself.
            "measureFilter" => Having::Const(true),
            other => bail_query!(
                "Operator '{other}' is not supported for measures (use equals, notEquals, gt, gte, lt, lte, set, notSet)"
            ),
        }
        .unwrap_single())
    }

    // ---- ordering -------------------------------------------------------------------------

    fn order(&self, dims: &[PlanDim], output_slots: usize) -> Result<Vec<OrderItem>> {
        let pairs: Option<Vec<(String, String)>> = match &self.q.order {
            None | Some(Value::Null) => None,
            Some(Value::Object(m)) => Some(
                m.iter()
                    .map(|(k, v)| {
                        let dir = v.as_str().ok_or_else(|| Error::query(format!("Order direction for '{k}' must be a string")))?;
                        Ok((k.clone(), dir.to_string()))
                    })
                    .collect::<Result<_>>()?,
            ),
            Some(Value::Array(items)) => Some(
                items
                    .iter()
                    .map(|i| match i.as_array().map(Vec::as_slice) {
                        Some([Value::String(m), Value::String(d)]) => Ok((m.clone(), d.clone())),
                        _ => Err(Error::query(format!("Order entries must be [member, \"asc\"|\"desc\"], got {i}"))),
                    })
                    .collect::<Result<_>>()?,
            ),
            Some(other) => bail_query!("'order' must be an object or an array of [member, direction] pairs, got {other}"),
        };
        let Some(pairs) = pairs else {
            return Ok(self.default_order(dims, output_slots));
        };
        pairs
            .into_iter()
            .map(|(member, dir)| {
                let desc = match dir.to_ascii_lowercase().as_str() {
                    "asc" => false,
                    "desc" => true,
                    _ => bail_query!("Order direction for '{member}' must be 'asc' or 'desc', got '{dir}'"),
                };
                let target = if let Some(i) = dims.iter().position(|d| d.key == member) {
                    OrderTarget::Dim(i)
                } else if let Some(i) = dims.iter().position(|d| d.alias.as_deref() == Some(member.as_str())) {
                    OrderTarget::Dim(i)
                } else if let Some(i) = self.slots[..output_slots].iter().position(|s| s.key == member) {
                    OrderTarget::Slot(i)
                } else {
                    self.model.resolve(&member)?;
                    bail_query!("Cannot order by '{member}': it must be one of the query's measures or dimensions");
                };
                Ok(OrderItem { member, target, desc })
            })
            .collect()
    }

    /// Cube's default is the first time dimension with a granularity ascending, else first measure
    /// descending, else first dimension ascending. Ungrouped queries keep storage order.
    fn default_order(&self, dims: &[PlanDim], output_slots: usize) -> Vec<OrderItem> {
        if self.q.ungrouped {
            return Vec::new();
        }
        if let Some(i) = dims.iter().position(|d| matches!(d.kind, DimKind::Bucket(_))) {
            return vec![OrderItem { member: dims[i].key.clone(), target: OrderTarget::Dim(i), desc: false }];
        }
        if output_slots > 0 {
            return vec![OrderItem { member: self.slots[0].key.clone(), target: OrderTarget::Slot(0), desc: true }];
        }
        dims.first()
            .map(|d| vec![OrderItem { member: d.key.clone(), target: OrderTarget::Dim(0), desc: false }])
            .unwrap_or_default()
    }

    // ---- annotation -----------------------------------------------------------------------

    fn annotation(&self, dims: &[PreDim], output_slots: usize) -> Value {
        let mut measures = Map::new();
        for slot in &self.slots[..output_slots] {
            if let Ok(Member::Measure(id)) = self.model.resolve(&slot.key) {
                let m = self.model.measure(id);
                let mut entry = json!({
                    "title": m.title,
                    "shortTitle": m.short_title,
                    "type": if slot.is_time { "time" } else { "number" },
                    "drillMembers": [],
                    "drillMembersGrouped": {"measures": [], "dimensions": []},
                });
                if let Some(f) = &m.format {
                    entry["format"] = json!(f);
                }
                measures.insert(slot.key.clone(), entry);
            }
        }
        let mut dimensions = Map::new();
        let mut time_dimensions = Map::new();
        for d in dims {
            let base = json!({"title": d.dim.title, "shortTitle": d.dim.short_title, "type": d.dim.dtype.as_str()});
            match d.kind {
                DimKind::Bucket(g) => {
                    let mut entry = base.clone();
                    entry["granularity"] =
                        json!({"name": g.as_str(), "title": g.as_str(), "interval": format!("1 {}", g.as_str())});
                    time_dimensions.insert(d.key.clone(), entry);
                    if let Some(alias) = &d.alias {
                        time_dimensions.entry(alias.clone()).or_insert(base);
                    }
                }
                _ => {
                    dimensions.insert(d.key.clone(), base);
                }
            }
        }
        let mut segments = Map::new();
        for s in &self.q.segments {
            if let Ok(Member::Segment { segment, .. }) = self.model.resolve(s) {
                segments.insert(s.clone(), json!({"title": segment.title, "shortTitle": segment.title}));
            }
        }
        json!({
            "measures": measures,
            "dimensions": dimensions,
            "segments": segments,
            "timeDimensions": time_dimensions,
        })
    }
}

impl Having {
    /// `Or` with a single element is common after filter translation, so unwrap it.
    fn unwrap_single(self) -> Having {
        match self {
            Having::Or(mut v) if v.len() == 1 => v.pop().unwrap(),
            other => other,
        }
    }
}
