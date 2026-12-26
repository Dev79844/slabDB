//! Execution: push-based pipelines (Neumann, VLDB 2011) that run in parallel
//! over morsels (Leis et al., SIGMOD 2014).
//!
//! A plan is cut into pipelines at its pipeline breakers. In a pipeline, the
//! source pushes one tuple at a time through all operators into a [`Sink`].
//! Workers claim morsels from a shared counter, so a fast worker simply takes
//! more of them. A morsel is one data block, or a range of materialised rows.
//!
//! The operators are interpreted. M9 replaces the bodies of [`push`]
//! and [`Expr::eval`] with generated code; pipelines, morsels and sinks stay.
//!
//! Hash tables and sorted rows live in heap memory outside the buffer pool's
//! budget, and there is no spill to disk yet.

mod index;
mod sink;

use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::buffer::BufferManager;
use crate::catalog::Catalog;
use crate::error::DbResult;
use crate::plan::{CmpOp, EvalError, Expr, JoinKind, Plan, PruneTerm, Query};
use crate::storage::block::{BlockMeta, ColumnView};
use crate::storage::page::PageId;
use crate::string::{Arena, Bump};
use crate::value::{DataType, Value};
use sink::{Collect, GroupTable, JoinBuild, JoinTable, Sink, join_hash};

/// Rows per morsel for materialised input.
const MORSEL_ROWS: usize = 1 << 14;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub blocks_scanned: usize,
    /// Blocks that were skipped because of their SMAs.
    pub blocks_pruned: usize,
}

pub struct Executor<'e, 'q> {
    pub bm: &'e BufferManager,
    pub catalog: &'e Catalog,
    /// Each worker pins one block, so `threads` blocks must fit in the pool.
    pub threads: usize,
    pub arena: &'q Arena,
    pub stats: Stats,
    /// The results of the named queries.
    pub with: Vec<Rows<'q>>,
}

/// Materialised rows, one after the other.
#[derive(Clone)]
pub struct Rows<'q> {
    width: usize,
    values: Arc<Vec<Value<'q>>>,
}

enum Source<'p, 'q> {
    Table { scan: Scan<'p, 'q>, blocks: Vec<PageId>, tail: Option<Vec<u8>> },
    Rows(Rows<'q>),
}

struct Scan<'p, 'q> {
    /// Column number in the block, and type, per output position.
    columns: Vec<(usize, DataType)>,
    /// Output positions that the filter reads, and all others.
    filter_columns: Vec<usize>,
    other_columns: Vec<usize>,
    filter: Option<&'p Expr<'q>>,
}

enum Op<'p, 'q> {
    Probe {
        kind: JoinKind,
        table: JoinTable<'q>,
        build_keys: &'p [Expr<'q>],
        probe_keys: &'p [Expr<'q>],
        residual: Option<&'p Expr<'q>>,
    },
    Project(&'p [Expr<'q>]),
    Filter(&'p Expr<'q>),
}

struct Pipeline<'p, 'q> {
    source: Source<'p, 'q>,
    ops: Vec<Op<'p, 'q>>,
    /// Registers that each operator needs to build its output tuple.
    registers: Vec<usize>,
    /// Width of the tuple that leaves the last operator.
    width: usize,
}

impl<'p, 'q> Pipeline<'p, 'q> {
    fn new(source: Source<'p, 'q>) -> Self {
        let width = match &source {
            Source::Table { scan, .. } => scan.columns.len(),
            Source::Rows(rows) => rows.width,
        };
        Pipeline { source, ops: Vec::new(), registers: Vec::new(), width }
    }

    fn add(&mut self, op: Op<'p, 'q>) {
        let (registers, width) = match &op {
            Op::Project(exprs) => (exprs.len(), exprs.len()),
            // Both pass on their input tuple.
            Op::Filter(_) => (0, self.width),
            Op::Probe { kind, table, .. } => {
                let both = table.width + self.width;
                let emits_both = matches!(kind, JoinKind::Inner | JoinKind::Left);
                (both, if emits_both { both } else { self.width })
            }
        };
        self.ops.push(op);
        self.registers.push(registers);
        self.width = width;
    }

    fn morsels(&self) -> usize {
        match &self.source {
            Source::Table { blocks, tail, .. } => blocks.len() + tail.is_some() as usize,
            Source::Rows(rows) => (rows.values.len() / rows.width).div_ceil(MORSEL_ROWS),
        }
    }
}

impl<'q> Executor<'_, 'q> {
    /// Runs a query. Rows end with the sort keys, after the output columns.
    pub fn run(&mut self, query: &Query<'q>) -> DbResult<Vec<Vec<Value<'q>>>> {
        let arena = self.arena;
        for plan in &query.with {
            let pipeline = self.pipeline(plan)?;
            let sinks = self.drive(&pipeline, || Collect::new(&[], None, Bump::new(arena)))?;
            let values = Arc::new(Collect::merge(sinks).concat());
            let width = pipeline.width;
            self.with.push(Rows { width, values });
        }
        let mut pipeline = self.pipeline(&query.plan)?;
        pipeline.add(Op::Project(&query.projection));
        let sinks = self.drive(&pipeline, || {
            Collect::new(&query.descending, query.limit, Bump::new(arena))
        })?;
        Ok(Collect::merge(sinks))
    }

    /// Runs all pipelines below `plan` and returns the one that emits its
    /// tuples, still without a sink.
    fn pipeline<'p>(&mut self, plan: &'p Plan<'q>) -> DbResult<Pipeline<'p, 'q>> {
        let arena = self.arena;
        match plan {
            Plan::Scan { table, columns, filter, prune } => {
                let source = self.scan(table, columns, filter.as_ref(), prune)?;
                Ok(Pipeline::new(source))
            }
            Plan::HashJoin { kind, build, probe, build_keys, probe_keys, residual } => {
                let input = self.pipeline(build)?;
                let sinks =
                    self.drive(&input, || JoinBuild::new(build_keys, Bump::new(arena)))?;
                let table = JoinTable::merge(sinks, input.width);
                drop(input);

                let mut output = self.pipeline(probe)?;
                output.add(Op::Probe {
                    kind: *kind,
                    table,
                    build_keys,
                    probe_keys,
                    residual: residual.as_ref(),
                });
                Ok(output)
            }
            Plan::Aggregate { input, groups, aggregates } => {
                let input = self.pipeline(input)?;
                let sinks = self
                    .drive(&input, || GroupTable::new(groups, aggregates, Bump::new(arena)))?;
                let values = GroupTable::merge(sinks)?;
                let width = groups.len() + aggregates.len();
                Ok(Pipeline::new(Source::Rows(Rows { width, values: Arc::new(values) })))
            }
            Plan::Filter { input, predicate } => {
                let mut output = self.pipeline(input)?;
                output.add(Op::Filter(predicate));
                Ok(output)
            }
            Plan::Project { input, exprs } => {
                let mut output = self.pipeline(input)?;
                output.add(Op::Project(exprs));
                Ok(output)
            }
            Plan::With(i) => Ok(Pipeline::new(Source::Rows(self.with[*i].clone()))),
        }
    }

    fn scan<'p>(
        &mut self,
        table: &str,
        columns: &[usize],
        filter: Option<&'p Expr<'q>>,
        prune: &[PruneTerm],
    ) -> DbResult<Source<'p, 'q>> {
        let table = self.catalog.table(table)?;
        let may_match = |b: &&BlockMeta| {
            prune.iter().all(|term| {
                let sma = b.smas[columns[term.column]];
                // Keys are prefixes for text, so equal keys never exclude.
                match term.op {
                    CmpOp::Eq => (sma.min..=sma.max).contains(&term.key),
                    CmpOp::Lt | CmpOp::Le => sma.min <= term.key,
                    CmpOp::Gt | CmpOp::Ge => sma.max >= term.key,
                    CmpOp::Ne => true,
                }
            })
        };
        let blocks: Vec<_> = table.blocks.iter().filter(may_match).map(|b| b.pid).collect();
        self.stats.blocks_scanned += blocks.len();
        self.stats.blocks_pruned += table.blocks.len() - blocks.len();

        let mut filter_columns = Vec::new();
        if let Some(filter) = filter {
            filter.clone().visit_columns(&mut |i| filter_columns.push(*i));
            filter_columns.sort();
            filter_columns.dedup();
        }
        let scan = Scan {
            columns: columns.iter().map(|&c| (c, table.columns[c].ty)).collect(),
            other_columns: (0..columns.len()).filter(|i| !filter_columns.contains(i)).collect(),
            filter_columns,
            filter,
        };
        let tail = (table.tail.rows() > 0).then(|| table.tail.encode());
        Ok(Source::Table { scan, blocks, tail })
    }

    /// Runs a pipeline to its end and returns the sink of each worker.
    fn drive<S: Sink>(
        &self,
        pipeline: &Pipeline<'_, 'q>,
        new_sink: impl Fn() -> S,
    ) -> DbResult<Vec<S>> {
        let morsels = pipeline.morsels();
        let next = AtomicUsize::new(0);
        let failure = OnceLock::new();
        let work = |mut sink: S| {
            while !sink.full() && failure.get().is_none() {
                let morsel = next.fetch_add(1, Ordering::Relaxed);
                if morsel >= morsels {
                    break;
                }
                if let Err(e) = self.morsel(pipeline, morsel, &mut sink) {
                    // Keep the first error only.
                    let _ = failure.set(e);
                }
            }
            sink
        };

        // Do not start threads for work that one thread can do at once.
        let workers = self.threads.min(morsels).max(1);
        let sinks = if workers == 1 {
            vec![work(new_sink())]
        } else {
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..workers)
                    .map(|_| {
                        let sink = new_sink();
                        scope.spawn(|| work(sink))
                    })
                    .collect();
                let join = |h: std::thread::ScopedJoinHandle<S>| {
                    h.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                };
                handles.into_iter().map(join).collect()
            })
        };
        failure.into_inner().map_or(Ok(sinks), Err)
    }

    fn morsel<S: Sink>(
        &self,
        pipeline: &Pipeline<'_, 'q>,
        morsel: usize,
        sink: &mut S,
    ) -> DbResult<()> {
        // Declared first: the registers borrow from the pinned block.
        let guard;
        let mut registers: Vec<Vec<Value>> =
            pipeline.registers.iter().map(|&w| vec![Value::Null; w]).collect();
        match &pipeline.source {
            Source::Rows(rows) => {
                let rows = rows.values.chunks_exact(rows.width);
                for row in rows.skip(morsel * MORSEL_ROWS).take(MORSEL_ROWS) {
                    push(&pipeline.ops, &mut registers, row, sink)?;
                    if sink.full() {
                        break;
                    }
                }
            }
            Source::Table { scan, blocks, tail } => {
                let block: &[u8] = match blocks.get(morsel) {
                    Some(&pid) => {
                        guard = self.bm.fix_read(pid)?;
                        &guard
                    }
                    None => tail.as_ref().expect("the last morsel is the tail"),
                };
                scan_block(scan, block, &pipeline.ops, &mut registers, sink)?;
            }
        }
        Ok(())
    }
}

fn scan_block<'a, 'q: 'a, S: Sink>(
    scan: &Scan<'_, 'q>,
    block: &'a [u8],
    ops: &[Op<'_, 'q>],
    registers: &mut [Vec<Value<'a>>],
    sink: &mut S,
) -> Result<(), EvalError> {
    let columns: Vec<_> =
        scan.columns.iter().map(|&(c, ty)| ColumnView::new(block, c, ty)).collect();
    let mut tuple = vec![Value::Null; columns.len()];
    for row in 0..BlockMeta::rows_of(block) {
        // Read the other columns only for rows that pass.
        for &c in &scan.filter_columns {
            tuple[c] = columns[c].get(row);
        }
        if let Some(filter) = scan.filter
            && !filter.accepts(&tuple)?
        {
            continue;
        }
        for &c in &scan.other_columns {
            tuple[c] = columns[c].get(row);
        }
        push(ops, registers, &tuple, sink)?;
        if sink.full() {
            break;
        }
    }
    Ok(())
}

/// Pushes one tuple through the operators into the sink. Each operator writes
/// its output tuple to its own registers.
fn push<'a, 'q: 'a, S: Sink>(
    ops: &[Op<'_, 'q>],
    registers: &mut [Vec<Value<'a>>],
    row: &[Value<'a>],
    sink: &mut S,
) -> Result<(), EvalError> {
    let Some((op, ops)) = ops.split_first() else {
        return sink.consume(row);
    };
    let (out, registers) = registers.split_first_mut().expect("one register set per operator");
    match op {
        Op::Project(exprs) => {
            for (out, e) in out.iter_mut().zip(*exprs) {
                *out = e.eval(row)?;
            }
            push(ops, registers, out, sink)
        }
        Op::Filter(predicate) => {
            if predicate.accepts(row)? { push(ops, registers, row, sink) } else { Ok(()) }
        }
        Op::Probe { kind, table, build_keys, probe_keys, residual } => {
            if *kind == JoinKind::NotIn && table.has_null_key {
                return Ok(());
            }
            let (build_at, probe_at) =
                if *kind == JoinKind::Inner { (0, table.width) } else { (row.len(), 0) };
            out[probe_at..][..row.len()].copy_from_slice(row);
            let hash = join_hash(probe_keys, row)?;
            // Nothing is IN an empty set, not even NULL.
            if *kind == JoinKind::NotIn && hash.is_none() && table.index.len() > 0 {
                return Ok(());
            }
            let mut matched = false;
            'candidates: for id in hash.into_iter().flat_map(|h| table.index.candidates(h)) {
                let build_row = table.row(id);
                for (b, p) in build_keys.iter().zip(*probe_keys) {
                    if b.eval(build_row)? != p.eval(row)? {
                        continue 'candidates;
                    }
                }
                out[build_at..][..table.width].copy_from_slice(build_row);
                if let Some(residual) = residual
                    && !residual.accepts(out)?
                {
                    continue;
                }
                matched = true;
                if !matches!(kind, JoinKind::Inner | JoinKind::Left) {
                    break;
                }
                push(ops, registers, out, sink)?;
                if sink.full() {
                    break;
                }
            }
            match (kind, matched) {
                (JoinKind::Semi, true) | (JoinKind::Anti | JoinKind::NotIn, false) => {
                    push(ops, registers, row, sink)
                }
                (JoinKind::Left, false) => {
                    out[build_at..].fill(Value::Null);
                    push(ops, registers, out, sink)
                }
                _ => Ok(()),
            }
        }
    }
}
