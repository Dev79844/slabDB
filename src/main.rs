//! A minimal SQL shell: `slabdb [directory] [buffer pool in MiB]`.
//! Reads statements from standard input; a statement ends with `;`.

use std::io::{self, BufRead, IsTerminal, Write};
use std::time::Instant;

use slabdb::db::{Database, QueryResult};
use slabdb::sql;
use slabdb::sql::ast::Statement;

fn main() {
    if let Err(e) = shell() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn shell() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let dir = args.next().unwrap_or_else(|| "data".into());
    let mib: usize = args.next().map_or(Ok(512), |s| s.parse())?;
    let mut db = Database::open(&dir, mib << 20)?;

    let stdin = io::stdin();
    let interactive = stdin.is_terminal();
    let mut failed = false;
    let mut buffer = String::new();
    loop {
        if interactive {
            print!("{}", if buffer.is_empty() { "slabdb> " } else { "   ...> " });
            io::stdout().flush()?;
        }
        let end = stdin.lock().read_line(&mut buffer)? == 0;
        if !end && !buffer.trim_end().ends_with(';') {
            continue;
        }
        match sql::parse(&buffer) {
            Ok(statements) => {
                for s in &statements {
                    let start = Instant::now();
                    match db.run(s) {
                        Ok(result) => print_result(s, &result, start.elapsed().as_secs_f64())?,
                        Err(e) => {
                            eprintln!("error: {e}");
                            failed = true;
                            break;
                        }
                    }
                }
            }
            Err(e) => {
                eprintln!("error: {e}");
                failed = true;
            }
        }
        buffer.clear();
        if end {
            break;
        }
    }
    db.checkpoint()?;
    if failed && !interactive {
        return Err("a statement failed".into());
    }
    Ok(())
}

fn print_result(statement: &Statement, result: &QueryResult, seconds: f64) -> io::Result<()> {
    let mut out = io::stdout().lock();
    let ms = seconds * 1000.0;
    match statement {
        Statement::Select(_) => {}
        Statement::Insert { .. } | Statement::Copy { .. } => {
            return writeln!(out, "{} rows added ({ms:.1} ms)", result.inserted);
        }
        _ => return writeln!(out, "ok ({ms:.1} ms)"),
    }
    let cells: Vec<Vec<String>> =
        result.rows.iter().map(|r| r.iter().map(|d| d.to_string()).collect()).collect();
    let width = |c: usize| {
        let cells = cells.iter().map(|r| &r[c]).chain([&result.columns[c]]);
        cells.map(|s| s.chars().count()).max().unwrap_or(0)
    };
    let widths: Vec<usize> = (0..result.columns.len()).map(width).collect();
    let mut line = |cells: &[String]| {
        let padded: Vec<_> = cells.iter().zip(&widths).map(|(s, &w)| format!("{s:<w$}")).collect();
        writeln!(out, "{}", padded.join(" | ").trim_end())
    };
    line(&result.columns)?;
    line(&widths.iter().map(|&w| "-".repeat(w)).collect::<Vec<_>>())?;
    cells.iter().try_for_each(|r| line(r))?;
    let s = result.stats;
    writeln!(
        out,
        "{} rows ({ms:.1} ms, {} blocks read, {} pruned)",
        result.rows.len(),
        s.blocks_scanned,
        s.blocks_pruned
    )
}
