//! Columnar storage, covering column encodings, CSV ingestion and the on-disk table cache.

pub mod bitmap;
pub mod column;
pub mod format;
pub mod ingest;
pub mod parse;
pub mod table;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub use bitmap::Bitmap;
pub use column::{Column, ColumnData, ColumnType, StrData, BLOCK_SIZE, BOOL_NULL, NULL_CODE};
pub use table::Table;

use crate::error::Result;

/// Column type requested by the data model. It overrides inference during ingestion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TypeHint {
    Str,
    Number,
    Time,
    Bool,
}

/// Bump when the ingestion rules or the binary layout change, to invalidate old caches.
const FORMAT_VERSION: u64 = 2;

/// Loads a CSV/TSV table, using (and refreshing) a binary cache in a `.cube-db` directory next
/// to the source file. The cache is keyed on the file's size, mtime and the model's type hints.
pub fn load_table(path: &Path, name: &str, hints: &HashMap<String, TypeHint>, use_cache: bool) -> Result<Table> {
    let cache = use_cache.then(|| cache_path(path)).flatten();
    let fingerprint = fingerprint(path, hints)?;
    if let Some(cache) = &cache {
        if format::read_fingerprint(cache) == Some(fingerprint) {
            match format::read_table(cache, name) {
                Ok(t) => return Ok(t),
                Err(e) => eprintln!("warning: ignoring unreadable cache {}: {e}", cache.display()),
            }
        }
    }
    let table = ingest::read_delimited(path, name, hints)?;
    if let Some(cache) = &cache {
        let written = cache.parent().map_or(Ok(()), std::fs::create_dir_all).map_err(Into::into).and_then(|_| {
            format::write_table(cache, &table, fingerprint)
        });
        if let Err(e) = written {
            eprintln!("warning: could not write cache {}: {e}", cache.display());
        }
    }
    Ok(table)
}

fn cache_path(source: &Path) -> Option<PathBuf> {
    let file = source.file_name()?.to_str()?;
    Some(source.parent()?.join(".cube-db").join(format!("{file}.cdb")))
}

fn fingerprint(path: &Path, hints: &HashMap<String, TypeHint>) -> Result<u64> {
    let meta = std::fs::metadata(path)
        .map_err(|e| crate::error::Error::data(format!("cannot read {}: {e}", path.display())))?;
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
    let mut sorted: Vec<_> = hints.iter().collect();
    sorted.sort();
    let mut h = Fnv::default();
    h.write(&FORMAT_VERSION.to_le_bytes());
    h.write(&meta.len().to_le_bytes());
    h.write(&mtime.to_le_bytes());
    for (k, v) in sorted {
        h.write(k.as_bytes());
        h.write(&[*v as u8]);
    }
    Ok(h.0)
}

/// FNV-1a, which is stable across Rust versions, unlike `DefaultHasher`.
struct Fnv(u64);

impl Default for Fnv {
    fn default() -> Self {
        Fnv(0xcbf2_9ce4_8422_2325)
    }
}

impl Fnv {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
}
