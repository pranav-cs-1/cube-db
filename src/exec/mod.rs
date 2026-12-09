//! Query execution runs scan + filter + aggregate, then HAVING, ORDER BY, LIMIT and decoding.

pub mod agg;
pub mod groupby;
pub mod keys;
pub mod result;
pub mod scan;

use std::cmp::Ordering;
use std::time::Instant;

use rayon::prelude::*;

use crate::model::expr::BinOp;
use crate::query::plan::{OrderTarget, Plan, SlotExpr};
use agg::{row_value, MVal};
use keys::KeyPart;
pub use result::{Cell, DataRows, ExecStats, ResultSet};
use scan::{run_blocks, select, BlockBuffers, BlockSel};

/// Intermediate rows (groups, or table rows for ungrouped queries) before ordering.
struct Rows {
    n: usize,
    nparts: usize,
    keys: Vec<u64>,
    nulls: Vec<bool>,
    nslots: usize,
    slots: Vec<MVal>,
}

impl Rows {
    #[inline]
    fn key(&self, row: usize, part: usize) -> (u64, bool) {
        let i = row * self.nparts + part;
        (self.keys[i], self.nulls[i])
    }

    #[inline]
    fn slot(&self, row: usize, slot: usize) -> MVal {
        self.slots[row * self.nslots + slot]
    }
}

pub fn execute(plan: &Plan) -> ResultSet {
    let started = Instant::now();
    let parts: Vec<KeyPart> = plan.dims.iter().map(|d| KeyPart::new(d, &plan.tz)).collect();
    let mut stats = ExecStats {
        rows_total: plan.num_rows,
        blocks_total: plan.num_rows.div_ceil(crate::storage::BLOCK_SIZE),
        ..Default::default()
    };

    let rows = if plan.ungrouped {
        stats.strategy = "ungrouped";
        ungrouped_rows(plan, &parts, &mut stats)
    } else {
        let groups = groupby::aggregate(plan, &parts, &mut stats);
        stats.groups = groups.n;
        let slots = compute_slots(plan, &groups.vals, groups.n);
        Rows { n: groups.n, nparts: parts.len(), keys: groups.keys, nulls: groups.nulls, nslots: plan.slots.len(), slots }
    };

    let mut order: Vec<u32> = match &plan.having {
        Some(h) => (0..rows.n as u32)
            .into_par_iter()
            .filter(|&r| h.eval(&|s| rows.slot(r as usize, s).as_f64()))
            .collect(),
        None => (0..rows.n as u32).collect(),
    };
    let total = order.len();
    let keep = plan.offset.saturating_add(plan.limit).min(total);
    sort_rows(&mut order, keep, &rows, plan, &parts);
    let page = &order[plan.offset.min(keep)..keep];

    let out_rows: Vec<Vec<Cell>> = page
        .iter()
        .map(|&r| {
            let r = r as usize;
            let mut cells = Vec::with_capacity(parts.len() + plan.output_slots);
            for (p, part) in parts.iter().enumerate() {
                let (v, null) = rows.key(r, p);
                cells.push(part.decode(v, null));
            }
            for s in 0..plan.output_slots {
                cells.push(match rows.slot(r, s) {
                    MVal::Null => Cell::Null,
                    MVal::I(v) => Cell::Int(v),
                    MVal::F(v) => Cell::Float(v),
                    MVal::T(t) => Cell::Time(plan.tz.to_wall(t)),
                });
            }
            cells
        })
        .collect();

    let mut keys = Vec::new();
    let mut headers = Vec::new();
    for (i, d) in plan.dims.iter().enumerate() {
        keys.push((d.key.clone(), i));
        headers.push(d.key.clone());
        if let Some(alias) = &d.alias {
            if !plan.dims.iter().any(|o| &o.key == alias) && !keys.iter().any(|(k, _)| k == alias) {
                keys.push((alias.clone(), i));
            }
        }
    }
    for (s, slot) in plan.slots[..plan.output_slots].iter().enumerate() {
        keys.push((slot.key.clone(), parts.len() + s));
        headers.push(slot.key.clone());
    }

    stats.exec_ms = started.elapsed().as_secs_f64() * 1000.0;
    ResultSet { keys, headers, rows: out_rows, total: plan.total.then_some(total as u64), stats }
}

/// Evaluates every measure slot (aggregates and formulas) for `n` rows of aggregate values.
fn compute_slots(plan: &Plan, aggvals: &[MVal], n: usize) -> Vec<MVal> {
    let naggs = plan.aggs.len();
    let nslots = plan.slots.len();
    let mut out = vec![MVal::Null; n * nslots];
    if nslots == 0 {
        return out;
    }
    out.par_chunks_mut(nslots).enumerate().for_each(|(r, row)| {
        let vals = &aggvals[r * naggs..(r + 1) * naggs];
        for (s, slot) in plan.slots.iter().enumerate() {
            row[s] = eval_slot(&slot.expr, vals);
        }
    });
    out
}

fn eval_slot(e: &SlotExpr, aggs: &[MVal]) -> MVal {
    match e {
        SlotExpr::Agg(i) => aggs[*i],
        SlotExpr::Const(c) => MVal::F(*c),
        SlotExpr::Neg(inner) => eval_slot(inner, aggs).as_f64().map_or(MVal::Null, |v| MVal::F(-v)),
        SlotExpr::Bin(op, a, b) => match (eval_slot(a, aggs).as_f64(), eval_slot(b, aggs).as_f64()) {
            (Some(x), Some(y)) => {
                let r = match op {
                    BinOp::Add => x + y,
                    BinOp::Sub => x - y,
                    BinOp::Mul => x * y,
                    BinOp::Div => x / y,
                    BinOp::Mod => x % y,
                    _ => f64::NAN,
                };
                // Division by zero yields NULL, like NULLIF(denominator, 0) in SQL.
                if r.is_finite() {
                    MVal::F(r)
                } else {
                    MVal::Null
                }
            }
            _ => MVal::Null,
        },
    }
}

/// Rows of the root table that pass the filter, with per-row measure values.
fn ungrouped_rows(plan: &Plan, parts: &[KeyPart], stats: &mut ExecStats) -> Rows {
    let filter = plan.filter.as_ref();
    let num_rows = plan.num_rows;
    let num_blocks = num_rows.div_ceil(crate::storage::BLOCK_SIZE);
    // Without ordering or totals we can stop as soon as the page is filled.
    let early_stop = plan.order.is_empty() && !plan.total && plan.having.is_none();
    let wanted = plan.offset.saturating_add(plan.limit);

    let mut sel: Vec<u32> = Vec::new();
    if early_stop {
        let mut buf = BlockBuffers::default();
        for b in 0..num_blocks {
            if sel.len() >= wanted {
                break;
            }
            match select(filter, b, num_rows, &mut buf) {
                BlockSel::Skipped => stats.blocks_skipped += 1,
                BlockSel::Rows { .. } => sel.extend_from_slice(&buf.sel),
            }
        }
        sel.truncate(wanted);
    } else {
        let per_worker = run_blocks(
            num_blocks,
            || (BlockBuffers::default(), Vec::<(usize, Vec<u32>)>::new(), 0usize),
            |(buf, out, skipped), b| match select(filter, b, num_rows, buf) {
                BlockSel::Skipped => *skipped += 1,
                BlockSel::Rows { .. } => out.push((b, buf.sel.clone())),
            },
        );
        let mut blocks: Vec<(usize, Vec<u32>)> = Vec::new();
        for (_, out, skipped) in per_worker {
            stats.blocks_skipped += skipped;
            blocks.extend(out);
        }
        blocks.sort_unstable_by_key(|(b, _)| *b);
        sel = blocks.into_iter().flat_map(|(_, s)| s).collect();
    }
    stats.rows_matched = sel.len();

    let nparts = parts.len();
    let mut keys = vec![0u64; sel.len() * nparts];
    let mut nulls = vec![false; sel.len() * nparts];
    for (p, part) in parts.iter().enumerate() {
        part.for_each(&sel, |i, v, null| {
            keys[i * nparts + p] = v;
            nulls[i * nparts + p] = null;
        });
    }
    let naggs = plan.aggs.len();
    let mut aggvals = vec![MVal::Null; sel.len() * naggs];
    if naggs > 0 {
        aggvals.par_chunks_mut(naggs).zip(sel.par_iter()).for_each(|(vals, &r)| {
            for (a, spec) in plan.aggs.iter().enumerate() {
                vals[a] = row_value(spec, r as usize);
            }
        });
    }
    let slots = compute_slots(plan, &aggvals, sel.len());
    Rows { n: sel.len(), nparts, keys, nulls, nslots: plan.slots.len(), slots }
}

/// Orders `idx` by the plan's ORDER BY, keeping only the first `keep` entries sorted.
///
/// NULLs sort last ascending and first descending (PostgreSQL's convention). Ties are broken by
/// the remaining dimensions so results are deterministic regardless of thread scheduling.
fn sort_rows(idx: &mut Vec<u32>, keep: usize, rows: &Rows, plan: &Plan, parts: &[KeyPart]) {
    if plan.order.is_empty() || idx.len() <= 1 {
        idx.truncate(keep);
        return;
    }
    let cmp_dim = |p: usize, a: usize, b: usize| -> Ordering {
        let (va, na) = rows.key(a, p);
        let (vb, nb) = rows.key(b, p);
        match (parts[p].is_null(va, na), parts[p].is_null(vb, nb)) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => parts[p].cmp_values(va, vb),
        }
    };
    let cmp = |a: &u32, b: &u32| -> Ordering {
        let (a, b) = (*a as usize, *b as usize);
        for item in &plan.order {
            let ord = match item.target {
                OrderTarget::Dim(p) => cmp_dim(p, a, b),
                OrderTarget::Slot(s) => match (rows.slot(a, s).as_f64(), rows.slot(b, s).as_f64()) {
                    (None, None) => Ordering::Equal,
                    (None, Some(_)) => Ordering::Greater,
                    (Some(_), None) => Ordering::Less,
                    (Some(x), Some(y)) => x.total_cmp(&y),
                },
            };
            let ord = if item.desc { ord.reverse() } else { ord };
            if ord != Ordering::Equal {
                return ord;
            }
        }
        (0..parts.len()).map(|p| cmp_dim(p, a, b)).find(|o| *o != Ordering::Equal).unwrap_or_else(|| a.cmp(&b))
    };
    let n = idx.len();
    if keep == 0 {
        idx.clear();
    } else if keep < n / 2 {
        // Top-K partitions around the K-th element, then sorts only the head.
        idx.select_nth_unstable_by(keep - 1, cmp);
        idx.truncate(keep);
        idx.sort_unstable_by(cmp);
    } else if n > 100_000 {
        idx.par_sort_unstable_by(cmp);
        idx.truncate(keep);
    } else {
        idx.sort_unstable_by(cmp);
        idx.truncate(keep);
    }
}
