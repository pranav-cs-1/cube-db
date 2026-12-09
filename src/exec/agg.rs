//! Aggregate accumulators, stored struct-of-arrays and indexed by group id.
//!
//! All states start zeroed (min/max use the non-NULL count to detect "no value yet"), so large
//! dense group arrays are allocated lazily by the OS and only touched pages cost anything.

use hashbrown::HashSet;

use crate::query::plan::{AggKind, AggSpec};
use crate::storage::{Column, ColumnData, BOOL_NULL};

/// A finalized measure value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MVal {
    Null,
    I(i64),
    F(f64),
    /// UTC milliseconds (min/max of a time column).
    T(i64),
}

impl MVal {
    #[inline]
    pub fn as_f64(self) -> Option<f64> {
        match self {
            MVal::Null => None,
            MVal::I(v) | MVal::T(v) => Some(v as f64),
            MVal::F(v) => Some(v),
        }
    }
}

/// Per-group non-NULL counts for sums/averages. `None` when every selected row counts (no NULLs
/// in the column and no measure filter). The group's row count is then used instead, which saves
/// a memory update per row.
type NonNull = Option<Vec<u64>>;

pub enum AggState {
    /// `count` without a filter is the group's row count, so it needs no state at all.
    Rows,
    Count(Vec<u64>),
    SumI { sum: Vec<i64>, nn: NonNull },
    SumF { sum: Vec<f64>, nn: NonNull },
    /// Exact sum of a fixed-scale float column, accumulated as integers times `mult`.
    SumScaled { sum: Vec<i64>, nn: NonNull, mult: f64 },
    MinI { v: Vec<i64>, nn: Vec<u64> },
    MaxI { v: Vec<i64>, nn: Vec<u64> },
    MinF { v: Vec<f64>, nn: Vec<u64> },
    MaxF { v: Vec<f64>, nn: Vec<u64> },
    Distinct(Vec<HashSet<u64>>),
    /// Exact distinct count over a small value domain, with one lazily allocated bitset per group.
    DistinctBits { sets: Vec<Option<Box<[u64]>>>, min: i64, words: usize },
    Approx(Vec<Hll>),
}

/// Largest value domain (in values) for bitset-based distinct counting.
const MAX_BITSET_DOMAIN: u64 = 1 << 22;
/// Upper bound on bitset memory per worker (if every group were touched).
const MAX_BITSET_BYTES: u64 = 64 << 20;

/// (minimum, size) of a column's value domain when it is small enough for bitsets.
fn small_domain(col: &Column) -> Option<(i64, u64)> {
    let (min, size) = match &col.data {
        ColumnData::Int(_) | ColumnData::Time(_) => {
            let (lo, hi) = (col.stats.min?, col.stats.max?);
            (lo, (hi as i128 - lo as i128 + 1).try_into().ok()?)
        }
        ColumnData::Str(s) => (0, s.dict.len() as u64),
        ColumnData::Bool(_) => (0, 3),
        ColumnData::Float(_) => return None,
    };
    (size <= MAX_BITSET_DOMAIN).then_some((min, size))
}

#[inline(always)]
fn domain_index(col: &Column, row: usize, min: i64) -> usize {
    match &col.data {
        ColumnData::Int(v) | ColumnData::Time(v) => (v[row] - min) as usize,
        ColumnData::Str(s) => s.codes[row] as usize,
        ColumnData::Bool(v) => v[row] as usize,
        ColumnData::Float(_) => unreachable!("floats never use bitsets"),
    }
}

/// Calls `f(group, row)` for selected rows that pass the measure filter and are non-NULL.
#[inline(always)]
fn each_row<V: Fn(usize) -> bool, F: FnMut(usize, usize)>(
    sel: &[u32],
    gids: &[u32],
    mask: Option<&[bool]>,
    start: usize,
    valid: V,
    mut f: F,
) {
    match mask {
        None => {
            for (&r, &g) in sel.iter().zip(gids) {
                let r = r as usize;
                if valid(r) {
                    f(g as usize, r);
                }
            }
        }
        Some(m) => {
            for (&r, &g) in sel.iter().zip(gids) {
                let r = r as usize;
                if m[r - start] && valid(r) {
                    f(g as usize, r);
                }
            }
        }
    }
}

/// Dispatches to a loop specialised for the column's NULL representation.
#[inline(always)]
fn each_valid<F: FnMut(usize, usize)>(col: &Column, sel: &[u32], gids: &[u32], mask: Option<&[bool]>, start: usize, f: F) {
    match (&col.validity, &col.data) {
        (Some(bm), _) => each_row(sel, gids, mask, start, |r| bm.get(r), f),
        (None, ColumnData::Str(s)) if col.stats.null_count > 0 => each_row(sel, gids, mask, start, |r| s.codes[r] != 0, f),
        (None, ColumnData::Bool(b)) if col.stats.null_count > 0 => {
            each_row(sel, gids, mask, start, |r| b[r] != BOOL_NULL, f)
        }
        _ => each_row(sel, gids, mask, start, |_| true, f),
    }
}

/// A `u64` identity for distinct counting.
#[inline(always)]
fn distinct_key(col: &Column, row: usize) -> u64 {
    match &col.data {
        ColumnData::Int(v) | ColumnData::Time(v) => v[row] as u64,
        ColumnData::Float(v) => v[row].to_bits(),
        ColumnData::Bool(v) => v[row] as u64,
        ColumnData::Str(s) => s.codes[row] as u64,
    }
}

impl AggState {
    /// A state for `groups` groups. `fixed` says the group count will not grow (dense
    /// aggregation), which allows bitset-based distinct counting. Zeroed vectors come straight
    /// from the allocator, so untouched groups cost no memory traffic.
    pub fn new(spec: &AggSpec, groups: usize, fixed: bool) -> Self {
        let col = spec.column.as_deref();
        let float = matches!(col.map(|c| &c.data), Some(ColumnData::Float(_)));
        let scale = col.and_then(|c| c.stats.decimal_scale);
        let (zi, zf, zn) = (|| vec![0i64; groups], || vec![0f64; groups], || vec![0u64; groups]);
        let every_row = spec.filter.is_none() && col.is_none_or(|c| c.stats.null_count == 0);
        let nn = || (!every_row).then(zn);
        match spec.kind {
            AggKind::Count | AggKind::CountValid if every_row => AggState::Rows,
            AggKind::Count | AggKind::CountValid => AggState::Count(zn()),
            AggKind::Sum | AggKind::Avg if float && scale.is_some() => {
                AggState::SumScaled { sum: zi(), nn: nn(), mult: 10f64.powi(scale.unwrap() as i32) }
            }
            AggKind::Sum | AggKind::Avg if float => AggState::SumF { sum: zf(), nn: nn() },
            AggKind::Sum | AggKind::Avg => AggState::SumI { sum: zi(), nn: nn() },
            AggKind::Min if float => AggState::MinF { v: zf(), nn: zn() },
            AggKind::Min => AggState::MinI { v: zi(), nn: zn() },
            AggKind::Max if float => AggState::MaxF { v: zf(), nn: zn() },
            AggKind::Max => AggState::MaxI { v: zi(), nn: zn() },
            AggKind::CountDistinct => match col.and_then(small_domain) {
                Some((min, size)) if fixed && (size / 8).saturating_mul(groups as u64) <= MAX_BITSET_BYTES => {
                    AggState::DistinctBits { sets: vec![None; groups], min, words: size.div_ceil(64) as usize }
                }
                _ => AggState::Distinct((0..groups).map(|_| HashSet::new()).collect()),
            },
            AggKind::CountDistinctApprox => AggState::Approx(vec![Hll::default(); groups]),
        }
    }

    pub fn resize(&mut self, n: usize) {
        match self {
            AggState::Rows => {}
            AggState::Count(c) => c.resize(n, 0),
            AggState::SumI { sum, nn } | AggState::SumScaled { sum, nn, .. } => {
                sum.resize(n, 0);
                nn.iter_mut().for_each(|c| c.resize(n, 0));
            }
            AggState::SumF { sum, nn } => {
                sum.resize(n, 0.0);
                nn.iter_mut().for_each(|c| c.resize(n, 0));
            }
            AggState::MinI { v, nn } | AggState::MaxI { v, nn } => {
                v.resize(n, 0);
                nn.resize(n, 0);
            }
            AggState::MinF { v, nn } | AggState::MaxF { v, nn } => {
                v.resize(n, 0.0);
                nn.resize(n, 0);
            }
            AggState::Distinct(s) => s.resize_with(n, HashSet::new),
            AggState::DistinctBits { sets, .. } => sets.resize(n, None),
            AggState::Approx(h) => h.resize_with(n, Hll::default),
        }
    }

    /// Fast path for a single group (no GROUP BY). It accumulates in locals instead of memory.
    pub fn update_single(&mut self, spec: &AggSpec, sel: &[u32], zeros: &[u32], mask: Option<&[bool]>, start: usize) {
        let col = spec.column.as_deref();
        let zeros = &zeros[..sel.len()];
        let add_nn = |nn: &mut NonNull, n: u64| nn.iter_mut().for_each(|c| c[0] += n);
        match self {
            AggState::Rows => {}
            AggState::SumI { sum, nn } => {
                let col = col.unwrap();
                let vals = col.i64s().unwrap();
                let (mut s, mut n) = (0i64, 0u64);
                each_valid(col, sel, zeros, mask, start, |_, r| {
                    s = s.wrapping_add(vals[r]);
                    n += 1;
                });
                sum[0] = sum[0].wrapping_add(s);
                add_nn(nn, n);
            }
            AggState::SumScaled { sum, nn, mult } => {
                let col = col.unwrap();
                let ColumnData::Float(vals) = &col.data else { unreachable!() };
                let (mut s, mut n, m) = (0i64, 0u64, *mult);
                each_valid(col, sel, zeros, mask, start, |_, r| {
                    s = s.wrapping_add((vals[r] * m).round() as i64);
                    n += 1;
                });
                sum[0] = sum[0].wrapping_add(s);
                add_nn(nn, n);
            }
            AggState::SumF { sum, nn } => {
                let col = col.unwrap();
                let ColumnData::Float(vals) = &col.data else { unreachable!() };
                let (mut s, mut n) = (0f64, 0u64);
                each_valid(col, sel, zeros, mask, start, |_, r| {
                    s += vals[r];
                    n += 1;
                });
                sum[0] += s;
                add_nn(nn, n);
            }
            other => other.update(spec, sel, zeros, mask, start),
        }
    }

    /// Folds rows `sel` (with group ids `gids`) into the state. `mask` is the measure filter
    /// evaluated for the block starting at `start`.
    pub fn update(&mut self, spec: &AggSpec, sel: &[u32], gids: &[u32], mask: Option<&[bool]>, start: usize) {
        let col = spec.column.as_deref();
        match self {
            AggState::Rows => {}
            AggState::Count(c) => match (spec.kind, col, mask) {
                (AggKind::Count, _, None) | (_, None, None) => gids.iter().for_each(|&g| c[g as usize] += 1),
                (AggKind::Count, _, Some(_)) | (_, None, Some(_)) => {
                    each_row(sel, gids, mask, start, |_| true, |g, _| c[g] += 1)
                }
                (_, Some(col), _) => each_valid(col, sel, gids, mask, start, |g, _| c[g] += 1),
            },
            AggState::SumI { sum, nn } => {
                let col = col.unwrap();
                let vals = col.i64s().unwrap();
                match nn {
                    Some(nn) => each_valid(col, sel, gids, mask, start, |g, r| {
                        sum[g] = sum[g].wrapping_add(vals[r]);
                        nn[g] += 1;
                    }),
                    None => each_row(sel, gids, None, start, |_| true, |g, r| sum[g] = sum[g].wrapping_add(vals[r])),
                }
            }
            AggState::SumF { sum, nn } => {
                let col = col.unwrap();
                let ColumnData::Float(vals) = &col.data else { unreachable!() };
                match nn {
                    Some(nn) => each_valid(col, sel, gids, mask, start, |g, r| {
                        sum[g] += vals[r];
                        nn[g] += 1;
                    }),
                    None => each_row(sel, gids, None, start, |_| true, |g, r| sum[g] += vals[r]),
                }
            }
            AggState::SumScaled { sum, nn, mult } => {
                let col = col.unwrap();
                let ColumnData::Float(vals) = &col.data else { unreachable!() };
                let mult = *mult;
                let scaled = |r: usize| (vals[r] * mult).round() as i64;
                match nn {
                    Some(nn) => each_valid(col, sel, gids, mask, start, |g, r| {
                        sum[g] = sum[g].wrapping_add(scaled(r));
                        nn[g] += 1;
                    }),
                    None => each_row(sel, gids, None, start, |_| true, |g, r| sum[g] = sum[g].wrapping_add(scaled(r))),
                }
            }
            AggState::MinI { v, nn } => {
                let col = col.unwrap();
                let vals = col.i64s().unwrap();
                each_valid(col, sel, gids, mask, start, |g, r| {
                    let x = vals[r];
                    if nn[g] == 0 || x < v[g] {
                        v[g] = x;
                    }
                    nn[g] += 1;
                });
            }
            AggState::MaxI { v, nn } => {
                let col = col.unwrap();
                let vals = col.i64s().unwrap();
                each_valid(col, sel, gids, mask, start, |g, r| {
                    let x = vals[r];
                    if nn[g] == 0 || x > v[g] {
                        v[g] = x;
                    }
                    nn[g] += 1;
                });
            }
            AggState::MinF { v, nn } => {
                let col = col.unwrap();
                let ColumnData::Float(vals) = &col.data else { unreachable!() };
                each_valid(col, sel, gids, mask, start, |g, r| {
                    let x = vals[r];
                    if nn[g] == 0 || x < v[g] {
                        v[g] = x;
                    }
                    nn[g] += 1;
                });
            }
            AggState::MaxF { v, nn } => {
                let col = col.unwrap();
                let ColumnData::Float(vals) = &col.data else { unreachable!() };
                each_valid(col, sel, gids, mask, start, |g, r| {
                    let x = vals[r];
                    if nn[g] == 0 || x > v[g] {
                        v[g] = x;
                    }
                    nn[g] += 1;
                });
            }
            AggState::Distinct(sets) => {
                let col = col.unwrap();
                each_valid(col, sel, gids, mask, start, |g, r| {
                    sets[g].insert(distinct_key(col, r));
                });
            }
            AggState::DistinctBits { sets, min, words } => {
                let col = col.unwrap();
                let (min, words) = (*min, *words);
                each_valid(col, sel, gids, mask, start, |g, r| {
                    let bits = sets[g].get_or_insert_with(|| vec![0u64; words].into_boxed_slice());
                    let i = domain_index(col, r, min);
                    bits[i >> 6] |= 1 << (i & 63);
                });
            }
            AggState::Approx(hlls) => {
                let col = col.unwrap();
                each_valid(col, sel, gids, mask, start, |g, r| hlls[g].add(distinct_key(col, r)));
            }
        }
    }

    /// Merges group `src` of `other` into group `dst` of `self`.
    pub fn merge_slot(&mut self, dst: usize, other: &AggState, src: usize) {
        let merge_nn = |a: &mut NonNull, b: &NonNull| {
            if let (Some(a), Some(b)) = (a, b) {
                a[dst] += b[src];
            }
        };
        match (self, other) {
            (AggState::Rows, AggState::Rows) => {}
            (AggState::Count(a), AggState::Count(b)) => a[dst] += b[src],
            (AggState::SumI { sum, nn }, AggState::SumI { sum: s2, nn: n2 })
            | (AggState::SumScaled { sum, nn, .. }, AggState::SumScaled { sum: s2, nn: n2, .. }) => {
                sum[dst] = sum[dst].wrapping_add(s2[src]);
                merge_nn(nn, n2);
            }
            (AggState::SumF { sum, nn }, AggState::SumF { sum: s2, nn: n2 }) => {
                sum[dst] += s2[src];
                merge_nn(nn, n2);
            }
            (AggState::MinI { v, nn }, AggState::MinI { v: v2, nn: n2 }) => {
                if n2[src] > 0 && (nn[dst] == 0 || v2[src] < v[dst]) {
                    v[dst] = v2[src];
                }
                nn[dst] += n2[src];
            }
            (AggState::MaxI { v, nn }, AggState::MaxI { v: v2, nn: n2 }) => {
                if n2[src] > 0 && (nn[dst] == 0 || v2[src] > v[dst]) {
                    v[dst] = v2[src];
                }
                nn[dst] += n2[src];
            }
            (AggState::MinF { v, nn }, AggState::MinF { v: v2, nn: n2 }) => {
                if n2[src] > 0 && (nn[dst] == 0 || v2[src] < v[dst]) {
                    v[dst] = v2[src];
                }
                nn[dst] += n2[src];
            }
            (AggState::MaxF { v, nn }, AggState::MaxF { v: v2, nn: n2 }) => {
                if n2[src] > 0 && (nn[dst] == 0 || v2[src] > v[dst]) {
                    v[dst] = v2[src];
                }
                nn[dst] += n2[src];
            }
            (AggState::Distinct(a), AggState::Distinct(b)) => {
                if a[dst].is_empty() {
                    a[dst] = b[src].clone();
                } else {
                    a[dst].extend(b[src].iter().copied());
                }
            }
            (AggState::DistinctBits { sets: a, .. }, AggState::DistinctBits { sets: b, .. }) => {
                if let Some(src_bits) = &b[src] {
                    match &mut a[dst] {
                        Some(dst_bits) => dst_bits.iter_mut().zip(src_bits.iter()).for_each(|(x, y)| *x |= y),
                        slot @ None => *slot = Some(src_bits.clone()),
                    }
                }
            }
            (AggState::Approx(a), AggState::Approx(b)) => a[dst].merge(&b[src]),
            _ => unreachable!("merging mismatched aggregate states"),
        }
    }

    /// Merges group `src` into group `dst` of the same state.
    pub fn fold_into(&mut self, dst: usize, src: usize) {
        let fold_nn = |nn: &mut NonNull| nn.iter_mut().for_each(|c| c[dst] += c[src]);
        match self {
            AggState::Rows => {}
            AggState::Count(c) => c[dst] += c[src],
            AggState::SumI { sum, nn } | AggState::SumScaled { sum, nn, .. } => {
                sum[dst] = sum[dst].wrapping_add(sum[src]);
                fold_nn(nn);
            }
            AggState::SumF { sum, nn } => {
                sum[dst] += sum[src];
                fold_nn(nn);
            }
            AggState::MinI { v, nn } => fold_extreme(v, nn, dst, src, |a, b| a < b),
            AggState::MaxI { v, nn } => fold_extreme(v, nn, dst, src, |a, b| a > b),
            AggState::MinF { v, nn } => fold_extreme(v, nn, dst, src, |a, b| a < b),
            AggState::MaxF { v, nn } => fold_extreme(v, nn, dst, src, |a, b| a > b),
            AggState::Distinct(sets) => {
                let moved = std::mem::take(&mut sets[src]);
                sets[dst].extend(moved);
            }
            AggState::DistinctBits { sets, .. } => {
                if let Some(moved) = sets[src].take() {
                    match &mut sets[dst] {
                        Some(d) => d.iter_mut().zip(moved.iter()).for_each(|(x, y)| *x |= y),
                        slot @ None => *slot = Some(moved),
                    }
                }
            }
            AggState::Approx(h) => {
                let moved = std::mem::take(&mut h[src]);
                h[dst].merge(&moved);
            }
        }
    }

    /// The value of group `g`, which received `rows` rows.
    pub fn finalize(&self, g: usize, rows: u64, spec: &AggSpec) -> MVal {
        let is_time = spec.column.as_ref().is_some_and(|c| matches!(c.data, ColumnData::Time(_)));
        let int_or_time = |v: i64| if is_time { MVal::T(v) } else { MVal::I(v) };
        let non_null = |nn: &NonNull| nn.as_ref().map_or(rows, |c| c[g]);
        match self {
            AggState::Rows => MVal::I(rows as i64),
            AggState::Count(c) => MVal::I(c[g] as i64),
            AggState::SumI { sum, nn } => match (non_null(nn), spec.kind) {
                (0, _) => MVal::Null,
                (n, AggKind::Avg) => MVal::F(sum[g] as f64 / n as f64),
                _ => MVal::I(sum[g]),
            },
            AggState::SumF { sum, nn } => match (non_null(nn), spec.kind) {
                (0, _) => MVal::Null,
                (n, AggKind::Avg) => MVal::F(sum[g] / n as f64),
                _ => MVal::F(sum[g]),
            },
            AggState::SumScaled { sum, nn, mult } => match (non_null(nn), spec.kind) {
                (0, _) => MVal::Null,
                (n, AggKind::Avg) => MVal::F(sum[g] as f64 / mult / n as f64),
                _ => MVal::F(sum[g] as f64 / mult),
            },
            AggState::MinI { v, nn } | AggState::MaxI { v, nn } => {
                if nn[g] == 0 {
                    MVal::Null
                } else {
                    int_or_time(v[g])
                }
            }
            AggState::MinF { v, nn } | AggState::MaxF { v, nn } => {
                if nn[g] == 0 {
                    MVal::Null
                } else {
                    MVal::F(v[g])
                }
            }
            AggState::Distinct(s) => MVal::I(s[g].len() as i64),
            AggState::DistinctBits { sets, .. } => {
                MVal::I(sets[g].as_ref().map_or(0, |b| b.iter().map(|w| w.count_ones() as i64).sum()))
            }
            AggState::Approx(h) => MVal::I(h[g].estimate().round() as i64),
        }
    }
}

fn fold_extreme<T: Copy>(v: &mut [T], nn: &mut [u64], dst: usize, src: usize, better: impl Fn(T, T) -> bool) {
    if nn[src] > 0 && (nn[dst] == 0 || better(v[src], v[dst])) {
        v[dst] = v[src];
    }
    nn[dst] += nn[src];
}

/// The value a measure takes for a single row in an ungrouped query.
pub fn row_value(spec: &AggSpec, row: usize) -> MVal {
    if spec.filter.as_ref().is_some_and(|f| !f.matches(row)) {
        return MVal::Null;
    }
    let Some(col) = spec.column.as_deref() else { return MVal::I(1) };
    if !col.is_valid(row) {
        return MVal::Null;
    }
    match (spec.kind, &col.data) {
        (AggKind::Count | AggKind::CountValid | AggKind::CountDistinct | AggKind::CountDistinctApprox, _) => MVal::I(1),
        (_, ColumnData::Int(v)) => MVal::I(v[row]),
        (_, ColumnData::Time(v)) => MVal::T(v[row]),
        (_, ColumnData::Float(v)) => MVal::F(v[row]),
        _ => MVal::Null,
    }
}

/// HyperLogLog with 2^11 registers (~2.3% standard error).
///
/// A group starts sparse, keeping the distinct hashes it has seen (an exact count), and switches
/// to the 2 KB register array only past `HLL_SPARSE_MAX` values. Queries with millions of small
/// groups therefore cost a few bytes per group instead of 2 KB.
#[derive(Clone, Default)]
pub enum Hll {
    #[default]
    Empty,
    Sparse(Vec<u64>),
    Dense(Box<[u8; HLL_M]>),
}

const HLL_P: u32 = 11;
const HLL_M: usize = 1 << HLL_P;
/// Hashes kept before switching to registers (1 KB of hashes, half the register array).
const HLL_SPARSE_MAX: usize = 128;

#[inline]
pub fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[inline]
fn register_add(regs: &mut [u8; HLL_M], h: u64) {
    let idx = (h >> (64 - HLL_P)) as usize;
    let rank = ((h << HLL_P) | (1 << (HLL_P - 1))).leading_zeros() as u8 + 1;
    if rank > regs[idx] {
        regs[idx] = rank;
    }
}

impl Hll {
    pub fn add(&mut self, value: u64) {
        self.add_hash(mix64(value));
    }

    fn add_hash(&mut self, h: u64) {
        match self {
            Hll::Empty => *self = Hll::Sparse(vec![h]),
            Hll::Sparse(hashes) => {
                if !hashes.contains(&h) {
                    hashes.push(h);
                    if hashes.len() > HLL_SPARSE_MAX {
                        let mut regs = Box::new([0u8; HLL_M]);
                        hashes.iter().for_each(|&x| register_add(&mut regs, x));
                        *self = Hll::Dense(regs);
                    }
                }
            }
            Hll::Dense(regs) => register_add(regs, h),
        }
    }

    pub fn merge(&mut self, other: &Hll) {
        match other {
            Hll::Empty => {}
            Hll::Sparse(hashes) => hashes.iter().for_each(|&h| self.add_hash(h)),
            Hll::Dense(o) => {
                if let Hll::Dense(regs) = self {
                    regs.iter_mut().zip(o.iter()).for_each(|(a, b)| *a = (*a).max(*b));
                } else {
                    let mine = std::mem::replace(self, Hll::Dense(o.clone()));
                    self.merge(&mine);
                }
            }
        }
    }

    pub fn estimate(&self) -> f64 {
        let regs = match self {
            Hll::Empty => return 0.0,
            Hll::Sparse(hashes) => return hashes.len() as f64,
            Hll::Dense(regs) => regs,
        };
        let m = HLL_M as f64;
        let alpha = 0.7213 / (1.0 + 1.079 / m);
        let sum: f64 = regs.iter().map(|&r| 2f64.powi(-(r as i32))).sum();
        let zeros = regs.iter().filter(|&&r| r == 0).count();
        let e = alpha * m * m / sum;
        if e <= 2.5 * m && zeros > 0 {
            m * (m / zeros as f64).ln()
        } else {
            e
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hll_is_reasonably_accurate() {
        for n in [10u64, 1_000, 100_000] {
            let mut h = Hll::default();
            (0..n).for_each(|i| h.add(i));
            let err = (h.estimate() - n as f64).abs() / n as f64;
            assert!(err < 0.06, "n={n} err={err}");
        }
        let (mut a, mut b) = (Hll::default(), Hll::default());
        (0..5000).for_each(|i| a.add(i));
        (2500..7500).for_each(|i| b.add(i));
        a.merge(&b);
        assert!((a.estimate() - 7500.0).abs() / 7500.0 < 0.06);
        // Small groups stay sparse and exact, and sparse/dense merges work in both directions.
        let (mut small, mut other) = (Hll::default(), Hll::default());
        (0..50).for_each(|i| small.add(i));
        (25..75).for_each(|i| other.add(i));
        small.merge(&other);
        assert_eq!(small.estimate(), 75.0);
        let mut dense = Hll::default();
        (0..5000).for_each(|i| dense.add(i));
        small.merge(&dense);
        assert!((small.estimate() - 5000.0).abs() / 5000.0 < 0.06);
        let mut sparse = Hll::default();
        (0..10).for_each(|i| sparse.add(i));
        dense.merge(&sparse);
        assert!((dense.estimate() - 5000.0).abs() / 5000.0 < 0.06);
    }
}
