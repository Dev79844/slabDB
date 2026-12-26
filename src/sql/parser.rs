use crate::catalog::Column;
use crate::error::{DbError, DbResult};
use crate::sql::ast::*;
use crate::sql::lexer::{Token, lex};
use crate::value::{DataType, Datum, add_months, parse_date};

/// Words that cannot be a name without quotes. This keeps `FROM t WHERE ...`
/// from being read as a table `t` with the alias `where`.
const RESERVED: [&str; 36] = [
    "select", "from", "where", "group", "order", "by", "limit", "on", "join", "inner", "and", "or",
    "not", "is", "null", "in", "between", "as", "asc", "desc", "true", "false", "left", "right",
    "full", "cross", "having", "union", "distinct", "case", "when", "then", "else", "end", "like",
    "exists",
];

/// Parses statements that are separated by semicolons.
pub fn parse(sql: &str) -> DbResult<Vec<Statement>> {
    let mut p = Parser { tokens: lex(sql)?, at: 0 };
    let mut statements = Vec::new();
    loop {
        while p.eat(";") {}
        if *p.peek() == Token::End {
            return Ok(statements);
        }
        statements.push(p.statement()?);
        if *p.peek() != Token::End {
            p.expect(";")?;
        }
    }
}

type MakeBinary = fn(Box<Expr>, Box<Expr>) -> Expr;

struct Parser {
    tokens: Vec<Token>,
    at: usize,
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.tokens[self.at]
    }

    fn unexpected<T>(&self, wanted: &str) -> DbResult<T> {
        let found = match self.peek() {
            Token::Word(s) | Token::Number(s) => format!("\"{s}\""),
            Token::Quoted(s) => format!("name \"{s}\""),
            Token::String(s) => format!("text '{s}'"),
            Token::Symbol(s) => format!("\"{s}\""),
            Token::End => "the end of the statement".into(),
        };
        Err(DbError::Syntax(format!("expected {wanted}, found {found}")))
    }

    /// Consumes the next token if it is this keyword or symbol.
    fn eat(&mut self, text: &str) -> bool {
        let hit = match self.peek() {
            Token::Word(s) => s == text,
            Token::Symbol(s) => *s == text,
            _ => false,
        };
        self.at += hit as usize;
        hit
    }

    fn expect(&mut self, text: &str) -> DbResult<()> {
        if self.eat(text) { Ok(()) } else { self.unexpected(&format!("\"{text}\"")) }
    }

    fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> DbResult<T>) -> DbResult<Vec<T>> {
        let mut items = vec![item(self)?];
        while self.eat(",") {
            items.push(item(self)?);
        }
        Ok(items)
    }

    fn try_name(&mut self) -> Option<String> {
        let name = match self.peek() {
            Token::Word(s) if !RESERVED.contains(&s.as_str()) => s.clone(),
            Token::Quoted(s) => s.clone(),
            _ => return None,
        };
        self.at += 1;
        Some(name)
    }

    fn name(&mut self) -> DbResult<String> {
        match self.try_name() {
            Some(name) => Ok(name),
            None => self.unexpected("a name"),
        }
    }

    fn string(&mut self) -> DbResult<String> {
        let Token::String(s) = self.peek().clone() else {
            return self.unexpected("a text in single quotes");
        };
        self.at += 1;
        Ok(s)
    }

    fn statement(&mut self) -> DbResult<Statement> {
        if self.eat("select") {
            self.select().map(Statement::Select)
        } else if self.eat("with") {
            let with = self.list(|p| {
                let name = p.name()?;
                p.expect("as")?;
                p.expect("(")?;
                Ok((name, p.subquery()?))
            })?;
            self.expect("select")?;
            Ok(Statement::Select(Select { with, ..self.select()? }))
        } else if self.eat("create") {
            self.create_table()
        } else if self.eat("insert") {
            self.insert()
        } else if self.eat("copy") {
            self.copy()
        } else if self.eat("checkpoint") {
            Ok(Statement::Checkpoint)
        } else {
            self.unexpected("a statement")
        }
    }

    fn create_table(&mut self) -> DbResult<Statement> {
        self.expect("table")?;
        let name = self.name()?;
        self.expect("(")?;
        let columns =
            self.list(|p| Ok(Column { name: p.name()?, ty: p.data_type()? }))?;
        self.expect(")")?;
        Ok(Statement::CreateTable { name, columns })
    }

    fn data_type(&mut self) -> DbResult<DataType> {
        let ty = match self.peek() {
            Token::Word(s) => match s.as_str() {
                "bigint" | "integer" | "int" => DataType::BigInt,
                "double" => DataType::Double,
                "bool" | "boolean" => DataType::Bool,
                "date" => DataType::Date,
                "text" => DataType::Text,
                _ => return self.unexpected("BIGINT, DOUBLE, BOOL, DATE or TEXT"),
            },
            _ => return self.unexpected("a data type"),
        };
        self.at += 1;
        Ok(ty)
    }

    fn insert(&mut self) -> DbResult<Statement> {
        self.expect("into")?;
        let table = self.name()?;
        self.expect("values")?;
        let rows = self.list(|p| {
            p.expect("(")?;
            let row = p.list(Self::expr)?;
            p.expect(")")?;
            Ok(row)
        })?;
        Ok(Statement::Insert { table, rows })
    }

    fn copy(&mut self) -> DbResult<Statement> {
        let table = self.name()?;
        self.expect("from")?;
        let path = self.string()?;
        let (mut delimiter, mut header) = (',', false);
        loop {
            if self.eat("delimiter") {
                let text = self.string()?;
                let mut chars = text.chars();
                delimiter = match (chars.next(), chars.next()) {
                    (Some(c), None) if c != '"' => c,
                    _ => return Err(DbError::Syntax("DELIMITER must be one character".into())),
                };
            } else if self.eat("header") {
                header = true;
            } else {
                return Ok(Statement::Copy { table, path, delimiter, header });
            }
        }
    }

    /// Reads the rest of a subquery, after its `(`.
    fn subquery(&mut self) -> DbResult<Select> {
        self.expect("select")?;
        let select = self.select()?;
        self.expect(")")?;
        Ok(select)
    }

    fn select(&mut self) -> DbResult<Select> {
        let items = if self.eat("*") { Vec::new() } else { self.list(Self::select_item)? };
        self.expect("from")?;
        let mut conjuncts = Vec::new();
        let mut from = vec![self.table_ref()?];
        loop {
            if self.eat(",") {
                from.push(self.table_ref()?);
            } else if self.eat("inner") || matches!(self.peek(), Token::Word(s) if s == "join") {
                self.expect("join")?;
                from.push(self.table_ref()?);
                self.expect("on")?;
                split_and(self.expr()?, &mut conjuncts);
            } else if self.eat("left") {
                self.eat("outer");
                self.expect("join")?;
                let mut table = self.table_ref()?;
                self.expect("on")?;
                split_and(self.expr()?, table.left_join.insert(Vec::new()));
                from.push(table);
            } else {
                break;
            }
        }
        if self.eat("where") {
            split_and(self.expr()?, &mut conjuncts);
        }
        let mut group_by = Vec::new();
        if self.eat("group") {
            self.expect("by")?;
            group_by = self.list(Self::expr)?;
        }
        let having = if self.eat("having") { Some(self.expr()?) } else { None };
        let mut order_by = Vec::new();
        if self.eat("order") {
            self.expect("by")?;
            order_by = self.list(|p| {
                let expr = p.expr()?;
                let descending = p.eat("desc");
                if !descending {
                    p.eat("asc");
                }
                Ok(OrderItem { expr, descending })
            })?;
        }
        let mut limit = None;
        if self.eat("limit") {
            limit = match self.peek() {
                Token::Number(n) if n.parse::<usize>().is_ok() => n.parse().ok(),
                _ => return self.unexpected("a row count"),
            };
            self.at += 1;
        }
        Ok(Select { with: Vec::new(), items, from, conjuncts, group_by, having, order_by, limit })
    }

    fn select_item(&mut self) -> DbResult<SelectItem> {
        let expr = self.expr()?;
        let alias = if self.eat("as") { Some(self.name()?) } else { self.try_name() };
        Ok(SelectItem { expr, alias })
    }

    fn table_ref(&mut self) -> DbResult<TableRef> {
        let source = if self.eat("(") {
            TableSource::Derived(Box::new(self.subquery()?))
        } else {
            TableSource::Named(self.name()?)
        };
        let alias = if self.eat("as") { Some(self.name()?) } else { self.try_name() };
        let alias = match (alias, &source) {
            (Some(alias), _) => alias,
            (None, TableSource::Named(name)) => name.clone(),
            (None, TableSource::Derived(_)) => return self.unexpected("a name for the subquery"),
        };
        Ok(TableRef { source, alias, left_join: None })
    }

    fn expr(&mut self) -> DbResult<Expr> {
        self.expr_above(0)
    }

    /// Pratt parsing: reads an expression whose operators all bind more
    /// tightly than `min`. OR 1, AND 2, NOT 3, comparison 4, `+ -` 5, `* /` 6.
    fn expr_above(&mut self, min: u8) -> DbResult<Expr> {
        let mut left = self.prefix()?;
        loop {
            let Token::Word(op) = self.peek().clone() else {
                let Token::Symbol(op) = *self.peek() else { return Ok(left) };
                let (power, make): (u8, MakeBinary) = match op {
                    "=" => (4, |l, r| Expr::Cmp(CmpOp::Eq, l, r)),
                    "<>" | "!=" => (4, |l, r| Expr::Cmp(CmpOp::Ne, l, r)),
                    "<" => (4, |l, r| Expr::Cmp(CmpOp::Lt, l, r)),
                    "<=" => (4, |l, r| Expr::Cmp(CmpOp::Le, l, r)),
                    ">" => (4, |l, r| Expr::Cmp(CmpOp::Gt, l, r)),
                    ">=" => (4, |l, r| Expr::Cmp(CmpOp::Ge, l, r)),
                    "+" => (5, |l, r| Expr::Arith(ArithOp::Add, l, r)),
                    "-" => (5, |l, r| Expr::Arith(ArithOp::Sub, l, r)),
                    "*" => (6, |l, r| Expr::Arith(ArithOp::Mul, l, r)),
                    "/" => (6, |l, r| Expr::Arith(ArithOp::Div, l, r)),
                    _ => return Ok(left),
                };
                if power <= min {
                    return Ok(left);
                }
                self.at += 1;
                if matches!(op, "+" | "-") && self.eat("interval") {
                    left = self.interval(left, op == "-")?;
                    continue;
                }
                left = make(Box::new(left), Box::new(self.expr_above(power)?));
                continue;
            };
            let power = match op.as_str() {
                "or" => 1,
                "and" => 2,
                "is" | "between" | "in" | "like" | "not" => 4,
                _ => return Ok(left),
            };
            if power <= min {
                return Ok(left);
            }
            self.at += 1;
            left = match op.as_str() {
                "or" => Expr::Or(Box::new(left), Box::new(self.expr_above(1)?)),
                "and" => Expr::And(Box::new(left), Box::new(self.expr_above(2)?)),
                "is" => {
                    let negated = self.eat("not");
                    self.expect("null")?;
                    negate_if(negated, Expr::IsNull(Box::new(left)))
                }
                "not" if self.eat("between") => negate_if(true, self.between(left)?),
                "not" if self.eat("in") => negate_if(true, self.in_list(left)?),
                "not" if self.eat("like") => negate_if(true, self.like(left)?),
                "between" => self.between(left)?,
                "in" => self.in_list(left)?,
                "like" => self.like(left)?,
                _ => return self.unexpected("BETWEEN, IN or LIKE"),
            };
        }
    }

    /// Reads the rest of `date '...' + interval '3' month` and calculates it.
    /// An interval can be added only to a literal, so there is no type for it.
    fn interval(&mut self, date: Expr, subtract: bool) -> DbResult<Expr> {
        let Expr::Literal(Datum::Date(day)) = date else {
            return Err(DbError::Syntax("an interval needs a date literal before it".into()));
        };
        let text = self.string()?;
        let invalid = || DbError::Syntax(format!("invalid interval '{text}'"));
        let count: i32 = text.parse().map_err(|_| invalid())?;
        let count = if subtract { count.checked_neg() } else { Some(count) };
        let day = if self.eat("day") {
            count.and_then(|n| day.checked_add(n))
        } else if self.eat("month") {
            count.and_then(|n| add_months(day, n))
        } else if self.eat("year") {
            count.and_then(|n| add_months(day, n.checked_mul(12)?))
        } else {
            return self.unexpected("DAY, MONTH or YEAR");
        };
        day.map(|d| Expr::Literal(Datum::Date(d))).ok_or_else(invalid)
    }

    fn like(&mut self, x: Expr) -> DbResult<Expr> {
        Ok(Expr::Like(Box::new(x), self.string()?))
    }

    /// Reads the rest of `CASE WHEN a THEN b ... ELSE c END`.
    fn case(&mut self) -> DbResult<Expr> {
        let mut branches = Vec::new();
        self.expect("when")?;
        loop {
            let condition = self.expr()?;
            self.expect("then")?;
            branches.push((condition, self.expr()?));
            if !self.eat("when") {
                break;
            }
        }
        let otherwise = if self.eat("else") { self.expr()? } else { Expr::Literal(Datum::Null) };
        self.expect("end")?;
        Ok(Expr::Case(branches, Box::new(otherwise)))
    }

    fn position(&mut self) -> DbResult<usize> {
        match self.peek() {
            Token::Number(n) if n.parse::<usize>().is_ok_and(|n| n > 0) => {
                let n = n.parse().expect("checked");
                self.at += 1;
                Ok(n)
            }
            _ => self.unexpected("a positive whole number"),
        }
    }

    /// `x BETWEEN a AND b` is `x >= a AND x <= b`.
    fn between(&mut self, x: Expr) -> DbResult<Expr> {
        let low = self.expr_above(4)?;
        self.expect("and")?;
        let high = self.expr_above(4)?;
        Ok(Expr::And(
            Box::new(Expr::Cmp(CmpOp::Ge, Box::new(x.clone()), Box::new(low))),
            Box::new(Expr::Cmp(CmpOp::Le, Box::new(x), Box::new(high))),
        ))
    }

    /// `x IN (a, b)` is `x = a OR x = b`.
    fn in_list(&mut self, x: Expr) -> DbResult<Expr> {
        self.expect("(")?;
        if matches!(self.peek(), Token::Word(w) if w == "select") {
            return Ok(Expr::InSubquery(Box::new(x), Box::new(self.subquery()?)));
        }
        let items = self.list(Self::expr)?;
        self.expect(")")?;
        let equals = |item| Expr::Cmp(CmpOp::Eq, Box::new(x.clone()), Box::new(item));
        let any = items.into_iter().map(equals);
        Ok(any.reduce(|l, r| Expr::Or(Box::new(l), Box::new(r))).expect("a list is not empty"))
    }

    fn prefix(&mut self) -> DbResult<Expr> {
        if self.eat("(") {
            if matches!(self.peek(), Token::Word(w) if w == "select") {
                return Ok(Expr::Scalar(Box::new(self.subquery()?)));
            }
            let e = self.expr()?;
            self.expect(")")?;
            return Ok(e);
        }
        if self.eat("not") {
            return Ok(Expr::Not(Box::new(self.expr_above(3)?)));
        }
        if self.eat("case") {
            return self.case();
        }
        if self.eat("exists") {
            self.expect("(")?;
            return Ok(Expr::Exists(Box::new(self.subquery()?)));
        }
        if self.eat("-") {
            return Ok(Expr::Neg(Box::new(self.expr_above(6)?)));
        }
        for (word, value) in
            [("null", Datum::Null), ("true", Datum::Bool(true)), ("false", Datum::Bool(false))]
        {
            if self.eat(word) {
                return Ok(Expr::Literal(value));
            }
        }
        match self.peek().clone() {
            Token::String(s) => {
                self.at += 1;
                Ok(Expr::Literal(Datum::Text(s)))
            }
            Token::Number(n) => {
                self.at += 1;
                let value = if n.contains('.') {
                    n.parse().ok().map(Datum::Double)
                } else {
                    n.parse().ok().map(Datum::Int)
                };
                value
                    .map(Expr::Literal)
                    .ok_or_else(|| DbError::Syntax(format!("invalid number \"{n}\"")))
            }
            Token::Word(w) if w == "date" && matches!(self.tokens[self.at + 1], Token::String(_)) => {
                self.at += 1;
                let text = self.string()?;
                let day = parse_date(&text)
                    .ok_or_else(|| DbError::Syntax(format!("invalid date '{text}'")))?;
                Ok(Expr::Literal(Datum::Date(day)))
            }
            Token::Word(w) if self.tokens[self.at + 1] == Token::Symbol("(") => {
                if w == "extract" {
                    self.at += 2;
                    self.expect("year")?;
                    self.expect("from")?;
                    let date = self.expr()?;
                    self.expect(")")?;
                    return Ok(Expr::Year(Box::new(date)));
                }
                if w == "substring" {
                    self.at += 2;
                    let text = self.expr()?;
                    self.expect("from")?;
                    let from = self.position()?;
                    self.expect("for")?;
                    let count = self.position()?;
                    self.expect(")")?;
                    return Ok(Expr::Substring(Box::new(text), from, count));
                }
                let func = match w.as_str() {
                    "count" => AggFunc::Count,
                    "sum" => AggFunc::Sum,
                    "avg" => AggFunc::Avg,
                    "min" => AggFunc::Min,
                    "max" => AggFunc::Max,
                    _ => return Err(DbError::Syntax(format!("unknown function \"{w}\""))),
                };
                self.at += 2;
                let distinct = self.eat("distinct");
                let arg = if !distinct && func == AggFunc::Count && self.eat("*") {
                    None
                } else {
                    Some(Box::new(self.expr()?))
                };
                self.expect(")")?;
                Ok(Expr::Aggregate { func, arg, distinct })
            }
            _ => {
                let Some(first) = self.try_name() else {
                    return self.unexpected("an expression");
                };
                Ok(if self.eat(".") {
                    Expr::Column { table: Some(first), name: self.name()? }
                } else {
                    Expr::Column { table: None, name: first }
                })
            }
        }
    }
}

fn negate_if(negated: bool, e: Expr) -> Expr {
    if negated { Expr::Not(Box::new(e)) } else { e }
}

fn split_and(e: Expr, out: &mut Vec<Expr>) {
    if let Expr::And(l, r) = e {
        split_and(*l, out);
        split_and(*r, out);
    } else if matches!(e, Expr::Or(..)) {
        factor_or(e, out);
    } else {
        out.push(e);
    }
}

/// `(a AND b) OR (a AND c)` is `a AND (b OR c)`. This finds a join key that is
/// repeated in each part of an OR, as in TPC-H Q19.
fn factor_or(e: Expr, out: &mut Vec<Expr>) {
    let mut parts = Vec::new();
    split_or(e, &mut parts);
    let mut common = parts[0].clone();
    common.retain(|c| parts.iter().all(|part| part.contains(c)));
    let rest = parts.into_iter().map(|mut part| {
        part.retain(|c| !common.contains(c));
        part.into_iter().reduce(|l, r| Expr::And(Box::new(l), Box::new(r)))
    });
    // A part with nothing left is `a OR (a AND b)`, which is `a`.
    let rest: Option<Vec<Expr>> = rest.collect();
    out.extend(rest.and_then(|rest| {
        rest.into_iter().reduce(|l, r| Expr::Or(Box::new(l), Box::new(r)))
    }));
    out.append(&mut common);
}

/// Splits an OR into its parts, and each part into its conjuncts.
fn split_or(e: Expr, out: &mut Vec<Vec<Expr>>) {
    if let Expr::Or(l, r) = e {
        split_or(*l, out);
        split_or(*r, out);
    } else {
        let mut conjuncts = Vec::new();
        split_and(e, &mut conjuncts);
        out.push(conjuncts);
    }
}
