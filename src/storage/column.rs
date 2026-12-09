//! In-memory columnar data.
//!
//! Encoding choices made for fast scans
//! * Strings are dictionary encoded. The dictionary is **sorted**, so comparing codes is the same
//!   as comparing strings, and code [`NULL_CODE`] (0) is reserved for NULL.
//! * Booleans are bytes with [`BOOL_NULL`] for NULL.
//! * Numeric and time columns carry an optional validity bitmap (absent when there are no NULLs).
//! * Numeric and time columns keep per-block min/max "zone maps" used to skip blocks.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::bitmap::Bitmap;

/// Rows per scan block (morsel). Zone maps are kept at this granularity.
pub const BLOCK_SIZE: usize = 1 << 16;
/// Dictionary code reserved for NULL in string columns.
pub const NULL_CODE: u32 = 0;
/// Byte value representing NULL in boolean columns.
pub const BOOL_NULL: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColumnType {
    Int,
    Float,
    Bool,
    Time,
    Str,
}

impl ColumnType {
    pub fn as_str(self) -> &'static str {
        match self {
            ColumnType::Int => "int",
            ColumnType::Float => "float",
            ColumnType::Bool => "bool",
            ColumnType::Time => "time",
            ColumnType::Str => "string",
        }
    }
}

#[derive(Debug)]
pub struct StrData {
    pub codes: Vec<u32>,
    /// `dict[0]` is a placeholder for NULL, and `dict[1..]` is sorted and unique.
    pub dict: Vec<Arc<str>>,
}

impl StrData {
    /// Code of `s` in the dictionary, if present.
    pub fn code_of(&self, s: &str) -> Option<u32> {
        self.dict[1..].binary_search_by(|e| e.as_ref().cmp(s)).ok().map(|i| i as u32 + 1)
    }

    pub fn value(&self, row: usize) -> Option<&Arc<str>> {
        match self.codes[row] {
            NULL_CODE => None,
            c => Some(&self.dict[c as usize]),
        }
    }
}

#[derive(Debug)]
pub enum ColumnData {
    Int(Vec<i64>),
    Float(Vec<f64>),
    Bool(Vec<u8>),
    /// Milliseconds since the Unix epoch, UTC.
    Time(Vec<i64>),
    Str(StrData),
}

#[derive(Debug, Clone, Default)]
pub struct ColumnStats {
    pub null_count: usize,
    /// Min/max of Int and Time columns.
    pub min: Option<i64>,
    pub max: Option<i64>,
    /// Min/max of Float columns.
    pub fmin: Option<f64>,
    pub fmax: Option<f64>,
    /// Per-block (min, max) for Int/Time columns. `(i64::MAX, i64::MIN)` marks an all-NULL block.
    pub int_zones: Vec<(i64, i64)>,
    /// Per-block (min, max) for Float columns.
    pub float_zones: Vec<(f64, f64)>,
    /// The number of decimals, for Float columns whose values all have at most a few decimal
    /// places (prices, rates). Sums over such columns are computed exactly in scaled integers.
    pub decimal_scale: Option<u32>,
}

#[derive(Debug)]
pub struct Column {
    pub name: String,
    pub data: ColumnData,
    /// Present only for Int/Float/Time columns that contain NULLs.
    pub validity: Option<Bitmap>,
    pub stats: ColumnStats,
}

impl Column {
    pub fn new(name: impl Into<String>, data: ColumnData, validity: Option<Bitmap>) -> Self {
        let validity = match data {
            ColumnData::Str(_) | ColumnData::Bool(_) => None,
            _ => validity.filter(|v| v.count_ones() != v.len()),
        };
        let stats = compute_stats(&data, validity.as_ref());
        Self { name: name.into(), data, validity, stats }
    }

    pub fn len(&self) -> usize {
        match &self.data {
            ColumnData::Int(v) | ColumnData::Time(v) => v.len(),
            ColumnData::Float(v) => v.len(),
            ColumnData::Bool(v) => v.len(),
            ColumnData::Str(s) => s.codes.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn col_type(&self) -> ColumnType {
        match &self.data {
            ColumnData::Int(_) => ColumnType::Int,
            ColumnData::Float(_) => ColumnType::Float,
            ColumnData::Bool(_) => ColumnType::Bool,
            ColumnData::Time(_) => ColumnType::Time,
            ColumnData::Str(_) => ColumnType::Str,
        }
    }

    #[inline]
    pub fn is_valid(&self, row: usize) -> bool {
        match (&self.validity, &self.data) {
            (Some(v), _) => v.get(row),
            (None, ColumnData::Str(s)) => s.codes[row] != NULL_CODE,
            (None, ColumnData::Bool(b)) => b[row] != BOOL_NULL,
            (None, _) => true,
        }
    }

    /// Int or Time values.
    pub fn i64s(&self) -> Option<&[i64]> {
        match &self.data {
            ColumnData::Int(v) | ColumnData::Time(v) => Some(v),
            _ => None,
        }
    }

    pub fn str_data(&self) -> Option<&StrData> {
        match &self.data {
            ColumnData::Str(s) => Some(s),
            _ => None,
        }
    }

    /// Number of distinct non-NULL values, when cheaply known.
    pub fn distinct_hint(&self) -> Option<usize> {
        match &self.data {
            ColumnData::Str(s) => Some(s.dict.len() - 1),
            ColumnData::Bool(_) => Some(2),
            _ => None,
        }
    }

    /// Approximate heap size in bytes.
    pub fn memory_bytes(&self) -> usize {
        let data = match &self.data {
            ColumnData::Int(v) | ColumnData::Time(v) => v.len() * 8,
            ColumnData::Float(v) => v.len() * 8,
            ColumnData::Bool(v) => v.len(),
            ColumnData::Str(s) => s.codes.len() * 4 + s.dict.iter().map(|d| d.len() + 16).sum::<usize>(),
        };
        data + self.validity.as_ref().map_or(0, |v| v.words().len() * 8)
    }
}

/// Largest scale tried. It also bounds magnitudes so that scaled values fit in an i64 sum.
const MAX_DECIMAL_SCALE: u32 = 4;

fn detect_decimal_scale(vals: &[f64], validity: Option<&Bitmap>) -> Option<u32> {
    use rayon::prelude::*;
    (0..=MAX_DECIMAL_SCALE).find(|&scale| {
        let mult = 10f64.powi(scale as i32);
        vals.par_iter().enumerate().all(|(i, &v)| {
            if validity.is_some_and(|b| !b.get(i)) {
                return true;
            }
            let x = v * mult;
            x.abs() < 1e13 && (x - x.round()).abs() < 1e-6
        })
    })
}

fn compute_stats(data: &ColumnData, validity: Option<&Bitmap>) -> ColumnStats {
    let valid = |i: usize| validity.is_none_or(|v| v.get(i));
    let mut stats = ColumnStats::default();
    match data {
        ColumnData::Int(vals) | ColumnData::Time(vals) => {
            stats.int_zones = vals
                .chunks(BLOCK_SIZE)
                .enumerate()
                .map(|(b, chunk)| {
                    let base = b * BLOCK_SIZE;
                    let (mut lo, mut hi) = (i64::MAX, i64::MIN);
                    if validity.is_none() {
                        for &v in chunk {
                            lo = lo.min(v);
                            hi = hi.max(v);
                        }
                    } else {
                        for (i, &v) in chunk.iter().enumerate() {
                            if valid(base + i) {
                                lo = lo.min(v);
                                hi = hi.max(v);
                            }
                        }
                    }
                    (lo, hi)
                })
                .collect();
            let lo = stats.int_zones.iter().map(|z| z.0).min();
            let hi = stats.int_zones.iter().map(|z| z.1).max();
            if let (Some(lo), Some(hi)) = (lo, hi) {
                if lo <= hi {
                    stats.min = Some(lo);
                    stats.max = Some(hi);
                }
            }
            stats.null_count = validity.map_or(0, |v| v.len() - v.count_ones());
        }
        ColumnData::Float(vals) => {
            stats.float_zones = vals
                .chunks(BLOCK_SIZE)
                .enumerate()
                .map(|(b, chunk)| {
                    let base = b * BLOCK_SIZE;
                    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
                    for (i, &v) in chunk.iter().enumerate() {
                        if valid(base + i) && !v.is_nan() {
                            lo = lo.min(v);
                            hi = hi.max(v);
                        }
                    }
                    (lo, hi)
                })
                .collect();
            let lo = stats.float_zones.iter().map(|z| z.0).fold(f64::INFINITY, f64::min);
            let hi = stats.float_zones.iter().map(|z| z.1).fold(f64::NEG_INFINITY, f64::max);
            if lo <= hi {
                stats.fmin = Some(lo);
                stats.fmax = Some(hi);
            }
            stats.null_count = validity.map_or(0, |v| v.len() - v.count_ones());
            stats.decimal_scale = detect_decimal_scale(vals, validity);
        }
        ColumnData::Bool(vals) => stats.null_count = vals.iter().filter(|&&b| b == BOOL_NULL).count(),
        ColumnData::Str(s) => stats.null_count = s.codes.iter().filter(|&&c| c == NULL_CODE).count(),
    }
    stats
}
