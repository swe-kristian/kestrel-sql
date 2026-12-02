// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Binder and type-checker error cases. Each statement must be rejected with
//! the right error family, a message that names the problem, and a source
//! span that points at the offending token.

use kestrel_sql::{Database, KestrelError, Span};

fn fresh() -> Database {
    let mut db = Database::open_memory().expect("open database");
    db.execute_simple(
        "CREATE TABLE t (a INT PRIMARY KEY, b TEXT NOT NULL, c DOUBLE, d BOOL); \
         CREATE TABLE u (a INT, x INT); \
         INSERT INTO t VALUES (1, 'one', 1.5, TRUE), (2, 'two', 2.5, FALSE)",
    )
    .expect("schema");
    db
}

fn error(sql: &str) -> KestrelError {
    let mut db = fresh();
    db.execute_simple(sql).expect_err(sql)
}

#[test]
fn unknown_column_and_table() {
    match error("SELECT missing FROM t") {
        KestrelError::Resolve { message, span } => {
            assert!(message.contains("missing"), "{message}");
            assert_eq!(span, Span::new(1, 8));
        }
        other => panic!("expected resolve error, got {other}"),
    }
    match error("SELECT * FROM missing") {
        KestrelError::Resolve { message, .. } => {
            assert!(message.contains("missing"), "{message}");
        }
        other => panic!("expected resolve error, got {other}"),
    }
}

#[test]
fn arithmetic_type_mismatch() {
    match error("SELECT a + b FROM t") {
        KestrelError::Type { message, span } => {
            assert!(message.contains("INT and TEXT"), "{message}");
            assert_eq!(span, Span::new(1, 10));
        }
        other => panic!("expected type error, got {other}"),
    }
    match error("SELECT -b FROM t") {
        KestrelError::Type { message, .. } => {
            assert!(message.contains("unary"), "{message}");
        }
        other => panic!("expected type error, got {other}"),
    }
}

#[test]
fn comparison_type_mismatch() {
    match error("SELECT a FROM t WHERE a = 'text'") {
        KestrelError::Type { message, .. } => {
            assert!(
                message.contains("cannot compare INT with TEXT"),
                "{message}"
            );
        }
        other => panic!("expected type error, got {other}"),
    }
    match error("SELECT a FROM t WHERE b = 1") {
        KestrelError::Type { message, .. } => {
            assert!(
                message.contains("cannot compare TEXT with BIGINT"),
                "{message}"
            );
        }
        other => panic!("expected type error, got {other}"),
    }
}

#[test]
fn function_arity_and_unknown_function() {
    match error("SELECT ABS(a, b) FROM t") {
        KestrelError::Type { message, .. } => {
            assert!(message.contains("exactly one argument"), "{message}");
        }
        other => panic!("expected type error, got {other}"),
    }
    match error("SELECT UPPER(a) FROM t") {
        KestrelError::Type { message, .. } => {
            assert!(message.contains("text"), "{message}");
        }
        other => panic!("expected type error, got {other}"),
    }
    match error("SELECT NOSUCH(a) FROM t") {
        KestrelError::Resolve { message, .. } => {
            assert!(message.contains("NOSUCH"), "{message}");
        }
        other => panic!("expected resolve error, got {other}"),
    }
}

#[test]
fn aggregate_placement_rules() {
    match error("SELECT a FROM t GROUP BY b") {
        KestrelError::Type { message, .. } => {
            assert!(message.contains("GROUP BY"), "{message}");
        }
        other => panic!("expected type error, got {other}"),
    }
    match error("SELECT COUNT(*) FROM t HAVING a > 1") {
        KestrelError::Type { message, .. } => {
            assert!(message.contains("GROUP BY"), "{message}");
        }
        other => panic!("expected type error, got {other}"),
    }
    match error("SELECT a + SUM(a) FROM t") {
        KestrelError::Type { message, .. } => {
            assert!(message.contains("GROUP BY"), "{message}");
        }
        other => panic!("expected type error, got {other}"),
    }
}

#[test]
fn insert_assignment_type_checks() {
    match error("INSERT INTO t VALUES ('x', 'y', 1.0, TRUE)") {
        KestrelError::Type { message, .. } => {
            assert!(message.contains("column 'a'"), "{message}");
            assert!(message.contains("INT"), "{message}");
        }
        other => panic!("expected type error, got {other}"),
    }
    match error("INSERT INTO t (a, b) VALUES (1, 2)") {
        KestrelError::Type { message, .. } => {
            assert!(message.contains("column 'b'"), "{message}");
        }
        other => panic!("expected type error, got {other}"),
    }
    match error("INSERT INTO t (a, missing) VALUES (1, 2)") {
        KestrelError::Resolve { message, .. } => {
            assert!(message.contains("missing"), "{message}");
        }
        other => panic!("expected resolve error, got {other}"),
    }
    match error("INSERT INTO t (a) VALUES (1, 2)") {
        KestrelError::Type { message, .. } => {
            assert!(message.contains("values supplied"), "{message}");
        }
        other => panic!("expected type error, got {other}"),
    }
}

#[test]
fn update_and_delete_checks() {
    match error("UPDATE t SET missing = 1") {
        KestrelError::Resolve { message, .. } => {
            assert!(message.contains("missing"), "{message}");
        }
        other => panic!("expected resolve error, got {other}"),
    }
    match error("UPDATE t SET a = 'text'") {
        KestrelError::Type { message, .. } => {
            assert!(message.contains("column 'a'"), "{message}");
        }
        other => panic!("expected type error, got {other}"),
    }
    match error("DELETE FROM t WHERE a = 'text'") {
        KestrelError::Type { message, .. } => {
            assert!(message.contains("cannot compare"), "{message}");
        }
        other => panic!("expected type error, got {other}"),
    }
}

#[test]
fn ambiguous_and_qualified_names() {
    match error("SELECT a FROM t, u") {
        KestrelError::Resolve { message, .. } => {
            assert!(message.contains("ambiguous"), "{message}");
        }
        other => panic!("expected resolve error, got {other}"),
    }
    let mut db = fresh();
    db.execute_simple("SELECT t.a, u.a FROM t, u WHERE t.a = u.a")
        .expect("qualified names resolve");
}

#[test]
fn parse_errors_have_spans() {
    match error("SELECT FROM t") {
        KestrelError::Parse { span, .. } => assert_eq!(span, Span::new(1, 8)),
        other => panic!("expected parse error, got {other}"),
    }
    match error("SELECT a FROM t WHERE") {
        KestrelError::Parse { span, .. } => assert_eq!(span, Span::new(1, 22)),
        other => panic!("expected parse error, got {other}"),
    }
    match error("SELECT a FROM t WHERE a =") {
        KestrelError::Parse { span, .. } => assert_eq!(span, Span::new(1, 26)),
        other => panic!("expected parse error, got {other}"),
    }
}

#[test]
fn limit_and_offset_must_be_constant() {
    match error("SELECT a FROM t LIMIT a") {
        KestrelError::Type { message, .. } => {
            assert!(message.contains("constant"), "{message}");
        }
        other => panic!("expected type error, got {other}"),
    }
    match error("SELECT a FROM t LIMIT 1 OFFSET b") {
        KestrelError::Type { message, .. } => {
            assert!(message.contains("constant"), "{message}");
        }
        other => panic!("expected type error, got {other}"),
    }
}

#[test]
fn catalog_errors() {
    let mut db = Database::open_memory().unwrap();
    db.execute_simple("CREATE TABLE t (a INT)").unwrap();
    match db.execute_simple("CREATE TABLE t (a INT)").unwrap_err() {
        KestrelError::Catalog(message) => {
            assert!(message.contains("already exists"), "{message}");
        }
        other => panic!("expected catalog error, got {other}"),
    }
    match db
        .execute_simple("CREATE INDEX i ON missing (a)")
        .unwrap_err()
    {
        KestrelError::Catalog(message) => {
            assert!(message.contains("does not exist"), "{message}");
        }
        other => panic!("expected catalog error, got {other}"),
    }
}
