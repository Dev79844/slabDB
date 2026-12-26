//! Bound query plans. Types are checked and columns are tuple positions.
//!
//! A plan is the seam between the front end and execution: the interpreter in
//! [`crate::exec`] reads it today, and code generation (M9) can start from
//! the same tree.

use std::cmp::Ordering;

use thiserror::Error;

pub use crate::sql::ast::{AggFunc, ArithOp, CmpOp};
use crate::value::{Value, year};

/// A run-time error in an expression. Small, because every evaluation in the
/// inner loop returns a `Result` with it.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Error)]
pub enum EvalError {
    #[error("a number is out of range")]
    Overflow,
    #[error("division by zero")]
    DivisionByZero,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr<'q> {
    /// A position in the input tuple.
    Column(usize),
    Const(Value<'q>),
    Cmp(CmpOp, Box<Expr<'q>>, Box<Expr<'q>>),
    Arith(ArithOp, Box<Expr<'q>>, Box<Expr<'q>>),
    And(Box<Expr<'q>>, Box<Expr<'q>>),
    Or(Box<Expr<'q>>, Box<Expr<'q>>),
    Not(Box<Expr<'q>>),
    Neg(Box<Expr<'q>>),
    IsNull(Box<Expr<'q>>),
    ToDouble(Box<Expr<'q>>),
    /// `%` matches any text and `_` matches one character.
    Like(Box<Expr<'q>>, Vec<u8>),
    Year(Box<Expr<'q>>),
    /// First character, counted from 0, and number of characters.
    Substring(Box<Expr<'q>>, usize, usize),
    Case(Vec<(Expr<'q>, Expr<'q>)>, Box<Expr<'q>>),
}

impl<'q> Expr<'q> {
    pub fn eval<'a>(&self, row: &[Value<'a>]) -> Result<Value<'a>, EvalError>
    where
        'q: 'a,
    {
        Ok(match self {
            Expr::Column(i) => row[*i],
            Expr::Const(v) => *v,
            Expr::Cmp(op, l, r) => {
                let (l, r) = (l.eval(row)?, r.eval(row)?);
                if l.is_null() || r.is_null() {
                    return Ok(Value::Null);
                }
                Value::Bool(match op {
                    CmpOp::Eq => l == r,
                    CmpOp::Ne => l != r,
                    CmpOp::Lt => l.cmp(&r) == Ordering::Less,
                    CmpOp::Le => l.cmp(&r) != Ordering::Greater,
                    CmpOp::Gt => l.cmp(&r) == Ordering::Greater,
                    CmpOp::Ge => l.cmp(&r) != Ordering::Less,
                })
            }
            Expr::Arith(op, l, r) => arith(*op, l.eval(row)?, r.eval(row)?)?,
            // SQL's three-valued logic: a NULL operand is "unknown".
            Expr::And(l, r) => match l.eval(row)? {
                Value::Bool(false) => Value::Bool(false),
                l => match r.eval(row)? {
                    Value::Bool(true) => l,
                    r => r_or_null(r, l),
                },
            },
            Expr::Or(l, r) => match l.eval(row)? {
                Value::Bool(true) => Value::Bool(true),
                l => match r.eval(row)? {
                    Value::Bool(false) => l,
                    r => r_or_null(r, l),
                },
            },
            Expr::Not(e) => match e.eval(row)? {
                Value::Bool(v) => Value::Bool(!v),
                v => v,
            },
            Expr::Neg(e) => match e.eval(row)? {
                Value::Int(v) => Value::Int(v.checked_neg().ok_or(EvalError::Overflow)?),
                Value::Double(v) => Value::Double(-v),
                v => v,
            },
            Expr::IsNull(e) => Value::Bool(e.eval(row)?.is_null()),
            Expr::ToDouble(e) => match e.eval(row)? {
                Value::Int(v) => Value::Double(v as f64),
                v => v,
            },
            Expr::Like(e, pattern) => match e.eval(row)? {
                Value::Text(s) => Value::Bool(like(s.as_bytes(), pattern)),
                v => v,
            },
            Expr::Year(e) => match e.eval(row)? {
                Value::Date(day) => Value::Int(year(day)),
                v => v,
            },
            Expr::Substring(e, from, count) => match e.eval(row)? {
                Value::Text(s) => Value::Text(s.substring(*from, *count)),
                v => v,
            },
            Expr::Case(branches, otherwise) => {
                for (condition, result) in branches {
                    if condition.accepts(row)? {
                        return result.eval(row);
                    }
                }
                otherwise.eval(row)?
            }
        })
    }

    /// True if the expression is true; both false and NULL reject a row.
    pub fn accepts<'a>(&self, row: &[Value<'a>]) -> Result<bool, EvalError>
    where
        'q: 'a,
    {
        Ok(matches!(self.eval(row)?, Value::Bool(true)))
    }

    /// Calls `f` on each tuple position that the expression reads.
    pub fn visit_columns(&mut self, f: &mut impl FnMut(&mut usize)) {
        match self {
            Expr::Column(i) => f(i),
            Expr::Const(_) => {}
            Expr::Cmp(_, l, r) | Expr::Arith(_, l, r) | Expr::And(l, r) | Expr::Or(l, r) => {
                l.visit_columns(f);
                r.visit_columns(f);
            }
            Expr::Not(e)
            | Expr::Neg(e)
            | Expr::IsNull(e)
            | Expr::ToDouble(e)
            | Expr::Like(e, _)
            | Expr::Year(e)
            | Expr::Substring(e, ..) => e.visit_columns(f),
            Expr::Case(branches, otherwise) => {
                for (condition, result) in branches {
                    condition.visit_columns(f);
                    result.visit_columns(f);
                }
                otherwise.visit_columns(f);
            }
        }
    }
}

/// The right operand decides an AND or OR, unless it is not decisive itself:
/// for AND, `r` is false or NULL here; for OR, true or NULL.
fn r_or_null<'a>(r: Value<'a>, l: Value<'a>) -> Value<'a> {
    match (r, l) {
        (Value::Bool(v), _) => Value::Bool(v),
        _ => Value::Null,
    }
}

/// Matches a text against a `LIKE` pattern. After a mismatch, only the last
/// `%` can take more text, so there is one place to go back to.
fn like(text: &[u8], pattern: &[u8]) -> bool {
    // Bytes of the UTF-8 character that starts at `t`.
    let character = |t: usize| {
        1 + text[t + 1..].iter().take_while(|&&b| b & 0xC0 == 0x80).count()
    };
    let (mut t, mut p) = (0, 0);
    let mut retry = None;
    while t < text.len() {
        match pattern.get(p) {
            Some(b'%') => {
                p += 1;
                retry = Some((t, p));
            }
            Some(b'_') => {
                t += character(t);
                p += 1;
            }
            Some(&b) if b == text[t] => {
                t += 1;
                p += 1;
            }
            _ => {
                let Some((from, after)) = retry else { return false };
                t = from + character(from);
                p = after;
                retry = Some((t, p));
            }
        }
    }
    pattern[p..].iter().all(|&b| b == b'%')
}

fn arith<'a>(op: ArithOp, l: Value<'a>, r: Value<'a>) -> Result<Value<'a>, EvalError> {
    use EvalError::*;
    Ok(match (l, r) {
        (Value::Null, _) | (_, Value::Null) => Value::Null,
        (Value::Double(l), Value::Double(r)) => Value::Double(match op {
            ArithOp::Add => l + r,
            ArithOp::Sub => l - r,
            ArithOp::Mul => l * r,
            ArithOp::Div if r == 0.0 => return Err(DivisionByZero),
            ArithOp::Div => l / r,
        }),
        (Value::Int(l), Value::Int(r)) => Value::Int(
            match op {
                ArithOp::Add => l.checked_add(r),
                ArithOp::Sub => l.checked_sub(r),
                ArithOp::Mul => l.checked_mul(r),
                ArithOp::Div if r == 0 => return Err(DivisionByZero),
                ArithOp::Div => l.checked_div(r),
            }
            .ok_or(Overflow)?,
        ),
        (Value::Date(l), Value::Date(r)) => Value::Int(l as i64 - r as i64),
        (Value::Date(l), Value::Int(r)) => {
            let days = match op {
                ArithOp::Add => (l as i64).checked_add(r),
                _ => (l as i64).checked_sub(r),
            };
            Value::Date(days.and_then(|d| i32::try_from(d).ok()).ok_or(Overflow)?)
        }
        _ => unreachable!("the binder checked the operand types"),
    })
}

/// `column op constant`, tested against SMAs to skip whole blocks.
#[derive(Clone, Debug)]
pub struct PruneTerm {
    /// Position in the scan's output tuple.
    pub column: usize,
    pub op: CmpOp,
    pub key: u64,
}

#[derive(Clone, Debug)]
pub struct Aggregate<'q> {
    pub func: AggFunc,
    /// `None` counts rows.
    pub arg: Option<Expr<'q>>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum JoinKind {
    /// Emits build tuple ++ probe tuple.
    Inner,
    /// Emits probe tuple ++ build tuple. A probe tuple without a match gets
    /// NULLs. A subquery that gives one value is joined in this way.
    Left,
    /// Emits the probe tuples that have a match: `EXISTS` and `IN`.
    Semi,
    /// Emits the probe tuples that have no match: `NOT EXISTS`.
    Anti,
    /// `NOT IN`: as `Anti`, but a NULL on one of the sides makes the
    /// comparison unknown, and an unknown result rejects the tuple.
    NotIn,
}

#[derive(Clone, Debug)]
pub enum Plan<'q> {
    /// Emits the given table columns of rows that pass the filter.
    Scan {
        table: String,
        columns: Vec<usize>,
        filter: Option<Expr<'q>>,
        prune: Vec<PruneTerm>,
    },
    /// No keys means that all pairs match. The residual reads the tuple that
    /// `Inner` or `Left` emits; the semi and anti joins use the layout of `Left`.
    HashJoin {
        kind: JoinKind,
        build: Box<Plan<'q>>,
        probe: Box<Plan<'q>>,
        build_keys: Vec<Expr<'q>>,
        probe_keys: Vec<Expr<'q>>,
        residual: Option<Expr<'q>>,
    },
    /// Emits group keys ++ aggregates.
    Aggregate { input: Box<Plan<'q>>, groups: Vec<Expr<'q>>, aggregates: Vec<Aggregate<'q>> },
    Filter { input: Box<Plan<'q>>, predicate: Expr<'q> },
    Project { input: Box<Plan<'q>>, exprs: Vec<Expr<'q>> },
    /// Emits the rows of `Query::with` at this position.
    With(usize),
}

/// A complete `SELECT`: a plan, and the final projection, sort and limit.
#[derive(Clone, Debug)]
pub struct Query<'q> {
    /// The named queries. Each runs once, before the plan, so all readers see
    /// the same rows. A plan reads only those before it.
    pub with: Vec<Plan<'q>>,
    pub plan: Plan<'q>,
    /// The output columns, then the sort keys.
    pub projection: Vec<Expr<'q>>,
    pub names: Vec<String>,
    /// For each sort key: true for descending.
    pub descending: Vec<bool>,
    pub limit: Option<usize>,
}
