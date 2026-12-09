//! CSV/TSV ingestion with per-column type inference.
//!
//! Each column starts untyped and settles on a type from its first non-NULL value. A value that
//! does not fit widens the column (int -> float -> string). Columns declared in the data model
//! get a [`TypeHint`] that pins the type. Unparsable values then become NULL and are reported.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use hashbrown::HashMap as FastMap;

use super::bitmap::Bitmap;
use super::column::{Column, ColumnData, StrData, BOOL_NULL, NULL_CODE};
use super::parse::*;
use super::table::Table;
use super::TypeHint;
use crate::error::{Error, Result};
use crate::timeutil::format_ms;

pub fn read_delimited(path: &Path, table_name: &str, hints: &HashMap<String, TypeHint>) -> Result<Table> {
    let delimiter = match path.extension().and_then(|e| e.to_str()) {
        Some("tsv") | Some("tab") => b'\t',
        _ => b',',
    };
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(true)
        .flexible(true)
        .buffer_capacity(1 << 20)
        .from_path(path)
        .map_err(|e| Error::data(format!("cannot open {}: {e}", path.display())))?;

    let headers: Vec<String> = reader
        .headers()
        .map_err(|e| Error::data(format!("{}: cannot read header: {e}", path.display())))?
        .iter()
        .map(|h| h.trim().to_string())
        .collect();
    let mut builders: Vec<ColumnBuilder> =
        headers.iter().map(|h| ColumnBuilder::new(h.clone(), hints.get(h).copied())).collect();

    let mut record = csv::ByteRecord::new();
    let mut line = 1u64;
    loop {
        match reader.read_byte_record(&mut record) {
            Ok(false) => break,
            Ok(true) => {}
            Err(e) => return Err(Error::data(format!("{}: {e}", path.display()))),
        }
        line += 1;
        if record.len() != builders.len() {
            return Err(Error::data(format!(
                "{}:{line}: expected {} fields, found {}",
                path.display(),
                builders.len(),
                record.len()
            )));
        }
        for (builder, field) in builders.iter_mut().zip(record.iter()) {
            match std::str::from_utf8(field) {
                Ok(s) => builder.push(s),
                Err(_) => builder.push(&String::from_utf8_lossy(field)),
            }
        }
    }

    let mut columns = Vec::with_capacity(builders.len());
    for builder in builders {
        if builder.rejected > 0 {
            eprintln!(
                "warning: {}: column '{}': {} value(s) could not be parsed as {:?} and were stored as NULL",
                path.display(),
                builder.name,
                builder.rejected,
                builder.hint.unwrap_or(TypeHint::Str)
            );
        }
        columns.push(Arc::new(builder.finish()));
    }
    Table::new(table_name, columns)
}

/// Incrementally builds one column, widening its type as needed.
struct ColumnBuilder {
    name: String,
    hint: Option<TypeHint>,
    state: State,
    len: usize,
    rejected: usize,
}

enum State {
    /// Only NULLs seen so far (`len` of them).
    Nulls,
    Int(Vec<i64>, Bitmap),
    Float(Vec<f64>, Bitmap),
    Time(Vec<i64>, Bitmap),
    Bool(Vec<u8>),
    Str(StrBuilder),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Int,
    Float,
    Time,
    Bool,
    Str,
}

impl ColumnBuilder {
    fn new(name: String, hint: Option<TypeHint>) -> Self {
        Self { name, hint, state: State::Nulls, len: 0, rejected: 0 }
    }

    fn push(&mut self, raw: &str) {
        if is_null_token(raw) {
            self.push_null();
        } else {
            self.push_value(raw);
        }
        self.len += 1;
    }

    fn push_null(&mut self) {
        match &mut self.state {
            State::Nulls => {}
            State::Int(v, b) | State::Time(v, b) => {
                v.push(0);
                b.push(false);
            }
            State::Float(v, b) => {
                v.push(0.0);
                b.push(false);
            }
            State::Bool(v) => v.push(BOOL_NULL),
            State::Str(s) => s.push_null(),
        }
    }

    fn infer(&self, raw: &str) -> Kind {
        match self.hint {
            Some(TypeHint::Str) => Kind::Str,
            Some(TypeHint::Time) => Kind::Time,
            Some(TypeHint::Bool) => Kind::Bool,
            Some(TypeHint::Number) => {
                if parse_int(raw).is_some() {
                    Kind::Int
                } else {
                    Kind::Float
                }
            }
            None if parse_int(raw).is_some() => Kind::Int,
            None if parse_float(raw).is_some() => Kind::Float,
            None if parse_bool(raw).is_some() => Kind::Bool,
            None if parse_timestamp(raw).is_some() => Kind::Time,
            None => Kind::Str,
        }
    }

    fn push_value(&mut self, raw: &str) {
        loop {
            match &mut self.state {
                State::Nulls => {
                    let kind = self.infer(raw);
                    self.state = State::with_nulls(kind, self.len);
                    continue;
                }
                State::Int(v, b) => {
                    if let Some(x) = parse_int(raw) {
                        v.push(x);
                        b.push(true);
                        return;
                    }
                    if parse_float(raw).is_some() {
                        self.widen(Kind::Float);
                        continue;
                    }
                }
                State::Float(v, b) => {
                    if let Some(x) = parse_float(raw) {
                        v.push(x);
                        b.push(true);
                        return;
                    }
                }
                State::Time(v, b) => {
                    let parsed = if self.hint == Some(TypeHint::Time) {
                        parse_timestamp_lenient(raw)
                    } else {
                        parse_timestamp(raw)
                    };
                    if let Some(x) = parsed {
                        v.push(x);
                        b.push(true);
                        return;
                    }
                }
                State::Bool(v) => {
                    let parsed =
                        if self.hint == Some(TypeHint::Bool) { parse_bool_lenient(raw) } else { parse_bool(raw) };
                    if let Some(x) = parsed {
                        v.push(x as u8);
                        return;
                    }
                }
                State::Str(s) => {
                    s.push(raw);
                    return;
                }
            }
            // The value does not fit the current type.
            if self.hint.is_some_and(|h| h != TypeHint::Str) {
                self.rejected += 1;
                self.push_null();
                return;
            }
            self.widen(Kind::Str);
        }
    }

    /// Converts the values gathered so far to `kind` (Float or Str).
    fn widen(&mut self, kind: Kind) {
        let state = std::mem::replace(&mut self.state, State::Nulls);
        self.state = match (state, kind) {
            (State::Int(v, b), Kind::Float) => State::Float(v.into_iter().map(|x| x as f64).collect(), b),
            (state, Kind::Str) => {
                let mut s = StrBuilder::default();
                let mut add = |valid: bool, text: &dyn Fn() -> String| {
                    if valid {
                        s.push(&text())
                    } else {
                        s.push_null()
                    }
                };
                match state {
                    State::Nulls => (0..self.len).for_each(|_| add(false, &String::new)),
                    State::Int(v, b) => v.iter().enumerate().for_each(|(i, x)| add(b.get(i), &|| x.to_string())),
                    State::Float(v, b) => v.iter().enumerate().for_each(|(i, x)| add(b.get(i), &|| format_float(*x))),
                    State::Time(v, b) => v.iter().enumerate().for_each(|(i, x)| add(b.get(i), &|| format_ms(*x))),
                    State::Bool(v) => v.iter().for_each(|&x| add(x != BOOL_NULL, &|| (x == 1).to_string())),
                    State::Str(_) => unreachable!("string columns never widen"),
                }
                State::Str(s)
            }
            (_, kind) => unreachable!("unsupported widening to {kind:?}"),
        };
    }

    fn finish(self) -> Column {
        let state = match self.state {
            State::Nulls => {
                let kind = match self.hint {
                    Some(TypeHint::Time) => Kind::Time,
                    Some(TypeHint::Number) => Kind::Float,
                    Some(TypeHint::Bool) => Kind::Bool,
                    _ => Kind::Str,
                };
                State::with_nulls(kind, self.len)
            }
            other => other,
        };
        let (data, validity) = match state {
            State::Int(v, b) => (ColumnData::Int(v), Some(b)),
            State::Float(v, b) => (ColumnData::Float(v), Some(b)),
            State::Time(v, b) => (ColumnData::Time(v), Some(b)),
            State::Bool(v) => (ColumnData::Bool(v), None),
            State::Str(s) => (ColumnData::Str(s.finish()), None),
            State::Nulls => unreachable!(),
        };
        Column::new(self.name, data, validity)
    }
}

impl State {
    fn with_nulls(kind: Kind, n: usize) -> State {
        match kind {
            Kind::Int => State::Int(vec![0; n], Bitmap::new(n, false)),
            Kind::Float => State::Float(vec![0.0; n], Bitmap::new(n, false)),
            Kind::Time => State::Time(vec![0; n], Bitmap::new(n, false)),
            Kind::Bool => State::Bool(vec![BOOL_NULL; n]),
            Kind::Str => {
                let mut s = StrBuilder::default();
                (0..n).for_each(|_| s.push_null());
                State::Str(s)
            }
        }
    }
}

/// Builds a dictionary-encoded string column. The dictionary is sorted on `finish`.
pub struct StrBuilder {
    map: FastMap<Arc<str>, u32>,
    dict: Vec<Arc<str>>,
    codes: Vec<u32>,
}

impl Default for StrBuilder {
    fn default() -> Self {
        Self { map: FastMap::new(), dict: vec![Arc::from("")], codes: Vec::new() }
    }
}

impl StrBuilder {
    #[inline]
    pub fn push(&mut self, s: &str) {
        let code = match self.map.get(s) {
            Some(&c) => c,
            None => {
                let c = self.dict.len() as u32;
                let a: Arc<str> = Arc::from(s);
                self.dict.push(a.clone());
                self.map.insert(a, c);
                c
            }
        };
        self.codes.push(code);
    }

    #[inline]
    pub fn push_null(&mut self) {
        self.codes.push(NULL_CODE);
    }

    /// Sorts the dictionary so that code order equals string order.
    pub fn finish(self) -> StrData {
        let StrBuilder { dict, mut codes, .. } = self;
        let mut order: Vec<u32> = (1..dict.len() as u32).collect();
        order.sort_unstable_by(|&a, &b| dict[a as usize].cmp(&dict[b as usize]));
        let mut remap = vec![0u32; dict.len()];
        let mut sorted = Vec::with_capacity(dict.len());
        sorted.push(dict[0].clone());
        for (new, &old) in order.iter().enumerate() {
            remap[old as usize] = new as u32 + 1;
            sorted.push(dict[old as usize].clone());
        }
        for c in codes.iter_mut() {
            *c = remap[*c as usize];
        }
        StrData { codes, dict: sorted }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(values: &[&str], hint: Option<TypeHint>) -> Column {
        let mut b = ColumnBuilder::new("c".into(), hint);
        values.iter().for_each(|v| b.push(v));
        b.finish()
    }

    #[test]
    fn infers_and_widens() {
        assert!(matches!(build(&["1", "", "3"], None).data, ColumnData::Int(_)));
        assert!(matches!(build(&["1", "2.5"], None).data, ColumnData::Float(_)));
        let c = build(&["", "1", "x"], None);
        let s = c.str_data().unwrap();
        assert_eq!(s.value(0), None);
        assert_eq!(s.value(1).map(|v| v.as_ref()), Some("1"));
        assert!(matches!(build(&["2024-01-01", "2024-01-02 10:00:00"], None).data, ColumnData::Time(_)));
        assert!(matches!(build(&["true", "false", ""], None).data, ColumnData::Bool(_)));
    }

    #[test]
    fn hints_pin_types() {
        let c = build(&["02139", "10001"], Some(TypeHint::Str));
        assert_eq!(c.str_data().unwrap().value(0).unwrap().as_ref(), "02139");
        let c = build(&["1", "oops", "3"], Some(TypeHint::Number));
        assert!(!c.is_valid(1));
        assert_eq!(c.stats.null_count, 1);
    }

    #[test]
    fn dictionary_is_sorted() {
        let c = build(&["b", "a", "c", "a"], None);
        let s = c.str_data().unwrap();
        assert_eq!(s.codes, vec![2, 1, 3, 1]);
        assert_eq!(s.code_of("c"), Some(3));
        assert_eq!(s.code_of("z"), None);
    }
}
