//! Morsel-driven parallel scanning.
//!
//! A table is processed in blocks of [`BLOCK_SIZE`] rows. Worker tasks pull block numbers from a
//! shared atomic counter, so fast workers take more blocks and skew does not stall the query.

use std::sync::atomic::{AtomicUsize, Ordering};

use rayon::prelude::*;

use crate::query::predicate::Pred;
use crate::storage::BLOCK_SIZE;

/// Runs `step(state, block)` for every block across the thread pool and returns one state per worker.
pub fn run_blocks<S: Send>(num_blocks: usize, init: impl Fn() -> S + Sync, step: impl Fn(&mut S, usize) + Sync) -> Vec<S> {
    let workers = rayon::current_num_threads().min(num_blocks).max(1);
    let next = AtomicUsize::new(0);
    (0..workers)
        .into_par_iter()
        .map(|_| {
            let mut state = init();
            loop {
                let b = next.fetch_add(1, Ordering::Relaxed);
                if b >= num_blocks {
                    break;
                }
                step(&mut state, b);
            }
            state
        })
        .collect()
}

/// Reusable per-worker buffers.
#[derive(Default)]
pub struct BlockBuffers {
    pub mask: Vec<bool>,
    pub sel: Vec<u32>,
}

pub enum BlockSel {
    /// Zone maps proved no row can match.
    Skipped,
    /// `sel` holds the matching row ids of the block starting at `start` with `len` rows.
    Rows { start: usize, len: usize },
}

/// Fills `buf.sel` with the rows of `block` that pass `filter`.
pub fn select(filter: Option<&Pred>, block: usize, num_rows: usize, buf: &mut BlockBuffers) -> BlockSel {
    let start = block * BLOCK_SIZE;
    let len = (num_rows - start).min(BLOCK_SIZE);
    buf.sel.clear();
    match filter {
        None => buf.sel.extend(start as u32..(start + len) as u32),
        Some(p) => {
            if !p.may_match_block(block) {
                return BlockSel::Skipped;
            }
            buf.mask.resize(len, false);
            p.eval(start, &mut buf.mask[..len]);
            // Branch-free compaction of the mask into a selection vector.
            buf.sel.resize(len, 0);
            let mut k = 0;
            for (i, &m) in buf.mask[..len].iter().enumerate() {
                buf.sel[k] = (start + i) as u32;
                k += m as usize;
            }
            buf.sel.truncate(k);
        }
    }
    BlockSel::Rows { start, len }
}
