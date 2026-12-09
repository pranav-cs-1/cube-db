//! Binary columnar file format used to cache ingested tables.
//!
//! Re-parsing large CSV files is slow, so after the first load each table is written as a
//! `.cdb` file next to its source. The layout is below, with all integers little-endian.
//!
//! ```text
//! magic "CUBEDB02" | fingerprint u64 | rows u64 | columns u32
//! then per column    name_len u32, name, type u8, has_validity u8, [validity words u64...], data
//!   int/time/float   rows x 8 bytes
//!   bool             rows x 1 byte
//!   string           dict_len u32, dict entries (len u32 + utf8), rows x u32 codes
//! ```

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::Arc;

use super::bitmap::Bitmap;
use super::column::{Column, ColumnData, ColumnType, StrData};
use super::table::Table;
use crate::error::{Error, Result};

const MAGIC: &[u8; 8] = b"CUBEDB02";

pub fn write_table(path: &Path, table: &Table, fingerprint: u64) -> Result<()> {
    let tmp = path.with_extension("cdb.tmp");
    {
        let mut w = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
        w.write_all(MAGIC)?;
        w.write_all(&fingerprint.to_le_bytes())?;
        w.write_all(&(table.num_rows as u64).to_le_bytes())?;
        w.write_all(&(table.columns.len() as u32).to_le_bytes())?;
        for col in &table.columns {
            write_column(&mut w, col)?;
        }
        w.flush()?;
    }
    // Rename so readers never observe a half-written file.
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn write_column(w: &mut impl Write, col: &Column) -> Result<()> {
    w.write_all(&(col.name.len() as u32).to_le_bytes())?;
    w.write_all(col.name.as_bytes())?;
    let ty = match col.col_type() {
        ColumnType::Int => 0u8,
        ColumnType::Float => 1,
        ColumnType::Bool => 2,
        ColumnType::Time => 3,
        ColumnType::Str => 4,
    };
    w.write_all(&[ty, col.validity.is_some() as u8])?;
    if let Some(v) = &col.validity {
        write_slice(w, v.words(), |x| x.to_le_bytes())?;
    }
    match &col.data {
        ColumnData::Int(v) | ColumnData::Time(v) => write_slice(w, v, |x| x.to_le_bytes())?,
        ColumnData::Float(v) => write_slice(w, v, |x| x.to_le_bytes())?,
        ColumnData::Bool(v) => w.write_all(v)?,
        ColumnData::Str(s) => {
            w.write_all(&(s.dict.len() as u32).to_le_bytes())?;
            for entry in &s.dict {
                w.write_all(&(entry.len() as u32).to_le_bytes())?;
                w.write_all(entry.as_bytes())?;
            }
            write_slice(w, &s.codes, |x| x.to_le_bytes())?;
        }
    }
    Ok(())
}

fn write_slice<T: Copy, const N: usize>(w: &mut impl Write, vals: &[T], f: impl Fn(T) -> [u8; N]) -> Result<()> {
    let mut buf = Vec::with_capacity(64 * 1024);
    for chunk in vals.chunks(8 * 1024) {
        buf.clear();
        chunk.iter().for_each(|&x| buf.extend_from_slice(&f(x)));
        w.write_all(&buf)?;
    }
    Ok(())
}

/// Returns the fingerprint stored in a cache file without reading the rest.
pub fn read_fingerprint(path: &Path) -> Option<u64> {
    let mut f = File::open(path).ok()?;
    let mut head = [0u8; 16];
    f.read_exact(&mut head).ok()?;
    (&head[..8] == MAGIC).then(|| u64::from_le_bytes(head[8..16].try_into().unwrap()))
}

pub fn read_table(path: &Path, name: &str) -> Result<Table> {
    let mut r = Reader(BufReader::with_capacity(1 << 20, File::open(path)?));
    let mut magic = [0u8; 8];
    r.0.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(Error::data(format!("{}: not a cube-db table file", path.display())));
    }
    let _fingerprint = r.u64()?;
    let rows = r.u64()? as usize;
    let ncols = r.u32()? as usize;
    let mut columns = Vec::with_capacity(ncols);
    for _ in 0..ncols {
        let name_len = r.u32()? as usize;
        let col_name = String::from_utf8(r.bytes(name_len)?).map_err(|e| Error::data(e.to_string()))?;
        let ty = r.bytes(2)?;
        let validity = if ty[1] == 1 {
            Some(Bitmap::from_words(r.vec(rows.div_ceil(64), u64::from_le_bytes)?, rows))
        } else {
            None
        };
        let data = match ty[0] {
            0 => ColumnData::Int(r.vec(rows, i64::from_le_bytes)?),
            1 => ColumnData::Float(r.vec(rows, f64::from_le_bytes)?),
            2 => ColumnData::Bool(r.bytes(rows)?),
            3 => ColumnData::Time(r.vec(rows, i64::from_le_bytes)?),
            4 => {
                let dict_len = r.u32()? as usize;
                let mut dict = Vec::with_capacity(dict_len);
                for _ in 0..dict_len {
                    let len = r.u32()? as usize;
                    let s = String::from_utf8(r.bytes(len)?).map_err(|e| Error::data(e.to_string()))?;
                    dict.push(Arc::<str>::from(s));
                }
                ColumnData::Str(StrData { codes: r.vec(rows, u32::from_le_bytes)?, dict })
            }
            t => return Err(Error::data(format!("{}: unknown column type {t}", path.display()))),
        };
        columns.push(Arc::new(Column::new(col_name, data, validity)));
    }
    Table::new(name, columns)
}

struct Reader<R: Read>(R);

impl<R: Read> Reader<R> {
    fn bytes(&mut self, n: usize) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; n];
        self.0.read_exact(&mut buf)?;
        Ok(buf)
    }
    fn u32(&mut self) -> Result<u32> {
        let mut b = [0u8; 4];
        self.0.read_exact(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }
    fn u64(&mut self) -> Result<u64> {
        let mut b = [0u8; 8];
        self.0.read_exact(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }
    fn vec<T, const N: usize>(&mut self, n: usize, f: impl Fn([u8; N]) -> T) -> Result<Vec<T>> {
        let raw = self.bytes(n * N)?;
        Ok(raw.chunks_exact(N).map(|c| f(c.try_into().unwrap())).collect())
    }
}
