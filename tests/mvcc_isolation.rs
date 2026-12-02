// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Snapshot and read-committed isolation behavior driven through two
//! sessions on one database. The single-threaded engine interleaves the
//! sessions explicitly, which is enough to exercise visibility rules, write
//! locks, first-updater-wins conflicts, and wait-for-graph deadlock detection.
//!
//! Snapshot isolation permits write skew. The test below asserts the anomaly
//! rather than a serial outcome, so the documented semantic cannot drift
//! silently.

use kestrel_sql::{Database, KestrelError, Session, Value};

fn memory() -> Database {
    Database::open_memory().expect("open memory database")
}

fn exec(db: &mut Database, session: &mut Session, sql: &str) -> kestrel_sql::Result<()> {
    db.execute(session, sql).map(|_| ())
}

fn scalar(db: &mut Database, session: &mut Session, sql: &str) -> Value {
    let result = db.execute(session, sql).expect(sql);
    result[0].rows[0][0].clone()
}

fn setup_on_call(db: &mut Database) {
    exec(
        db,
        &mut Session::new(),
        "CREATE TABLE on_call (id INT PRIMARY KEY, doctor TEXT NOT NULL, active BOOL NOT NULL); \
         INSERT INTO on_call VALUES (1, 'alice', TRUE), (2, 'bob', TRUE), (3, 'carol', FALSE)",
    )
    .expect("schema");
}

#[test]
fn snapshot_reader_does_not_see_later_committed_inserts() {
    let mut db = memory();
    setup_on_call(&mut db);
    let mut reader = Session::new();
    let mut writer = Session::new();
    exec(&mut db, &mut reader, "BEGIN").unwrap();
    let before = scalar(&mut db, &mut reader, "SELECT COUNT(*) FROM on_call");
    exec(
        &mut db,
        &mut writer,
        "INSERT INTO on_call VALUES (4, 'dave', TRUE)",
    )
    .unwrap();
    let after = scalar(&mut db, &mut reader, "SELECT COUNT(*) FROM on_call");
    assert_eq!(before, Value::Int(3));
    assert_eq!(after, Value::Int(3), "snapshot must not see new rows");
    exec(&mut db, &mut reader, "COMMIT").unwrap();
    let fresh = scalar(&mut db, &mut Session::new(), "SELECT COUNT(*) FROM on_call");
    assert_eq!(fresh, Value::Int(4));
}

#[test]
fn snapshot_reader_sees_its_own_writes() {
    let mut db = memory();
    setup_on_call(&mut db);
    let mut tx = Session::new();
    exec(&mut db, &mut tx, "BEGIN").unwrap();
    exec(
        &mut db,
        &mut tx,
        "UPDATE on_call SET active = FALSE WHERE id = 1",
    )
    .unwrap();
    let active = scalar(
        &mut db,
        &mut tx,
        "SELECT COUNT(*) FROM on_call WHERE active",
    );
    assert_eq!(active, Value::Int(1));
    exec(&mut db, &mut tx, "ROLLBACK").unwrap();
    let active = scalar(
        &mut db,
        &mut Session::new(),
        "SELECT COUNT(*) FROM on_call WHERE active",
    );
    assert_eq!(active, Value::Int(2));
}

#[test]
fn lost_update_is_rejected_by_first_updater_wins() {
    let mut db = memory();
    setup_on_call(&mut db);
    let mut a = Session::new();
    let mut b = Session::new();
    exec(&mut db, &mut a, "BEGIN").unwrap();
    exec(&mut db, &mut b, "BEGIN").unwrap();
    let a_reads = scalar(&mut db, &mut a, "SELECT active FROM on_call WHERE id = 1");
    let b_reads = scalar(&mut db, &mut b, "SELECT active FROM on_call WHERE id = 1");
    assert_eq!(a_reads, Value::Bool(true));
    assert_eq!(b_reads, Value::Bool(true));
    exec(
        &mut db,
        &mut a,
        "UPDATE on_call SET active = FALSE WHERE id = 1",
    )
    .unwrap();
    exec(&mut db, &mut a, "COMMIT").unwrap();
    let err = exec(
        &mut db,
        &mut b,
        "UPDATE on_call SET active = TRUE WHERE id = 1",
    )
    .expect_err("second writer must conflict");
    assert!(
        matches!(err, KestrelError::Transaction(_)),
        "unexpected error: {err}"
    );
    exec(&mut db, &mut b, "ROLLBACK").unwrap();
    let value = scalar(
        &mut db,
        &mut Session::new(),
        "SELECT active FROM on_call WHERE id = 1",
    );
    assert_eq!(value, Value::Bool(false), "first writer's value survives");
}

#[test]
fn write_skew_is_possible_under_snapshot_isolation() {
    let mut db = memory();
    setup_on_call(&mut db);
    let mut a = Session::new();
    let mut b = Session::new();
    exec(&mut db, &mut a, "BEGIN").unwrap();
    exec(&mut db, &mut b, "BEGIN").unwrap();
    let a_count = scalar(&mut db, &mut a, "SELECT COUNT(*) FROM on_call WHERE active");
    let b_count = scalar(&mut db, &mut b, "SELECT COUNT(*) FROM on_call WHERE active");
    assert_eq!(a_count, Value::Int(2));
    assert_eq!(b_count, Value::Int(2));
    exec(
        &mut db,
        &mut a,
        "UPDATE on_call SET active = FALSE WHERE id = 1",
    )
    .unwrap();
    exec(
        &mut db,
        &mut b,
        "UPDATE on_call SET active = FALSE WHERE id = 2",
    )
    .unwrap();
    exec(&mut db, &mut a, "COMMIT").unwrap();
    exec(&mut db, &mut b, "COMMIT").unwrap();
    let remaining = scalar(
        &mut db,
        &mut Session::new(),
        "SELECT COUNT(*) FROM on_call WHERE active",
    );
    assert_eq!(
        remaining,
        Value::Int(0),
        "snapshot isolation does not prevent write skew"
    );
}

#[test]
fn read_committed_sees_phantoms_between_statements() {
    let mut db = memory();
    setup_on_call(&mut db);
    let mut reader = Session::new();
    exec(&mut db, &mut reader, "BEGIN ISOLATION LEVEL READ COMMITTED").unwrap();
    let before = scalar(&mut db, &mut reader, "SELECT COUNT(*) FROM on_call");
    exec(
        &mut db,
        &mut Session::new(),
        "INSERT INTO on_call VALUES (4, 'dave', TRUE)",
    )
    .unwrap();
    let after = scalar(&mut db, &mut reader, "SELECT COUNT(*) FROM on_call");
    assert_eq!(before, Value::Int(3));
    assert_eq!(
        after,
        Value::Int(4),
        "read committed refreshes the snapshot per statement"
    );
    exec(&mut db, &mut reader, "COMMIT").unwrap();
}

#[test]
fn deadlock_cycle_picks_a_victim() {
    let mut db = memory();
    setup_on_call(&mut db);
    let mut a = Session::new();
    let mut b = Session::new();
    exec(&mut db, &mut a, "BEGIN").unwrap();
    exec(&mut db, &mut b, "BEGIN").unwrap();
    exec(
        &mut db,
        &mut a,
        "UPDATE on_call SET active = FALSE WHERE id = 1",
    )
    .unwrap();
    exec(
        &mut db,
        &mut b,
        "UPDATE on_call SET active = FALSE WHERE id = 2",
    )
    .unwrap();
    let first = exec(
        &mut db,
        &mut a,
        "UPDATE on_call SET active = TRUE WHERE id = 2",
    )
    .expect_err("A must wait for B");
    assert!(matches!(first, KestrelError::Transaction(_)));
    let second = exec(
        &mut db,
        &mut b,
        "UPDATE on_call SET active = TRUE WHERE id = 1",
    )
    .expect_err("B closes the wait-for cycle");
    match second {
        KestrelError::Deadlock { victim } => assert_eq!(victim, b.tx.expect("B is active")),
        other => panic!("expected deadlock, got {other}"),
    }
    assert_eq!(db.transaction_manager().deadlocks_detected, 1);
    exec(&mut db, &mut b, "ROLLBACK").unwrap();
    exec(
        &mut db,
        &mut a,
        "UPDATE on_call SET active = TRUE WHERE id = 2",
    )
    .unwrap();
    exec(&mut db, &mut a, "COMMIT").unwrap();
    let both = scalar(
        &mut db,
        &mut Session::new(),
        "SELECT COUNT(*) FROM on_call WHERE id IN (1, 2) AND active",
    );
    assert_eq!(both, Value::Int(1));
}

#[test]
fn rollback_restores_deleted_rows_and_index_entries() {
    let mut db = memory();
    setup_on_call(&mut db);
    let mut tx = Session::new();
    exec(&mut db, &mut tx, "BEGIN").unwrap();
    exec(&mut db, &mut tx, "DELETE FROM on_call WHERE id = 1").unwrap();
    exec(&mut db, &mut tx, "ROLLBACK").unwrap();
    let count = scalar(&mut db, &mut Session::new(), "SELECT COUNT(*) FROM on_call");
    assert_eq!(count, Value::Int(3));
    let found = scalar(
        &mut db,
        &mut Session::new(),
        "SELECT doctor FROM on_call WHERE id = 1",
    );
    assert_eq!(found, Value::Text("alice".into()));
    let err = exec(
        &mut db,
        &mut Session::new(),
        "INSERT INTO on_call VALUES (1, 'dup', TRUE)",
    )
    .expect_err("primary key index entry must be back");
    assert!(matches!(err, KestrelError::Constraint(_)), "{err}");
}
