//! Resolves names, checks types, and builds the plan.
//!
//! There is no optimizer before M8. The binder applies three rules only:
//! scans read only the columns that the query uses; a predicate runs as early
//! as its columns exist, in the scan if possible; and joins run in the order
//! of the `FROM` list. Each join builds its hash table on the tables so far
//! and probes with the next one, so a query should name small tables first.

use crate::catalog::{Catalog, Table};
use crate::error::{DbError, DbResult};
use crate::plan::{Aggregate, Expr, Plan, PruneTerm, Query};
use crate::sql::ast::{self, AggFunc, ArithOp, CmpOp};
use crate::string::Bump;
use crate::value::{DataType, Datum, Value};

/// `None` is the type of a bare NULL, which fits every type.
type Typed<'q> = (Expr<'q>, Option<DataType>);

struct ScopeTable<'c> {
    alias: String,
    name: String,
    table: &'c Table,
    /// Table columns that the query uses.
    used: Vec<usize>,
    /// Position of the first used column in the joined tuple.
    base: usize,
}

struct Binder<'c, 'q, 'b> {
    scope: Vec<ScopeTable<'c>>,
    bump: &'b mut Bump<'q>,
}

/// The aggregates found so far, and the group keys they are computed for.
struct Grouping<'q> {
    groups: Vec<Typed<'q>>,
    aggregates: Vec<Typed<'q>>,
    specs: Vec<Aggregate<'q>>,
}

fn error<T>(message: String) -> DbResult<T> {
    Err(DbError::Bind(message))
}

/// Binds an expression that reads no table, such as a value in an `INSERT`,
/// and evaluates it as a value of type `ty`.
pub fn constant<'q>(e: &ast::Expr, ty: DataType, bump: &mut Bump<'q>) -> DbResult<Value<'q>> {
    let (e, found) = Binder { scope: Vec::new(), bump }.expr(e)?;
    let e = match found {
        Some(DataType::BigInt) if ty == DataType::Double => Expr::ToDouble(Box::new(e)),
        Some(found) if found != ty => return error(format!("expected {ty}, found {found}")),
        _ => e,
    };
    Ok(e.eval(&[])?)
}

pub fn select<'q>(
    catalog: &Catalog,
    select: &ast::Select,
    bump: &mut Bump<'q>,
) -> DbResult<Query<'q>> {
    let mut scope: Vec<ScopeTable> = Vec::new();
    for r in &select.from {
        if scope.iter().any(|t| t.alias == r.alias) {
            return error(format!("table name \"{}\" is used more than once", r.alias));
        }
        let table = catalog.table(&r.table)?;
        let (alias, name) = (r.alias.clone(), r.table.clone());
        scope.push(ScopeTable { alias, name, table, used: Vec::new(), base: 0 });
    }
    let mut b = Binder { scope, bump };

    let mut items = select.items.clone();
    if items.is_empty() {
        for t in &b.scope {
            items.extend(t.table.columns.iter().map(|c| ast::SelectItem {
                expr: ast::Expr::Column { table: Some(t.alias.clone()), name: c.name.clone() },
                alias: None,
            }));
        }
    }
    let order_by = order_by_expressions(select, &items)?;

    // First find the columns in use, because they define the tuple layout.
    let expressions = items
        .iter()
        .map(|i| &i.expr)
        .chain(&order_by)
        .chain(&select.conjuncts)
        .chain(&select.group_by);
    let mut columns = Vec::new();
    for e in expressions {
        e.walk(&mut |e| {
            if let ast::Expr::Column { table, name } = e {
                columns.push((table, name));
            }
        });
    }
    for (table, name) in columns {
        let (t, c) = b.resolve(table.as_deref(), name)?;
        if !b.scope[t].used.contains(&c) {
            b.scope[t].used.push(c);
        }
    }
    let mut base = 0;
    for t in &mut b.scope {
        t.base = base;
        base += t.used.len();
    }

    let mut plan = b.joins(&select.conjuncts)?;

    let mut grouping = None;
    let mut outputs = items.iter().map(|i| &i.expr).chain(&order_by);
    if !select.group_by.is_empty() || outputs.any(|e| e.has_aggregate()) {
        let groups = select.group_by.iter().map(|e| b.expr(e)).collect::<DbResult<_>>()?;
        grouping = Some(Grouping { groups, aggregates: Vec::new(), specs: Vec::new() });
    }
    let mut projection = Vec::new();
    for e in items.iter().map(|i| &i.expr).chain(&order_by) {
        projection.push(match &mut grouping {
            Some(g) => b.grouped_expr(e, g)?.0,
            None => b.expr(e)?.0,
        });
    }
    if let Some(g) = grouping {
        plan = Plan::Aggregate {
            input: Box::new(plan),
            groups: g.groups.into_iter().map(|(e, _)| e).collect(),
            aggregates: g.specs,
        };
    }

    Ok(Query {
        plan,
        projection,
        names: items.iter().map(output_name).collect(),
        descending: select.order_by.iter().map(|o| o.descending).collect(),
        limit: select.limit,
    })
}

/// `ORDER BY` can also name an output column, by alias or by number.
fn order_by_expressions(
    select: &ast::Select,
    items: &[ast::SelectItem],
) -> DbResult<Vec<ast::Expr>> {
    let resolve = |o: &ast::OrderItem| match &o.expr {
        ast::Expr::Literal(Datum::Int(n)) => usize::try_from(*n)
            .ok()
            .and_then(|n| items.get(n.checked_sub(1)?))
            .map(|i| i.expr.clone())
            .ok_or_else(|| DbError::Bind(format!("ORDER BY position {n} does not exist"))),
        ast::Expr::Column { table: None, name } => {
            let aliased = items.iter().find(|i| i.alias.as_ref() == Some(name));
            Ok(aliased.map_or(&o.expr, |i| &i.expr).clone())
        }
        e => Ok(e.clone()),
    };
    select.order_by.iter().map(resolve).collect()
}

fn output_name(item: &ast::SelectItem) -> String {
    match (&item.alias, &item.expr) {
        (Some(alias), _) => alias.clone(),
        (None, ast::Expr::Column { name, .. }) => name.clone(),
        (None, ast::Expr::Aggregate(func, _)) => format!("{func:?}").to_lowercase(),
        _ => "?column?".into(),
    }
}

fn conjunction<'q>(conjuncts: Vec<Expr<'q>>) -> Option<Expr<'q>> {
    conjuncts.into_iter().reduce(|l, r| Expr::And(Box::new(l), Box::new(r)))
}

impl<'q> Binder<'_, 'q, '_> {
    fn resolve(&self, table: Option<&str>, name: &str) -> DbResult<(usize, usize)> {
        let mut found = None;
        for (t, entry) in self.scope.iter().enumerate() {
            if table.is_some_and(|table| table != entry.alias) {
                continue;
            }
            if let Some(c) = entry.table.columns.iter().position(|c| c.name == name)
                && found.replace((t, c)).is_some()
            {
                return error(format!("column \"{name}\" is ambiguous"));
            }
        }
        let full = table.map_or(name.to_string(), |t| format!("{t}.{name}"));
        found.ok_or_else(|| DbError::Bind(format!("column \"{full}\" does not exist")))
    }

    /// The first and last table that an expression reads.
    fn table_span(&self, e: &mut Expr<'q>) -> Option<(usize, usize)> {
        let mut span: Option<(usize, usize)> = None;
        e.visit_columns(&mut |&mut i| {
            // Tables without used columns share their base with the next one.
            let t = self.scope.iter().rposition(|t| t.base <= i && !t.used.is_empty()).unwrap();
            let (lo, hi) = span.unwrap_or((t, t));
            span = Some((lo.min(t), hi.max(t)));
        });
        span
    }

    /// Builds the left-deep join tree and places each conjunct in it.
    fn joins(&mut self, conjuncts: &[ast::Expr]) -> DbResult<Plan<'q>> {
        // Per table: conjuncts on it alone, and conjuncts that it completes.
        let mut local: Vec<Vec<Expr>> = vec![Vec::new(); self.scope.len()];
        let mut joining: Vec<Vec<Expr>> = vec![Vec::new(); self.scope.len()];
        for c in conjuncts {
            let (mut e, ty) = self.expr(c)?;
            expect_type(ty, DataType::Bool, "a condition")?;
            match self.table_span(&mut e) {
                None => local[0].push(e),
                Some((lo, hi)) if lo == hi => {
                    let base = self.scope[hi].base;
                    e.visit_columns(&mut |i| *i -= base);
                    local[hi].push(e);
                }
                Some((_, hi)) => joining[hi].push(e),
            }
        }

        let mut plan: Option<Plan> = None;
        for (t, (local, joining)) in local.into_iter().zip(joining).enumerate() {
            let scan = Plan::Scan {
                table: self.scope[t].name.clone(),
                columns: self.scope[t].used.clone(),
                prune: local.iter().filter_map(prune_term).collect(),
                filter: conjunction(local),
            };
            let Some(build) = plan else {
                plan = Some(scan);
                continue;
            };
            let base = self.scope[t].base;
            let (mut build_keys, mut probe_keys) = (Vec::new(), Vec::new());
            let mut residual = Vec::new();
            for e in joining {
                match e {
                    Expr::Cmp(CmpOp::Eq, mut l, mut r) => {
                        let sides = (self.table_span(&mut l), self.table_span(&mut r));
                        let (build, mut probe) = match sides {
                            (Some((_, hi)), Some((lo, _))) if hi < t && lo == t => (l, r),
                            (Some((lo, _)), Some((_, hi))) if hi < t && lo == t => (r, l),
                            _ => {
                                residual.push(Expr::Cmp(CmpOp::Eq, l, r));
                                continue;
                            }
                        };
                        probe.visit_columns(&mut |i| *i -= base);
                        build_keys.push(*build);
                        probe_keys.push(*probe);
                    }
                    e => residual.push(e),
                }
            }
            plan = Some(Plan::HashJoin {
                build: Box::new(build),
                probe: Box::new(scan),
                build_keys,
                probe_keys,
                residual: conjunction(residual),
            });
        }
        Ok(plan.expect("FROM names at least one table"))
    }

    /// Binds an expression over the joined tuple.
    fn expr(&mut self, e: &ast::Expr) -> DbResult<Typed<'q>> {
        match e {
            ast::Expr::Column { table, name } => {
                let (t, c) = self.resolve(table.as_deref(), name)?;
                let t = &self.scope[t];
                let slot = t.used.iter().position(|&u| u == c).expect("collected before");
                Ok((Expr::Column(t.base + slot), Some(t.table.columns[c].ty)))
            }
            ast::Expr::Literal(d) => Ok(self.literal(d)),
            ast::Expr::Aggregate(..) => {
                error("an aggregate function is not permitted here".into())
            }
            _ => self.operator(e, &mut |b, e| b.expr(e)),
        }
    }

    /// Binds an expression over the output of the aggregation.
    fn grouped_expr(&mut self, e: &ast::Expr, g: &mut Grouping<'q>) -> DbResult<Typed<'q>> {
        if let ast::Expr::Aggregate(func, arg) = e {
            return self.aggregate(*func, arg.as_deref(), g);
        }
        if let ast::Expr::Literal(d) = e {
            return Ok(self.literal(d));
        }
        if !e.has_aggregate() {
            let bound = self.expr(e)?;
            if let Some(i) = g.groups.iter().position(|k| *k == bound) {
                return Ok((Expr::Column(i), bound.1));
            }
        }
        if let ast::Expr::Column { name, .. } = e {
            return error(format!(
                "column \"{name}\" must be in GROUP BY or in an aggregate function"
            ));
        }
        self.operator(e, &mut |b, e| b.grouped_expr(e, g))
    }

    fn aggregate(
        &mut self,
        func: AggFunc,
        arg: Option<&ast::Expr>,
        g: &mut Grouping<'q>,
    ) -> DbResult<Typed<'q>> {
        let mut arg = arg.map(|a| self.expr(a)).transpose()?;
        let ty = match (func, &mut arg) {
            (AggFunc::Count, _) => Some(DataType::BigInt),
            (AggFunc::Min | AggFunc::Max, Some((_, ty))) => *ty,
            (AggFunc::Sum | AggFunc::Avg, Some((e, ty))) => {
                if !matches!(ty, None | Some(DataType::BigInt | DataType::Double)) {
                    return error(format!("{func:?} needs a number").to_lowercase());
                }
                if func == AggFunc::Avg && *ty == Some(DataType::BigInt) {
                    *e = Expr::ToDouble(Box::new(e.clone()));
                }
                if func == AggFunc::Avg { Some(DataType::Double) } else { *ty }
            }
            (_, None) => unreachable!("the parser permits only count(*)"),
        };
        let arg = arg.map(|(e, _)| e);
        // Compute equal aggregates once.
        let known = g.specs.iter().position(|s| s.func == func && s.arg == arg);
        let at = known.unwrap_or_else(|| {
            g.specs.push(Aggregate { func, arg });
            g.aggregates.push((Expr::Column(g.groups.len() + g.specs.len() - 1), ty));
            g.specs.len() - 1
        });
        Ok(g.aggregates[at].clone())
    }

    fn literal(&mut self, d: &Datum) -> Typed<'q> {
        let (value, ty) = match d {
            Datum::Null => (Value::Null, None),
            Datum::Bool(v) => (Value::Bool(*v), Some(DataType::Bool)),
            Datum::Int(v) => (Value::Int(*v), Some(DataType::BigInt)),
            Datum::Double(v) => (Value::Double(*v), Some(DataType::Double)),
            Datum::Date(v) => (Value::Date(*v), Some(DataType::Date)),
            Datum::Text(s) => {
                (Value::Text(self.bump.intern(s.as_bytes())), Some(DataType::Text))
            }
        };
        (Expr::Const(value), ty)
    }

    /// Binds an operator; `bind` binds its operands.
    fn operator(
        &mut self,
        e: &ast::Expr,
        bind: &mut dyn FnMut(&mut Self, &ast::Expr) -> DbResult<Typed<'q>>,
    ) -> DbResult<Typed<'q>> {
        let (bound, ty) = match e {
            ast::Expr::Cmp(op, l, r) => {
                let (l, r, _) = same_type(bind(self, l)?, bind(self, r)?, "compare")?;
                (Expr::Cmp(*op, l, r), Some(DataType::Bool))
            }
            ast::Expr::Arith(op, l, r) => {
                let (l, r) = (bind(self, l)?, bind(self, r)?);
                match (op, l.1, r.1) {
                    (ArithOp::Add | ArithOp::Sub, Some(DataType::Date), Some(DataType::BigInt)) => {
                        (Expr::Arith(*op, Box::new(l.0), Box::new(r.0)), Some(DataType::Date))
                    }
                    (ArithOp::Sub, Some(DataType::Date), Some(DataType::Date)) => {
                        (Expr::Arith(*op, Box::new(l.0), Box::new(r.0)), Some(DataType::BigInt))
                    }
                    _ => {
                        let (l, r, ty) = same_type(l, r, "calculate with")?;
                        if !matches!(ty, None | Some(DataType::BigInt | DataType::Double)) {
                            return error("this arithmetic needs numbers".into());
                        }
                        (Expr::Arith(*op, l, r), ty)
                    }
                }
            }
            ast::Expr::And(l, r) | ast::Expr::Or(l, r) => {
                let (l, lt) = bind(self, l)?;
                let (r, rt) = bind(self, r)?;
                expect_type(lt, DataType::Bool, "AND and OR")?;
                expect_type(rt, DataType::Bool, "AND and OR")?;
                let make = if matches!(e, ast::Expr::And(..)) { Expr::And } else { Expr::Or };
                (make(Box::new(l), Box::new(r)), Some(DataType::Bool))
            }
            ast::Expr::Not(e) => {
                let (e, ty) = bind(self, e)?;
                expect_type(ty, DataType::Bool, "NOT")?;
                (Expr::Not(Box::new(e)), Some(DataType::Bool))
            }
            ast::Expr::Neg(e) => {
                let (e, ty) = bind(self, e)?;
                if !matches!(ty, None | Some(DataType::BigInt | DataType::Double)) {
                    return error("\"-\" needs a number".into());
                }
                (Expr::Neg(Box::new(e)), ty)
            }
            ast::Expr::IsNull(e) => {
                (Expr::IsNull(Box::new(bind(self, e)?.0)), Some(DataType::Bool))
            }
            ast::Expr::Column { .. } | ast::Expr::Literal(_) | ast::Expr::Aggregate(..) => {
                unreachable!("handled by the caller")
            }
        };
        Ok((fold(bound), ty))
    }
}

/// Evaluates an operator on constants now. An error, such as a division by
/// zero, stays in the plan, because the expression may never run.
fn fold(e: Expr) -> Expr {
    let is_const = |e: &Expr| matches!(e, Expr::Const(_));
    let constant = match &e {
        Expr::Column(_) | Expr::Const(_) => false,
        Expr::Cmp(_, l, r) | Expr::Arith(_, l, r) | Expr::And(l, r) | Expr::Or(l, r) => {
            is_const(l) && is_const(r)
        }
        Expr::Not(e) | Expr::Neg(e) | Expr::IsNull(e) | Expr::ToDouble(e) => is_const(e),
    };
    if constant && let Ok(v) = e.eval(&[]) { Expr::Const(v) } else { e }
}

fn expect_type(found: Option<DataType>, wanted: DataType, what: &str) -> DbResult<()> {
    match found {
        Some(found) if found != wanted => error(format!("{what} needs {wanted}, found {found}")),
        _ => Ok(()),
    }
}

type Pair<'q> = (Box<Expr<'q>>, Box<Expr<'q>>, Option<DataType>);

/// Gives both operands one type; BIGINT becomes DOUBLE if the other is.
fn same_type<'q>(l: Typed<'q>, r: Typed<'q>, verb: &str) -> DbResult<Pair<'q>> {
    let widen = |e| Box::new(fold(Expr::ToDouble(Box::new(e))));
    match (l.1, r.1) {
        (Some(DataType::BigInt), Some(DataType::Double)) => Ok((widen(l.0), Box::new(r.0), r.1)),
        (Some(DataType::Double), Some(DataType::BigInt)) => Ok((Box::new(l.0), widen(r.0), l.1)),
        (Some(a), Some(b)) if a != b => error(format!("cannot {verb} {a} and {b}")),
        (a, b) => Ok((Box::new(l.0), Box::new(r.0), a.or(b))),
    }
}

/// Recognises `column op constant` and `constant op column`.
fn prune_term(e: &Expr) -> Option<PruneTerm> {
    let Expr::Cmp(op, l, r) = e else { return None };
    let (column, value, op) = match (&**l, &**r) {
        (Expr::Column(c), Expr::Const(v)) => (*c, v, *op),
        (Expr::Const(v), Expr::Column(c)) => {
            let mirrored = match op {
                CmpOp::Lt => CmpOp::Gt,
                CmpOp::Le => CmpOp::Ge,
                CmpOp::Gt => CmpOp::Lt,
                CmpOp::Ge => CmpOp::Le,
                op => *op,
            };
            (*c, v, mirrored)
        }
        _ => return None,
    };
    Some(PruneTerm { column, op, key: value.order_key()? })
}
