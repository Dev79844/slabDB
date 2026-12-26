//! End-to-end acceptance tests: TPC-H Q1, Q3 and Q6 on tables larger than the
//! buffer pool, compared with a direct calculation over the generated rows,
//! and all 22 queries on official data, compared with the official answers.

mod common;

use std::collections::BTreeMap;

use common::{Data, Q1, Q3, Q6};
use slabdb::db::Database;
use slabdb::storage::page::MAX_PAGE_SIZE;
use slabdb::value::Datum;

fn assert_rows(name: &str, found: &[Vec<Datum>], expected: &[Vec<Datum>]) {
    assert_eq!(found.len(), expected.len(), "{name}: row count");
    for (f, e) in found.iter().flatten().zip(expected.iter().flatten()) {
        match (f, e) {
            // Workers add in any order, so the last digits can differ.
            (Datum::Double(f), Datum::Double(e)) => {
                assert!((f - e).abs() <= e.abs() * 1e-9, "{name}: {f} != {e}")
            }
            _ => assert_eq!(f, e, "{name}"),
        }
    }
}

fn expected_q1(data: &Data) -> Vec<Vec<Datum>> {
    let mut groups = BTreeMap::new();
    for l in data.lines.iter().filter(|l| *l.shipped <= *"1998-09-02") {
        let (sums, count) = groups.entry((l.flag, l.status)).or_insert(([0.0; 5], 0));
        let discounted = l.price * (1.0 - l.discount);
        let row = [l.quantity, l.price, discounted, discounted * (1.0 + l.tax), l.discount];
        sums.iter_mut().zip(row).for_each(|(s, v)| *s += v);
        *count += 1;
    }
    let row = |((flag, status), (s, n)): ((&str, &str), ([f64; 5], i64))| {
        let mut row = vec![Datum::Text(flag.into()), Datum::Text(status.into())];
        row.extend(s[..4].iter().map(|&v| Datum::Double(v)));
        row.extend([s[0], s[1], s[4]].map(|v| Datum::Double(v / n as f64)));
        row.push(Datum::Int(n));
        row
    };
    groups.into_iter().map(row).collect()
}

fn expected_q3(data: &Data) -> Vec<Vec<Datum>> {
    let mut revenue = BTreeMap::new();
    for l in data.lines.iter().filter(|l| *l.shipped > *"1995-03-15") {
        let o = &data.orders[l.order];
        if o.building && *o.date < *"1995-03-15" {
            *revenue.entry(l.order).or_insert(0.0) += l.price * (1.0 - l.discount);
        }
    }
    let mut rows: Vec<_> = revenue.into_iter().collect();
    rows.sort_by(|a, b| b.1.total_cmp(&a.1));
    let row = |&(order, revenue): &(usize, f64)| {
        let o = &data.orders[order];
        vec![
            Datum::Int(order as i64 + 1),
            Datum::Double(revenue),
            Datum::Date(slabdb::value::parse_date(&o.date).unwrap()),
            Datum::Int(o.priority),
        ]
    };
    rows.iter().take(10).map(row).collect()
}

fn expected_q6(data: &Data) -> Vec<Vec<Datum>> {
    let matching = data.lines.iter().filter(|l| {
        l.shipped.starts_with("1994")
            && (5..=7).contains(&((l.discount * 100.0).round() as i64))
            && l.quantity < 24.0
    });
    vec![vec![Datum::Double(matching.map(|l| l.price * l.discount).sum())]]
}

#[test]
fn tpch_results_are_correct_also_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db_dir = dir.path().join("db");
    // Pools for one worker and for several workers; both smaller than the data.
    let mut db = Database::open(&db_dir, MAX_PAGE_SIZE).unwrap();
    let data = common::load(&mut db, dir.path(), 60_000);

    let check = |db: &mut Database| {
        for (name, sql, expected) in [
            ("Q1", Q1, expected_q1(&data)),
            ("Q3", Q3, expected_q3(&data)),
            ("Q6", Q6, expected_q6(&data)),
        ] {
            assert!(!expected.is_empty());
            assert_rows(name, &db.execute(sql).unwrap().rows, &expected);
        }
    };
    check(&mut db);
    drop(db);

    let size: u64 = std::fs::read_dir(&db_dir)
        .unwrap()
        .map(|f| f.unwrap().metadata().unwrap().len())
        .sum();
    let budget = 2 * MAX_PAGE_SIZE;
    assert!(size > budget as u64, "the data must not fit in the pool: {size}");
    check(&mut Database::open(&db_dir, budget).unwrap());
}

/// Compares a result with an official answer, which has a header line and
/// numbers with two decimals. It cuts long comments to 25 characters.
fn check_answer(number: usize, found: &[Vec<Datum>], answer: &str) -> Result<(), String> {
    let expected: Vec<Vec<&str>> = answer
        .lines()
        .filter(|l| !l.trim().is_empty())
        .skip(1)
        .map(|l| l.split('|').map(str::trim).collect())
        .collect();
    if found.len() != expected.len() {
        return Err(format!("{} rows, expected {}", found.len(), expected.len()));
    }
    for (row, (found, expected)) in found.iter().zip(&expected).enumerate() {
        assert_eq!(found.len(), expected.len(), "column count");
        for (f, e) in found.iter().zip(expected) {
            let equal = match f {
                Datum::Double(f) => (f - e.parse::<f64>().unwrap()).abs() <= 0.01,
                Datum::Text(f) if e.len() >= 23 => f.trim().starts_with(e),
                // The crate cuts the keys in this answer to 4 digits.
                Datum::Int(f) if number == 11 => f.to_string().starts_with(e),
                f => f.to_string().trim() == *e,
            };
            if !equal {
                return Err(format!("row {row}: {f} != {e}"));
            }
        }
    }
    Ok(())
}

#[test]
#[cfg_attr(debug_assertions, ignore = "slow without --release")]
fn all_queries_give_the_official_answers() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Database::open(dir.path().join("db"), 512 << 20).unwrap();
    common::load_official(&mut db, dir.path(), 1.0);
    let mut failures = Vec::new();
    for number in 1..=22 {
        let answer = match number {
            // The crate has 348406.02. Exact decimal arithmetic on the same
            // data gives 348406.054.
            17 => "avg_yearly\n348406.05",
            _ => tpchgen::q_and_a::answers_sf1::answer(number as i32).unwrap(),
        };
        let result = db.execute(&common::query(number)).map_err(|e| e.to_string());
        if let Err(e) = result.and_then(|r| check_answer(number, &r.rows, answer)) {
            failures.push(format!("Q{number}: {e}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
