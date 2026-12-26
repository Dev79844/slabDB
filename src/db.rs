//! The database: one directory, one buffer pool, one session.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use crate::binder;
use crate::buffer::BufferManager;
use crate::catalog::{Catalog, Table};
use crate::error::{DbError, DbResult};
use crate::exec::{Executor, Stats};
use crate::sql::{self, ast::Statement};
use crate::storage::disk::DiskManager;
use crate::storage::page::MAX_PAGE_SIZE;
use crate::string::{Arena, Bump};
use crate::value::{Datum, Value};

pub struct Database {
    bm: BufferManager,
    catalog: Catalog,
    threads: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Datum>>,
    /// Rows that an `INSERT` or `COPY` added.
    pub inserted: usize,
    pub stats: Stats,
}

impl Database {
    /// Opens or creates a database. `budget` limits the buffer pool in bytes.
    pub fn open(dir: impl AsRef<Path>, budget: usize) -> DbResult<Self> {
        let bm = BufferManager::new(DiskManager::open(dir)?, budget)?;
        let catalog = Catalog::load(&bm)?;
        let cores = std::thread::available_parallelism()?.get();
        // Each worker pins one block of up to MAX_PAGE_SIZE.
        Ok(Database { bm, catalog, threads: cores.min(budget / MAX_PAGE_SIZE) })
    }

    /// Runs one or more statements and returns the result of the last one.
    pub fn execute(&mut self, sql: &str) -> DbResult<QueryResult> {
        let mut last = QueryResult::default();
        for statement in sql::parse(sql)? {
            last = self.run(&statement)?;
        }
        Ok(last)
    }

    pub fn run(&mut self, statement: &Statement) -> DbResult<QueryResult> {
        let arena = Arena::default();
        let mut bump = Bump::new(&arena);
        let mut result = QueryResult::default();
        match statement {
            Statement::CreateTable { name, columns } => {
                if self.catalog.tables.contains_key(name) {
                    return Err(DbError::Bind(format!("table \"{name}\" exists already")));
                }
                for (i, c) in columns.iter().enumerate() {
                    if columns[..i].iter().any(|other| other.name == c.name) {
                        return Err(DbError::Bind(format!("column \"{}\" is not unique", c.name)));
                    }
                }
                self.catalog.tables.insert(name.clone(), Table::new(columns.clone()));
            }
            Statement::Insert { table, rows } => {
                let table = self.catalog.table_mut(table)?;
                let mut values = Vec::new();
                for row in rows {
                    if row.len() != table.columns.len() {
                        let (found, wanted) = (row.len(), table.columns.len());
                        return Err(DbError::Bind(format!(
                            "the table has {wanted} columns, but a row has {found} values"
                        )));
                    }
                    let typed = row.iter().zip(&table.columns);
                    values.push(
                        typed
                            .map(|(e, c)| binder::constant(e, c.ty, &mut bump))
                            .collect::<DbResult<Vec<Value>>>()?,
                    );
                }
                if let [row] = &values[..] {
                    table.append(&self.bm, row)?;
                } else {
                    table.atomically(&self.bm, |table| {
                        values.iter().try_for_each(|row| table.append(&self.bm, row))
                    })?;
                }
                result.inserted = values.len();
            }
            Statement::Copy { table, path, delimiter, header } => {
                let table = self.catalog.table_mut(table)?;
                let file = File::open(path)
                    .map_err(|e| DbError::Execution(format!("cannot open '{path}': {e}")))?;
                let input = BufReader::with_capacity(1 << 20, file);
                result.inserted = table
                    .atomically(&self.bm, |t| copy(t, &self.bm, input, *delimiter, *header))?;
            }
            Statement::Select(select) => {
                let query = binder::select(&self.catalog, select, &mut bump)?;
                let mut executor = Executor {
                    bm: &self.bm,
                    catalog: &self.catalog,
                    threads: self.threads,
                    arena: &arena,
                    stats: Stats::default(),
                    with: Vec::new(),
                };
                let rows = executor.run(&query)?;
                result.stats = executor.stats;
                let visible = |row: &Vec<Value>| {
                    row[..query.names.len()].iter().map(Value::to_datum).collect()
                };
                result.rows = rows.iter().map(visible).collect();
                result.columns = query.names;
            }
            Statement::Checkpoint => self.checkpoint()?,
        }
        Ok(result)
    }

    /// Makes all data durable.
    pub fn checkpoint(&mut self) -> DbResult<()> {
        self.catalog.checkpoint(&self.bm)
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        // Best effort; an explicit checkpoint() is the way to see errors.
        if !std::thread::panicking() {
            let _ = self.checkpoint();
        }
    }
}

/// Loads delimited text, one row per line. An empty field is NULL; `""` is an
/// empty text. A field in double quotes can contain the delimiter, but not a
/// line break.
fn copy(
    table: &mut Table,
    bm: &BufferManager,
    mut input: impl BufRead,
    delimiter: char,
    header: bool,
) -> DbResult<usize> {
    let types: Vec<_> = table.columns.iter().map(|c| c.ty).collect();
    let (mut line, mut number, mut rows) = (String::new(), 0, 0);
    let mut fields: Vec<Option<String>> = Vec::new();
    loop {
        line.clear();
        if input.read_line(&mut line)? == 0 {
            return Ok(rows);
        }
        number += 1;
        if header && number == 1 {
            continue;
        }
        let error = |m: String| DbError::Execution(format!("line {number}: {m}"));
        let text = line.strip_suffix('\n').unwrap_or(&line);
        let text = text.strip_suffix('\r').unwrap_or(text);
        split_fields(text, delimiter, &mut fields)
            .ok_or_else(|| error("a quoted field is not closed correctly".into()))?;
        // TPC-H files end each line with a delimiter.
        if fields.len() == types.len() + 1 && fields.last() == Some(&None) {
            fields.pop();
        }
        if fields.len() != types.len() {
            return Err(error(format!("expected {} fields, found {}", types.len(), fields.len())));
        }
        let row = fields
            .iter()
            .zip(&types)
            .map(|(field, ty)| match field {
                None => Ok(Value::Null),
                Some(s) => ty.parse(s).ok_or_else(|| error(format!("\"{s}\" is not a {ty}"))),
            })
            .collect::<DbResult<Vec<_>>>()?;
        table.append(bm, &row)?;
        rows += 1;
    }
}

/// Splits a line. Returns `None` if the quotes are wrong.
fn split_fields(line: &str, delimiter: char, out: &mut Vec<Option<String>>) -> Option<()> {
    out.clear();
    let mut rest = line;
    loop {
        let after = if let Some(quoted) = rest.strip_prefix('"') {
            let mut text = String::new();
            let mut quoted = quoted;
            loop {
                let end = quoted.find('"')?;
                text.push_str(&quoted[..end]);
                quoted = &quoted[end + 1..];
                match quoted.strip_prefix('"') {
                    Some(more) => {
                        text.push('"');
                        quoted = more;
                    }
                    None => break,
                }
            }
            out.push(Some(text));
            quoted
        } else {
            let end = rest.find(delimiter).unwrap_or(rest.len());
            out.push((end > 0).then(|| rest[..end].to_string()));
            &rest[end..]
        };
        if after.is_empty() {
            return Some(());
        }
        rest = after.strip_prefix(delimiter)?;
    }
}
