//! End-to-end acceptance test: TPC-H Q1, Q3 and Q6 on tables larger than the
//! buffer pool, compared with a direct calculation over the generated rows.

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
