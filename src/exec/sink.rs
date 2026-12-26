//! Pipeline breakers. Each worker fills its own sink without locks; when the
//! pipeline ends, the sinks are merged on one thread.
//!
//! A sink outlives the blocks that its input borrows from, so it must intern
//! the strings that it keeps. The lifetimes enforce this: `consume` takes
//! `Value<'_>`, and a sink can only store `Value<'q>`.

use crate::exec::index::HashIndex;
use crate::plan::{AggFunc, Aggregate, EvalError, Expr};
use crate::string::Bump;
use crate::value::Value;

pub trait Sink: Send {
    fn consume(&mut self, row: &[Value]) -> Result<(), EvalError>;

    /// True if more input cannot change the result.
    fn full(&self) -> bool {
        false
    }
}

const HASH_SEED: u64 = 0x51AB_D800;

/// Hashes a tuple's keys. `None` if a key is NULL, which no `=` accepts.
pub fn join_hash<'a, 'q: 'a>(
    keys: &[Expr<'q>],
    row: &[Value<'a>],
) -> Result<Option<u64>, EvalError> {
    let mut hash = HASH_SEED;
    for key in keys {
        let value = key.eval(row)?;
        if value.is_null() {
            return Ok(None);
        }
        hash = value.hash(hash);
    }
    Ok(Some(hash))
}

fn intern<'q>(bump: &mut Bump<'q>, value: Value) -> Value<'q> {
    match value {
        Value::Null => Value::Null,
        Value::Bool(v) => Value::Bool(v),
        Value::Int(v) => Value::Int(v),
        Value::Double(v) => Value::Double(v),
        Value::Date(v) => Value::Date(v),
        Value::Text(s) => Value::Text(bump.intern(s.as_bytes())),
    }
}

// --- Hash join, build side -------------------------------------------------

pub struct JoinBuild<'p, 'q> {
    keys: &'p [Expr<'q>],
    bump: Bump<'q>,
    hashes: Vec<u64>,
    values: Vec<Value<'q>>,
    has_null_key: bool,
}

impl<'p, 'q> JoinBuild<'p, 'q> {
    pub fn new(keys: &'p [Expr<'q>], bump: Bump<'q>) -> Self {
        JoinBuild { keys, bump, hashes: Vec::new(), values: Vec::new(), has_null_key: false }
    }
}

impl Sink for JoinBuild<'_, '_> {
    fn consume(&mut self, row: &[Value]) -> Result<(), EvalError> {
        if let Some(hash) = join_hash(self.keys, row)? {
            self.hashes.push(hash);
            self.values.extend(row.iter().map(|v| intern(&mut self.bump, *v)));
        } else {
            self.has_null_key = true;
        }
        Ok(())
    }
}

pub struct JoinTable<'q> {
    pub index: HashIndex,
    pub width: usize,
    /// Rows with a NULL key are not in the table, because they match nothing.
    pub has_null_key: bool,
    values: Vec<Value<'q>>,
}

impl<'q> JoinTable<'q> {
    pub fn merge(parts: Vec<JoinBuild<'_, 'q>>, width: usize) -> Self {
        let rows = parts.iter().map(|p| p.hashes.len()).sum();
        let mut index = HashIndex::with_capacity(rows);
        let mut values = Vec::with_capacity(rows * width);
        let has_null_key = parts.iter().any(|p| p.has_null_key);
        for mut part in parts {
            part.hashes.iter().for_each(|&h| _ = index.insert(h));
            values.append(&mut part.values);
        }
        JoinTable { index, width, has_null_key, values }
    }

    pub fn row(&self, id: usize) -> &[Value<'q>] {
        &self.values[id * self.width..][..self.width]
    }
}

// --- Hash aggregation ------------------------------------------------------

#[derive(Copy, Clone)]
enum State<'q> {
    Count(i64),
    /// SUM, MIN and MAX of no values are NULL.
    Sum(Value<'q>),
    Min(Value<'q>),
    Max(Value<'q>),
    Avg { sum: f64, count: i64 },
}

fn add<'q>(l: Value<'q>, r: Value) -> Result<Value<'q>, EvalError> {
    Ok(match (l, r) {
        (Value::Null, Value::Int(r)) => Value::Int(r),
        (Value::Null, Value::Double(r)) => Value::Double(r),
        (Value::Int(l), Value::Int(r)) => {
            Value::Int(l.checked_add(r).ok_or(EvalError::Overflow)?)
        }
        (Value::Double(l), Value::Double(r)) => Value::Double(l + r),
        (l, _) => l,
    })
}

impl<'q> State<'q> {
    fn new(func: AggFunc) -> Self {
        match func {
            AggFunc::Count => State::Count(0),
            AggFunc::Sum => State::Sum(Value::Null),
            AggFunc::Min => State::Min(Value::Null),
            AggFunc::Max => State::Max(Value::Null),
            AggFunc::Avg => State::Avg { sum: 0.0, count: 0 },
        }
    }

    /// Adds one value that is not NULL.
    fn update(&mut self, v: Value, bump: &mut Bump<'q>) -> Result<(), EvalError> {
        match self {
            State::Count(n) => *n += 1,
            State::Sum(sum) => *sum = add(*sum, v)?,
            State::Min(min) if min.is_null() || v < *min => *min = intern(bump, v),
            State::Max(max) if max.is_null() || v > *max => *max = intern(bump, v),
            State::Min(_) | State::Max(_) => {}
            State::Avg { sum, count } => {
                if let Value::Double(v) = v {
                    *sum += v;
                    *count += 1;
                }
            }
        }
        Ok(())
    }

    fn merge(&mut self, other: State<'q>) -> Result<(), EvalError> {
        match (self, other) {
            (State::Count(a), State::Count(b)) => *a += b,
            (State::Sum(a), State::Sum(b)) => *a = add(*a, b)?,
            // NULL is the largest value, so MIN needs no special case.
            (State::Min(a), State::Min(b)) => *a = (*a).min(b),
            (State::Max(a), State::Max(b)) if a.is_null() || (!b.is_null() && b > *a) => *a = b,
            (State::Max(_), State::Max(_)) => {}
            (State::Avg { sum, count }, State::Avg { sum: s, count: c }) => {
                *sum += s;
                *count += c;
            }
            _ => unreachable!("workers use the same aggregates"),
        }
        Ok(())
    }

    fn finish(self) -> Value<'q> {
        match self {
            State::Count(n) => Value::Int(n),
            State::Sum(v) | State::Min(v) | State::Max(v) => v,
            State::Avg { count: 0, .. } => Value::Null,
            State::Avg { sum, count } => Value::Double(sum / count as f64),
        }
    }
}

pub struct GroupTable<'p, 'q> {
    groups: &'p [Expr<'q>],
    aggregates: &'p [Aggregate<'q>],
    bump: Bump<'q>,
    index: HashIndex,
    keys: Vec<Value<'q>>,
    states: Vec<State<'q>>,
}

impl<'p, 'q> GroupTable<'p, 'q> {
    pub fn new(groups: &'p [Expr<'q>], aggregates: &'p [Aggregate<'q>], bump: Bump<'q>) -> Self {
        let (keys, states) = (Vec::new(), Vec::new());
        GroupTable { groups, aggregates, bump, index: HashIndex::default(), keys, states }
    }

    fn insert(&mut self, hash: u64) -> usize {
        self.states.extend(self.aggregates.iter().map(|a| State::new(a.func)));
        self.index.insert(hash)
    }

    fn absorb(&mut self, other: Self) -> Result<(), EvalError> {
        let (k, a) = (self.groups.len(), self.aggregates.len());
        for id in 0..other.index.len() {
            let hash = other.index.hash_of(id);
            let keys = &other.keys[id * k..][..k];
            let found = self.index.candidates(hash).find(|&c| self.keys[c * k..][..k] == *keys);
            let into = found.unwrap_or_else(|| {
                self.keys.extend_from_slice(keys);
                self.insert(hash)
            });
            for i in 0..a {
                self.states[into * a + i].merge(other.states[id * a + i])?;
            }
        }
        Ok(())
    }

    /// Merges the workers' tables into rows of keys ++ aggregates.
    pub fn merge(parts: Vec<Self>) -> Result<Vec<Value<'q>>, EvalError> {
        let mut parts = parts.into_iter();
        let mut all = parts.next().expect("a pipeline has at least one worker");
        for part in parts {
            all.absorb(part)?;
        }
        // Without GROUP BY there is one result row, also for no input.
        if all.groups.is_empty() && all.index.len() == 0 {
            all.insert(HASH_SEED);
        }
        let (k, a) = (all.groups.len(), all.aggregates.len());
        let mut rows = Vec::with_capacity(all.index.len() * (k + a));
        for id in 0..all.index.len() {
            rows.extend_from_slice(&all.keys[id * k..][..k]);
            rows.extend(all.states[id * a..][..a].iter().map(|s| s.finish()));
        }
        Ok(rows)
    }
}

impl Sink for GroupTable<'_, '_> {
    fn consume(&mut self, row: &[Value]) -> Result<(), EvalError> {
        let mut hash = HASH_SEED;
        for g in self.groups {
            hash = g.eval(row)?.hash(hash);
        }
        let k = self.groups.len();
        let mut found = None;
        'candidates: for id in self.index.candidates(hash) {
            for (g, key) in self.groups.iter().zip(&self.keys[id * k..]) {
                if g.eval(row)? != *key {
                    continue 'candidates;
                }
            }
            found = Some(id);
            break;
        }
        let id = match found {
            Some(id) => id,
            None => {
                for g in self.groups {
                    self.keys.push(intern(&mut self.bump, g.eval(row)?));
                }
                self.insert(hash)
            }
        };
        let states = &mut self.states[id * self.aggregates.len()..];
        for (state, aggregate) in states.iter_mut().zip(self.aggregates) {
            match &aggregate.arg {
                None => state.update(Value::Bool(true), &mut self.bump)?,
                Some(arg) => {
                    let v = arg.eval(row)?;
                    if !v.is_null() {
                        state.update(v, &mut self.bump)?;
                    }
                }
            }
        }
        Ok(())
    }
}

// --- Sort, limit and result ------------------------------------------------

/// Collects result rows. The sort keys are the last columns of a row.
pub struct Collect<'p, 'q> {
    descending: &'p [bool],
    limit: usize,
    bump: Bump<'q>,
    rows: Vec<Vec<Value<'q>>>,
}

impl<'p, 'q> Collect<'p, 'q> {
    pub fn new(descending: &'p [bool], limit: Option<usize>, bump: Bump<'q>) -> Self {
        Collect { descending, limit: limit.unwrap_or(usize::MAX), bump, rows: Vec::new() }
    }

    fn sort_and_cut(&mut self) {
        let keys = self.descending.len();
        self.rows.sort_unstable_by(|a, b| {
            let pairs = a[a.len() - keys..].iter().zip(&b[b.len() - keys..]);
            pairs
                .zip(self.descending)
                .map(|((a, b), &desc)| if desc { b.cmp(a) } else { a.cmp(b) })
                .find(|o| o.is_ne())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        self.rows.truncate(self.limit);
    }

    pub fn merge(parts: Vec<Self>) -> Vec<Vec<Value<'q>>> {
        let mut parts = parts.into_iter();
        let mut all = parts.next().expect("a pipeline has at least one worker");
        parts.for_each(|mut p| all.rows.append(&mut p.rows));
        all.sort_and_cut();
        all.rows
    }
}

impl Sink for Collect<'_, '_> {
    fn consume(&mut self, row: &[Value]) -> Result<(), EvalError> {
        self.rows.push(row.iter().map(|v| intern(&mut self.bump, *v)).collect());
        // Top-k: drop rows that cannot be in the result from time to time.
        if self.rows.len() >= self.limit.saturating_mul(2).saturating_add(1024) {
            self.sort_and_cut();
        }
        Ok(())
    }

    fn full(&self) -> bool {
        self.rows.len() >= self.limit && (self.descending.is_empty() || self.limit == 0)
    }
}
