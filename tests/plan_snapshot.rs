// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Plan snapshots. Each test fixes one optimizer decision in the EXPLAIN
//! text: access path, join algorithm, join order, pushdown, pruning, folding,
//! top-N, and the actual-rows columns of EXPLAIN ANALYZE. The assertions are
//! deliberately on plan fragments rather than whole trees, so unrelated cost
//! constant changes do not break them.

use kestrel_sql::{Database, QueryResult};

fn explain(db: &mut Database, sql: &str) -> String {
    let explain_sql = if sql.starts_with("EXPLAIN") {
        sql.to_string()
    } else {
        format!("EXPLAIN {sql}")
    };
    let result = db
        .execute_simple(&explain_sql)
        .unwrap_or_else(|e| panic!("{explain_sql}: {e}"));
    result[0]
        .raw
        .clone()
        .unwrap_or_else(|| panic!("{explain_sql}: no raw explain text"))
}

fn one(db: &mut Database, sql: &str) -> QueryResult {
    let mut results = db.execute_simple(sql).expect(sql);
    assert_eq!(results.len(), 1, "{sql}");
    results.remove(0)
}

fn load(db: &mut Database, rows: usize) {
    one(
        db,
        "CREATE TABLE t (a INT PRIMARY KEY, b INT, c TEXT, d DOUBLE)",
    );
    for start in (0..rows).step_by(400) {
        let end = (start + 400).min(rows);
        let values: Vec<String> = (start..end)
            .map(|i| {
                format!(
                    "({}, {}, 'v{}', {})",
                    i + 1,
                    i % 100,
                    i,
                    (i % 7) as f64 / 2.0
                )
            })
            .collect();
        one(db, &format!("INSERT INTO t VALUES {}", values.join(", ")));
    }
    one(db, "CREATE INDEX t_bc ON t (b, c)");
    one(db, "ANALYZE t");
}

fn loaded(rows: usize) -> Database {
    let mut db = Database::open_memory().unwrap();
    load(&mut db, rows);
    db
}

#[test]
fn point_lookup_uses_the_primary_key_index() {
    let mut db = loaded(3000);
    let text = explain(&mut db, "SELECT * FROM t WHERE a = 123");
    assert!(
        text.contains("Index Scan on t using t_pkey keys 123 to 123"),
        "{text}"
    );
}

#[test]
fn wide_range_falls_back_to_a_sequential_scan() {
    let mut db = loaded(3000);
    let text = explain(&mut db, "SELECT * FROM t WHERE a >= 2400");
    assert!(text.contains("Seq Scan on t"), "{text}");
    assert!(text.contains("a >= 2400"), "{text}");
}

#[test]
fn unindexed_equality_scans_and_filters() {
    let mut db = loaded(3000);
    let text = explain(&mut db, "SELECT a FROM t WHERE d < 1.0");
    assert!(text.contains("Seq Scan on t"), "{text}");
    assert!(text.contains("d < 1"), "{text}");
}

#[test]
fn multi_column_index_full_key_and_prefix_fallback() {
    let mut db = loaded(3000);
    // A 30-row prefix is cheaper to fetch with a sequential scan because the
    // index path pays a random page per matching row.
    let prefix = explain(&mut db, "SELECT * FROM t WHERE b = 7");
    assert!(prefix.contains("Seq Scan on t [(b = 7)]"), "{prefix}");
    let full = explain(&mut db, "SELECT * FROM t WHERE b = 7 AND c = 'v7'");
    assert!(
        full.contains("Index Scan on t using t_bc keys 7, v7 to 7, v7"),
        "{full}"
    );
}

#[test]
fn top_n_limit_is_pushed_into_the_sort() {
    let mut db = loaded(3000);
    let text = explain(&mut db, "SELECT a FROM t ORDER BY d DESC LIMIT 10");
    assert!(text.contains("Sort top 10"), "{text}");
    assert!(text.contains("Limit [limit=10, offset=0]"), "{text}");
}

#[test]
fn projection_pruning_narrows_the_scan() {
    let mut db = loaded(3000);
    let text = explain(&mut db, "SELECT a FROM t WHERE b = 3");
    assert!(text.contains("Scan t [2 cols]"), "{text}");
    let text = explain(&mut db, "SELECT b, c FROM t WHERE a < 10");
    assert!(text.contains("Scan t [3 cols]"), "{text}");
}

#[test]
fn constant_folding_removes_tautologies() {
    let mut db = loaded(3000);
    let text = explain(&mut db, "SELECT a FROM t WHERE 1 = 1 AND b = 4");
    assert!(!text.contains("1 = 1"), "{text}");
    assert!(text.contains("b = 4"), "{text}");
    let text = explain(&mut db, "SELECT a FROM t WHERE 1 = 2");
    assert!(!text.contains("1 = 2"), "{text}");
}

#[test]
fn predicate_pushdown_moves_filters_below_the_join() {
    let mut db = Database::open_memory().unwrap();
    one(&mut db, "CREATE TABLE s (id INT PRIMARY KEY, v INT)");
    one(
        &mut db,
        "CREATE TABLE b (id INT PRIMARY KEY, sid INT, v INT)",
    );
    for i in 0..200 {
        one(
            &mut db,
            &format!("INSERT INTO s VALUES ({}, {})", i + 1, i % 10),
        );
    }
    for i in 0..2000 {
        one(
            &mut db,
            &format!(
                "INSERT INTO b VALUES ({}, {}, {})",
                i + 1,
                i % 200 + 1,
                i % 50
            ),
        );
    }
    one(&mut db, "CREATE INDEX b_sid ON b (sid)");
    one(&mut db, "ANALYZE");
    let text = explain(
        &mut db,
        "SELECT s.v FROM b JOIN s ON b.sid = s.id WHERE s.v = 5",
    );
    let logical = text.split("physical plan:").next().unwrap_or("");
    let join = logical.find("Join (Inner)").expect("join");
    let filter = logical.find("Filter [(v = 5)]").expect("pushed filter");
    assert!(
        filter > join,
        "filter must sit below the join in the logical tree:\n{text}"
    );
    let join_line = logical
        .lines()
        .find(|l| l.contains("Join (Inner)"))
        .unwrap_or_default();
    assert!(!join_line.contains("v = 5"), "{text}");
    let physical = text.split("physical plan:").nth(1).unwrap_or("");
    let hash = physical.find("Hash Join (Inner)").expect("hash join");
    let pushed = physical.find("Filter [(v = 5)]").expect("pushed filter");
    let scan = physical.find("Seq Scan on s").expect("s scan");
    assert!(
        hash < pushed && pushed < scan,
        "physical plan must filter the small input before hashing:\n{text}"
    );
}

#[test]
fn equality_joins_use_hash_join_and_nonequi_uses_nested_loop() {
    let mut db = Database::open_memory().unwrap();
    one(&mut db, "CREATE TABLE s (id INT PRIMARY KEY, v INT)");
    one(
        &mut db,
        "CREATE TABLE b (id INT PRIMARY KEY, sid INT, v INT)",
    );
    for i in 0..100 {
        one(&mut db, &format!("INSERT INTO s VALUES ({}, {})", i + 1, i));
    }
    for i in 0..1000 {
        one(
            &mut db,
            &format!(
                "INSERT INTO b VALUES ({}, {}, {})",
                i + 1,
                i % 100 + 1,
                i % 20
            ),
        );
    }
    one(&mut db, "ANALYZE");
    let equi = explain(&mut db, "SELECT s.v FROM b JOIN s ON b.sid = s.id");
    assert!(equi.contains("Hash Join (Inner)"), "{equi}");
    let nonequi = explain(
        &mut db,
        "SELECT s.v FROM b JOIN s ON b.v > s.v WHERE b.id < 20",
    );
    assert!(nonequi.contains("Nested Loop Join (Inner)"), "{nonequi}");
}

#[test]
fn left_join_with_equality_uses_hash_join() {
    let mut db = Database::open_memory().unwrap();
    one(&mut db, "CREATE TABLE s (id INT PRIMARY KEY, v INT)");
    one(&mut db, "CREATE TABLE b (id INT PRIMARY KEY, sid INT)");
    for i in 0..100 {
        one(&mut db, &format!("INSERT INTO s VALUES ({}, {})", i + 1, i));
    }
    for i in 0..1000 {
        one(
            &mut db,
            &format!("INSERT INTO b VALUES ({}, {})", i + 1, i % 150),
        );
    }
    one(&mut db, "ANALYZE");
    let text = explain(&mut db, "SELECT s.v FROM b LEFT JOIN s ON b.sid = s.id");
    assert!(text.contains("Hash Join (Left)"), "{text}");
}

#[test]
fn join_reorder_builds_the_filtered_small_relation() {
    let mut db = Database::open_memory().unwrap();
    one(&mut db, "CREATE TABLE small (id INT PRIMARY KEY, v INT)");
    one(
        &mut db,
        "CREATE TABLE big (id INT PRIMARY KEY, sid INT, v INT)",
    );
    for i in 0..100 {
        one(
            &mut db,
            &format!("INSERT INTO small VALUES ({}, {})", i + 1, i % 10),
        );
    }
    for i in 0..2000 {
        one(
            &mut db,
            &format!(
                "INSERT INTO big VALUES ({}, {}, {})",
                i + 1,
                i % 100 + 1,
                i % 50
            ),
        );
    }
    one(&mut db, "CREATE INDEX big_sid ON big (sid)");
    one(&mut db, "ANALYZE");
    let text = explain(
        &mut db,
        "SELECT s.v FROM big b JOIN small s ON b.sid = s.id WHERE s.v = 5",
    );
    let small = text.find("Seq Scan on s").expect("small scan");
    let big = text.find("Seq Scan on b").expect("big scan");
    assert!(
        small < big,
        "the filtered 100-row relation should be built first:\n{text}"
    );
    assert!(
        text.contains("build left") || text.contains("build right"),
        "{text}"
    );
}

#[test]
fn equivalence_classes_propagate_constants() {
    let mut db = Database::open_memory().unwrap();
    one(&mut db, "CREATE TABLE a (x INT, y INT)");
    one(&mut db, "CREATE TABLE b (x INT, z INT)");
    one(&mut db, "CREATE TABLE c (x INT, w INT)");
    for i in 0..50 {
        let v = i + 1;
        one(&mut db, &format!("INSERT INTO a VALUES ({v}, {})", v * 2));
        one(&mut db, &format!("INSERT INTO b VALUES ({v}, {})", v * 3));
        one(&mut db, &format!("INSERT INTO c VALUES ({v}, {})", v * 4));
    }
    one(&mut db, "ANALYZE");
    let text = explain(
        &mut db,
        "SELECT a.y, b.z, c.w FROM a JOIN b ON a.x = b.x \
         JOIN c ON b.x = c.x WHERE a.x = 7",
    );
    let occurrences = text.matches("x = 7").count();
    assert!(
        occurrences >= 3,
        "constant must reach every member of the equivalence class:\n{text}"
    );
}

#[test]
fn aggregate_distinct_and_limit_nodes_appear() {
    let mut db = loaded(1000);
    let agg = explain(
        &mut db,
        "SELECT b, COUNT(*), SUM(a) FROM t GROUP BY b HAVING COUNT(*) > 1",
    );
    assert!(agg.contains("Hash Aggregate"), "{agg}");
    let distinct = explain(&mut db, "SELECT DISTINCT b FROM t");
    assert!(distinct.contains("Distinct"), "{distinct}");
    let limit = explain(&mut db, "SELECT a FROM t ORDER BY a LIMIT 5 OFFSET 2");
    assert!(limit.contains("Limit [limit=5, offset=2]"), "{limit}");
}

#[test]
fn explain_analyze_reports_actual_rows_and_time() {
    let mut db = loaded(500);
    let text = explain(&mut db, "EXPLAIN ANALYZE SELECT a FROM t WHERE b = 5");
    assert!(text.contains("actual rows"), "{text}");
    assert!(text.contains("time ms"), "{text}");
}

#[test]
fn index_scan_is_not_chosen_when_it_is_more_expensive() {
    let mut db = loaded(1000);
    let text = explain(&mut db, "SELECT COUNT(*) FROM t WHERE b >= 0 AND b <= 99");
    assert!(text.contains("Seq Scan on t"), "{text}");
}

#[test]
fn repeated_query_hits_the_plan_cache() {
    let mut db = loaded(200);
    let sql = "SELECT a FROM t WHERE b = 3";
    one(&mut db, sql);
    let misses_after_first = db.plan_cache_misses;
    one(&mut db, sql);
    assert!(db.plan_cache_hits >= 1, "second run must hit the cache");
    assert_eq!(db.plan_cache_misses, misses_after_first);
    one(&mut db, "CREATE INDEX t_d ON t (d)");
    one(&mut db, sql);
    assert!(
        db.plan_cache_misses > misses_after_first,
        "DDL must invalidate cached plans"
    );
}
