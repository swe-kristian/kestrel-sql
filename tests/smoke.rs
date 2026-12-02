// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! End-to-end engine checks over the public API: DDL, DML, queries with
//! joins, aggregates, sorting, limits, EXPLAIN, transactions, persistence.

use kestrel_sql::{Config, Database, Value};

fn rows(result: &kestrel_sql::QueryResult) -> &Vec<Vec<Value>> {
    &result.rows
}

fn text(v: &Value) -> String {
    match v {
        Value::Text(s) => s.clone(),
        other => other.to_string(),
    }
}

fn q(db: &mut Database, sql: &str) -> kestrel_sql::QueryResult {
    let mut r = db.execute_simple(sql).expect(sql);
    assert_eq!(r.len(), 1, "{sql}: expected one result");
    r.remove(0)
}

#[test]
fn basic_ddl_dml_and_queries() {
    let mut db = Database::open_memory().unwrap();
    q(
        &mut db,
        "CREATE TABLE users (id INT PRIMARY KEY, name VARCHAR(40) NOT NULL, age INT, city TEXT)",
    );
    let r = q(&mut db, "INSERT INTO users VALUES (1, 'Ada', 36, 'London'), (2, 'Linus', 55, 'Helsinki'), (3, 'Grace', 45, NULL), (4, 'Edsger', 70, 'Nijmegen')");
    assert_eq!(r.rows_affected, 4);
    let r = q(
        &mut db,
        "SELECT id, name FROM users WHERE age > 40 ORDER BY age DESC",
    );
    assert_eq!(r.columns, vec!["id", "name"]);
    assert_eq!(
        rows(&r),
        &vec![
            vec![Value::Int(4), Value::Text("Edsger".into())],
            vec![Value::Int(2), Value::Text("Linus".into())],
            vec![Value::Int(3), Value::Text("Grace".into())],
        ]
    );
    let r = q(
        &mut db,
        "SELECT COUNT(*), AVG(age), MIN(name), MAX(age) FROM users",
    );
    assert_eq!(rows(&r)[0][0], Value::Int(4));
    assert_eq!(rows(&r)[0][1], Value::Double(206.0 / 4.0));
    assert_eq!(rows(&r)[0][2], Value::Text("Ada".into()));
    assert_eq!(rows(&r)[0][3], Value::Int(70));
    let r = q(&mut db, "UPDATE users SET age = age + 1 WHERE city IS NULL");
    assert_eq!(r.rows_affected, 1);
    let r = q(&mut db, "SELECT age FROM users WHERE id = 3");
    assert_eq!(rows(&r)[0][0], Value::Int(46));
    let r = q(&mut db, "DELETE FROM users WHERE id = 4");
    assert_eq!(r.rows_affected, 1);
    let r = q(&mut db, "SELECT COUNT(*) FROM users");
    assert_eq!(rows(&r)[0][0], Value::Int(3));
    let r = q(
        &mut db,
        "SELECT name FROM users ORDER BY name LIMIT 2 OFFSET 1",
    );
    assert_eq!(
        rows(&r).iter().map(|r| text(&r[0])).collect::<Vec<_>>(),
        vec!["Grace", "Linus"]
    );
    let err = db
        .execute_simple("INSERT INTO users VALUES (1, 'Dup', 1, 'x')")
        .unwrap_err();
    assert!(
        matches!(err, kestrel_sql::KestrelError::Constraint(_)),
        "{err}"
    );
}

#[test]
fn constraints_are_enforced() {
    let mut db = Database::open_memory().unwrap();
    q(
        &mut db,
        "CREATE TABLE t (id INT PRIMARY KEY, v VARCHAR(5) NOT NULL, big BIGINT, d DOUBLE)",
    );
    q(&mut db, "INSERT INTO t VALUES (1, 'abc', 9999999999, 1.5)");
    let err = db
        .execute_simple("INSERT INTO t VALUES (1, 'x', 1, 1.0)")
        .unwrap_err();
    assert!(
        matches!(err, kestrel_sql::KestrelError::Constraint(_)),
        "{err}"
    );
    let err = db
        .execute_simple("INSERT INTO t VALUES (2, NULL, 1, 1.0)")
        .unwrap_err();
    assert!(err.to_string().contains("NOT NULL"), "{err}");
    let err = db
        .execute_simple("INSERT INTO t VALUES (2, 'abcdef', 1, 1.0)")
        .unwrap_err();
    assert!(err.to_string().contains("VARCHAR"), "{err}");
    let err = db
        .execute_simple("INSERT INTO t VALUES (3000000000, 'a', 1, 1.0)")
        .unwrap_err();
    assert!(err.to_string().contains("INT"), "{err}");
    q(&mut db, "CREATE UNIQUE INDEX t_big ON t (big)");
    q(&mut db, "INSERT INTO t VALUES (2, 'b', 2, 2.0)");
    let err = db
        .execute_simple("INSERT INTO t VALUES (3, 'c', 9999999999, 1.0)")
        .unwrap_err();
    assert!(err.to_string().contains("unique index"), "{err}");
    let err = db
        .execute_simple("INSERT INTO t VALUES (NULL, 'c', 3, 1.0)")
        .unwrap_err();
    assert!(err.to_string().contains("NOT NULL"), "{err}");
}

#[test]
fn joins_aggregates_and_case() {
    let mut db = Database::open_memory().unwrap();
    q(&mut db, "CREATE TABLE dept (id INT PRIMARY KEY, name TEXT)");
    q(
        &mut db,
        "CREATE TABLE emp (id INT PRIMARY KEY, dept_id INT, name TEXT, salary DOUBLE)",
    );
    q(
        &mut db,
        "INSERT INTO dept VALUES (1, 'eng'), (2, 'ops'), (3, 'sales')",
    );
    q(
        &mut db,
        "INSERT INTO emp VALUES (1, 1, 'a', 100.0), (2, 1, 'b', 120.0), (3, 2, 'c', 90.0), (4, NULL, 'd', 80.0), (5, 1, 'e', 150.0)",
    );
    let r = q(&mut db, "SELECT d.name, COUNT(*), SUM(e.salary) FROM emp e JOIN dept d ON e.dept_id = d.id GROUP BY d.name HAVING COUNT(*) > 1 ORDER BY d.name");
    assert_eq!(rows(&r).len(), 1);
    assert_eq!(rows(&r)[0][0], Value::Text("eng".into()));
    assert_eq!(rows(&r)[0][1], Value::Int(3));
    assert_eq!(rows(&r)[0][2], Value::Double(370.0));
    let r = q(
        &mut db,
        "SELECT e.name, d.name FROM emp e LEFT JOIN dept d ON e.dept_id = d.id ORDER BY e.id",
    );
    assert_eq!(rows(&r).len(), 5);
    assert_eq!(rows(&r)[3][1], Value::Null);
    let r = q(&mut db, "SELECT name, CASE WHEN salary >= 120 THEN 'high' WHEN salary >= 90 THEN 'mid' ELSE 'low' END AS band FROM emp ORDER BY id");
    assert_eq!(
        rows(&r).iter().map(|r| text(&r[1])).collect::<Vec<_>>(),
        vec!["mid", "high", "mid", "low", "high"]
    );
    let r = q(&mut db, "SELECT DISTINCT dept_id FROM emp ORDER BY dept_id");
    assert_eq!(rows(&r).len(), 3);
    assert_eq!(rows(&r)[0][0], Value::Null);
    let r = q(
        &mut db,
        "SELECT name FROM emp WHERE id IN (1, 3) OR name LIKE '%e%' ORDER BY 1",
    );
    assert_eq!(
        rows(&r).iter().map(|r| text(&r[0])).collect::<Vec<_>>(),
        vec!["a", "c", "e"]
    );
    let r = q(&mut db, "SELECT COALESCE(dept_id, -1), LENGTH(name), UPPER(name), ABS(-salary) FROM emp WHERE id BETWEEN 3 AND 4 ORDER BY id");
    assert_eq!(
        rows(&r)[0],
        vec![
            Value::Int(2),
            Value::Int(1),
            Value::Text("C".into()),
            Value::Double(90.0)
        ]
    );
    assert_eq!(
        rows(&r)[1],
        vec![
            Value::Int(-1),
            Value::Int(1),
            Value::Text("D".into()),
            Value::Double(80.0)
        ]
    );
    let r = q(
        &mut db,
        "SELECT (SELECT MAX(salary) FROM emp) AS top, name FROM emp WHERE id = 1",
    );
    assert_eq!(rows(&r)[0][0], Value::Double(150.0));
    let r = q(
        &mut db,
        "SELECT * FROM dept, emp WHERE dept.id = emp.dept_id AND emp.id = 2",
    );
    assert_eq!(rows(&r).len(), 1);
    assert_eq!(r.columns.len(), 6);
}

#[test]
fn explain_reports_plans() {
    let mut db = Database::open_memory().unwrap();
    q(&mut db, "CREATE TABLE t (id INT PRIMARY KEY, v INT)");
    for i in 0..2000 {
        q(&mut db, &format!("INSERT INTO t VALUES ({i}, {})", i % 97));
    }
    q(&mut db, "ANALYZE t");
    let r = q(&mut db, "EXPLAIN SELECT * FROM t WHERE id = 2");
    let text = r.raw.unwrap();
    assert!(text.contains("logical plan:"), "{text}");
    assert!(text.contains("Index Scan on t using t_pkey"), "{text}");
    let r = q(
        &mut db,
        "EXPLAIN ANALYZE SELECT v FROM t WHERE id >= 1990 ORDER BY v DESC LIMIT 1",
    );
    let text = r.raw.unwrap();
    assert!(text.contains("actual rows"), "{text}");
    assert!(
        text.contains("Seq Scan") || text.contains("Index Scan"),
        "{text}"
    );
}

#[test]
fn transactions_commit_and_rollback() {
    let mut db = Database::open_memory().unwrap();
    let mut s = kestrel_sql::Session::new();
    q(&mut db, "CREATE TABLE t (id INT PRIMARY KEY)");
    db.execute(&mut s, "BEGIN; INSERT INTO t VALUES (1), (2); COMMIT;")
        .unwrap();
    assert!(s.tx.is_none());
    db.execute(&mut s, "BEGIN; INSERT INTO t VALUES (3);")
        .unwrap();
    let r = q(&mut db, "SELECT COUNT(*) FROM t");
    assert_eq!(
        rows(&r)[0][0],
        Value::Int(2),
        "uncommitted rows must stay hidden"
    );
    db.execute(&mut s, "ROLLBACK").unwrap();
    let r = q(&mut db, "SELECT COUNT(*) FROM t");
    assert_eq!(rows(&r)[0][0], Value::Int(2));
    let err = db.execute(&mut s, "COMMIT").unwrap_err();
    assert!(matches!(err, kestrel_sql::KestrelError::Transaction(_)));
    db.execute(
        &mut s,
        "BEGIN; INSERT INTO t VALUES (3); ROLLBACK; SELECT COUNT(*) FROM t",
    )
    .unwrap();
}

#[test]
fn persists_across_reopen() {
    let dir = std::env::temp_dir().join(format!("kestrel-smoke-persist-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.kdb");
    {
        let mut db = Database::open_with(Config::on_disk(&path)).unwrap();
        q(&mut db, "CREATE TABLE t (id INT PRIMARY KEY, name TEXT)");
        q(&mut db, "INSERT INTO t VALUES (1, 'one'), (2, 'two')");
        q(&mut db, "CREATE INDEX t_name ON t (name)");
        db.close().unwrap();
    }
    {
        let mut db = Database::open_with(Config::on_disk(&path)).unwrap();
        let r = q(&mut db, "SELECT name FROM t WHERE id = 2");
        assert_eq!(rows(&r)[0][0], Value::Text("two".into()));
        let r = q(&mut db, "SELECT id FROM t WHERE name >= 't'");
        assert_eq!(rows(&r)[0][0], Value::Int(2));
        q(&mut db, "INSERT INTO t VALUES (3, 'three')");
    }
    {
        let db = Database::open_with(Config::on_disk(&path)).unwrap();
        assert_eq!(db.catalog().table("t").unwrap().row_count, 3);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
