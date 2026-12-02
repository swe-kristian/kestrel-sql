// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Parser golden checks: statement shapes, expression precedence, and error
//! spans. Each case is a SQL string paired with the AST properties that must
//! hold; the goal is to catch grammar drift, not to pretty-print the AST.

use kestrel_sql::sql::ast::*;
use kestrel_sql::sql::lexer::{tokenize, Keyword, TokenKind};
use kestrel_sql::sql::parser::{parse_expression, parse_statements};
use kestrel_sql::types::{DataType, Value};
use kestrel_sql::{KestrelError, Span};

fn one(sql: &str) -> Stmt {
    let mut stmts = parse_statements(sql).expect(sql);
    assert_eq!(stmts.len(), 1, "{sql}: expected one statement");
    stmts.remove(0)
}

fn select(sql: &str) -> SelectStmt {
    match one(sql) {
        Stmt::Select(s) => *s,
        other => panic!("expected SELECT, got {other:?}"),
    }
}

fn expr(sql: &str) -> Expr {
    parse_expression(sql).expect(sql)
}

fn binop(e: &Expr) -> (BinOp, &Expr, &Expr) {
    match e {
        Expr::Binary {
            op, left, right, ..
        } => (*op, left, right),
        other => panic!("expected binary expression, got {other:?}"),
    }
}

fn lit(e: &Expr) -> Value {
    match e {
        Expr::Literal { value, .. } => value.clone(),
        other => panic!("expected literal, got {other:?}"),
    }
}

fn column(e: &Expr) -> (Option<&str>, &str) {
    match e {
        Expr::Column { table, name, .. } => (table.as_deref(), name.as_str()),
        other => panic!("expected column, got {other:?}"),
    }
}

#[test]
fn create_table_types_constraints_and_primary_key() {
    match one(
        "CREATE TABLE t (a INT PRIMARY KEY, b BIGINT NOT NULL, c VARCHAR(12), \
         d DOUBLE, e BOOL, f TEXT, PRIMARY KEY (a, b))",
    ) {
        Stmt::CreateTable {
            name,
            columns,
            table_pk,
            if_not_exists,
        } => {
            assert_eq!(name.name, "t");
            assert!(!if_not_exists);
            let types: Vec<DataType> = columns.iter().map(|c| c.data_type).collect();
            assert_eq!(
                types,
                vec![
                    DataType::Int,
                    DataType::BigInt,
                    DataType::Varchar(12),
                    DataType::Double,
                    DataType::Bool,
                    DataType::Text
                ]
            );
            assert!(columns[0]
                .constraints
                .contains(&ColumnConstraint::PrimaryKey));
            assert!(columns[1].constraints.contains(&ColumnConstraint::NotNull));
            let pk: Vec<&str> = table_pk.iter().map(|i| i.name.as_str()).collect();
            assert_eq!(pk, vec!["a", "b"]);
        }
        other => panic!("expected CREATE TABLE, got {other:?}"),
    }
}

#[test]
fn drop_index_if_exists_and_ddl_variants() {
    match one("DROP TABLE IF EXISTS old") {
        Stmt::DropTable { name, if_exists } => {
            assert_eq!(name.name, "old");
            assert!(if_exists);
        }
        other => panic!("expected DROP TABLE, got {other:?}"),
    }
    match one("CREATE UNIQUE INDEX IF NOT EXISTS t_ab ON t (a, b DESC)") {
        Stmt::CreateIndex {
            name,
            table,
            columns,
            unique,
            if_not_exists,
        } => {
            assert_eq!(name.name, "t_ab");
            assert_eq!(table.name, "t");
            assert_eq!(columns.len(), 2);
            assert!(unique);
            assert!(if_not_exists);
        }
        other => panic!("expected CREATE INDEX, got {other:?}"),
    }
    match one("CREATE TABLE IF NOT EXISTS t (a INT)") {
        Stmt::CreateTable { if_not_exists, .. } => assert!(if_not_exists),
        other => panic!("expected CREATE TABLE, got {other:?}"),
    }
}

#[test]
fn insert_update_delete_shapes() {
    match one("INSERT INTO t (a, b) VALUES (1, 'x'), (2, 'y')") {
        Stmt::Insert {
            table,
            columns,
            rows,
        } => {
            assert_eq!(table.name, "t");
            let cols: Vec<&str> = columns
                .as_ref()
                .expect("column list")
                .iter()
                .map(|c| c.name.as_str())
                .collect();
            assert_eq!(cols, vec!["a", "b"]);
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].len(), 2);
        }
        other => panic!("expected INSERT, got {other:?}"),
    }
    match one("UPDATE t SET a = a + 1, b = 'z' WHERE a > 3") {
        Stmt::Update {
            table,
            assignments,
            selection,
        } => {
            assert_eq!(table.name, "t");
            assert_eq!(assignments.len(), 2);
            assert_eq!(assignments[0].0.name, "a");
            assert!(selection.is_some());
        }
        other => panic!("expected UPDATE, got {other:?}"),
    }
    match one("DELETE FROM t WHERE a IS NULL") {
        Stmt::Delete { table, selection } => {
            assert_eq!(table.name, "t");
            assert!(matches!(selection, Some(Expr::IsNull { .. })));
        }
        other => panic!("expected DELETE, got {other:?}"),
    }
}

#[test]
fn select_clause_coverage() {
    let s = select(
        "SELECT DISTINCT c.a AS x, t.*, COUNT(*), ABS(-1) \
         FROM t JOIN c ON t.id = c.id LEFT JOIN d ON d.id = c.id \
         WHERE c.a BETWEEN 1 AND 10 AND c.b IN (1, 2, 3) OR c.c LIKE 'a%' \
         AND c.d IS NOT NULL \
         GROUP BY c.a HAVING COUNT(*) > 1 \
         ORDER BY x DESC, c.a ASC LIMIT 5 OFFSET 2",
    );
    assert!(s.distinct);
    assert_eq!(s.items.len(), 4);
    assert!(matches!(s.items[0], SelectItem::Expr { .. }));
    assert!(matches!(s.items[1], SelectItem::Star { table: Some(_) }));
    assert_eq!(s.from.len(), 3);
    assert_eq!(s.from[1].join.as_ref().map(|j| j.0), Some(JoinKind::Inner));
    assert_eq!(s.from[2].join.as_ref().map(|j| j.0), Some(JoinKind::Left));
    assert!(s.selection.is_some());
    assert_eq!(s.group_by.len(), 1);
    assert!(s.having.is_some());
    assert_eq!(s.order_by.len(), 2);
    assert!(!s.order_by[0].asc);
    assert!(s.order_by[1].asc);
    assert!(s.limit.is_some());
    assert!(s.offset.is_some());
}

#[test]
fn expression_precedence() {
    let add_expr = expr("1 + 2 * 3");
    let add = binop(&add_expr);
    assert_eq!(add.0, BinOp::Add);
    assert_eq!(lit(add.1), Value::Int(1));
    let mul = binop(add.2);
    assert_eq!(mul.0, BinOp::Mul);
    assert_eq!(lit(mul.1), Value::Int(2));
    assert_eq!(lit(mul.2), Value::Int(3));

    let or_expr = expr("a OR b AND c");
    let or = binop(&or_expr);
    assert_eq!(or.0, BinOp::Or);
    assert_eq!(column(or.1), (None, "a"));
    let and = binop(or.2);
    assert_eq!(and.0, BinOp::And);

    let not = expr("NOT a = b");
    match not {
        Expr::Unary { op: UnOp::Not, .. } => {}
        other => panic!("expected NOT, got {other:?}"),
    }

    let cmp_expr = expr("a + 1 > b - 2");
    let cmp = binop(&cmp_expr);
    assert_eq!(cmp.0, BinOp::Gt);
    assert_eq!(binop(cmp.1).0, BinOp::Add);
    assert_eq!(binop(cmp.2).0, BinOp::Sub);
}

#[test]
fn case_functions_and_subquery() {
    match expr("CASE x WHEN 1 THEN 'one' WHEN 2 THEN 'two' ELSE 'many' END") {
        Expr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            assert!(operand.is_some());
            assert_eq!(branches.len(), 2);
            assert!(else_expr.is_some());
        }
        other => panic!("expected CASE, got {other:?}"),
    }
    match expr("COALESCE(a, b, 'x')") {
        Expr::Func { name, args, .. } => {
            assert_eq!(name, "COALESCE");
            assert_eq!(args.len(), 3);
        }
        other => panic!("expected function, got {other:?}"),
    }
    match expr("(SELECT MAX(v) FROM t)") {
        Expr::Subquery { stmt, .. } => {
            assert!(!stmt.items.is_empty());
        }
        other => panic!("expected subquery, got {other:?}"),
    }
}

#[test]
fn tokens_carry_line_and_column() {
    let tokens = tokenize("SELECT\n  a,\n  b FROM t").unwrap();
    assert_eq!(tokens[0].kind, TokenKind::Keyword(Keyword::Select));
    assert_eq!(tokens[0].span, Span::new(1, 1));
    assert_eq!(tokens[1].kind, TokenKind::Ident("a".into()));
    assert_eq!(tokens[1].span, Span::new(2, 3));
    assert_eq!(tokens[4].kind, TokenKind::Keyword(Keyword::From));
    assert_eq!(tokens[4].span, Span::new(3, 5));
}

#[test]
fn errors_report_the_offending_span() {
    let err = parse_statements("SELECT a\n  FROM WHERE").unwrap_err();
    match err {
        KestrelError::Parse { span, .. } => assert_eq!(span, Span::new(2, 8)),
        other => panic!("expected parse error, got {other}"),
    }
    let err = parse_statements("SELECT 'unterminated").unwrap_err();
    match err {
        KestrelError::Lex { span, .. } => assert_eq!(span, Span::new(1, 8)),
        other => panic!("expected lex error, got {other}"),
    }
    let err = parse_expression("1 +").unwrap_err();
    assert!(matches!(err, KestrelError::Parse { .. }));
}

#[test]
fn statements_split_on_semicolons_and_comments() {
    let stmts = parse_statements(
        "CREATE TABLE t (a INT); -- comment\n\
         INSERT INTO t VALUES (1); /* block\ncomment */ SELECT a FROM t;",
    )
    .unwrap();
    assert_eq!(stmts.len(), 3);
    assert!(matches!(stmts[0], Stmt::CreateTable { .. }));
    assert!(matches!(stmts[1], Stmt::Insert { .. }));
    assert!(matches!(stmts[2], Stmt::Select(_)));
}
