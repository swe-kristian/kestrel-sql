// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Executor correctness: expression semantics, joins, aggregates, ordering,
//! subqueries, and the spill paths. Spill tests run the same query with a
//! tiny memory budget and with the default budget and require identical
//! results, which proves the external merge sort and the partitioned
//! aggregate preserve semantics.

use kestrel_sql::{Config, Database, Value};

fn q(db: &mut Database, sql: &str) -> kestrel_sql::QueryResult {
    let mut results = db
        .execute_simple(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(results.len(), 1, "{sql}");
    results.remove(0)
}

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    q(db, sql).rows
}

fn text(v: &Value) -> String {
    match v {
        Value::Text(s) => s.clone(),
        other => other.to_string(),
    }
}

fn sample() -> Database {
    let mut db = Database::open_memory().unwrap();
    q(
        &mut db,
        "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, s TEXT)",
    );
    for i in 0..300 {
        let s = if i % 3 == 0 {
            Value::Null
        } else {
            Value::Text(format!("s{}", i % 11))
        };
        let s = match s {
            Value::Null => "NULL".to_string(),
            Value::Text(s) => format!("'{s}'"),
            other => other.to_string(),
        };
        q(
            &mut db,
            &format!(
                "INSERT INTO t VALUES ({}, {}, {}, {})",
                i + 1,
                i % 17,
                i % 5,
                s
            ),
        );
    }
    q(&mut db, "ANALYZE t");
    db
}

#[test]
fn expression_precedence_and_null_semantics() {
    let mut db = Database::open_memory().unwrap();
    assert_eq!(rows(&mut db, "SELECT 1 + 2 * 3")[0][0], Value::Int(7));
    assert_eq!(rows(&mut db, "SELECT (1 + 2) * 3")[0][0], Value::Int(9));
    assert_eq!(
        rows(&mut db, "SELECT 10 / 4, 10 % 4")[0],
        vec![Value::Int(2), Value::Int(2)]
    );
    assert_eq!(
        rows(&mut db, "SELECT NULL = NULL, NULL IS NULL")[0],
        vec![Value::Null, Value::Bool(true)]
    );
    assert_eq!(
        rows(&mut db, "SELECT TRUE AND NULL, FALSE AND NULL")[0],
        vec![Value::Null, Value::Bool(false)]
    );
}

#[test]
fn order_by_multiple_keys_with_nulls_first() {
    let mut db = sample();
    let r = rows(
        &mut db,
        "SELECT id, s FROM t ORDER BY s ASC, id DESC LIMIT 5",
    );
    assert_eq!(r.len(), 5);
    for row in &r {
        assert_eq!(row[1], Value::Null, "NULLs sort first ascending");
    }
    assert_eq!(
        r.iter().map(|x| x[0].clone()).collect::<Vec<_>>(),
        vec![
            Value::Int(298),
            Value::Int(295),
            Value::Int(292),
            Value::Int(289),
            Value::Int(286)
        ]
    );
    let r = rows(
        &mut db,
        "SELECT id, s FROM t ORDER BY s DESC, id ASC LIMIT 3",
    );
    assert_eq!(r[0][1], Value::Text("s9".into()));
    assert_eq!(r[1][1], Value::Text("s9".into()));
    assert_eq!(r[2][1], Value::Text("s9".into()));
}

#[test]
fn group_by_having_and_aggregate_functions() {
    let mut db = sample();
    let r = rows(
        &mut db,
        "SELECT b, COUNT(*), SUM(a), AVG(a), MIN(a), MAX(a) FROM t GROUP BY b ORDER BY b",
    );
    assert_eq!(r.len(), 5);
    for (i, row) in r.iter().enumerate() {
        assert_eq!(row[0], Value::Int(i as i64));
        assert_eq!(row[1], Value::Int(60));
        assert!(matches!(row[2], Value::Int(_)));
        assert!(matches!(row[3], Value::Double(_)));
    }
    let r = rows(
        &mut db,
        "SELECT b, COUNT(*) AS n FROM t GROUP BY b HAVING COUNT(*) > 55 ORDER BY b",
    );
    assert_eq!(r.len(), 5);
    let r = rows(
        &mut db,
        "SELECT a + 1 AS k, COUNT(*) FROM t GROUP BY a + 1 ORDER BY k",
    );
    assert_eq!(r.len(), 17);
}

#[test]
fn joins_left_join_and_cross_join() {
    let mut db = Database::open_memory().unwrap();
    q(&mut db, "CREATE TABLE d (id INT PRIMARY KEY, name TEXT)");
    q(
        &mut db,
        "CREATE TABLE e (id INT PRIMARY KEY, dept_id INT, name TEXT)",
    );
    q(
        &mut db,
        "INSERT INTO d VALUES (1, 'eng'), (2, 'ops'), (3, 'sales')",
    );
    q(
        &mut db,
        "INSERT INTO e VALUES (1, 1, 'a'), (2, 1, 'b'), (3, 2, 'c'), (4, NULL, 'd')",
    );
    let inner = rows(
        &mut db,
        "SELECT e.name, d.name FROM e JOIN d ON e.dept_id = d.id ORDER BY e.id",
    );
    assert_eq!(inner.len(), 3);
    let left = rows(
        &mut db,
        "SELECT e.name, d.name FROM e LEFT JOIN d ON e.dept_id = d.id ORDER BY e.id",
    );
    assert_eq!(left.len(), 4);
    assert_eq!(left[3][1], Value::Null);
    let cross = rows(
        &mut db,
        "SELECT d.name, e.name FROM d, e WHERE d.id = 1 AND e.id <= 2 ORDER BY e.id",
    );
    assert_eq!(cross.len(), 2);
    assert_eq!(cross[0][0], Value::Text("eng".into()));
}

#[test]
fn case_like_in_between_and_scalar_subquery() {
    let mut db = sample();
    let r = rows(
        &mut db,
        "SELECT id, CASE WHEN a < 5 THEN 'low' WHEN a < 10 THEN 'mid' ELSE 'high' END \
         FROM t WHERE id IN (1, 6, 11) ORDER BY id",
    );
    assert_eq!(
        r.iter().map(|x| text(&x[1])).collect::<Vec<_>>(),
        vec!["low", "mid", "high"]
    );
    let r = rows(&mut db, "SELECT COUNT(*) FROM t WHERE s LIKE 's1%'");
    let n = match &r[0][0] {
        Value::Int(n) => n,
        other => panic!("count {other:?}"),
    };
    assert!(*n > 0);
    let r = rows(
        &mut db,
        "SELECT COUNT(*) FROM t WHERE a BETWEEN 3 AND 7 AND s IS NOT NULL",
    );
    assert!(matches!(r[0][0], Value::Int(n) if n > 0));
    let r = rows(
        &mut db,
        "SELECT id, (SELECT MAX(a) FROM t) AS top FROM t WHERE id = 1",
    );
    assert_eq!(r[0][1], Value::Int(16));
}

#[test]
fn distinct_limit_offset_and_alias_order() {
    let mut db = sample();
    let r = rows(&mut db, "SELECT DISTINCT b FROM t ORDER BY b");
    assert_eq!(r.len(), 5);
    let r = rows(&mut db, "SELECT id FROM t ORDER BY id LIMIT 4 OFFSET 2");
    assert_eq!(
        r.iter().map(|x| x[0].clone()).collect::<Vec<_>>(),
        vec![Value::Int(3), Value::Int(4), Value::Int(5), Value::Int(6)]
    );
    let r = rows(
        &mut db,
        "SELECT a * 2 AS doubled FROM t WHERE id <= 3 ORDER BY doubled DESC",
    );
    assert_eq!(r.len(), 3);
    assert!(matches!(r[0][0], Value::Int(_)));
}

#[test]
fn update_delete_and_index_maintenance() {
    let mut db = sample();
    let r = q(&mut db, "UPDATE t SET a = a + 100 WHERE b = 0");
    assert_eq!(r.rows_affected, 60);
    let r = rows(&mut db, "SELECT COUNT(*) FROM t WHERE a >= 100");
    assert_eq!(r[0][0], Value::Int(60));
    let r = q(&mut db, "DELETE FROM t WHERE b = 4");
    assert_eq!(r.rows_affected, 60);
    let r = rows(&mut db, "SELECT COUNT(*) FROM t");
    assert_eq!(r[0][0], Value::Int(240));
    let r = rows(&mut db, "SELECT COUNT(*) FROM t WHERE b = 4");
    assert_eq!(r[0][0], Value::Int(0));
}

#[test]
fn external_sort_spill_matches_in_memory() {
    let mut in_memory = sample();
    let mut spilled = Database::open_with(Config {
        sort_budget_rows: 8,
        agg_budget_groups: 8,
        ..Config::default()
    })
    .unwrap();
    load_sample(&mut spilled);
    let sql = "SELECT id, a, b, s FROM t ORDER BY b DESC, a ASC, id DESC";
    let expected = rows(&mut in_memory, sql);
    let actual = rows(&mut spilled, sql);
    assert_eq!(expected.len(), 300);
    assert_eq!(actual, expected);
}

#[test]
fn partitioned_aggregate_spill_matches_in_memory() {
    let mut in_memory = sample();
    let mut spilled = Database::open_with(Config {
        sort_budget_rows: 8,
        agg_budget_groups: 8,
        ..Config::default()
    })
    .unwrap();
    load_sample(&mut spilled);
    let sql = "SELECT a AS g, COUNT(*), SUM(id) FROM t GROUP BY a ORDER BY g";
    let expected = rows(&mut in_memory, sql);
    let actual = rows(&mut spilled, sql);
    assert_eq!(expected.len(), 17);
    assert_eq!(actual, expected);
}

fn load_sample(db: &mut Database) {
    q(
        db,
        "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, s TEXT)",
    );
    for i in 0..300 {
        let s = if i % 3 == 0 {
            "NULL".to_string()
        } else {
            format!("'s{}'", i % 11)
        };
        q(
            db,
            &format!(
                "INSERT INTO t VALUES ({}, {}, {}, {})",
                i + 1,
                i % 17,
                i % 5,
                s
            ),
        );
    }
    q(db, "ANALYZE t");
}

#[test]
fn multi_row_insert_and_varchar_bounds() {
    let mut db = Database::open_memory().unwrap();
    q(
        &mut db,
        "CREATE TABLE v (id INT PRIMARY KEY, name VARCHAR(4) NOT NULL, big BIGINT)",
    );
    let r = q(
        &mut db,
        "INSERT INTO v VALUES (1, 'abcd', 9223372036854775807), (2, 'xy', -42)",
    );
    assert_eq!(r.rows_affected, 2);
    let r = rows(&mut db, "SELECT name, big FROM v ORDER BY id");
    assert_eq!(r[0][1], Value::Int(9_223_372_036_854_775_807));
    assert_eq!(r[1][1], Value::Int(-42));
    let err = db
        .execute_simple("INSERT INTO v VALUES (3, 'abcde', 1)")
        .unwrap_err();
    assert!(err.to_string().contains("VARCHAR"), "{err}");
}
