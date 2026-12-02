// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! TPC-H-like query benchmarks. The scale factor comes from
//! `KESTREL_TPCH_SF` (default 0.01); SF 0.1 loads about 800k rows and takes
//! correspondingly longer. Each measured iteration executes the query
//! through the public API; repeated runs of one SQL string hit the plan
//! cache, so the numbers cover binding lookup plus execution.

use std::hint::black_box;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, Criterion};
use kestrel_sql::tpch;

fn tpch_bench(c: &mut Criterion) {
    let sf: f64 = std::env::var("KESTREL_TPCH_SF")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.01);
    let (mut db, stats) = tpch::open_loaded(sf).expect("load tpch data");
    println!(
        "loaded TPC-H-like SF {sf}: {} rows in {:.2}s",
        stats.rows, stats.seconds
    );

    let mut group = c.benchmark_group("tpch");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(5));
    for (name, sql) in tpch::QUERIES {
        group.bench_function(*name, |b| {
            b.iter(|| {
                let result = db.execute_simple(sql).expect("query");
                black_box(result[0].rows.len());
            })
        });
    }
    group.finish();
}

criterion_group!(benches, tpch_bench);
criterion_main!(benches);
