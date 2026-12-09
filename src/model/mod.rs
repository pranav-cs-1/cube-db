//! The compiled data model. Cubes with their dimensions, measures, segments and joins are bound
//! to loaded tables.
//!
//! Model `sql:` fields are compiled once at load time. Plain column references bind directly,
//! arithmetic expressions are materialized into derived columns, `case` dimensions become
//! dictionary-encoded columns and joins become row-index arrays.

pub mod expr;
pub mod schema;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rayon::prelude::*;

use crate::error::{Error, Result};
use crate::query::cond::{ColRef, Cond};
use crate::query::predicate::{self, NO_ROW};
use crate::query::time::Granularity;
use crate::storage::ingest::StrBuilder;
use crate::storage::{load_table, Bitmap, Column, ColumnData, ColumnType, Table, TypeHint};
use expr::{BinOp, Expr, Ref};
use schema::{format_name, CubeDef, DimensionDef, MeasureDef, ModelFile};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DimType {
    String,
    Number,
    Time,
    Boolean,
}

impl DimType {
    pub fn as_str(self) -> &'static str {
        match self {
            DimType::String => "string",
            DimType::Number => "number",
            DimType::Time => "time",
            DimType::Boolean => "boolean",
        }
    }

    fn parse(s: &str) -> Option<DimType> {
        match s {
            "string" => Some(DimType::String),
            "number" => Some(DimType::Number),
            "time" => Some(DimType::Time),
            "boolean" => Some(DimType::Boolean),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct Dimension {
    pub name: String,
    pub full_name: String,
    pub title: String,
    pub short_title: String,
    pub description: Option<String>,
    pub dtype: DimType,
    pub column: Arc<Column>,
    pub primary_key: bool,
    pub public: bool,
    pub format: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggType {
    Count,
    CountColumn,
    Sum,
    Avg,
    Min,
    Max,
    CountDistinct,
    CountDistinctApprox,
    Number,
}

impl AggType {
    fn parse(s: &str) -> Option<AggType> {
        Some(match s {
            "count" => AggType::Count,
            "sum" => AggType::Sum,
            "avg" => AggType::Avg,
            "min" => AggType::Min,
            "max" => AggType::Max,
            "count_distinct" | "countDistinct" => AggType::CountDistinct,
            "count_distinct_approx" | "countDistinctApprox" => AggType::CountDistinctApprox,
            "number" => AggType::Number,
            _ => return None,
        })
    }

    /// The name Cube reports as `aggType` in `/meta`.
    pub fn meta_name(self) -> &'static str {
        match self {
            AggType::Count | AggType::CountColumn => "count",
            AggType::Sum => "sum",
            AggType::Avg => "avg",
            AggType::Min => "min",
            AggType::Max => "max",
            AggType::CountDistinct => "countDistinct",
            AggType::CountDistinctApprox => "countDistinctApprox",
            AggType::Number => "number",
        }
    }
}

/// Arithmetic over other measures, for `type: number` measures.
#[derive(Debug, Clone)]
pub enum Formula {
    Const(f64),
    Measure(MeasureId),
    Neg(Box<Formula>),
    Bin(BinOp, Box<Formula>, Box<Formula>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MeasureId {
    pub cube: usize,
    pub index: usize,
}

#[derive(Debug)]
pub struct Measure {
    pub name: String,
    pub full_name: String,
    pub title: String,
    pub short_title: String,
    pub description: Option<String>,
    pub agg: AggType,
    pub column: Option<Arc<Column>>,
    pub formula: Option<Formula>,
    /// Row filter applied before aggregating (`filters:` in the model).
    pub filter: Option<Cond>,
    pub public: bool,
    pub format: Option<String>,
}

#[derive(Debug)]
pub struct Segment {
    pub name: String,
    pub full_name: String,
    pub title: String,
    pub description: Option<String>,
    pub cond: Cond,
}

#[derive(Debug)]
pub struct Cube {
    pub name: String,
    pub title: String,
    pub description: Option<String>,
    pub public: bool,
    pub table: Arc<Table>,
    pub source: PathBuf,
    pub dimensions: Vec<Dimension>,
    pub measures: Vec<Measure>,
    pub segments: Vec<Segment>,
    members: HashMap<String, MemberRef>,
}

#[derive(Debug, Clone, Copy)]
enum MemberRef {
    Dimension(usize),
    Measure(usize),
    Segment(usize),
}

impl Cube {
    pub fn dimension(&self, name: &str) -> Option<&Dimension> {
        match self.members.get(name) {
            Some(MemberRef::Dimension(i)) => Some(&self.dimensions[*i]),
            _ => None,
        }
    }

    pub fn measure_index(&self, name: &str) -> Option<usize> {
        match self.members.get(name) {
            Some(MemberRef::Measure(i)) => Some(*i),
            _ => None,
        }
    }

    /// Resolves a reference inside this cube, trying a dimension name first and then a raw column.
    fn column(&self, name: &str) -> Option<Arc<Column>> {
        self.dimension(name).map(|d| d.column.clone()).or_else(|| self.table.column(name).cloned())
    }
}

/// A resolved query member.
#[derive(Debug, Clone, Copy)]
pub enum Member<'a> {
    Dimension { cube: usize, dim: &'a Dimension, granularity: Option<Granularity> },
    Measure(MeasureId),
    Segment { cube: usize, segment: &'a Segment },
}

struct JoinEdge {
    to: usize,
    /// Maps each row of the source cube to a row of `to` (or [`NO_ROW`]).
    index: Arc<Vec<u32>>,
}

/// Join indices already composed, keyed by (from cube, to cube).
type JoinCache = HashMap<(usize, usize), Arc<Vec<u32>>>;

pub struct Model {
    pub cubes: Vec<Cube>,
    cube_index: HashMap<String, usize>,
    edges: Vec<Vec<JoinEdge>>,
    path_cache: Mutex<JoinCache>,
}

#[derive(Debug, Clone)]
pub struct LoadOptions {
    /// Read/write the binary table cache next to source files.
    pub use_cache: bool,
}

impl Default for LoadOptions {
    fn default() -> Self {
        Self { use_cache: true }
    }
}

impl Model {
    /// Loads a model from a YAML/JSON file or a directory of them, along with its data.
    pub fn load(path: &Path, opts: &LoadOptions) -> Result<Model> {
        let (defs, base) = read_model_files(path)?;
        Self::build(defs, &base, opts)
    }

    pub fn build(defs: Vec<CubeDef>, base: &Path, opts: &LoadOptions) -> Result<Model> {
        let mut seen = HashSet::new();
        for d in &defs {
            if !seen.insert(d.name.as_str()) {
                bail_model!("cube '{}' is defined more than once", d.name);
            }
        }

        // Resolve table files and collect the column types the model asks for.
        let mut sources = Vec::with_capacity(defs.len());
        let mut hints: HashMap<PathBuf, HashMap<String, TypeHint>> = HashMap::new();
        for d in &defs {
            let src = resolve_table_path(base, d)?;
            collect_hints(d, hints.entry(src.clone()).or_default());
            sources.push(src);
        }

        let unique: Vec<&PathBuf> = {
            let mut u: Vec<&PathBuf> = hints.keys().collect();
            u.sort();
            u
        };
        let loaded: Vec<(PathBuf, Arc<Table>)> = unique
            .par_iter()
            .map(|p| {
                let name = p.file_stem().and_then(|s| s.to_str()).unwrap_or("table");
                load_table(p, name, &hints[*p], opts.use_cache).map(|t| ((*p).clone(), Arc::new(t)))
            })
            .collect::<Result<_>>()?;
        let tables: HashMap<PathBuf, Arc<Table>> = loaded.into_iter().collect();

        let cube_index: HashMap<String, usize> = defs.iter().enumerate().map(|(i, d)| (d.name.clone(), i)).collect();

        // Pass 1 builds dimensions and measure columns (these only reference the cube's own table).
        let mut cubes = Vec::with_capacity(defs.len());
        for (d, src) in defs.iter().zip(&sources) {
            cubes.push(build_cube(d, tables[src].clone(), src.clone())?);
        }
        let mut model = Model { cubes, cube_index, edges: Vec::new(), path_cache: Mutex::new(HashMap::new()) };

        // Pass 2 builds what may reference other cubes, which is formulas, measure filters and segments.
        for (ci, d) in defs.iter().enumerate() {
            for m in &d.measures {
                let mi = model.cubes[ci].measure_index(&m.name).unwrap();
                let ctx = format!("measure '{}.{}'", d.name, m.name);
                if model.cubes[ci].measures[mi].agg == AggType::Number {
                    let sql = m.sql.as_deref().ok_or_else(|| Error::model(format!("{ctx}: type number needs sql")))?;
                    let formula = model.formula(ci, &expr::parse(sql)?, &ctx)?;
                    model.cubes[ci].measures[mi].formula = Some(formula);
                }
                if !m.filters.is_empty() {
                    let conds = m
                        .filters
                        .iter()
                        .map(|f| model.sql_cond(ci, &f.sql, &ctx))
                        .collect::<Result<Vec<_>>>()?;
                    model.cubes[ci].measures[mi].filter = Some(Cond::and(conds));
                }
            }
            for s in &d.segments {
                let ctx = format!("segment '{}.{}'", d.name, s.name);
                let cond = model.sql_cond(ci, &s.sql, &ctx)?;
                let cube = &mut model.cubes[ci];
                if cube.members.contains_key(&s.name) {
                    bail_model!("{ctx}: name clashes with another member");
                }
                cube.members.insert(s.name.clone(), MemberRef::Segment(cube.segments.len()));
                cube.segments.push(Segment {
                    full_name: format!("{}.{}", d.name, s.name),
                    title: s.title.clone().unwrap_or_else(|| titleize(&s.name)),
                    name: s.name.clone(),
                    description: s.description.clone(),
                    cond,
                });
            }
        }
        model.check_formula_cycles()?;

        // Pass 3 builds joins.
        model.edges = (0..model.cubes.len()).map(|_| Vec::new()).collect();
        for (ci, d) in defs.iter().enumerate() {
            for j in &d.joins {
                let (from, to, index) = model.build_join(ci, j)?;
                model.edges[from].push(JoinEdge { to, index: Arc::new(index) });
            }
        }
        Ok(model)
    }

    pub fn cube_by_name(&self, name: &str) -> Option<usize> {
        self.cube_index.get(name).copied()
    }

    pub fn measure(&self, id: MeasureId) -> &Measure {
        &self.cubes[id.cube].measures[id.index]
    }

    /// Resolves `cube.member` or `cube.time_dimension.granularity`.
    pub fn resolve(&self, full: &str) -> Result<Member<'_>> {
        let not_found = || {
            let mut msg = format!("Unknown member '{full}'.");
            if let Some(s) = suggest(full, self.member_names()) {
                msg.push_str(&format!(" Did you mean '{s}'?"));
            }
            Error::query(msg)
        };
        let mut parts = full.splitn(3, '.');
        let (Some(cube_name), Some(member)) = (parts.next(), parts.next()) else {
            return Err(Error::query(format!("Invalid member name '{full}': expected 'cube.member'")));
        };
        let gran = parts.next();
        let ci = self.cube_by_name(cube_name).ok_or_else(not_found)?;
        let cube = &self.cubes[ci];
        match (cube.members.get(member), gran) {
            (Some(MemberRef::Dimension(i)), g) => {
                let dim = &cube.dimensions[*i];
                let granularity = match g {
                    None => None,
                    Some(g) if dim.dtype == DimType::Time => Some(Granularity::parse(g).ok_or_else(|| {
                        Error::query(format!("Unknown granularity '{g}' in '{full}'. {}", Granularity::help()))
                    })?),
                    Some(_) => return Err(Error::query(format!("'{full}': only time dimensions take a granularity"))),
                };
                Ok(Member::Dimension { cube: ci, dim, granularity })
            }
            (Some(MemberRef::Measure(i)), None) => Ok(Member::Measure(MeasureId { cube: ci, index: *i })),
            (Some(MemberRef::Segment(i)), None) => Ok(Member::Segment { cube: ci, segment: &cube.segments[*i] }),
            _ => Err(not_found()),
        }
    }

    fn member_names(&self) -> impl Iterator<Item = String> + '_ {
        self.cubes.iter().flat_map(|c| c.members.keys().map(move |m| format!("{}.{}", c.name, m)))
    }

    /// Is `to` reachable from `from` through many-to-one joins?
    pub fn reachable(&self, from: usize, to: usize) -> bool {
        from == to || self.find_path(from, to).is_some()
    }

    /// The row index mapping `from` rows to `to` rows (composed along the shortest join path).
    pub fn join_index(&self, from: usize, to: usize) -> Result<Arc<Vec<u32>>> {
        if let Some(idx) = self.path_cache.lock().unwrap().get(&(from, to)) {
            return Ok(idx.clone());
        }
        let path = self.find_path(from, to).ok_or_else(|| {
            Error::query(format!(
                "Can't find a join path from '{}' to '{}'. Measures must come from a cube that joins (many_to_one) to every other cube in the query.",
                self.cubes[from].name, self.cubes[to].name
            ))
        })?;
        let mut index = path[0].clone();
        for next in &path[1..] {
            let composed: Vec<u32> =
                index.par_iter().map(|&r| if r == NO_ROW { NO_ROW } else { next[r as usize] }).collect();
            index = Arc::new(composed);
        }
        self.path_cache.lock().unwrap().insert((from, to), index.clone());
        Ok(index)
    }

    fn find_path(&self, from: usize, to: usize) -> Option<Vec<Arc<Vec<u32>>>> {
        let mut prev: HashMap<usize, (usize, usize)> = HashMap::new();
        let mut queue = VecDeque::from([from]);
        let mut visited = HashSet::from([from]);
        while let Some(c) = queue.pop_front() {
            if c == to {
                let mut path = Vec::new();
                let mut cur = to;
                while cur != from {
                    let (p, e) = prev[&cur];
                    path.push(self.edges[p][e].index.clone());
                    cur = p;
                }
                path.reverse();
                return Some(path);
            }
            for (ei, e) in self.edges[c].iter().enumerate() {
                if visited.insert(e.to) {
                    prev.insert(e.to, (c, ei));
                    queue.push_back(e.to);
                }
            }
        }
        None
    }

    /// Names of cubes `cube` joins to directly.
    pub fn joins_of(&self, cube: usize) -> Vec<&str> {
        self.edges[cube].iter().map(|e| self.cubes[e.to].name.as_str()).collect()
    }

    fn resolve_ref(&self, ci: usize, r: &Ref, ctx: &str) -> Result<ColRef> {
        let target = match &r.cube {
            None => ci,
            Some(name) => self
                .cube_by_name(name)
                .ok_or_else(|| Error::model(format!("{ctx}: unknown cube '{name}' in reference '{r}'")))?,
        };
        let cube = &self.cubes[target];
        let column = cube.column(&r.name).ok_or_else(|| {
            Error::model(format!("{ctx}: '{r}' is neither a dimension nor a column of cube '{}'", cube.name))
        })?;
        Ok(ColRef { cube: target, column })
    }

    fn sql_cond(&self, ci: usize, sql: &str, ctx: &str) -> Result<Cond> {
        let e = expr::parse(sql).map_err(|e| Error::model(format!("{ctx}: {e}")))?;
        let cond = Cond::from_expr(&e, &|r| self.resolve_ref(ci, r, ctx))?;
        // Validate literal types now rather than at query time.
        let mut cubes = Vec::new();
        cond.visit_cubes(&mut |c| cubes.push(c));
        if cubes.iter().all(|&c| c == ci) {
            predicate::compile(&cond, ci, &|_, _| unreachable!())
                .map_err(|e| Error::model(format!("{ctx}: {e}")))?;
        }
        Ok(cond)
    }

    fn formula(&self, ci: usize, e: &Expr, ctx: &str) -> Result<Formula> {
        Ok(match e {
            Expr::Num(n) => Formula::Const(*n),
            Expr::Neg(inner) => Formula::Neg(Box::new(self.formula(ci, inner, ctx)?)),
            Expr::Binary(op, a, b) if op.is_arithmetic() => {
                Formula::Bin(*op, Box::new(self.formula(ci, a, ctx)?), Box::new(self.formula(ci, b, ctx)?))
            }
            Expr::Ref(r) => {
                let target = match &r.cube {
                    None => ci,
                    Some(n) => self.cube_by_name(n).ok_or_else(|| Error::model(format!("{ctx}: unknown cube '{n}'")))?,
                };
                let index = self.cubes[target].measure_index(&r.name).ok_or_else(|| {
                    Error::model(format!("{ctx}: '{r}' is not a measure (number measures combine other measures)"))
                })?;
                Formula::Measure(MeasureId { cube: target, index })
            }
            other => bail_model!("{ctx}: unsupported expression {other:?} in number measure"),
        })
    }

    fn check_formula_cycles(&self) -> Result<()> {
        fn visit(model: &Model, id: MeasureId, stack: &mut Vec<MeasureId>) -> Result<()> {
            if stack.contains(&id) {
                bail_model!("measure '{}' references itself", model.measure(id).full_name);
            }
            if let Some(f) = &model.measure(id).formula {
                stack.push(id);
                let mut deps = Vec::new();
                formula_deps(f, &mut deps);
                for d in deps {
                    visit(model, d, stack)?;
                }
                stack.pop();
            }
            Ok(())
        }
        for (ci, c) in self.cubes.iter().enumerate() {
            for index in 0..c.measures.len() {
                visit(self, MeasureId { cube: ci, index }, &mut Vec::new())?;
            }
        }
        Ok(())
    }

    fn build_join(&self, ci: usize, j: &schema::JoinDef) -> Result<(usize, usize, Vec<u32>)> {
        let ctx = format!("join '{}' -> '{}'", self.cubes[ci].name, j.name);
        let target = self.cube_by_name(&j.name).ok_or_else(|| Error::model(format!("{ctx}: unknown cube")))?;
        let e = expr::parse(&j.sql)?;
        let Expr::Binary(BinOp::Eq, a, b) = &e else {
            bail_model!("{ctx}: join sql must be an equality like {{CUBE}}.user_id = {{users}}.id");
        };
        let (Expr::Ref(a), Expr::Ref(b)) = (a.as_ref(), b.as_ref()) else {
            bail_model!("{ctx}: join sql must compare two columns");
        };
        let points_to_target = |r: &Ref| r.cube.as_deref() == Some(j.name.as_str());
        let (own, other) = if points_to_target(a) { (b, a) } else { (a, b) };
        let own_ref = Ref { cube: None, name: own.name.clone() };
        let own_col = self.resolve_ref(ci, &own_ref, &ctx)?.column;
        let other_col = self.resolve_ref(target, &Ref { cube: None, name: other.name.clone() }, &ctx)?.column;
        let one_side = |cube: usize| self.cubes[cube].name.clone();
        match j.relationship.as_str() {
            "many_to_one" | "manyToOne" | "belongs_to" | "belongsTo" | "one_to_one" | "oneToOne" | "has_one" | "hasOne" => {
                Ok((ci, target, build_join_index(&own_col, &other_col, &one_side(target))?))
            }
            "one_to_many" | "oneToMany" | "has_many" | "hasMany" => {
                Ok((target, ci, build_join_index(&other_col, &own_col, &one_side(ci))?))
            }
            other => bail_model!("{ctx}: unknown relationship '{other}'"),
        }
    }

    pub fn total_rows(&self) -> usize {
        let mut seen = HashSet::new();
        self.cubes.iter().filter(|c| seen.insert(Arc::as_ptr(&c.table))).map(|c| c.table.num_rows).sum()
    }
}

pub fn formula_deps(f: &Formula, out: &mut Vec<MeasureId>) {
    match f {
        Formula::Const(_) => {}
        Formula::Measure(id) => out.push(*id),
        Formula::Neg(inner) => formula_deps(inner, out),
        Formula::Bin(_, a, b) => {
            formula_deps(a, out);
            formula_deps(b, out);
        }
    }
}

/// Maps each row of `many` to the row of `one` with an equal key.
fn build_join_index(many: &Column, one: &Column, one_name: &str) -> Result<Vec<u32>> {
    let dup = |k: &dyn std::fmt::Display| {
        Error::model(format!("join key '{k}' is not unique in cube '{one_name}' (column '{}')", one.name))
    };
    match (&many.data, &one.data) {
        (ColumnData::Str(m), ColumnData::Str(o)) => {
            let mut by_value: HashMap<&str, u32> = HashMap::with_capacity(o.codes.len());
            for (row, &c) in o.codes.iter().enumerate() {
                if c != 0 && by_value.insert(&o.dict[c as usize], row as u32).is_some() {
                    return Err(dup(&o.dict[c as usize]));
                }
            }
            let code_map: Vec<u32> = m
                .dict
                .iter()
                .enumerate()
                .map(|(c, v)| if c == 0 { NO_ROW } else { by_value.get(v.as_ref()).copied().unwrap_or(NO_ROW) })
                .collect();
            Ok(m.codes.par_iter().map(|&c| code_map[c as usize]).collect())
        }
        _ => {
            let key = |col: &Column, row: usize| -> Option<i64> {
                if !col.is_valid(row) {
                    return None;
                }
                match &col.data {
                    ColumnData::Int(v) | ColumnData::Time(v) => Some(v[row]),
                    ColumnData::Float(v) if v[row].fract() == 0.0 => Some(v[row] as i64),
                    ColumnData::Str(s) => s.value(row).and_then(|v| v.parse().ok()),
                    _ => None,
                }
            };
            let mut by_value: hashbrown::HashMap<i64, u32> = hashbrown::HashMap::with_capacity(one.len());
            for row in 0..one.len() {
                if let Some(k) = key(one, row) {
                    if by_value.insert(k, row as u32).is_some() {
                        return Err(dup(&k));
                    }
                }
            }
            Ok((0..many.len())
                .into_par_iter()
                .map(|r| key(many, r).and_then(|k| by_value.get(&k).copied()).unwrap_or(NO_ROW))
                .collect())
        }
    }
}

fn read_model_files(path: &Path) -> Result<(Vec<CubeDef>, PathBuf)> {
    let mut files = Vec::new();
    let base = if path.is_dir() {
        collect_model_files(path, &mut files)?;
        files.sort();
        path.to_path_buf()
    } else {
        files.push(path.to_path_buf());
        path.parent().map(Path::to_path_buf).unwrap_or_default()
    };
    if files.is_empty() {
        bail_model!("no model files (*.yml, *.yaml, *.json) found in {}", path.display());
    }
    let mut cubes = Vec::new();
    for f in files {
        let text = std::fs::read_to_string(&f)
            .map_err(|e| Error::model(format!("cannot read model file {}: {e}", f.display())))?;
        let parsed: ModelFile =
            serde_yaml::from_str(&text).map_err(|e| Error::model(format!("{}: {e}", f.display())))?;
        cubes.extend(parsed.cubes);
    }
    Ok((cubes, base))
}

fn collect_model_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let p = entry?.path();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.starts_with('.') {
            continue;
        }
        if p.is_dir() {
            collect_model_files(&p, out)?;
        } else if matches!(p.extension().and_then(|e| e.to_str()), Some("yml" | "yaml" | "json")) {
            out.push(p);
        }
    }
    Ok(())
}

fn resolve_table_path(base: &Path, d: &CubeDef) -> Result<PathBuf> {
    let table = d.table.as_deref().unwrap_or(&d.name);
    let mut tried = Vec::new();
    for dir in [base.to_path_buf(), base.join("data")] {
        for candidate in [table.to_string(), format!("{table}.csv"), format!("{table}.tsv")] {
            let p = dir.join(&candidate);
            if p.is_file() {
                return Ok(p);
            }
            tried.push(p.display().to_string());
        }
    }
    bail_model!("cube '{}': data file not found (tried {})", d.name, tried.join(", "))
}

/// A bare column name if `sql` is a plain reference to the cube's own column.
fn plain_column(sql: Option<&str>, default: &str) -> Option<String> {
    match sql {
        None => Some(default.to_string()),
        Some(s) => match expr::parse(s) {
            Ok(Expr::Ref(Ref { cube: None, name })) => Some(name),
            _ => None,
        },
    }
}

fn collect_hints(d: &CubeDef, hints: &mut HashMap<String, TypeHint>) {
    for dim in d.dimensions.iter().filter(|d| d.case.is_none()) {
        let hint = match DimType::parse(&dim.kind) {
            Some(DimType::String) => TypeHint::Str,
            Some(DimType::Number) => TypeHint::Number,
            Some(DimType::Time) => TypeHint::Time,
            Some(DimType::Boolean) => TypeHint::Bool,
            None => continue,
        };
        if let Some(col) = plain_column(dim.sql.as_deref(), &dim.name) {
            hints.entry(col).or_insert(hint);
        }
    }
    for m in &d.measures {
        if matches!(AggType::parse(&m.kind), Some(AggType::Sum | AggType::Avg)) {
            if let Some(col) = m.sql.as_deref().and_then(|s| plain_column(Some(s), "")) {
                hints.entry(col).or_insert(TypeHint::Number);
            }
        }
    }
}

fn build_cube(d: &CubeDef, table: Arc<Table>, source: PathBuf) -> Result<Cube> {
    let mut cube = Cube {
        name: d.name.clone(),
        title: d.title.clone().unwrap_or_else(|| titleize(&d.name)),
        description: d.description.clone(),
        public: d.public.unwrap_or(true),
        table,
        source,
        dimensions: Vec::new(),
        measures: Vec::new(),
        segments: Vec::new(),
        members: HashMap::new(),
    };
    for dim in &d.dimensions {
        let built = build_dimension(&cube, dim)?;
        if cube.members.insert(dim.name.clone(), MemberRef::Dimension(cube.dimensions.len())).is_some() {
            bail_model!("cube '{}': member '{}' is defined more than once", d.name, dim.name);
        }
        cube.dimensions.push(built);
    }
    for m in &d.measures {
        let built = build_measure(&cube, m)?;
        if cube.members.insert(m.name.clone(), MemberRef::Measure(cube.measures.len())).is_some() {
            bail_model!("cube '{}': member '{}' is defined more than once", d.name, m.name);
        }
        cube.measures.push(built);
    }
    Ok(cube)
}

fn build_dimension(cube: &Cube, d: &DimensionDef) -> Result<Dimension> {
    let ctx = format!("dimension '{}.{}'", cube.name, d.name);
    let dtype = DimType::parse(&d.kind).ok_or_else(|| {
        Error::model(format!("{ctx}: unknown type '{}' (expected string, number, time or boolean)", d.kind))
    })?;
    let column = if let Some(case) = &d.case {
        build_case_column(cube, case, &d.name, &ctx)?
    } else {
        let sql = d.sql.clone().unwrap_or_else(|| d.name.clone());
        let e = expr::parse(&sql).map_err(|e| Error::model(format!("{ctx}: {e}")))?;
        column_for_expr(cube, &e, &d.name, &ctx)?
    };
    let ok = matches!(
        (dtype, column.col_type()),
        (DimType::String, _)
            | (DimType::Number, ColumnType::Int | ColumnType::Float)
            | (DimType::Time, ColumnType::Time)
            | (DimType::Boolean, ColumnType::Bool)
    );
    if !ok {
        bail_model!(
            "{ctx}: declared as {} but column '{}' holds {} values",
            dtype.as_str(),
            column.name,
            column.col_type().as_str()
        );
    }
    if dtype == DimType::String && column.col_type() != ColumnType::Str {
        bail_model!("{ctx}: declared as string but column '{}' holds {} values", column.name, column.col_type().as_str());
    }
    Ok(Dimension {
        full_name: format!("{}.{}", cube.name, d.name),
        title: d.title.clone().unwrap_or_else(|| format!("{} {}", cube.title, titleize(&d.name))),
        short_title: d.title.clone().unwrap_or_else(|| titleize(&d.name)),
        name: d.name.clone(),
        description: d.description.clone(),
        dtype,
        column,
        primary_key: d.primary_key,
        public: d.public.unwrap_or(true),
        format: format_name(&d.format),
    })
}

fn build_measure(cube: &Cube, m: &MeasureDef) -> Result<Measure> {
    let ctx = format!("measure '{}.{}'", cube.name, m.name);
    let mut agg = AggType::parse(&m.kind).ok_or_else(|| {
        Error::model(format!(
            "{ctx}: unsupported type '{}' (expected count, sum, avg, min, max, count_distinct, count_distinct_approx or number)",
            m.kind
        ))
    })?;
    let mut column = None;
    if agg != AggType::Number {
        if let Some(sql) = &m.sql {
            let e = expr::parse(sql).map_err(|e| Error::model(format!("{ctx}: {e}")))?;
            let col = column_for_expr(cube, &e, &m.name, &ctx)?;
            let numeric = matches!(col.col_type(), ColumnType::Int | ColumnType::Float);
            let ok = match agg {
                AggType::Sum | AggType::Avg => numeric,
                AggType::Min | AggType::Max => numeric || col.col_type() == ColumnType::Time,
                _ => true,
            };
            if !ok {
                bail_model!("{ctx}: cannot {} a {} column ('{}')", m.kind, col.col_type().as_str(), col.name);
            }
            if agg == AggType::Count {
                agg = AggType::CountColumn;
            }
            column = Some(col);
        } else if agg != AggType::Count {
            bail_model!("{ctx}: type {} needs sql", m.kind);
        }
    }
    Ok(Measure {
        full_name: format!("{}.{}", cube.name, m.name),
        title: m.title.clone().unwrap_or_else(|| format!("{} {}", cube.title, titleize(&m.name))),
        short_title: m.title.clone().unwrap_or_else(|| titleize(&m.name)),
        name: m.name.clone(),
        description: m.description.clone(),
        agg,
        column,
        formula: None,
        filter: None,
        public: m.public.unwrap_or(true),
        format: format_name(&m.format),
    })
}

/// A column for a dimension/measure expression. Plain references bind directly, and arithmetic is
/// evaluated once into a derived numeric column.
fn column_for_expr(cube: &Cube, e: &Expr, name: &str, ctx: &str) -> Result<Arc<Column>> {
    if let Expr::Ref(r) = e {
        if r.cube.is_some() {
            bail_model!("{ctx}: references to other cubes ('{r}') are not supported here");
        }
        return cube.column(&r.name).ok_or_else(|| {
            Error::model(format!("{ctx}: no column or dimension named '{}' in {}", r.name, cube.source.display()))
        });
    }
    let (vals, has_div) = eval_numeric(cube, e, ctx)?;
    let validity = Bitmap::from_words(
        vals.chunks(64)
            .map(|c| c.iter().enumerate().fold(0u64, |a, (i, v)| a | ((!v.is_nan() as u64) << i)))
            .collect(),
        vals.len(),
    );
    let integral = !has_div && vals.iter().all(|v| v.is_nan() || (v.fract() == 0.0 && v.abs() < 9e15));
    let data = if integral {
        ColumnData::Int(vals.iter().map(|&v| if v.is_nan() { 0 } else { v as i64 }).collect())
    } else {
        ColumnData::Float(vals.iter().map(|&v| if v.is_nan() { 0.0 } else { v }).collect())
    };
    Ok(Arc::new(Column::new(format!("{name}<derived>"), data, Some(validity))))
}

/// Vectorized evaluation of an arithmetic expression, where NaN encodes NULL. Returns whether the
/// expression divides (so the result should stay floating point).
fn eval_numeric(cube: &Cube, e: &Expr, ctx: &str) -> Result<(Vec<f64>, bool)> {
    let n = cube.table.num_rows;
    Ok(match e {
        Expr::Num(v) => (vec![*v; n], false),
        Expr::Ref(r) => {
            if r.cube.is_some() {
                bail_model!("{ctx}: references to other cubes ('{r}') are not supported in expressions");
            }
            let col = cube
                .column(&r.name)
                .ok_or_else(|| Error::model(format!("{ctx}: unknown column or dimension '{}'", r.name)))?;
            let vals: Vec<f64> = match &col.data {
                ColumnData::Int(v) => v.iter().map(|&x| x as f64).collect(),
                ColumnData::Float(v) => v.clone(),
                _ => bail_model!("{ctx}: '{}' is not numeric and cannot be used in arithmetic", r.name),
            };
            let vals = match &col.validity {
                Some(valid) => vals.into_iter().enumerate().map(|(i, v)| if valid.get(i) { v } else { f64::NAN }).collect(),
                None => vals,
            };
            (vals, false)
        }
        Expr::Neg(inner) => {
            let (v, d) = eval_numeric(cube, inner, ctx)?;
            (v.into_iter().map(|x| -x).collect(), d)
        }
        Expr::Binary(op, a, b) if op.is_arithmetic() => {
            let (a, da) = eval_numeric(cube, a, ctx)?;
            let (b, db) = eval_numeric(cube, b, ctx)?;
            let out = a
                .iter()
                .zip(&b)
                .map(|(&x, &y)| match op {
                    BinOp::Add => x + y,
                    BinOp::Sub => x - y,
                    BinOp::Mul => x * y,
                    BinOp::Div if y == 0.0 => f64::NAN,
                    BinOp::Div => x / y,
                    BinOp::Mod if y == 0.0 => f64::NAN,
                    BinOp::Mod => x % y,
                    _ => unreachable!(),
                })
                .collect();
            (out, da || db || *op == BinOp::Div)
        }
        other => bail_model!("{ctx}: unsupported expression {other:?} (only arithmetic over columns is supported)"),
    })
}

fn build_case_column(cube: &Cube, case: &schema::CaseDef, name: &str, ctx: &str) -> Result<Arc<Column>> {
    let n = cube.table.num_rows;
    let mut assigned: Vec<Option<usize>> = vec![None; n];
    let mut labels: Vec<&str> = case.when.iter().map(|w| w.label.as_str()).collect();
    let resolve = |r: &Ref| -> Result<ColRef> {
        if r.cube.is_some() {
            bail_model!("{ctx}: case conditions may only reference the cube's own columns");
        }
        let column = cube.column(&r.name).ok_or_else(|| Error::model(format!("{ctx}: unknown column '{}'", r.name)))?;
        Ok(ColRef { cube: 0, column })
    };
    for (li, when) in case.when.iter().enumerate() {
        let e = expr::parse(&when.sql).map_err(|e| Error::model(format!("{ctx}: {e}")))?;
        let pred = predicate::compile(&Cond::from_expr(&e, &resolve)?, 0, &|_, _| unreachable!())?;
        let hits = pred.eval_bitmap(n);
        for (row, slot) in assigned.iter_mut().enumerate() {
            if slot.is_none() && hits.get(row) {
                *slot = Some(li);
            }
        }
    }
    let otherwise = case.otherwise.as_ref().map(|o| {
        labels.push(o.label.as_str());
        labels.len() - 1
    });
    let mut b = StrBuilder::default();
    for slot in assigned {
        match slot.or(otherwise) {
            Some(li) => b.push(labels[li]),
            None => b.push_null(),
        }
    }
    Ok(Arc::new(Column::new(format!("{name}<case>"), ColumnData::Str(b.finish()), None)))
}

/// `total_amount` / `totalAmount` -> `Total Amount`.
pub fn titleize(s: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for ch in s.chars() {
        if ch == '_' || ch == ' ' || ch == '-' {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
            continue;
        }
        if ch.is_uppercase() && prev_lower && !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
        prev_lower = ch.is_lowercase() || ch.is_ascii_digit();
        cur.push(ch);
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
        .iter()
        .map(|w| {
            let mut c = w.chars();
            c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
        })
        .collect::<Vec<String>>()
        .join(" ")
}

/// The closest candidate within a small edit distance, for "did you mean" hints.
pub fn suggest(name: &str, candidates: impl Iterator<Item = String>) -> Option<String> {
    let max = (name.len() / 3).clamp(1, 4);
    candidates
        .map(|c| (levenshtein(name, &c), c))
        .filter(|(d, _)| *d <= max)
        .min_by_key(|(d, _)| *d)
        .map(|(_, c)| c)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, &cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + (ca != cb) as usize).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles() {
        assert_eq!(titleize("total_amount"), "Total Amount");
        assert_eq!(titleize("createdAt"), "Created At");
        assert_eq!(titleize("orders"), "Orders");
    }

    #[test]
    fn suggestions() {
        let c = || vec!["orders.status".to_string(), "orders.count".to_string()].into_iter();
        assert_eq!(suggest("orders.statsu", c()), Some("orders.status".into()));
        assert_eq!(suggest("users.name", c()), None);
    }
}
