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

#[derive(Clone, Debug)]
pub struct Select {
    /// Empty means `*`.
    pub items: Vec<SelectItem>,
    /// In join order.
    pub from: Vec<TableRef>,
    /// Conjuncts of all `ON` conditions and of `WHERE`. For inner joins there
    /// is no difference between the two.
    pub conjuncts: Vec<Expr>,
    pub group_by: Vec<Expr>,
    pub order_by: Vec<OrderItem>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct SelectItem {
    pub expr: Expr,
    pub alias: Option<String>,
}

#[derive(Clone, Debug)]
pub struct TableRef {
    pub table: String,
    pub alias: String,
}

#[derive(Clone, Debug)]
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

#[derive(Clone, Debug)]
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
    /// `None` is the `*` of `count(*)`.
    Aggregate(AggFunc, Option<Box<Expr>>),
}

impl Expr {
    /// Calls `f` on this expression and everything below it.
    pub fn walk<'e>(&'e self, f: &mut impl FnMut(&'e Expr)) {
        f(self);
        match self {
            Expr::Column { .. } | Expr::Literal(_) | Expr::Aggregate(_, None) => {}
            Expr::Cmp(_, l, r) | Expr::Arith(_, l, r) | Expr::And(l, r) | Expr::Or(l, r) => {
                l.walk(f);
                r.walk(f);
            }
            Expr::Not(e) | Expr::Neg(e) | Expr::IsNull(e) | Expr::Aggregate(_, Some(e)) => {
                e.walk(f)
            }
        }
    }

    pub fn has_aggregate(&self) -> bool {
        let mut found = false;
        self.walk(&mut |e| found |= matches!(e, Expr::Aggregate(..)));
        found
    }
}
