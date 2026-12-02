// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Crash recovery over a real database file. The "crash" is a child process
//! running this test binary that calls `abort()` after its commits, so no
//! destructor, checkpoint, or flush runs. The parent then reopens the file
//! and checks what survived.

use std::path::{Path, PathBuf};
use std::process::Command;

use kestrel_sql::{Config, Database, Session, Value};

const CHILD_ENV: &str = "KESTREL_RECOVERY_CHILD";

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kestrel-recovery-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(path: &Path) -> Database {
    Database::open_with(Config::on_disk(path)).unwrap()
}

fn count(db: &mut Database, table: &str) -> i64 {
    let result = db
        .execute_simple(&format!("SELECT COUNT(*) FROM {table}"))
        .unwrap();
    match &result[0].rows[0][0] {
        Value::Int(n) => *n,
        other => panic!("unexpected count {other:?}"),
    }
}

fn ids(db: &mut Database, table: &str) -> Vec<i64> {
    let result = db
        .execute_simple(&format!("SELECT id FROM {table} ORDER BY id"))
        .unwrap();
    result[0]
        .rows
        .iter()
        .map(|r| match &r[0] {
            Value::Int(n) => *n,
            other => panic!("unexpected id {other:?}"),
        })
        .collect()
}

/// Spawn this test binary with `--exact <test>` so only the child branch
/// runs, then wait for the abort.
fn run_crashing_child(test_name: &str, path: &Path) {
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name, "--nocapture"])
        .env(CHILD_ENV, path)
        .status()
        .expect("spawn child");
    assert!(!status.success(), "child must die by abort, got {status}");
}

#[test]
fn committed_rows_survive_a_process_kill() {
    let Ok(path) = std::env::var(CHILD_ENV) else {
        let dir = temp_dir("kill");
        let path = dir.join("kill.kdb");
        run_crashing_child("committed_rows_survive_a_process_kill", &path);
        let mut db = open(&path);
        let recovery = db.recovery.as_ref().expect("recovery ran");
        assert!(recovery.replayed_pages > 0, "WAL deltas must be redone");
        assert_eq!(ids(&mut db, "t"), vec![1, 2, 10, 11], "only committed rows");
        db.execute_simple("INSERT INTO t VALUES (12, 'after')")
            .unwrap();
        assert_eq!(count(&mut db, "t"), 5);
        let _ = std::fs::remove_dir_all(&dir);
        return;
    };
    let path = PathBuf::from(path);
    let mut db = open(&path);
    db.execute_simple("CREATE TABLE t (id INT PRIMARY KEY, v TEXT)")
        .unwrap();
    db.execute_simple("INSERT INTO t VALUES (1, 'a'), (2, 'b')")
        .unwrap();
    db.execute_simple("INSERT INTO t VALUES (10, 'j'), (11, 'k')")
        .unwrap();
    let mut session = Session::new();
    db.execute(&mut session, "BEGIN; INSERT INTO t VALUES (3, 'lost');")
        .unwrap();
    std::process::abort();
}

#[test]
fn checkpoint_state_survives_a_later_crash() {
    let Ok(path) = std::env::var(CHILD_ENV) else {
        let dir = temp_dir("ckp");
        let path = dir.join("ckp.kdb");
        {
            let mut db = open(&path);
            db.execute_simple("CREATE TABLE t (id INT PRIMARY KEY, v TEXT)")
                .unwrap();
            for i in 0..50 {
                db.execute_simple(&format!("INSERT INTO t VALUES ({i}, 'v{i}')"))
                    .unwrap();
            }
            db.close().unwrap();
        }
        let wal_after_close = std::fs::metadata(dir.join("ckp.kdb.wal")).unwrap().len();
        run_crashing_child("checkpoint_state_survives_a_later_crash", &path);
        let mut db = open(&path);
        let recovery = db.recovery.as_ref().expect("recovery ran");
        assert!(recovery.checkpoint_found, "clean close writes a checkpoint");
        let mut expected: Vec<i64> = (0..50).collect();
        expected.push(60);
        assert_eq!(ids(&mut db, "t"), expected);
        assert!(
            db.transaction_manager().next_tx() > 50,
            "transaction ids must not restart after the checkpoint"
        );
        db.execute_simple("INSERT INTO t VALUES (61, 'later')")
            .unwrap();
        assert_eq!(count(&mut db, "t"), 52);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            wal_after_close < 64 * 1024,
            "log restarts at checkpoint: {wal_after_close} bytes"
        );
        return;
    };
    let path = PathBuf::from(&path);
    let mut db = open(&path);
    db.execute_simple("INSERT INTO t VALUES (60, 'committed')")
        .unwrap();
    let mut session = Session::new();
    db.execute(&mut session, "BEGIN; DELETE FROM t WHERE id = 1;")
        .unwrap();
    std::process::abort();
}

#[test]
fn auto_checkpoint_bounds_the_log_and_keeps_visibility() {
    let dir = temp_dir("auto");
    let path = dir.join("auto.kdb");
    let wal_path = dir.join("auto.kdb.wal");
    let threshold = 16 * 1024u64;
    let mut db = Database::open_with(Config {
        sync_commits: false,
        wal_auto_checkpoint_bytes: threshold,
        ..Config::on_disk(&path)
    })
    .unwrap();
    db.execute_simple("CREATE TABLE t (id INT PRIMARY KEY, v TEXT, n INT)")
        .unwrap();
    db.execute_simple("CREATE INDEX t_n ON t (n)").unwrap();
    let rows = 3_000;
    for i in 0..rows {
        db.execute_simple(&format!("INSERT INTO t VALUES ({i}, 'v{i}', {})", i % 97))
            .unwrap();
        assert!(
            db.storage_mut().wal_bytes_since_checkpoint() < threshold * 4,
            "log must restart at the threshold"
        );
    }
    let wal_len = std::fs::metadata(&wal_path).unwrap().len();
    assert!(wal_len < threshold * 4, "WAL file stayed small: {wal_len}");
    drop(db);
    let mut db = open(&path);
    assert_eq!(count(&mut db, "t"), rows);
    let result = db
        .execute_simple("SELECT COUNT(*) FROM t WHERE n = 5")
        .unwrap();
    assert_eq!(result[0].rows[0][0], Value::Int(31));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn torn_wal_tail_is_cut_on_reopen() {
    let dir = temp_dir("torn");
    let path = dir.join("torn.kdb");
    let wal_path = dir.join("torn.kdb.wal");
    {
        let mut db = open(&path);
        db.execute_simple("CREATE TABLE t (id INT PRIMARY KEY)")
            .unwrap();
        db.execute_simple("INSERT INTO t VALUES (1), (2)").unwrap();
    }
    let committed_len = std::fs::metadata(&wal_path).unwrap().len();
    let mut garbage = std::fs::OpenOptions::new()
        .append(true)
        .open(&wal_path)
        .unwrap();
    use std::io::Write;
    garbage.write_all(&[0, 0, 0, 200, 1, 2, 3]).unwrap();
    drop(garbage);
    let mut db = open(&path);
    let recovery = db.recovery.as_ref().unwrap();
    assert_eq!(recovery.torn_tail_bytes, 7);
    assert_eq!(std::fs::metadata(&wal_path).unwrap().len(), committed_len);
    assert_eq!(count(&mut db, "t"), 2);
    db.execute_simple("INSERT INTO t VALUES (3)").unwrap();
    drop(db);
    let mut db = open(&path);
    assert_eq!(count(&mut db, "t"), 3);
    let _ = std::fs::remove_dir_all(&dir);
}
