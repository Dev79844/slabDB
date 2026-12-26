//! The syntax tree. Names are not resolved and types are not checked.

use crate::catalog::Column;
use crate::value::Datum;

#[derive(Clone, Debug)]
pub enum Statement {
    CreateTable { name: String, columns: Vec<Column> },
    Insert { table: String, rows: Vec<Vec<Expr>> },
    Copy { table: String, path: String, delimiter: char, header: bool },
    Select(Select),
    Checkpoint,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Select {
    /// The named queries of a `WITH` clause. Only the outermost `SELECT` can
    /// have one.
    pub with: Vec<(String, Select)>,
    /// Empty means `*`.
    pub items: Vec<SelectItem>,
    /// In join order.
    pub from: Vec<TableRef>,
    /// Conjuncts of `WHERE` and of the `ON` conditions of inner joins. For
    /// inner joins there is no difference between the two.
    pub conjuncts: Vec<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderItem>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SelectItem {
    pub expr: Expr,
    pub alias: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableRef {
    pub source: TableSource,
    pub alias: String,
    /// The conjuncts of `ON` if this is the right side of a `LEFT JOIN`.
    pub left_join: Option<Vec<Expr>>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TableSource {
    /// A table, or a named query of the `WITH` clause.
    Named(String),
    Derived(Box<Select>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct OrderItem {
    pub expr: Expr,
    pub descending: bool,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AggFunc {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Column { table: Option<String>, name: String },
    Literal(Datum),
    Cmp(CmpOp, Box<Expr>, Box<Expr>),
    Arith(ArithOp, Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Neg(Box<Expr>),
    IsNull(Box<Expr>),
    /// `%` matches any text and `_` matches one character.
    Like(Box<Expr>, String),
    /// The year of a date.
    Year(Box<Expr>),
    /// First character, counted from 1, and number of characters.
    Substring(Box<Expr>, usize, usize),
    /// Conditions with their results, then the result of `ELSE`.
    Case(Vec<(Expr, Expr)>, Box<Expr>),
    /// `arg` is `None` for the `*` of `count(*)`.
    Aggregate { func: AggFunc, arg: Option<Box<Expr>>, distinct: bool },
    /// A subquery that gives one value.
    Scalar(Box<Select>),
    Exists(Box<Select>),
    InSubquery(Box<Expr>, Box<Select>),
}

impl Select {
    /// Calls `f` on each column name in the query and in all its subqueries.
    pub fn columns<'e>(&'e self, f: &mut dyn FnMut(Option<&'e str>, &'e str)) {
        let on = self.from.iter().filter_map(|t| t.left_join.as_ref()).flatten();
        self.items
            .iter()
            .map(|i| &i.expr)
            .chain(on)
            .chain(&self.conjuncts)
            .chain(&self.group_by)
            .chain(&self.having)
            .chain(self.order_by.iter().map(|o| &o.expr))
            .for_each(|e| e.columns(f));
    }
}

impl Expr {
    /// Calls `f` on each column name, also in subqueries.
    pub fn columns<'e>(&'e self, f: &mut dyn FnMut(Option<&'e str>, &'e str)) {
        self.walk(&mut |e| match e {
            Expr::Column { table, name } => f(table.as_deref(), name),
            Expr::Scalar(s) | Expr::Exists(s) | Expr::InSubquery(_, s) => s.columns(f),
            _ => {}
        });
    }

    /// Calls `f` on this expression and everything below it, but not on the
    /// expressions inside a subquery.
    pub fn walk<'e>(&'e self, f: &mut impl FnMut(&'e Expr)) {
        f(self);
        match self {
            Expr::Column { .. }
            | Expr::Literal(_)
            | Expr::Aggregate { arg: None, .. }
            | Expr::Scalar(_)
            | Expr::Exists(_) => {}
            Expr::Cmp(_, l, r) | Expr::Arith(_, l, r) | Expr::And(l, r) | Expr::Or(l, r) => {
                l.walk(f);
                r.walk(f);
            }
            Expr::Not(e)
            | Expr::Neg(e)
            | Expr::IsNull(e)
            | Expr::Like(e, _)
            | Expr::Year(e)
            | Expr::Substring(e, ..)
            | Expr::Aggregate { arg: Some(e), .. }
            | Expr::InSubquery(e, _) => e.walk(f),
            Expr::Case(branches, otherwise) => {
                for (condition, result) in branches {
                    condition.walk(f);
                    result.walk(f);
                }
                otherwise.walk(f);
            }
        }
    }

    pub fn has_aggregate(&self) -> bool {
        let mut found = false;
        self.walk(&mut |e| found |= matches!(e, Expr::Aggregate { .. }));
        found
    }
}
