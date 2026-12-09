//! Group-key encoding.
//!
//! Every grouping column is turned into a `u64` component per row. Wherever possible the
//! component is a small dense ordinal with a known upper bound (dictionary codes, booleans,
//! integer offsets from the column minimum, time-bucket numbers), with 0 reserved for NULL.
//! When all components are bounded, a row's group is a mixed-radix number. It is a direct array
//! index when the product of bounds is small, or a packed `u64` hash key otherwise.

use std::cmp::Ordering;
use std::sync::Arc;

use crate::exec::result::Cell;
use crate::query::plan::{DimKind, PlanDim};
use crate::query::predicate::NO_ROW;
use crate::query::time::{Granularity, TzConv, TzInfo};
use crate::storage::{Bitmap, ColumnData};
use crate::timeutil::MS_PER_DAY;

/// Integer columns whose value range is below this get dense (bounded) keys.
const DENSE_INT_RANGE: i128 = 1 << 24;

pub struct KeyPart<'a> {
    src: KeySrc<'a>,
    index: Option<&'a [u32]>,
    /// Exclusive upper bound of the component (including the NULL slot 0), if bounded.
    pub bound: Option<u64>,
}

enum KeySrc<'a> {
    Codes { codes: &'a [u32], dict: &'a [Arc<str>] },
    Bools(&'a [u8]),
    IntDense { vals: &'a [i64], valid: Option<&'a Bitmap>, min: i64 },
    IntRaw { vals: &'a [i64], valid: Option<&'a Bitmap> },
    FloatRaw { vals: &'a [f64], valid: Option<&'a Bitmap> },
    Bucket { vals: &'a [i64], valid: Option<&'a Bitmap>, gran: Granularity, conv: Arc<TzConv>, min_ord: i64, days: Option<DayTable> },
    RawTime { vals: &'a [i64], valid: Option<&'a Bitmap>, conv: Arc<TzConv> },
}

/// Maps day numbers to bucket components for day-or-coarser granularities, replacing per-row
/// calendar arithmetic (month/quarter/year need a civil-date conversion) with one lookup.
struct DayTable {
    first_day: i64,
    components: Vec<u32>,
}

const MAX_DAY_TABLE: i64 = 1 << 20;

impl DayTable {
    fn build(gran: Granularity, first_wall: i64, last_wall: i64, min_ord: i64) -> Option<DayTable> {
        if matches!(gran, Granularity::Second | Granularity::Minute | Granularity::Hour) {
            return None;
        }
        let first_day = first_wall.div_euclid(MS_PER_DAY);
        let last_day = last_wall.div_euclid(MS_PER_DAY);
        if last_day - first_day > MAX_DAY_TABLE {
            return None;
        }
        let components =
            (first_day..=last_day).map(|d| (gran.ordinal(d * MS_PER_DAY) - min_ord + 1) as u32).collect();
        Some(DayTable { first_day, components })
    }
}

#[inline(always)]
fn ok(valid: Option<&Bitmap>, row: usize) -> bool {
    valid.is_none_or(|v| v.get(row))
}

impl<'a> KeyPart<'a> {
    pub fn new(dim: &'a PlanDim, tz: &TzInfo) -> Self {
        let col = &dim.src.column;
        let valid = col.validity.as_ref();
        let index = dim.src.index.as_deref().map(Vec::as_slice);
        let (lo, hi) = (col.stats.min.unwrap_or(0), col.stats.max.unwrap_or(0));
        let (src, bound) = match (&col.data, dim.kind) {
            (ColumnData::Str(s), _) => (KeySrc::Codes { codes: &s.codes, dict: &s.dict }, Some(s.dict.len() as u64)),
            (ColumnData::Bool(b), _) => (KeySrc::Bools(b), Some(3)),
            (ColumnData::Int(vals), _) if (hi as i128 - lo as i128) < DENSE_INT_RANGE => {
                (KeySrc::IntDense { vals, valid, min: lo }, Some((hi - lo) as u64 + 2))
            }
            (ColumnData::Int(vals), _) => (KeySrc::IntRaw { vals, valid }, None),
            (ColumnData::Float(vals), _) => (KeySrc::FloatRaw { vals, valid }, None),
            (ColumnData::Time(vals), DimKind::Bucket(gran)) => {
                let conv = tz.converter(lo, hi);
                // Pad by a day, because wall-clock time is not monotonic across DST changes.
                let (first, last) = (conv.to_wall(lo) - MS_PER_DAY, conv.to_wall(hi) + MS_PER_DAY);
                let (min_ord, max_ord) = (gran.ordinal(first), gran.ordinal(last));
                let days = DayTable::build(gran, first, last, min_ord);
                (KeySrc::Bucket { vals, valid, gran, conv, min_ord, days }, Some((max_ord - min_ord) as u64 + 2))
            }
            (ColumnData::Time(vals), _) => (KeySrc::RawTime { vals, valid, conv: tz.converter(lo, hi) }, None),
        };
        KeyPart { src, index, bound }
    }

    /// Calls `f(i, component, is_null)` for every row `sel[i]`.
    #[inline]
    pub fn for_each(&self, sel: &[u32], mut f: impl FnMut(usize, u64, bool)) {
        macro_rules! run {
            (|$t:ident| $val:expr) => {
                match self.index {
                    None => {
                        for (i, &r) in sel.iter().enumerate() {
                            let $t = r as usize;
                            let (v, n) = $val;
                            f(i, v, n);
                        }
                    }
                    Some(ix) => {
                        for (i, &r) in sel.iter().enumerate() {
                            let t = ix[r as usize];
                            if t == NO_ROW {
                                f(i, 0, true);
                            } else {
                                let $t = t as usize;
                                let (v, n) = $val;
                                f(i, v, n);
                            }
                        }
                    }
                }
            };
        }
        match &self.src {
            KeySrc::Codes { codes, .. } => run!(|t| (codes[t] as u64, false)),
            // false -> 1, true -> 2, NULL -> 0
            KeySrc::Bools(b) => run!(|t| (((b[t] as u64) + 1) % 3, false)),
            KeySrc::IntDense { vals, valid, min } => {
                run!(|t| if ok(*valid, t) { ((vals[t] - min) as u64 + 1, false) } else { (0, true) })
            }
            KeySrc::IntRaw { vals, valid } => run!(|t| if ok(*valid, t) { (vals[t] as u64, false) } else { (0, true) }),
            KeySrc::FloatRaw { vals, valid } => run!(|t| if ok(*valid, t) {
                let v = vals[t];
                (if v == 0.0 { 0f64.to_bits() } else { v.to_bits() }, false)
            } else {
                (0, true)
            }),
            KeySrc::Bucket { vals, valid, conv, days: Some(table), .. } => run!(|t| if ok(*valid, t) {
                let day = conv.to_wall(vals[t]).div_euclid(MS_PER_DAY) - table.first_day;
                (table.components[day as usize] as u64, false)
            } else {
                (0, true)
            }),
            KeySrc::Bucket { vals, valid, gran, conv, min_ord, days: None } => run!(|t| if ok(*valid, t) {
                ((gran.ordinal(conv.to_wall(vals[t])) - min_ord) as u64 + 1, false)
            } else {
                (0, true)
            }),
            KeySrc::RawTime { vals, valid, .. } => {
                run!(|t| if ok(*valid, t) { (vals[t] as u64, false) } else { (0, true) })
            }
        }
    }

    #[inline]
    pub fn is_null(&self, v: u64, null_flag: bool) -> bool {
        match self.bound {
            Some(_) => v == 0,
            None => null_flag,
        }
    }

    pub fn decode(&self, v: u64, null_flag: bool) -> Cell {
        if self.is_null(v, null_flag) {
            return Cell::Null;
        }
        match &self.src {
            KeySrc::Codes { dict, .. } => Cell::Str(dict[v as usize].clone()),
            KeySrc::Bools(_) => Cell::Bool(v == 2),
            KeySrc::IntDense { min, .. } => Cell::Int(v as i64 - 1 + min),
            KeySrc::IntRaw { .. } => Cell::Int(v as i64),
            KeySrc::FloatRaw { .. } => Cell::Float(f64::from_bits(v)),
            KeySrc::Bucket { gran, min_ord, .. } => Cell::Time(gran.start_ms(v as i64 - 1 + min_ord)),
            KeySrc::RawTime { conv, .. } => Cell::Time(conv.to_wall(v as i64)),
        }
    }

    /// Orders two non-NULL components by the values they encode.
    #[inline]
    pub fn cmp_values(&self, a: u64, b: u64) -> Ordering {
        match &self.src {
            KeySrc::IntRaw { .. } | KeySrc::RawTime { .. } => (a as i64).cmp(&(b as i64)),
            KeySrc::FloatRaw { .. } => f64::from_bits(a).total_cmp(&f64::from_bits(b)),
            // Dense encodings are order-preserving (string dictionaries are sorted).
            _ => a.cmp(&b),
        }
    }
}
