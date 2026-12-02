// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Produce Kestrel's side of the PostgreSQL plan comparison: for every
//! TPC-H-like and optimizer demo query, write the SQL text, the
//! `EXPLAIN ANALYZE` output, the result rows, and a median wall time.
//! `scripts/compare_postgres.sh` runs the same queries through PostgreSQL and
//! stores its plans next to these files under `docs/plans/`.
//!
//! Run with `cargo run --release --example tpch_plans -- [SF] [OUT_DIR]`.
//! Defaults: SF 0.01, directory `docs/plans/kestrel`.

use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use kestrel_sql::tpch;
use kestrel_sql::{Config, Database, Value};

fn queries() -> Vec<(&'static str, &'static str)> {
    tpch::QUERIES
        .iter()
        .chain(tpch::DEMO_QUERIES)
        .copied()
        .collect()
}

fn tsv_field(v: &Value) -> String {
    if v.is_null() {
        String::new()
    } else {
        v.to_string()
    }
}

fn median_ms(db: &mut Database, sql: &str, runs: usize) -> f64 {
    let _ = db.execute_simple(sql).expect("warm-up run");
    let mut samples: Vec<f64> = Vec::with_capacity(runs);
    for _ in 0..runs {
        let start = Instant::now();
        let _ = db.execute_simple(sql).expect("timed run");
        samples.push(start.elapsed().as_secs_f64() * 1e3);
    }
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

fn main() {
    let process_start = Instant::now();
    let mut args = std::env::args().skip(1);
    let sf: f64 = args
        .next()
        .map(|a| a.parse().expect("scale factor must be a number"))
        .unwrap_or(0.01);
    let out_dir = PathBuf::from(args.next().unwrap_or_else(|| "docs/plans/kestrel".into()));
    fs::create_dir_all(&out_dir).expect("create output directory");

    let mut db = Database::open_with(Config {
        sync_commits: false,
        buffer_frames: 512,
        ..Config::default()
    })
    .expect("open database");
    let stats = tpch::load(&mut db, sf).expect("load TPC-H-like data");
    eprintln!(
        "loaded {} rows at SF {sf} in {:.2}s",
        stats.rows, stats.seconds
    );

    let mut timings = String::from("query,sf,rows_loaded,median_ms\n");
    for (name, sql) in queries() {
        fs::write(out_dir.join(format!("{name}.sql")), format!("{sql};\n")).expect("write sql");
        let explain = db
            .execute_simple(&format!("EXPLAIN ANALYZE {sql}"))
            .expect("explain analyze");
        let text = explain[0].raw.clone().expect("explain returns raw text");
        fs::write(out_dir.join(format!("{name}.explain.txt")), &text).expect("write explain");
        let result = db.execute_simple(sql).expect("run query");
        let mut rows = String::new();
        for row in &result[0].rows {
            let line: Vec<String> = row.iter().map(tsv_field).collect();
            rows.push_str(&line.join("\t"));
            rows.push('\n');
        }
        fs::write(out_dir.join(format!("{name}.rows.tsv")), &rows).expect("write rows");
        let ms = median_ms(&mut db, sql, 5);
        timings.push_str(&format!("{name},{sf},{},{ms:.3}\n", stats.rows));
        println!(
            "{name:<26} {:>7} rows  median {ms:>9.3} ms  -> {}",
            result[0].rows.len(),
            out_dir.join(format!("{name}.explain.txt")).display()
        );
    }
    fs::write(out_dir.join("kestrel_timings.csv"), timings).expect("write timings");
    eprintln!(
        "done after {:.1}s of total process time",
        process_start.elapsed().as_secs_f64()
    );
}
