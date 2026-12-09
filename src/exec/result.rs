//! Query results and their JSON / text rendering.

use std::sync::Arc;

use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};

use crate::storage::parse::format_float;
use crate::timeutil::format_ms;

#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(Arc<str>),
    /// Wall-clock milliseconds in the query time zone.
    Time(i64),
}

impl Cell {
    pub fn to_text(&self) -> String {
        match self {
            Cell::Null => String::new(),
            Cell::Int(v) => v.to_string(),
            Cell::Float(v) => {
                if v.fract() == 0.0 {
                    format_float(*v)
                } else {
                    let s = format!("{v:.6}");
                    s.trim_end_matches('0').trim_end_matches('.').to_string()
                }
            }
            Cell::Bool(b) => b.to_string(),
            Cell::Str(s) => s.to_string(),
            Cell::Time(t) => format_ms(*t),
        }
    }
}

impl Serialize for Cell {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Cell::Null => s.serialize_none(),
            Cell::Int(v) => s.serialize_i64(*v),
            Cell::Float(v) if v.is_finite() => s.serialize_f64(*v),
            Cell::Float(_) => s.serialize_none(),
            Cell::Bool(b) => s.serialize_bool(*b),
            Cell::Str(v) => s.serialize_str(v),
            Cell::Time(t) => s.serialize_str(&format_ms(*t)),
        }
    }
}

/// Execution statistics returned with every result.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecStats {
    /// Aggregation strategy, one of `dense`, `hash`, `hash-wide` or `ungrouped`.
    pub strategy: &'static str,
    pub rows_total: usize,
    pub rows_matched: usize,
    pub blocks_total: usize,
    pub blocks_skipped: usize,
    pub groups: usize,
    pub plan_ms: f64,
    pub exec_ms: f64,
    pub cached: bool,
}

#[derive(Debug, Clone)]
pub struct ResultSet {
    /// Output keys and the cell each one reads (time buckets appear under two keys).
    pub keys: Vec<(String, usize)>,
    /// Display headers, one per distinct cell.
    pub headers: Vec<String>,
    pub rows: Vec<Vec<Cell>>,
    /// Row count before limit/offset (only when the query asked for `total`).
    pub total: Option<u64>,
    pub stats: ExecStats,
}

/// Serializes rows as Cube does, as an array of `{member: value}` objects.
pub struct DataRows<'a>(pub &'a ResultSet);

impl Serialize for DataRows<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut seq = s.serialize_seq(Some(self.0.rows.len()))?;
        for row in &self.0.rows {
            seq.serialize_element(&RowObject { keys: &self.0.keys, row })?;
        }
        seq.end()
    }
}

struct RowObject<'a> {
    keys: &'a [(String, usize)],
    row: &'a [Cell],
}

impl Serialize for RowObject<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(self.keys.len()))?;
        for (key, idx) in self.keys {
            map.serialize_entry(key, &self.row[*idx])?;
        }
        map.end()
    }
}

impl ResultSet {
    /// Renders an aligned text table for terminals.
    pub fn to_table(&self) -> String {
        const MAX_WIDTH: usize = 48;
        let clip = |s: String| -> String {
            if s.chars().count() > MAX_WIDTH {
                s.chars().take(MAX_WIDTH - 1).chain(std::iter::once('…')).collect()
            } else {
                s
            }
        };
        let cells: Vec<Vec<String>> =
            self.rows.iter().map(|r| r.iter().map(|c| clip(c.to_text())).collect()).collect();
        let numeric: Vec<bool> = (0..self.headers.len())
            .map(|i| self.rows.iter().all(|r| matches!(r[i], Cell::Int(_) | Cell::Float(_) | Cell::Null)))
            .collect();
        let widths: Vec<usize> = self
            .headers
            .iter()
            .enumerate()
            .map(|(i, h)| cells.iter().map(|r| r[i].chars().count()).chain([h.chars().count()]).max().unwrap_or(0))
            .collect();
        let line = |l: &str, m: &str, r: &str| {
            let parts: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
            format!("{l}{}{r}\n", parts.join(m))
        };
        let mut out = line("┌", "┬", "┐");
        let header: Vec<String> = self.headers.iter().zip(&widths).map(|(h, w)| format!(" {h:<w$} ")).collect();
        out.push_str(&format!("│{}│\n", header.join("│")));
        out.push_str(&line("├", "┼", "┤"));
        for row in &cells {
            let parts: Vec<String> = row
                .iter()
                .enumerate()
                .map(|(i, c)| if numeric[i] { format!(" {c:>w$} ", w = widths[i]) } else { format!(" {c:<w$} ", w = widths[i]) })
                .collect();
            out.push_str(&format!("│{}│\n", parts.join("│")));
        }
        out.push_str(&line("└", "┴", "┘"));
        out
    }

    pub fn to_csv(&self) -> String {
        let escape = |s: String| {
            if s.contains([',', '"', '\n']) {
                format!("\"{}\"", s.replace('"', "\"\""))
            } else {
                s
            }
        };
        let mut out = self.headers.iter().map(|h| escape(h.clone())).collect::<Vec<_>>().join(",");
        out.push('\n');
        for row in &self.rows {
            out.push_str(&row.iter().map(|c| escape(c.to_text())).collect::<Vec<_>>().join(","));
            out.push('\n');
        }
        out
    }
}
