//! Parallel hash/array aggregation.
//!
//! There are three strategies, chosen from the group-key bounds (see [`super::keys`]).
//! * **dense** is used when all key components are bounded and their product is small. The
//!   mixed-radix key is a direct index into per-worker accumulator arrays (no hashing at all).
//! * **hash** is used when all components are bounded but the product is large. The mixed-radix
//!   key is packed into a `u64` and looked up in a per-worker hash table.
//! * **hash-wide** is used when some component is unbounded (floats, wide integer ranges). Keys
//!   are `[u64]` slices.
//!
//! Workers aggregate independently. Partial results are merged either sequentially (few groups)
//! or by hash-partitioning groups so that partitions merge in parallel.

use std::hash::Hash;

use hashbrown::HashMap;
use rayon::prelude::*;

use super::agg::{mix64, AggState, MVal};
use super::keys::KeyPart;
use super::result::ExecStats;
use super::scan::{run_blocks, select, BlockBuffers, BlockSel};
use crate::query::plan::{AggKind, AggSpec, Plan};

/// Largest dense group array per worker.
const DENSE_LIMIT: u64 = 1 << 18;
/// Dense limit when distinct-count accumulators (which are heavier) are present.
const DENSE_LIMIT_DISTINCT: u64 = 1 << 12;
/// Accumulator lanes per group when there are at most `SMALL_GROUP_COUNT` groups.
const LANES: usize = 4;
const SMALL_GROUP_COUNT: usize = 1024;
/// Below this many partial groups, merge sequentially.
const PARALLEL_MERGE_THRESHOLD: usize = 1 << 16;

/// Aggregated groups in row-major layout.
#[derive(Default)]
pub struct Groups {
    pub n: usize,
    /// `n * parts` key components.
    pub keys: Vec<u64>,
    /// `n * parts` NULL flags (meaningful for unbounded components only).
    pub nulls: Vec<bool>,
    /// `n * aggs` finalized aggregate values.
    pub vals: Vec<MVal>,
}

pub fn aggregate(plan: &Plan, parts: &[KeyPart], stats: &mut ExecStats) -> Groups {
    let bounds: Option<Vec<u64>> = parts.iter().map(|p| p.bound).collect();
    let product = bounds.as_ref().and_then(|b| b.iter().try_fold(1u64, |acc, &x| acc.checked_mul(x)));
    let has_distinct =
        plan.aggs.iter().any(|a| matches!(a.kind, AggKind::CountDistinct | AggKind::CountDistinctApprox));
    let dense_limit = if has_distinct { DENSE_LIMIT_DISTINCT } else { DENSE_LIMIT };
    match (product, bounds) {
        (Some(p), Some(b)) if p <= dense_limit => {
            stats.strategy = "dense";
            dense(plan, parts, &b, p as usize, stats)
        }
        (Some(_), Some(b)) => {
            stats.strategy = "hash";
            hashed(plan, parts, PackedKeys(b), stats)
        }
        _ => {
            stats.strategy = "hash-wide";
            hashed(plan, parts, WideKeys, stats)
        }
    }
}

/// `keys[i] = mixed-radix group number of row sel[i]`.
fn mixed_radix(parts: &[KeyPart], sel: &[u32], keys: &mut Vec<u64>) {
    keys.clear();
    keys.resize(sel.len(), 0);
    for p in parts {
        let b = p.bound.expect("bounded key part");
        p.for_each(sel, |i, v, _| keys[i] = keys[i] * b + v);
    }
}

fn decode_mixed_radix(mut key: u64, bounds: &[u64], out: &mut Vec<u64>) {
    let start = out.len();
    out.resize(start + bounds.len(), 0);
    for (i, &b) in bounds.iter().enumerate().rev() {
        out[start + i] = key % b;
        key /= b;
    }
}

struct AggBuffers {
    masks: Vec<Vec<bool>>,
}

impl AggBuffers {
    fn new(n: usize) -> Self {
        AggBuffers { masks: vec![Vec::new(); n] }
    }

    fn update(&mut self, specs: &[AggSpec], aggs: &mut [AggState], sel: &[u32], gids: &[u32], start: usize, len: usize) {
        for (i, (spec, state)) in specs.iter().zip(aggs.iter_mut()).enumerate() {
            let mask = spec.filter.as_ref().map(|f| {
                let m = &mut self.masks[i];
                m.resize(len, false);
                f.eval(start, &mut m[..len]);
                &m[..len]
            });
            state.update(spec, sel, gids, mask, start);
        }
    }

    /// Like `update` for a query without GROUP BY. `zeros` is a block-sized zero buffer.
    fn update_single(&mut self, specs: &[AggSpec], aggs: &mut [AggState], sel: &[u32], zeros: &[u32], start: usize, len: usize) {
        for (i, (spec, state)) in specs.iter().zip(aggs.iter_mut()).enumerate() {
            let mask = spec.filter.as_ref().map(|f| {
                let m = &mut self.masks[i];
                m.resize(len, false);
                f.eval(start, &mut m[..len]);
                &m[..len]
            });
            state.update_single(spec, sel, zeros, mask, start);
        }
    }
}

struct WorkerStats {
    matched: usize,
    skipped: usize,
}

// ---- dense ------------------------------------------------------------------------------------

struct DenseWorker {
    counts: Vec<u64>,
    aggs: Vec<AggState>,
    buf: BlockBuffers,
    keys: Vec<u64>,
    gids: Vec<u32>,
    agg_buf: AggBuffers,
    stats: WorkerStats,
}

fn dense(plan: &Plan, parts: &[KeyPart], bounds: &[u64], slots: usize, stats: &mut ExecStats) -> Groups {
    let filter = plan.filter.as_ref();
    let num_rows = plan.num_rows;
    // With few groups, consecutive rows update the same accumulator and every update waits for
    // the previous store. Spreading each group over interleaved lanes breaks those chains.
    // Distinct-count states are large, and a single group gets its own register-based path.
    let single = parts.is_empty();
    let has_distinct = plan.aggs.iter().any(|a| matches!(a.kind, AggKind::CountDistinct | AggKind::CountDistinctApprox));
    let lanes = if slots <= SMALL_GROUP_COUNT && !single && !has_distinct { LANES } else { 1 };
    let alloc = slots * lanes;
    let workers = run_blocks(
        num_rows.div_ceil(crate::storage::BLOCK_SIZE),
        || DenseWorker {
            counts: vec![0; alloc],
            aggs: plan.aggs.iter().map(|s| AggState::new(s, alloc, true)).collect(),
            buf: BlockBuffers::default(),
            keys: Vec::new(),
            gids: if single { vec![0; crate::storage::BLOCK_SIZE] } else { Vec::new() },
            agg_buf: AggBuffers::new(plan.aggs.len()),
            stats: WorkerStats { matched: 0, skipped: 0 },
        },
        |w, block| {
            let BlockSel::Rows { start, len } = select(filter, block, num_rows, &mut w.buf) else {
                w.stats.skipped += 1;
                return;
            };
            let sel = &w.buf.sel;
            if sel.is_empty() {
                return;
            }
            w.stats.matched += sel.len();
            if single {
                w.counts[0] += sel.len() as u64;
                w.agg_buf.update_single(&plan.aggs, &mut w.aggs, sel, &w.gids, start, len);
                return;
            }
            mixed_radix(parts, sel, &mut w.keys);
            w.gids.clear();
            w.gids.extend(w.keys.iter().enumerate().map(|(i, &k)| (k as usize * lanes + (i & (lanes - 1))) as u32));
            for &g in &w.gids {
                w.counts[g as usize] += 1;
            }
            w.agg_buf.update(&plan.aggs, &mut w.aggs, sel, &w.gids, start, len);
        },
    );

    let mut iter = workers.into_iter();
    let mut base = iter.next().expect("at least one worker");
    collect_stats(&base.stats, stats);
    for w in iter {
        collect_stats(&w.stats, stats);
        for (slot, &c) in w.counts.iter().enumerate() {
            if c == 0 {
                continue;
            }
            base.counts[slot] += c;
            for (a, b) in base.aggs.iter_mut().zip(&w.aggs) {
                a.merge_slot(slot, b, slot);
            }
        }
    }
    if lanes > 1 {
        for s in 0..slots {
            let dst = s * lanes;
            for src in dst + 1..dst + lanes {
                if base.counts[src] > 0 {
                    base.counts[dst] += base.counts[src];
                    base.aggs.iter_mut().for_each(|a| a.fold_into(dst, src));
                }
            }
        }
    }

    let mut groups = Groups::default();
    for slot in (0..slots).filter(|&s| base.counts[s * lanes] > 0) {
        decode_mixed_radix(slot as u64, bounds, &mut groups.keys);
        groups.push_aggs(&base.aggs, slot * lanes, base.counts[slot * lanes], &plan.aggs);
    }
    // A global aggregate (no dimensions) always returns one row, even over zero rows.
    if parts.is_empty() && groups.n == 0 {
        groups.push_aggs(&base.aggs, 0, 0, &plan.aggs);
    }
    groups.nulls = vec![false; groups.keys.len()];
    groups
}

fn collect_stats(w: &WorkerStats, stats: &mut ExecStats) {
    stats.rows_matched += w.matched;
    stats.blocks_skipped += w.skipped;
}

impl Groups {
    fn push_aggs(&mut self, aggs: &[AggState], g: usize, rows: u64, specs: &[AggSpec]) {
        self.vals.extend(aggs.iter().zip(specs).map(|(a, s)| a.finalize(g, rows, s)));
        self.n += 1;
    }
}

// ---- hashed -----------------------------------------------------------------------------------

/// A group key type with a hash used for partitioning (independent of the table's hasher).
trait GroupKey: Hash + Eq + Clone + Send + Sync {
    fn part_hash(&self) -> u64;
}

impl GroupKey for u64 {
    fn part_hash(&self) -> u64 {
        mix64(*self)
    }
}

impl GroupKey for Box<[u64]> {
    fn part_hash(&self) -> u64 {
        self.iter().fold(0u64, |h, &v| mix64(h ^ v))
    }
}

/// How rows of a block are turned into group keys.
trait KeyEncoder: Sync {
    type Key: GroupKey;
    fn assign(&self, parts: &[KeyPart], sel: &[u32], w: &mut HashWorker<Self::Key>);
    fn decode(&self, key: &Self::Key, nparts: usize, keys: &mut Vec<u64>, nulls: &mut Vec<bool>);
}

struct PackedKeys(Vec<u64>);
struct WideKeys;

impl KeyEncoder for PackedKeys {
    type Key = u64;

    fn assign(&self, parts: &[KeyPart], sel: &[u32], w: &mut HashWorker<u64>) {
        mixed_radix(parts, sel, &mut w.scratch);
        w.gids.clear();
        for &k in &w.scratch {
            let next = w.table.keys.len() as u32;
            let g = *w.table.map.entry(k).or_insert(next);
            if g == next {
                w.table.keys.push(k);
            }
            w.gids.push(g);
        }
    }

    fn decode(&self, key: &u64, nparts: usize, keys: &mut Vec<u64>, nulls: &mut Vec<bool>) {
        decode_mixed_radix(*key, &self.0, keys);
        nulls.extend(std::iter::repeat_n(false, nparts));
    }
}

impl KeyEncoder for WideKeys {
    type Key = Box<[u64]>;

    fn assign(&self, parts: &[KeyPart], sel: &[u32], w: &mut HashWorker<Box<[u64]>>) {
        let np = parts.len();
        // Row-major components plus one NULL-mask word per row.
        w.scratch.clear();
        w.scratch.resize(sel.len() * (np + 1), 0);
        for (p, part) in parts.iter().enumerate() {
            let unbounded = part.bound.is_none();
            let scratch = &mut w.scratch;
            part.for_each(sel, |i, v, null| {
                scratch[i * (np + 1) + p] = v;
                if null && unbounded {
                    scratch[i * (np + 1) + np] |= 1 << p;
                }
            });
        }
        w.gids.clear();
        for key in w.scratch.chunks_exact(np + 1) {
            let g = match w.table.map.get(key) {
                Some(&g) => g,
                None => {
                    let g = w.table.keys.len() as u32;
                    let boxed: Box<[u64]> = key.into();
                    w.table.map.insert(boxed.clone(), g);
                    w.table.keys.push(boxed);
                    g
                }
            };
            w.gids.push(g);
        }
    }

    fn decode(&self, key: &Box<[u64]>, nparts: usize, keys: &mut Vec<u64>, nulls: &mut Vec<bool>) {
        keys.extend_from_slice(&key[..nparts]);
        let mask = key[nparts];
        nulls.extend((0..nparts).map(|p| mask & (1 << p) != 0));
    }
}

/// Partial aggregation state, holding group keys, row counts and accumulators.
struct GroupTable<K> {
    map: HashMap<K, u32>,
    keys: Vec<K>,
    counts: Vec<u64>,
    aggs: Vec<AggState>,
}

impl<K: GroupKey> GroupTable<K> {
    fn new(specs: &[AggSpec]) -> Self {
        GroupTable {
            map: HashMap::new(),
            keys: Vec::new(),
            counts: Vec::new(),
            aggs: specs.iter().map(|s| AggState::new(s, 0, false)).collect(),
        }
    }

    fn sync_sizes(&mut self) {
        let n = self.keys.len();
        self.counts.resize(n, 0);
        self.aggs.iter_mut().for_each(|a| a.resize(n));
    }

    fn group_of(&mut self, key: &K) -> usize {
        if let Some(&g) = self.map.get(key) {
            return g as usize;
        }
        let g = self.keys.len();
        self.map.insert(key.clone(), g as u32);
        self.keys.push(key.clone());
        self.counts.push(0);
        self.aggs.iter_mut().for_each(|a| a.resize(g + 1));
        g
    }

    fn absorb(&mut self, other: &GroupTable<K>, groups: impl Iterator<Item = usize>) {
        for lg in groups {
            let g = self.group_of(&other.keys[lg]);
            self.counts[g] += other.counts[lg];
            for (a, b) in self.aggs.iter_mut().zip(&other.aggs) {
                a.merge_slot(g, b, lg);
            }
        }
    }
}

struct HashWorker<K> {
    table: GroupTable<K>,
    buf: BlockBuffers,
    scratch: Vec<u64>,
    gids: Vec<u32>,
    agg_buf: AggBuffers,
    stats: WorkerStats,
}

fn hashed<E: KeyEncoder>(plan: &Plan, parts: &[KeyPart], enc: E, stats: &mut ExecStats) -> Groups {
    let filter = plan.filter.as_ref();
    let num_rows = plan.num_rows;
    let workers = run_blocks(
        num_rows.div_ceil(crate::storage::BLOCK_SIZE),
        || HashWorker {
            table: GroupTable::new(&plan.aggs),
            buf: BlockBuffers::default(),
            scratch: Vec::new(),
            gids: Vec::new(),
            agg_buf: AggBuffers::new(plan.aggs.len()),
            stats: WorkerStats { matched: 0, skipped: 0 },
        },
        |w, block| {
            let BlockSel::Rows { start, len } = select(filter, block, num_rows, &mut w.buf) else {
                w.stats.skipped += 1;
                return;
            };
            if w.buf.sel.is_empty() {
                return;
            }
            w.stats.matched += w.buf.sel.len();
            let sel = std::mem::take(&mut w.buf.sel);
            enc.assign(parts, &sel, w);
            w.table.sync_sizes();
            for &g in &w.gids {
                w.table.counts[g as usize] += 1;
            }
            w.agg_buf.update(&plan.aggs, &mut w.table.aggs, &sel, &w.gids, start, len);
            w.buf.sel = sel;
        },
    );
    let mut tables = Vec::with_capacity(workers.len());
    for w in workers {
        collect_stats(&w.stats, stats);
        if !w.table.keys.is_empty() {
            tables.push(w.table);
        }
    }

    let merged = merge_tables(tables, &plan.aggs);
    let np = parts.len();
    let chunks: Vec<Groups> = merged
        .par_iter()
        .map(|t| {
            let mut g = Groups::default();
            for (i, key) in t.keys.iter().enumerate() {
                enc.decode(key, np, &mut g.keys, &mut g.nulls);
                g.push_aggs(&t.aggs, i, t.counts[i], &plan.aggs);
            }
            g
        })
        .collect();
    let mut out = Groups::default();
    for c in chunks {
        out.n += c.n;
        out.keys.extend(c.keys);
        out.nulls.extend(c.nulls);
        out.vals.extend(c.vals);
    }
    out
}

fn merge_tables<K: GroupKey>(mut tables: Vec<GroupTable<K>>, specs: &[AggSpec]) -> Vec<GroupTable<K>> {
    if tables.len() <= 1 {
        return tables;
    }
    let total: usize = tables.iter().map(|t| t.keys.len()).sum();
    if total <= PARALLEL_MERGE_THRESHOLD {
        tables.sort_by_key(|t| std::cmp::Reverse(t.keys.len()));
        let mut iter = tables.into_iter();
        let mut base = iter.next().unwrap();
        for t in iter {
            base.absorb(&t, 0..t.keys.len());
        }
        return vec![base];
    }
    // Partition groups by hash so each partition can be merged independently.
    let partitions = (rayon::current_num_threads() * 4).next_power_of_two();
    let shift = 64 - partitions.trailing_zeros();
    let buckets: Vec<Vec<Vec<usize>>> = tables
        .par_iter()
        .map(|t| {
            let mut b = vec![Vec::new(); partitions];
            for (g, k) in t.keys.iter().enumerate() {
                b[(k.part_hash() >> shift) as usize].push(g);
            }
            b
        })
        .collect();
    (0..partitions)
        .into_par_iter()
        .map(|p| {
            let mut out = GroupTable::new(specs);
            for (t, b) in tables.iter().zip(&buckets) {
                out.absorb(t, b[p].iter().copied());
            }
            out
        })
        .filter(|t| !t.keys.is_empty())
        .collect()
}
