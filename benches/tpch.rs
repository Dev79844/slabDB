//! All 22 TPC-H queries on official data and a warm buffer pool (ROADMAP P7).
//! These numbers are the baseline for code generation (M9). `TPCH_SCALE` sets
//! the scale factor; the default is 1, which is about 1 GB of text.

#[allow(dead_code)] // The tests use more of it.
#[path = "../tests/common/mod.rs"]
mod common;

use std::time::Duration;

use criterion::{Criterion, criterion_group, criterion_main};
use slabdb::db::Database;

fn tpch(c: &mut Criterion) {
    let scale = std::env::var("TPCH_SCALE").map_or(1.0, |s| s.parse().expect("a number"));
    let dir = tempfile::tempdir().unwrap();
    // At scale factor 1, all tables fit in the pool.
    let mut db = Database::open(dir.path().join("db"), 2 << 30).unwrap();
    common::load_official(&mut db, dir.path(), scale);

    // The scale is in the name, so that Criterion compares equal data only.
    let mut group = c.benchmark_group(format!("tpch-sf{scale}"));
    group.sample_size(10).warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(2));
    for number in 1..=22 {
        let sql = common::query(number);
        group.bench_function(format!("q{number:02}"), |b| b.iter(|| db.execute(&sql).unwrap()));
    }
    group.finish();
}

criterion_group!(benches, tpch);
criterion_main!(benches);
