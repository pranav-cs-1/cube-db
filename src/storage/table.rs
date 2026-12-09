//! A table is a named set of equally long columns.

use std::collections::HashMap;
use std::sync::Arc;

use super::column::Column;
use crate::error::{Error, Result};

#[derive(Debug)]
pub struct Table {
    pub name: String,
    pub num_rows: usize,
    pub columns: Vec<Arc<Column>>,
    index: HashMap<String, usize>,
}

impl Table {
    pub fn new(name: impl Into<String>, columns: Vec<Arc<Column>>) -> Result<Self> {
        let name = name.into();
        let num_rows = columns.first().map_or(0, |c| c.len());
        if let Some(bad) = columns.iter().find(|c| c.len() != num_rows) {
            return Err(Error::data(format!(
                "table '{name}': column '{}' has {} rows, expected {num_rows}",
                bad.name,
                bad.len()
            )));
        }
        let index = columns.iter().enumerate().map(|(i, c)| (c.name.clone(), i)).collect();
        Ok(Self { name, num_rows, columns, index })
    }

    pub fn column(&self, name: &str) -> Option<&Arc<Column>> {
        self.index.get(name).map(|&i| &self.columns[i])
    }

    pub fn num_blocks(&self) -> usize {
        self.num_rows.div_ceil(super::BLOCK_SIZE)
    }

    pub fn memory_bytes(&self) -> usize {
        self.columns.iter().map(|c| c.memory_bytes()).sum()
    }
}
