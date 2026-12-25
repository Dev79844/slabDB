//! TPC-H Q1, Q3 and Q6 on a warm buffer pool (ROADMAP P7). These numbers are
//! the baseline for code generation (M9).

#[allow(dead_code)] // The tests use more of it.
#[path = "../tests/common/mod.rs"]
mod common;

use std::time::Duration;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use slabdb::db::Database;

fn tpch(c: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Database::open(dir.path().join("db"), 512 << 20).unwrap();
    let data = common::load(&mut db, dir.path(), 250_000);

    let mut group = c.benchmark_group("tpch");
    group.throughput(Throughput::Elements(data.lines.len() as u64));
    group.sample_size(30).warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(4));
    for (name, sql) in [("q1", common::Q1), ("q3", common::Q3), ("q6", common::Q6)] {
        group.bench_function(name, |b| b.iter(|| db.execute(sql).unwrap()));
    }
    group.finish();
}

criterion_group!(benches, tpch);
criterion_main!(benches);
