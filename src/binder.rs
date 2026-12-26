//! Resolves names, checks types, and builds the plan.
//!
//! There is no optimizer before M8. The binder applies three rules only:
//! scans read only the columns that the query uses; a predicate runs as early
//! as its columns exist, in the scan if possible; and joins run in the order
//! of the `FROM` list. Each join builds its hash table on the tables so far
//! and probes with the next one, so a query should name small tables first.
//!
//! No subquery runs once per outer row: each becomes a join, in the spirit of
//! Neumann & Kemper, "Unnesting Arbitrary Queries" (BTW 2015). `EXISTS` and
//! `IN` are semi joins, and their negations are anti joins. An aggregate that
//! depends on the outer row is grouped by the columns that connect it to that
//! row, and then joined on them. Deviation: this covers conditions between a
//! subquery and the query directly around it, not arbitrary nesting, which is
//! the task of M8.

use crate::catalog::Catalog;
use crate::error::{DbError, DbResult};
use crate::plan::{Aggregate, Expr, JoinKind, Plan, PruneTerm, Query};
use crate::sql::ast::{self, AggFunc, ArithOp, CmpOp, TableSource};
use crate::string::Bump;
use crate::value::{DataType, Datum, Value};

/// `None` is the type of a bare NULL, which fits every type.
type Typed<'q> = (Expr<'q>, Option<DataType>);

/// Name and type of each output column.
type Columns = Vec<(String, Option<DataType>)>;

/// Tuple positions from here on are not final. They are positions in the
/// tuple of the query around the subquery that is being bound.
const OUTER: usize = 1 << 62;
/// Positions from here to `OUTER` are in the output of the scalar subqueries
/// that wait in `Binder::scalars`.
const SCALAR: usize = 1 << 61;

/// What a table name can refer to.
#[derive(Copy, Clone)]
struct Tables<'c> {
    catalog: &'c Catalog,
    with: &'c [(String, Columns)],
}

struct ScopeTable<'q> {
    alias: String,
    columns: Columns,
    source: Source<'q>,
    /// Columns that the query uses.
    used: Vec<usize>,
    /// Position of the first used column in the joined tuple.
    base: usize,
    /// The `ON` conjuncts, if this is the right side of a `LEFT JOIN`.
    left_join: Option<Vec<ast::Expr>>,
}

enum Source<'q> {
    Table(String),
    /// A subquery. All its columns count as used.
    Plan(Plan<'q>),
}

struct Binder<'c, 'q, 'b> {
    /// `None` if subqueries are not permitted.
    tables: Option<Tables<'c>>,
    scope: Vec<ScopeTable<'q>>,
    /// The tables of the query around this one, if this one can read them.
    outer: Option<&'c [ScopeTable<'q>]>,
    /// Only `WHERE` can read outer columns or contain correlated subqueries.
    in_where: bool,
    /// True if a grouped query depends on the outer row.
    correlated: bool,
    /// Scalar subqueries that are bound but not yet joined.
    scalars: Vec<Body<'q>>,
    bump: &'b mut Bump<'q>,
}

/// A bound `SELECT` without its final projection.
struct Body<'q> {
    plan: Plan<'q>,
    /// Width of the tuple that the plan emits.
    width: usize,
    /// Conditions between the plan's tuple and the outer tuple.
    correlated: Vec<Expr<'q>>,
    /// The output columns, then the sort keys.
    projection: Vec<Typed<'q>>,
    names: Vec<String>,
}

/// A condition of `WHERE` that needs a join with a subquery.
enum SubqueryCondition<'q> {
    /// Keeps or rejects a row by its matches. The key belongs to `IN`: the
    /// outer side, then the inner side.
    Match { kind: JoinKind, body: Box<Body<'q>>, key: Option<(Expr<'q>, Expr<'q>)> },
    /// Compares with the results of scalar subqueries.
    Compare { scalars: Vec<Body<'q>>, predicate: Expr<'q> },
}

/// The aggregates found so far, and the group keys they are computed for.
struct Grouping<'q> {
    groups: Vec<Typed<'q>>,
    aggregates: Vec<Typed<'q>>,
    specs: Vec<Aggregate<'q>>,
    /// For each aggregate: true for `DISTINCT`.
    distinct: Vec<bool>,
}

fn error<T>(message: String) -> DbResult<T> {
    Err(DbError::Bind(message))
}

/// Binds an expression that reads no table, such as a value in an `INSERT`,
/// and evaluates it as a value of type `ty`.
pub fn constant<'q>(e: &ast::Expr, ty: DataType, bump: &mut Bump<'q>) -> DbResult<Value<'q>> {
    let (e, found) = Binder::new(None, None, bump).expr(e)?;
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
    let (mut with, mut plans) = (Vec::new(), Vec::new());
    for (name, select) in &select.with {
        let (plan, columns) = relation(Tables { catalog, with: &with }, select, bump)?;
        plans.push(plan);
        with.push((name.clone(), columns));
    }
    let body = body(Tables { catalog, with: &with }, select, None, bump)?;
    Ok(Query {
        with: plans,
        plan: body.plan,
        projection: body.projection.into_iter().map(|(e, _)| e).collect(),
        names: body.names,
        descending: select.order_by.iter().map(|o| o.descending).collect(),
        limit: select.limit,
    })
}

/// Binds a subquery whose rows are read like those of a table.
fn relation<'q>(
    tables: Tables,
    select: &ast::Select,
    bump: &mut Bump<'q>,
) -> DbResult<(Plan<'q>, Columns)> {
    let body = subquery(tables, select, None, bump)?;
    for (i, name) in body.names.iter().enumerate() {
        if body.names[..i].contains(name) {
            return error(format!("the subquery has more than one column \"{name}\""));
        }
    }
    let (exprs, types): (Vec<_>, Vec<_>) = body.projection.into_iter().unzip();
    let plan = Plan::Project { input: Box::new(body.plan), exprs };
    Ok((plan, body.names.into_iter().zip(types).collect()))
}

fn subquery<'q>(
    tables: Tables,
    select: &ast::Select,
    outer: Option<&[ScopeTable<'q>]>,
    bump: &mut Bump<'q>,
) -> DbResult<Body<'q>> {
    if !select.order_by.is_empty() || select.limit.is_some() {
        return error("a subquery cannot have ORDER BY or LIMIT".into());
    }
    body(tables, select, outer, bump)
}

fn body<'q>(
    tables: Tables,
    select: &ast::Select,
    outer: Option<&[ScopeTable<'q>]>,
    bump: &mut Bump<'q>,
) -> DbResult<Body<'q>> {
    let mut b = Binder::new(Some(tables), outer, bump);
    for r in &select.from {
        b.add_table(tables, r)?;
    }

    let mut items = select.items.clone();
    if items.is_empty() {
        for t in &b.scope {
            items.extend(t.columns.iter().map(|(name, _)| ast::SelectItem {
                expr: ast::Expr::Column { table: Some(t.alias.clone()), name: name.clone() },
                alias: None,
            }));
        }
    }
    let order_by = order_by_expressions(select, &items)?;

    // First find the columns in use, because they define the tuple layout.
    // A name in a subquery can belong to a table there, and then a column is
    // read here without need. A wrong name is reported when it is bound.
    let mut mark = |table: Option<&str>, name: &str| {
        if let Ok(Some((t, c))) = find(&b.scope, table, name)
            && !b.scope[t].used.contains(&c)
        {
            b.scope[t].used.push(c);
        }
    };
    items.iter().for_each(|i| i.expr.columns(&mut mark));
    select.columns(&mut mark);
    let mut width = 0;
    for t in &mut b.scope {
        t.base = width;
        width += t.used.len();
    }

    let (mut plan, mut correlated) = b.joins(&select.conjuncts)?;

    let outputs = || items.iter().map(|i| &i.expr).chain(&order_by);
    let mut grouping = None;
    if !select.group_by.is_empty()
        || select.having.is_some()
        || outputs().any(|e| e.has_aggregate())
    {
        let mut groups = select.group_by.iter().map(|e| b.expr(e)).collect::<DbResult<Vec<_>>>()?;
        if !b.scalars.is_empty() {
            return error("a subquery is not permitted in GROUP BY".into());
        }
        if !correlated.is_empty() {
            if !groups.is_empty() || select.having.is_some() {
                return error("a subquery with GROUP BY or HAVING cannot use outer columns".into());
            }
            // One group per outer key, instead of one run per outer row.
            b.correlated = true;
            for e in &mut correlated {
                let Ok((mut outer, inner)) = key_sides(e.clone()) else {
                    return error(
                        "an aggregate subquery can use outer columns only as `inner = outer`".into(),
                    );
                };
                // The join with the outer tuple comes later.
                outer.visit_columns(&mut |i| *i += OUTER);
                let key = Expr::Column(groups.len());
                *e = Expr::Cmp(CmpOp::Eq, Box::new(outer), Box::new(key));
                groups.push((inner, None));
            }
        }
        let (aggregates, specs, distinct) = Default::default();
        grouping = Some(Grouping { groups, aggregates, specs, distinct });
    }
    let mut output = |b: &mut Binder<'_, 'q, '_>, e| match &mut grouping {
        Some(g) => b.grouped_expr(e, g),
        None => b.expr(e),
    };
    let mut projection = outputs().map(|e| output(&mut b, e)).collect::<DbResult<Vec<_>>>()?;
    let mut having = select.having.as_ref().map(|e| output(&mut b, e)).transpose()?;
    if let Some(g) = grouping {
        (plan, width) = g.plan(plan)?;
    }

    // Subqueries in HAVING and in the output columns.
    let joined = std::mem::take(&mut b.scalars);
    let settle = |e: &mut Expr| settle_scalars(e, width);
    projection.iter_mut().for_each(|(e, _)| settle(e));
    having.iter_mut().for_each(|(e, _)| settle(e));
    (plan, width) = join_scalars(plan, width, joined);
    if let Some((predicate, ty)) = having {
        expect_type(ty, DataType::Bool, "HAVING")?;
        plan = Plan::Filter { input: Box::new(plan), predicate };
    }
    Ok(Body { plan, width, correlated, projection, names: items.iter().map(output_name).collect() })
}

impl<'q> Grouping<'q> {
    /// The aggregation and the width of its output.
    fn plan(mut self, input: Plan<'q>) -> DbResult<(Plan<'q>, usize)> {
        if self.groups.is_empty() && self.specs.is_empty() {
            // `HAVING true` alone: a tuple needs at least one value.
            self.specs.push(Aggregate { func: AggFunc::Count, arg: None });
        }
        let mut input = Box::new(input);
        let mut groups: Vec<_> = self.groups.into_iter().map(|(e, _)| e).collect();
        let width = groups.len() + self.specs.len();
        if self.distinct.contains(&true) {
            // Remove duplicates with a first aggregation that has the
            // argument as one more group key.
            let arg = self.specs[0].arg.clone();
            if self.distinct.contains(&false) || self.specs.iter().any(|s| s.arg != arg) {
                return error(
                    "DISTINCT aggregates cannot be used with other aggregates or arguments".into(),
                );
            }
            let keys = groups.len();
            groups.extend(arg);
            input = Box::new(Plan::Aggregate { input, groups, aggregates: Vec::new() });
            groups = (0..keys).map(Expr::Column).collect();
            self.specs.iter_mut().for_each(|s| s.arg = Some(Expr::Column(keys)));
        }
        Ok((Plan::Aggregate { input, groups, aggregates: self.specs }, width))
    }
}

/// Finds a column: its table, and its number in the table.
fn find(
    scope: &[ScopeTable],
    table: Option<&str>,
    name: &str,
) -> DbResult<Option<(usize, usize)>> {
    let mut found = None;
    for (t, entry) in scope.iter().enumerate() {
        if table.is_some_and(|table| table != entry.alias) {
            continue;
        }
        if let Some(c) = entry.columns.iter().position(|(c, _)| c == name)
            && found.replace((t, c)).is_some()
        {
            return error(format!("column \"{name}\" is ambiguous"));
        }
    }
    Ok(found)
}

fn any_column(e: &mut Expr, test: impl Fn(usize) -> bool) -> bool {
    let mut found = false;
    e.visit_columns(&mut |i| found |= test(*i));
    found
}

/// Splits `outer = inner`, in any order, into a pair of join keys, with final
/// positions. Gives the expression back if it is something else.
fn key_sides<'q>(e: Expr<'q>) -> Result<(Expr<'q>, Expr<'q>), Expr<'q>> {
    let Expr::Cmp(CmpOp::Eq, mut l, mut r) = e else { return Err(e) };
    let is_outer = |i| i >= OUTER;
    let is_inner = |i| i < OUTER;
    let (mut outer, inner) = if !any_column(&mut l, is_inner) && !any_column(&mut r, is_outer) {
        (l, r)
    } else if !any_column(&mut r, is_inner) && !any_column(&mut l, is_outer) {
        (r, l)
    } else {
        return Err(Expr::Cmp(CmpOp::Eq, l, r));
    };
    outer.visit_columns(&mut |i| *i -= OUTER);
    Ok((*outer, *inner))
}

/// Joins `probe`, which emits `width` columns, with an inner plan. In the
/// conditions, the columns of `probe` are the outer columns.
fn join_inner<'q>(
    kind: JoinKind,
    probe: Plan<'q>,
    width: usize,
    build: Plan<'q>,
    conditions: Vec<Expr<'q>>,
    key: Option<(Expr<'q>, Expr<'q>)>,
) -> Plan<'q> {
    let (mut probe_keys, mut build_keys): (Vec<_>, Vec<_>) = key.into_iter().unzip();
    let mut residual = Vec::new();
    for e in conditions {
        match key_sides(e) {
            Ok((outer, inner)) => {
                probe_keys.push(outer);
                build_keys.push(inner);
            }
            Err(mut e) => {
                e.visit_columns(&mut |i| *i = if *i >= OUTER { *i - OUTER } else { *i + width });
                residual.push(e);
            }
        }
    }
    let residual = conjunction(residual);
    let (build, probe) = (Box::new(build), Box::new(probe));
    Plan::HashJoin { kind, build, probe, build_keys, probe_keys, residual }
}

/// Appends the output of scalar subqueries to each tuple.
fn join_scalars<'q>(
    mut plan: Plan<'q>,
    mut width: usize,
    scalars: Vec<Body<'q>>,
) -> (Plan<'q>, usize) {
    for s in scalars {
        plan = join_inner(JoinKind::Left, plan, width, s.plan, s.correlated, None);
        width += s.width;
    }
    (plan, width)
}

/// Gives scalar subqueries their final positions, after `width` columns.
fn settle_scalars(e: &mut Expr, width: usize) {
    e.visit_columns(&mut |i| {
        if (SCALAR..OUTER).contains(i) {
            *i = *i - SCALAR + width;
        }
    });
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
        (None, ast::Expr::Aggregate { func, .. }) => format!("{func:?}").to_lowercase(),
        _ => "?column?".into(),
    }
}

fn conjunction<'q>(conjuncts: Vec<Expr<'q>>) -> Option<Expr<'q>> {
    conjuncts.into_iter().reduce(|l, r| Expr::And(Box::new(l), Box::new(r)))
}

impl<'c, 'q, 'b> Binder<'c, 'q, 'b> {
    fn new(
        tables: Option<Tables<'c>>,
        outer: Option<&'c [ScopeTable<'q>]>,
        bump: &'b mut Bump<'q>,
    ) -> Self {
        let (scope, scalars) = Default::default();
        Binder { tables, scope, outer, in_where: false, correlated: false, scalars, bump }
    }

    fn add_table(&mut self, tables: Tables, r: &ast::TableRef) -> DbResult<()> {
        if self.scope.iter().any(|t| t.alias == r.alias) {
            return error(format!("table name \"{}\" is used more than once", r.alias));
        }
        let (source, columns) = match &r.source {
            TableSource::Derived(select) => {
                let (plan, columns) = relation(tables, select, self.bump)?;
                (Source::Plan(plan), columns)
            }
            TableSource::Named(name) => {
                if let Some(i) = tables.with.iter().rposition(|(n, _)| n == name) {
                    (Source::Plan(Plan::With(i)), tables.with[i].1.clone())
                } else {
                    let columns = &tables.catalog.table(name)?.columns;
                    let columns = columns.iter().map(|c| (c.name.clone(), Some(c.ty))).collect();
                    (Source::Table(name.clone()), columns)
                }
            }
        };
        let used = match source {
            Source::Table(_) => Vec::new(),
            Source::Plan(_) => (0..columns.len()).collect(),
        };
        let (alias, left_join) = (r.alias.clone(), r.left_join.clone());
        self.scope.push(ScopeTable { alias, columns, source, used, base: 0, left_join });
        Ok(())
    }

    /// The first and last table of this query that an expression reads.
    fn table_span(&self, e: &mut Expr<'q>) -> Option<(usize, usize)> {
        let mut span: Option<(usize, usize)> = None;
        e.visit_columns(&mut |&mut i| {
            if i >= SCALAR {
                return;
            }
            // Tables without used columns share their base with the next one.
            let t = self.scope.iter().rposition(|t| t.base <= i && !t.used.is_empty()).unwrap();
            let (lo, hi) = span.unwrap_or((t, t));
            span = Some((lo.min(t), hi.max(t)));
        });
        span
    }

    /// The first position in the join order where a subquery condition has
    /// all its columns.
    fn last_table(&self, condition: &mut SubqueryCondition<'q>) -> usize {
        let mut last = 0;
        let mut include = |e: &mut Expr<'q>| {
            last = last.max(self.table_span(e).map_or(0, |(_, hi)| hi));
        };
        let mut include_outer = |body: &Body<'q>| {
            for e in &body.correlated {
                // The subquery's own columns are not relevant here.
                e.clone().visit_columns(&mut |i| {
                    if *i >= OUTER {
                        include(&mut Expr::Column(*i - OUTER));
                    }
                });
            }
        };
        match condition {
            SubqueryCondition::Match { body, key, .. } => {
                include_outer(body);
                key.iter_mut().for_each(|(outer, _)| include(outer));
            }
            SubqueryCondition::Compare { scalars, predicate } => {
                scalars.iter().for_each(include_outer);
                include(predicate);
            }
        }
        last
    }

    /// Recognises a conjunct of `WHERE` that is `[NOT] EXISTS (...)` or
    /// `x [NOT] IN (SELECT ...)`.
    fn match_condition(&mut self, e: &ast::Expr) -> DbResult<Option<SubqueryCondition<'q>>> {
        let (negated, e) = match e {
            ast::Expr::Not(e) => (true, &**e),
            e => (false, e),
        };
        let tables = self.tables.expect("a query has tables");
        Ok(Some(match e {
            ast::Expr::Exists(select) => {
                if select.group_by.is_empty() && select.items.iter().any(|i| i.expr.has_aggregate())
                {
                    return error("EXISTS needs a subquery without aggregates".into());
                }
                // Only the existence of a row counts, so read no columns.
                let one = ast::Expr::Literal(Datum::Int(1));
                let items = vec![ast::SelectItem { expr: one, alias: None }];
                let select = ast::Select { items, ..(**select).clone() };
                let body = subquery(tables, &select, Some(&self.scope), self.bump)?;
                let kind = if negated { JoinKind::Anti } else { JoinKind::Semi };
                SubqueryCondition::Match { kind, body: Box::new(body), key: None }
            }
            ast::Expr::InSubquery(x, select) => {
                let x = self.expr(x)?;
                let body = subquery(tables, select, Some(&self.scope), self.bump)?;
                let [value] = &body.projection[..] else {
                    return error("a subquery after IN must have one column".into());
                };
                let grouped = select.items.iter().any(|i| i.expr.has_aggregate());
                if !body.correlated.is_empty() && (negated || grouped) {
                    return error(
                        "NOT IN, and IN with an aggregate, need a subquery without outer columns"
                            .into(),
                    );
                }
                let (outer, inner, _) = same_type(x, value.clone(), "compare")?;
                let kind = if negated { JoinKind::NotIn } else { JoinKind::Semi };
                SubqueryCondition::Match { kind, body: Box::new(body), key: Some((*outer, *inner)) }
            }
            _ => return Ok(None),
        }))
    }

    /// Builds the left-deep join tree and places each conjunct in it. Also
    /// returns the conjuncts that read outer columns.
    fn joins(&mut self, conjuncts: &[ast::Expr]) -> DbResult<(Plan<'q>, Vec<Expr<'q>>)> {
        let n = self.scope.len();
        // Per table: conjuncts on it alone, and conjuncts that it completes.
        let mut local: Vec<Vec<Expr>> = vec![Vec::new(); n];
        let mut joining: Vec<Vec<Expr>> = vec![Vec::new(); n];
        let mut subqueries: Vec<Vec<SubqueryCondition>> = (0..n).map(|_| Vec::new()).collect();
        let mut correlated = Vec::new();
        self.in_where = true;
        for c in conjuncts {
            let condition = self.match_condition(c)?;
            let condition = match condition {
                Some(condition) if self.scalars.is_empty() => Some(condition),
                Some(_) => return error("a subquery is not permitted before IN".into()),
                None => {
                    let (mut e, ty) = self.expr(c)?;
                    expect_type(ty, DataType::Bool, "a condition")?;
                    let scalars = std::mem::take(&mut self.scalars);
                    if !scalars.is_empty() {
                        Some(SubqueryCondition::Compare { scalars, predicate: e })
                    } else {
                        if any_column(&mut e, |i| i >= OUTER) {
                            correlated.push(e);
                        } else {
                            match self.table_span(&mut e) {
                                None => local[0].push(e),
                                Some((lo, hi)) if lo == hi => local[hi].push(e),
                                Some((_, hi)) => joining[hi].push(e),
                            }
                        }
                        None
                    }
                }
            };
            if let Some(mut condition) = condition {
                let own = match &mut condition {
                    SubqueryCondition::Match { key, .. } => key.as_mut().map(|(outer, _)| outer),
                    SubqueryCondition::Compare { predicate, .. } => Some(predicate),
                };
                if own.is_some_and(|e| any_column(e, |i| i >= OUTER)) {
                    return error("a condition with a subquery cannot use outer columns".into());
                }
                let at = self.last_table(&mut condition);
                subqueries[at].push(condition);
            }
        }
        self.in_where = false;

        let mut plan: Option<Plan> = None;
        for (t, subqueries) in subqueries.into_iter().enumerate() {
            let (mut local, joining) =
                (std::mem::take(&mut local[t]), std::mem::take(&mut joining[t]));
            let base = self.scope[t].base;
            let mut joined = if let Some(on) = self.scope[t].left_join.take() {
                let mut conditions = Vec::new();
                let mut filter = Vec::new();
                for e in &on {
                    let (mut e, ty) = self.expr(e)?;
                    expect_type(ty, DataType::Bool, "a condition")?;
                    if !self.scalars.is_empty() {
                        return error("a subquery is not permitted in ON".into());
                    }
                    if self.table_span(&mut e) == Some((t, t)) {
                        filter.push(e);
                    } else {
                        e.visit_columns(&mut |i| *i = if *i < base { *i + OUTER } else { *i - base });
                        conditions.push(e);
                    }
                }
                let probe = plan.take().expect("a join has a left side");
                let build = self.scan(t, filter);
                let joined = join_inner(JoinKind::Left, probe, base, build, conditions, None);
                // WHERE runs after the join, because it also sees the NULLs.
                local.extend(joining);
                match conjunction(local) {
                    Some(predicate) => Plan::Filter { input: Box::new(joined), predicate },
                    None => joined,
                }
            } else {
                let scan = self.scan(t, local);
                match plan.take() {
                    None => scan,
                    Some(build) => self.inner_join(t, build, scan, joining),
                }
            };
            let width = base + self.scope[t].used.len();
            for condition in subqueries {
                joined = apply_condition(joined, width, condition);
            }
            plan = Some(joined);
        }
        Ok((plan.expect("FROM names at least one table"), correlated))
    }

    /// Reads one table. The conjuncts use only this table.
    fn scan(&mut self, t: usize, mut conjuncts: Vec<Expr<'q>>) -> Plan<'q> {
        let entry = &mut self.scope[t];
        for e in &mut conjuncts {
            e.visit_columns(&mut |i| *i -= entry.base);
        }
        match &mut entry.source {
            Source::Table(table) => Plan::Scan {
                table: table.clone(),
                columns: entry.used.clone(),
                prune: conjuncts.iter().filter_map(prune_term).collect(),
                filter: conjunction(conjuncts),
            },
            Source::Plan(plan) => {
                // `With(0)` is only a placeholder: each table is read once.
                let input = std::mem::replace(plan, Plan::With(0));
                match conjunction(conjuncts) {
                    Some(predicate) => Plan::Filter { input: Box::new(input), predicate },
                    None => input,
                }
            }
        }
    }

    /// Joins the tables before `t` with `t`.
    fn inner_join(
        &self,
        t: usize,
        build: Plan<'q>,
        probe: Plan<'q>,
        conjuncts: Vec<Expr<'q>>,
    ) -> Plan<'q> {
        let base = self.scope[t].base;
        let (mut build_keys, mut probe_keys) = (Vec::new(), Vec::new());
        let mut residual = Vec::new();
        for e in conjuncts {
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
        Plan::HashJoin {
            kind: JoinKind::Inner,
            build: Box::new(build),
            probe: Box::new(probe),
            build_keys,
            probe_keys,
            residual: conjunction(residual),
        }
    }

    /// Binds a subquery that gives one value.
    fn scalar(&mut self, select: &ast::Select) -> DbResult<Typed<'q>> {
        let Some(tables) = self.tables else {
            return error("a subquery is not permitted here".into());
        };
        // Such a query always has exactly one row.
        let one_row = select.group_by.is_empty() && select.having.is_none();
        if !one_row || !matches!(&select.items[..], [item] if item.expr.has_aggregate()) {
            return error(
                "a subquery that gives one value must be one aggregate without GROUP BY or HAVING"
                    .into(),
            );
        }
        let outer = self.in_where.then_some(&self.scope[..]);
        let mut body = subquery(tables, select, outer, self.bump)?;
        let (mut e, ty) = body.projection.remove(0);
        let at = SCALAR + self.scalars.iter().map(|s| s.width).sum::<usize>();
        e.visit_columns(&mut |i| *i += at);
        self.scalars.push(body);
        Ok((e, ty))
    }

    /// Binds an expression over the joined tuple.
    fn expr(&mut self, e: &ast::Expr) -> DbResult<Typed<'q>> {
        match e {
            ast::Expr::Column { table, name } => {
                let table = table.as_deref();
                let bound = |scope: &[ScopeTable], (t, c): (usize, usize)| {
                    let t: &ScopeTable = &scope[t];
                    let slot = t.used.iter().position(|&u| u == c).expect("collected before");
                    (t.base + slot, t.columns[c].1)
                };
                if let Some(found) = find(&self.scope, table, name)? {
                    let (i, ty) = bound(&self.scope, found);
                    return Ok((Expr::Column(i), ty));
                }
                if let Some(outer) = self.outer.filter(|_| self.in_where)
                    && let Some(found) = find(outer, table, name)?
                {
                    let (i, ty) = bound(outer, found);
                    return Ok((Expr::Column(OUTER + i), ty));
                }
                let full = table.map_or(name.to_string(), |t| format!("{t}.{name}"));
                error(format!("column \"{full}\" does not exist"))
            }
            ast::Expr::Literal(d) => Ok(self.literal(d)),
            ast::Expr::Aggregate { .. } => {
                error("an aggregate function is not permitted here".into())
            }
            ast::Expr::Scalar(select) => self.scalar(select),
            ast::Expr::Exists(_) | ast::Expr::InSubquery(..) => error(
                "EXISTS or IN with a subquery must be a condition of WHERE, not part of one".into(),
            ),
            _ => self.operator(e, &mut |b, e| b.expr(e)),
        }
    }

    /// Binds an expression over the output of the aggregation.
    fn grouped_expr(&mut self, e: &ast::Expr, g: &mut Grouping<'q>) -> DbResult<Typed<'q>> {
        if let ast::Expr::Aggregate { func, arg, distinct } = e {
            return self.aggregate(*func, arg.as_deref(), *distinct, g);
        }
        if let ast::Expr::Scalar(select) = e {
            return self.scalar(select);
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
        distinct: bool,
        g: &mut Grouping<'q>,
    ) -> DbResult<Typed<'q>> {
        let scalars = self.scalars.len();
        let mut arg = arg.map(|a| self.expr(a)).transpose()?;
        if self.scalars.len() > scalars {
            return error("a subquery is not permitted in an aggregate function".into());
        }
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
        let known = (0..g.specs.len()).find(|&i| {
            g.specs[i].func == func && g.specs[i].arg == arg && g.distinct[i] == distinct
        });
        let at = known.unwrap_or_else(|| {
            g.specs.push(Aggregate { func, arg });
            g.distinct.push(distinct);
            let mut e = Expr::Column(g.groups.len() + g.specs.len() - 1);
            if self.correlated && func == AggFunc::Count {
                // An outer row without a group gets NULL from the join, but
                // the count of no rows is 0.
                let zero = Expr::Const(Value::Int(0));
                e = Expr::Case(vec![(Expr::IsNull(Box::new(e.clone())), zero)], Box::new(e));
            }
            g.aggregates.push((e, ty));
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
            ast::Expr::Like(e, pattern) => {
                let (e, ty) = bind(self, e)?;
                expect_type(ty, DataType::Text, "LIKE")?;
                (Expr::Like(Box::new(e), pattern.as_bytes().to_vec()), Some(DataType::Bool))
            }
            ast::Expr::Year(e) => {
                let (e, ty) = bind(self, e)?;
                expect_type(ty, DataType::Date, "EXTRACT")?;
                (Expr::Year(Box::new(e)), Some(DataType::BigInt))
            }
            ast::Expr::Substring(e, from, count) => {
                let (e, ty) = bind(self, e)?;
                expect_type(ty, DataType::Text, "SUBSTRING")?;
                (Expr::Substring(Box::new(e), from - 1, *count), Some(DataType::Text))
            }
            ast::Expr::Case(branches, otherwise) => {
                let (mut conditions, mut results) = (Vec::new(), Vec::new());
                for (condition, result) in branches {
                    let (condition, ty) = bind(self, condition)?;
                    expect_type(ty, DataType::Bool, "WHEN")?;
                    conditions.push(condition);
                    results.push(bind(self, result)?);
                }
                results.push(bind(self, otherwise)?);
                // All results get one type.
                let null = |ty| (Expr::Const(Value::Null), ty);
                let mut common = None;
                for (_, ty) in &results {
                    common = same_type(null(common), null(*ty), "combine")?.2;
                }
                let mut results = results
                    .into_iter()
                    .map(|r| Ok(*same_type(r, null(common), "combine")?.0))
                    .collect::<DbResult<Vec<_>>>()?;
                let otherwise = Box::new(results.pop().expect("ELSE is always there"));
                (Expr::Case(conditions.into_iter().zip(results).collect(), otherwise), common)
            }
            ast::Expr::Column { .. }
            | ast::Expr::Literal(_)
            | ast::Expr::Aggregate { .. }
            | ast::Expr::Scalar(_) => unreachable!("handled by the caller"),
            ast::Expr::Exists(_) | ast::Expr::InSubquery(..) => return self.expr(e),
        };
        Ok((fold(bound), ty))
    }
}

/// Applies a subquery condition to a plan that emits `width` columns, and
/// keeps its output layout.
fn apply_condition<'q>(
    plan: Plan<'q>,
    width: usize,
    condition: SubqueryCondition<'q>,
) -> Plan<'q> {
    match condition {
        SubqueryCondition::Match { kind, body, key } => {
            join_inner(kind, plan, width, body.plan, body.correlated, key)
        }
        SubqueryCondition::Compare { scalars, mut predicate } => {
            settle_scalars(&mut predicate, width);
            let (input, _) = join_scalars(plan, width, scalars);
            let input = Box::new(Plan::Filter { input: Box::new(input), predicate });
            Plan::Project { input, exprs: (0..width).map(Expr::Column).collect() }
        }
    }
}

/// Evaluates an operator on constants now. An error, such as a division by
/// zero, stays in the plan, because the expression may never run.
fn fold(e: Expr) -> Expr {
    let is_const = |e: &Expr| matches!(e, Expr::Const(_));
    let constant = match &e {
        Expr::Column(_) | Expr::Const(_) | Expr::Case(..) => false,
        Expr::Cmp(_, l, r) | Expr::Arith(_, l, r) | Expr::And(l, r) | Expr::Or(l, r) => {
            is_const(l) && is_const(r)
        }
        Expr::Not(e)
        | Expr::Neg(e)
        | Expr::IsNull(e)
        | Expr::ToDouble(e)
        | Expr::Like(e, _)
        | Expr::Year(e)
        | Expr::Substring(e, ..) => is_const(e),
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
