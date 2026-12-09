//! Physical, vectorized predicates.
//!
//! A [`Cond`] is compiled into a [`Pred`] against a *root* table.
//! * String tests are evaluated once over the (small) dictionary into a bitset of matching
//!   codes, so the per-row work is a single bit lookup regardless of the operator.
//! * Numeric and time tests become sorted inclusive ranges, which also lets whole blocks be
//!   skipped using zone maps.
//! * A test on a joined cube is evaluated once over that cube's table into a row bitmap and
//!   then probed through the join index ("lifting"), so joins never repeat per-row work.

use std::fmt::Write;
use std::sync::Arc;

use hashbrown::HashSet;
use rayon::prelude::*;

use super::cond::{CmpOp, Cond, Leaf, Lit, Test};
use crate::error::{Error, Result};
use crate::storage::parse::{format_float, parse_bool_lenient};
use crate::storage::{Bitmap, Column, ColumnData, BLOCK_SIZE, BOOL_NULL};
use crate::timeutil::{format_ms, parse_datetime};

/// Join index value meaning "no matching row" (a NULL-extended LEFT JOIN row).
pub const NO_ROW: u32 = u32::MAX;

/// Resolves the join index from the root cube's rows to the target cube's rows.
pub type JoinResolver<'a> = &'a dyn Fn(usize, usize) -> Result<Arc<Vec<u32>>>;

#[derive(Debug)]
pub enum Pred {
    Const(bool),
    And(Vec<Pred>),
    Or(Vec<Pred>),
    /// String column. Bit `c` of `bits` says whether dictionary code `c` matches.
    Codes { col: Arc<Column>, bits: Vec<u64> },
    /// Boolean column, with acceptance of false / true / NULL.
    Bools { col: Arc<Column>, accept: [bool; 3] },
    /// Int/Time column. A non-NULL value matches iff (in any inclusive range) XOR `negate`.
    Ints { col: Arc<Column>, ranges: Vec<(i64, i64)>, negate: bool },
    IntSet { col: Arc<Column>, set: HashSet<i64>, negate: bool },
    Floats { col: Arc<Column>, ranges: Vec<FRange>, negate: bool },
    /// NULL check on a column with a validity bitmap.
    Null { col: Arc<Column>, want_null: bool },
    /// A predicate on a joined table, pre-evaluated into `rows` and probed through `index`.
    Lifted { index: Arc<Vec<u32>>, rows: Arc<Bitmap>, null_match: bool, inner: String },
}

#[derive(Debug, Clone, Copy)]
pub struct FRange {
    pub lo: f64,
    pub lo_inc: bool,
    pub hi: f64,
    pub hi_inc: bool,
}

impl FRange {
    #[inline(always)]
    fn contains(&self, v: f64) -> bool {
        (if self.lo_inc { v >= self.lo } else { v > self.lo }) && (if self.hi_inc { v <= self.hi } else { v < self.hi })
    }
    fn overlaps(&self, lo: f64, hi: f64) -> bool {
        lo <= hi && !(hi < self.lo || lo > self.hi)
    }
}

pub fn compile(cond: &Cond, root: usize, joins: JoinResolver) -> Result<Pred> {
    Ok(simplify(match cond {
        Cond::Const(b) => Pred::Const(*b),
        Cond::And(items) => Pred::And(items.iter().map(|c| compile(c, root, joins)).collect::<Result<_>>()?),
        Cond::Or(items) => Pred::Or(items.iter().map(|c| compile(c, root, joins)).collect::<Result<_>>()?),
        Cond::Leaf(leaf) if leaf.col.cube == root => compile_leaf(leaf)?,
        Cond::Leaf(leaf) => {
            let index = joins(root, leaf.col.cube)?;
            let inner = compile_leaf(leaf)?;
            let rows = inner.eval_bitmap(leaf.col.column.len());
            Pred::Lifted { index, rows: Arc::new(rows), null_match: inner.null_row(), inner: inner.describe() }
        }
    }))
}

/// Flattens nested AND/OR and folds constants.
fn simplify(p: Pred) -> Pred {
    match p {
        Pred::And(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Pred::Const(true) => {}
                    Pred::Const(false) => return Pred::Const(false),
                    Pred::And(inner) => out.extend(inner),
                    other => out.push(other),
                }
            }
            let mut out = merge_int_ranges(out);
            match out.len() {
                0 => Pred::Const(true),
                1 => out.pop().unwrap(),
                _ => Pred::And(out),
            }
        }
        Pred::Or(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Pred::Const(false) => {}
                    Pred::Const(true) => return Pred::Const(true),
                    Pred::Or(inner) => out.extend(inner),
                    other => out.push(other),
                }
            }
            match out.len() {
                0 => Pred::Const(false),
                1 => out.pop().unwrap(),
                _ => Pred::Or(out),
            }
        }
        other => other,
    }
}

/// Intersects single-range conditions on the same column (`t >= a AND t <= b` becomes one
/// range test), so date ranges cost one pass and prune blocks with both bounds.
fn merge_int_ranges(items: Vec<Pred>) -> Vec<Pred> {
    let mut out: Vec<Pred> = Vec::with_capacity(items.len());
    for item in items {
        if let Pred::Ints { col, ranges, negate: false } = &item {
            if let [(lo, hi)] = ranges.as_slice() {
                let existing = out.iter_mut().find_map(|p| match p {
                    Pred::Ints { col: c, ranges: r, negate: false } if Arc::ptr_eq(c, col) && r.len() == 1 => Some(r),
                    _ => None,
                });
                if let Some(r) = existing {
                    r[0] = (r[0].0.max(*lo), r[0].1.min(*hi));
                    if r[0].0 > r[0].1 {
                        r.clear();
                    }
                    continue;
                }
            }
        }
        out.push(item);
    }
    out
}

fn type_error(col: &Column, test: &Test) -> Error {
    Error::query(format!("filter {test:?} is not applicable to {} column '{}'", col.col_type().as_str(), col.name))
}

fn compile_leaf(leaf: &Leaf) -> Result<Pred> {
    let col = &leaf.col.column;
    let neg = leaf.negated;
    if matches!(leaf.test, Test::IsNull) {
        return Ok(match &col.data {
            ColumnData::Str(s) => {
                let mut bits = vec![0u64; s.dict.len().div_ceil(64)];
                for c in 0..s.dict.len() {
                    if (c == 0) != neg {
                        bits[c >> 6] |= 1 << (c & 63);
                    }
                }
                Pred::Codes { col: col.clone(), bits }
            }
            ColumnData::Bool(_) => Pred::Bools { col: col.clone(), accept: [neg, neg, !neg] },
            _ if col.validity.is_none() => Pred::Const(neg),
            _ => Pred::Null { col: col.clone(), want_null: !neg },
        });
    }
    match &col.data {
        ColumnData::Str(s) => {
            let mut bits = vec![0u64; s.dict.len().div_ceil(64)];
            let mut set = |c: usize| bits[c >> 6] |= 1 << (c & 63);
            match &leaf.test {
                Test::Cmp(CmpOp::Eq | CmpOp::Ne, _) | Test::In(_) => {
                    // Membership via dictionary lookups. Ne is NOT Eq for non-NULL values.
                    let (lits, ne) = match &leaf.test {
                        Test::Cmp(op, lit) => (std::slice::from_ref(lit), *op == CmpOp::Ne),
                        Test::In(lits) => (lits.as_slice(), false),
                        _ => unreachable!(),
                    };
                    let mut member = vec![false; s.dict.len()];
                    for lit in lits {
                        if let Some(c) = s.code_of(&lit_to_string(lit)) {
                            member[c as usize] = true;
                        }
                    }
                    for (c, &m) in member.iter().enumerate().skip(1) {
                        if m != (ne != neg) {
                            set(c);
                        }
                    }
                }
                test => {
                    let matcher = string_matcher(test, col)?;
                    for (c, v) in s.dict.iter().enumerate().skip(1) {
                        if matcher(v) != neg {
                            set(c);
                        }
                    }
                }
            }
            Ok(Pred::Codes { col: col.clone(), bits })
        }
        ColumnData::Bool(_) => {
            let test_bool = |b: bool| -> Result<bool> {
                Ok(match &leaf.test {
                    Test::Cmp(op, lit) => op.eval(b, lit_to_bool(lit, col)?),
                    Test::In(lits) => {
                        let vals = lits.iter().map(|l| lit_to_bool(l, col)).collect::<Result<Vec<_>>>()?;
                        vals.contains(&b)
                    }
                    t => return Err(type_error(col, t)),
                })
            };
            Ok(Pred::Bools { col: col.clone(), accept: [test_bool(false)? != neg, test_bool(true)? != neg, false] })
        }
        ColumnData::Int(_) | ColumnData::Time(_) => {
            let is_time = matches!(col.data, ColumnData::Time(_));
            let to_bound = |lit: &Lit| -> Result<Bound> {
                if is_time {
                    lit_to_time(lit, col).map(Bound::Exact)
                } else {
                    lit_to_f64(lit, col).map(Bound::from_f64)
                }
            };
            match &leaf.test {
                Test::Cmp(op, lit) => {
                    let b = to_bound(lit)?;
                    let (ranges, flip) = int_ranges(*op, b);
                    Ok(Pred::Ints { col: col.clone(), ranges, negate: neg != flip })
                }
                Test::In(lits) => {
                    let mut points: Vec<i64> = Vec::new();
                    for lit in lits {
                        if let Bound::Exact(v) = to_bound(lit)? {
                            points.push(v);
                        }
                    }
                    points.sort_unstable();
                    points.dedup();
                    if points.len() > 16 {
                        Ok(Pred::IntSet { col: col.clone(), set: points.into_iter().collect(), negate: neg })
                    } else {
                        Ok(Pred::Ints { col: col.clone(), ranges: points.iter().map(|&p| (p, p)).collect(), negate: neg })
                    }
                }
                t => Err(type_error(col, t)),
            }
        }
        ColumnData::Float(_) => {
            let point = |v: f64| FRange { lo: v, lo_inc: true, hi: v, hi_inc: true };
            match &leaf.test {
                Test::Cmp(op, lit) => {
                    let v = lit_to_f64(lit, col)?;
                    let inf = f64::INFINITY;
                    let (range, flip) = match op {
                        CmpOp::Eq => (point(v), false),
                        CmpOp::Ne => (point(v), true),
                        CmpOp::Gt => (FRange { lo: v, lo_inc: false, hi: inf, hi_inc: true }, false),
                        CmpOp::Ge => (FRange { lo: v, lo_inc: true, hi: inf, hi_inc: true }, false),
                        CmpOp::Lt => (FRange { lo: -inf, lo_inc: true, hi: v, hi_inc: false }, false),
                        CmpOp::Le => (FRange { lo: -inf, lo_inc: true, hi: v, hi_inc: true }, false),
                    };
                    Ok(Pred::Floats { col: col.clone(), ranges: vec![range], negate: neg != flip })
                }
                Test::In(lits) => {
                    let ranges = lits.iter().map(|l| lit_to_f64(l, col).map(point)).collect::<Result<_>>()?;
                    Ok(Pred::Floats { col: col.clone(), ranges, negate: neg })
                }
                t => Err(type_error(col, t)),
            }
        }
    }
}

/// A comparison bound on an integer column, either an exact integer or a fractional value that
/// no integer equals.
#[derive(Clone, Copy)]
enum Bound {
    Exact(i64),
    Fraction(f64),
}

impl Bound {
    fn from_f64(v: f64) -> Bound {
        if v.fract() == 0.0 && v.abs() < 9.0e18 {
            Bound::Exact(v as i64)
        } else {
            Bound::Fraction(v)
        }
    }
}

/// Inclusive ranges for `value <op> bound`. The bool asks the caller to negate (for `!=`).
fn int_ranges(op: CmpOp, b: Bound) -> (Vec<(i64, i64)>, bool) {
    let (lo_gt, lo_ge, hi_lt, hi_le) = match b {
        Bound::Exact(v) => (v.saturating_add(1), v, v.saturating_sub(1), v),
        Bound::Fraction(f) => {
            let (fl, ce) = (f.floor() as i64, f.ceil() as i64);
            (fl.saturating_add(1), ce, ce.saturating_sub(1), fl)
        }
    };
    match (op, b) {
        (CmpOp::Eq, Bound::Exact(v)) => (vec![(v, v)], false),
        (CmpOp::Ne, Bound::Exact(v)) => (vec![(v, v)], true),
        (CmpOp::Eq, Bound::Fraction(_)) => (vec![], false),
        (CmpOp::Ne, Bound::Fraction(_)) => (vec![], true),
        (CmpOp::Gt, _) => (vec![(lo_gt, i64::MAX)], false),
        (CmpOp::Ge, _) => (vec![(lo_ge, i64::MAX)], false),
        (CmpOp::Lt, _) => (vec![(i64::MIN, hi_lt)], false),
        (CmpOp::Le, _) => (vec![(i64::MIN, hi_le)], false),
    }
}

type StrMatcher = Box<dyn Fn(&str) -> bool>;

fn string_matcher(test: &Test, col: &Column) -> Result<StrMatcher> {
    Ok(match test.clone() {
        Test::Cmp(op, lit) => {
            let s = lit_to_string(&lit);
            Box::new(move |v: &str| op.eval(v, s.as_str()))
        }
        Test::Like(pattern, ci) => {
            let pattern = if ci { pattern.to_lowercase() } else { pattern };
            Box::new(move |v: &str| if ci { like_match(&pattern, &v.to_lowercase()) } else { like_match(&pattern, v) })
        }
        Test::Contains(s) => {
            let s = s.to_lowercase();
            Box::new(move |v: &str| v.to_lowercase().contains(&s))
        }
        Test::StartsWith(s) => {
            let s = s.to_lowercase();
            Box::new(move |v: &str| v.to_lowercase().starts_with(&s))
        }
        Test::EndsWith(s) => {
            let s = s.to_lowercase();
            Box::new(move |v: &str| v.to_lowercase().ends_with(&s))
        }
        t => return Err(type_error(col, &t)),
    })
}

/// SQL LIKE with `%` (any run) and `_` (any single character).
pub fn like_match(pattern: &str, s: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = s.chars().collect();
    let (mut pi, mut si) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() && (p[pi] == '_' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '%' {
            backtrack = Some((pi, si));
            pi += 1;
        } else if let Some((bp, bs)) = backtrack {
            pi = bp + 1;
            si = bs + 1;
            backtrack = Some((bp, bs + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '%')
}

fn lit_to_string(lit: &Lit) -> String {
    match lit {
        Lit::Str(s) => s.clone(),
        Lit::Num(n) => format_float(*n),
        Lit::Bool(b) => b.to_string(),
        Lit::Time(t) => format_ms(*t),
    }
}

fn lit_to_f64(lit: &Lit, col: &Column) -> Result<f64> {
    match lit {
        Lit::Num(n) => Ok(*n),
        Lit::Str(s) => s.trim().parse::<f64>().map_err(|_| {
            Error::query(format!("'{s}' is not a valid number for column '{}'", col.name))
        }),
        Lit::Time(t) => Ok(*t as f64),
        Lit::Bool(_) => Err(Error::query(format!("boolean value used with numeric column '{}'", col.name))),
    }
}

fn lit_to_time(lit: &Lit, col: &Column) -> Result<i64> {
    match lit {
        Lit::Time(t) => Ok(*t),
        Lit::Str(s) => parse_datetime(s)
            .map(|p| p.utc_ms())
            .ok_or_else(|| Error::query(format!("'{s}' is not a valid timestamp for column '{}'", col.name))),
        _ => Err(Error::query(format!("expected a timestamp for time column '{}'", col.name))),
    }
}

fn lit_to_bool(lit: &Lit, col: &Column) -> Result<bool> {
    match lit {
        Lit::Bool(b) => Ok(*b),
        Lit::Num(n) => Ok(*n != 0.0),
        Lit::Str(s) => parse_bool_lenient(s)
            .ok_or_else(|| Error::query(format!("'{s}' is not a valid boolean for column '{}'", col.name))),
        Lit::Time(_) => Err(Error::query(format!("expected a boolean for column '{}'", col.name))),
    }
}

#[inline(always)]
fn bit(bits: &[u64], i: usize) -> bool {
    (bits[i >> 6] >> (i & 63)) & 1 != 0
}

impl Pred {
    /// Writes the outcome for rows `start..start + out.len()` into `out`.
    pub fn eval(&self, start: usize, out: &mut [bool]) {
        let len = out.len();
        let end = start + len;
        match self {
            Pred::Const(b) => out.fill(*b),
            Pred::And(items) => {
                items[0].eval(start, out);
                let mut scratch = vec![false; len];
                for p in &items[1..] {
                    if !out.contains(&true) {
                        break;
                    }
                    p.eval(start, &mut scratch);
                    out.iter_mut().zip(&scratch).for_each(|(o, s)| *o &= *s);
                }
            }
            Pred::Or(items) => {
                items[0].eval(start, out);
                let mut scratch = vec![false; len];
                for p in &items[1..] {
                    p.eval(start, &mut scratch);
                    out.iter_mut().zip(&scratch).for_each(|(o, s)| *o |= *s);
                }
            }
            Pred::Codes { col, bits } => {
                let codes = &col.str_data().unwrap().codes[start..end];
                out.iter_mut().zip(codes).for_each(|(o, &c)| *o = bit(bits, c as usize));
            }
            Pred::Bools { col, accept } => {
                let ColumnData::Bool(vals) = &col.data else { unreachable!() };
                out.iter_mut().zip(&vals[start..end]).for_each(|(o, &v)| *o = accept[v as usize]);
            }
            Pred::Ints { col, ranges, negate } => {
                let vals = &col.i64s().unwrap()[start..end];
                let neg = *negate;
                match ranges.as_slice() {
                    [] => out.fill(neg),
                    &[(lo, hi)] => out.iter_mut().zip(vals).for_each(|(o, &v)| *o = ((v >= lo) & (v <= hi)) ^ neg),
                    rs => out
                        .iter_mut()
                        .zip(vals)
                        .for_each(|(o, &v)| *o = rs.iter().any(|&(lo, hi)| v >= lo && v <= hi) ^ neg),
                }
                apply_validity(col, start, out);
            }
            Pred::IntSet { col, set, negate } => {
                let vals = &col.i64s().unwrap()[start..end];
                out.iter_mut().zip(vals).for_each(|(o, v)| *o = set.contains(v) ^ *negate);
                apply_validity(col, start, out);
            }
            Pred::Floats { col, ranges, negate } => {
                let ColumnData::Float(vals) = &col.data else { unreachable!() };
                out.iter_mut()
                    .zip(&vals[start..end])
                    .for_each(|(o, &v)| *o = ranges.iter().any(|r| r.contains(v)) ^ *negate);
                apply_validity(col, start, out);
            }
            Pred::Null { col, want_null } => {
                let valid = col.validity.as_ref().unwrap();
                out.iter_mut().enumerate().for_each(|(i, o)| *o = valid.get(start + i) != *want_null);
            }
            Pred::Lifted { index, rows, null_match, .. } => {
                out.iter_mut().zip(&index[start..end]).for_each(|(o, &t)| {
                    *o = if t == NO_ROW { *null_match } else { rows.get(t as usize) };
                });
            }
        }
    }

    /// Scalar evaluation of a single row.
    pub fn matches(&self, row: usize) -> bool {
        let mut out = [false];
        self.eval(row, &mut out);
        out[0]
    }

    /// Evaluates the predicate for every row of a table of `n` rows, in parallel.
    pub fn eval_bitmap(&self, n: usize) -> Bitmap {
        const WORDS_PER_BLOCK: usize = BLOCK_SIZE / 64;
        let mut words = vec![0u64; n.div_ceil(64)];
        words.par_chunks_mut(WORDS_PER_BLOCK).enumerate().for_each(|(b, chunk)| {
            let start = b * BLOCK_SIZE;
            let mut mask = vec![false; (n - start).min(BLOCK_SIZE)];
            self.eval(start, &mut mask);
            for (w, bits) in chunk.iter_mut().zip(mask.chunks(64)) {
                *w = bits.iter().enumerate().fold(0u64, |acc, (i, &m)| acc | ((m as u64) << i));
            }
        });
        Bitmap::from_words(words, n)
    }

    /// Outcome for a row whose columns are all NULL (used for unmatched LEFT JOIN rows).
    pub fn null_row(&self) -> bool {
        match self {
            Pred::Const(b) => *b,
            Pred::And(items) => items.iter().all(Pred::null_row),
            Pred::Or(items) => items.iter().any(Pred::null_row),
            Pred::Codes { bits, .. } => bit(bits, 0),
            Pred::Bools { accept, .. } => accept[BOOL_NULL as usize],
            Pred::Ints { .. } | Pred::IntSet { .. } | Pred::Floats { .. } => false,
            Pred::Null { want_null, .. } => *want_null,
            Pred::Lifted { null_match, .. } => *null_match,
        }
    }

    /// False when zone maps prove that no row of `block` can match.
    pub fn may_match_block(&self, block: usize) -> bool {
        match self {
            Pred::Const(b) => *b,
            Pred::And(items) => items.iter().all(|p| p.may_match_block(block)),
            Pred::Or(items) => items.iter().any(|p| p.may_match_block(block)),
            Pred::Ints { col, ranges, negate } => match col.stats.int_zones.get(block) {
                Some(&(lo, hi)) if lo > hi => false, // all NULL
                Some(&(lo, hi)) if !negate => ranges.iter().any(|&(a, b)| !(hi < a || lo > b)),
                Some(&(lo, hi)) => !(lo == hi && ranges.iter().any(|&(a, b)| a <= lo && lo <= b)),
                None => true,
            },
            Pred::Floats { col, ranges, negate: false } => match col.stats.float_zones.get(block) {
                Some(&(lo, hi)) => ranges.iter().any(|r| r.overlaps(lo, hi)),
                None => true,
            },
            _ => true,
        }
    }

    /// Human-readable form for `explain`.
    pub fn describe(&self) -> String {
        let mut s = String::new();
        self.describe_into(&mut s);
        s
    }

    fn describe_into(&self, s: &mut String) {
        let join = |s: &mut String, items: &[Pred], sep: &str| {
            s.push('(');
            for (i, p) in items.iter().enumerate() {
                if i > 0 {
                    s.push_str(sep);
                }
                p.describe_into(s);
            }
            s.push(')');
        };
        match self {
            Pred::Const(b) => s.push_str(if *b { "TRUE" } else { "FALSE" }),
            Pred::And(items) => join(s, items, " AND "),
            Pred::Or(items) => join(s, items, " OR "),
            Pred::Codes { col, bits } => {
                let n: u32 = bits.iter().map(|w| w.count_ones()).sum();
                let _ = write!(s, "{} IN <{n} of {} dictionary codes>", col.name, col.distinct_hint().unwrap_or(0) + 1);
            }
            Pred::Bools { col, accept } => {
                let _ = write!(s, "{} accepts [false={}, true={}, null={}]", col.name, accept[0], accept[1], accept[2]);
            }
            Pred::Ints { col, ranges, negate } => {
                let _ = write!(s, "{} {}IN {:?}", col.name, if *negate { "NOT " } else { "" }, ranges);
            }
            Pred::IntSet { col, set, negate } => {
                let _ = write!(s, "{} {}IN <{} values>", col.name, if *negate { "NOT " } else { "" }, set.len());
            }
            Pred::Floats { col, ranges, negate } => {
                let _ = write!(s, "{} {}IN {:?}", col.name, if *negate { "NOT " } else { "" }, ranges);
            }
            Pred::Null { col, want_null } => {
                let _ = write!(s, "{} IS {}NULL", col.name, if *want_null { "" } else { "NOT " });
            }
            Pred::Lifted { rows, inner, .. } => {
                let _ = write!(s, "JOINED[{inner}; {} of {} rows match]", rows.count_ones(), rows.len());
            }
        }
    }
}

#[inline]
fn apply_validity(col: &Column, start: usize, out: &mut [bool]) {
    if let Some(valid) = &col.validity {
        for (i, o) in out.iter_mut().enumerate() {
            *o &= valid.get(start + i);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::cond::ColRef;
    use crate::storage::ingest::StrBuilder;

    fn str_col(vals: &[Option<&str>]) -> Arc<Column> {
        let mut b = StrBuilder::default();
        vals.iter().for_each(|v| match v {
            Some(s) => b.push(s),
            None => b.push_null(),
        });
        Arc::new(Column::new("s", ColumnData::Str(b.finish()), None))
    }

    fn int_col(vals: &[Option<i64>]) -> Arc<Column> {
        let validity = Bitmap::from_words(
            vec![vals.iter().enumerate().fold(0u64, |a, (i, v)| a | ((v.is_some() as u64) << i))],
            vals.len(),
        );
        Arc::new(Column::new("i", ColumnData::Int(vals.iter().map(|v| v.unwrap_or(0)).collect()), Some(validity)))
    }

    fn run(col: &Arc<Column>, test: Test, negated: bool) -> Vec<bool> {
        let cond = Cond::Leaf(Leaf { col: ColRef { cube: 0, column: col.clone() }, test, negated });
        let p = compile(&cond, 0, &|_, _| unreachable!()).unwrap();
        let mut out = vec![false; col.len()];
        p.eval(0, &mut out);
        out
    }

    #[test]
    fn string_tests_follow_sql_null_semantics() {
        let c = str_col(&[Some("Apple"), Some("banana"), None, Some("cherry")]);
        let eq = Test::Cmp(CmpOp::Eq, Lit::Str("banana".into()));
        assert_eq!(run(&c, eq.clone(), false), [false, true, false, false]);
        assert_eq!(run(&c, eq, true), [true, false, false, true]);
        assert_eq!(run(&c, Test::Contains("AN".into()), false), [false, true, false, false]);
        assert_eq!(run(&c, Test::StartsWith("app".into()), false), [true, false, false, false]);
        assert_eq!(run(&c, Test::IsNull, false), [false, false, true, false]);
        assert_eq!(run(&c, Test::Like("%e%".into(), false), false), [true, false, false, true]);
    }

    #[test]
    fn int_ranges_and_fractions() {
        let c = int_col(&[Some(1), Some(2), None, Some(3)]);
        assert_eq!(run(&c, Test::Cmp(CmpOp::Gt, Lit::Num(1.5)), false), [false, true, false, true]);
        assert_eq!(run(&c, Test::Cmp(CmpOp::Le, Lit::Num(2.0)), false), [true, true, false, false]);
        assert_eq!(run(&c, Test::Cmp(CmpOp::Ne, Lit::Num(2.0)), false), [true, false, false, true]);
        assert_eq!(run(&c, Test::Cmp(CmpOp::Eq, Lit::Num(2.5)), false), [false, false, false, false]);
        assert_eq!(run(&c, Test::In(vec![Lit::Num(1.0), Lit::Num(3.0)]), true), [false, true, false, false]);
        assert_eq!(run(&c, Test::IsNull, true), [true, true, false, true]);
    }

    #[test]
    fn like_patterns() {
        assert!(like_match("a%c", "abbbc"));
        assert!(like_match("a_c", "abc"));
        assert!(!like_match("a_c", "abbc"));
        assert!(like_match("%", ""));
        assert!(like_match("%b%", "abc"));
        assert!(!like_match("b%", "abc"));
    }
}
