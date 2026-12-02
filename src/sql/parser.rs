// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Recursive descent parser producing the typed AST. The grammar is a
//! pragmatic SQL subset: see docs/API.md for the exact surface.

use crate::error::{KestrelError, Result, Span};
use crate::types::{DataType, Value};

use super::ast::{
    BinOp, ColumnConstraint, ColumnDef, Expr, Ident, IsolationLevel, JoinKind, OrderKey,
    SelectItem, SelectStmt, Stmt, TableRef, UnOp,
};
use super::lexer::{tokenize, Keyword, Token, TokenKind};

pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

pub fn parse_statements(sql: &str) -> Result<Vec<Stmt>> {
    let tokens = tokenize(sql)?;
    let mut parser = Parser { tokens, pos: 0 };
    let mut stmts = Vec::new();
    while !parser.at_eof() {
        parser.consume_semis();
        if parser.at_eof() {
            break;
        }
        stmts.push(parser.parse_statement()?);
        if !parser.at_eof() {
            parser.expect_semi()?;
        }
    }
    Ok(stmts)
}

pub fn parse_expression(sql: &str) -> Result<Expr> {
    let tokens = tokenize(sql)?;
    let mut parser = Parser { tokens, pos: 0 };
    let expr = parser.parse_expr()?;
    parser.consume_semis();
    if !parser.at_eof() {
        return Err(KestrelError::parse(
            format!("unexpected trailing input: {}", parser.peek().kind),
            parser.peek().span,
        ));
    }
    Ok(expr)
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.tokens[self.pos.min(self.tokens.len() - 1)]
    }

    fn peek_kind(&self) -> &TokenKind {
        &self.peek().kind
    }

    fn bump(&mut self) -> Token {
        let t = self.tokens[self.pos.min(self.tokens.len() - 1)].clone();
        if self.pos < self.tokens.len() - 1 {
            self.pos += 1;
        }
        t
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek_kind(), TokenKind::Eof)
    }

    fn consume_semis(&mut self) {
        while matches!(self.peek_kind(), TokenKind::Semi) {
            self.bump();
        }
    }

    fn expect_semi(&mut self) -> Result<()> {
        if matches!(self.peek_kind(), TokenKind::Semi | TokenKind::Eof) {
            self.consume_semis();
            Ok(())
        } else {
            Err(self.unexpected("expected ';' or end of input"))
        }
    }

    fn unexpected(&self, what: &str) -> KestrelError {
        KestrelError::parse(
            format!("{what}, found {}", self.peek().kind),
            self.peek().span,
        )
    }

    fn accept_keyword(&mut self, kw: Keyword) -> bool {
        if *self.peek_kind() == TokenKind::Keyword(kw) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect_keyword(&mut self, kw: Keyword) -> Result<Span> {
        if *self.peek_kind() == TokenKind::Keyword(kw) {
            Ok(self.bump().span)
        } else {
            Err(self.unexpected(&format!("expected {kw:?}")))
        }
    }

    fn accept(&mut self, kind: &TokenKind) -> bool {
        if self.peek_kind() == kind {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, kind: &TokenKind) -> Result<Span> {
        if self.peek_kind() == kind {
            Ok(self.bump().span)
        } else {
            Err(self.unexpected(&format!("expected {kind}")))
        }
    }

    fn ident(&mut self) -> Result<Ident> {
        match self.peek_kind().clone() {
            TokenKind::Ident(name) => {
                let span = self.bump().span;
                Ok(Ident { name, span })
            }
            _ => Err(self.unexpected("expected identifier")),
        }
    }

    fn maybe_alias(&mut self) -> Result<Option<Ident>> {
        if self.accept_keyword(Keyword::As) {
            return Ok(Some(self.ident()?));
        }
        if let TokenKind::Ident(name) = self.peek_kind() {
            let name = name.clone();
            let span = self.bump().span;
            return Ok(Some(Ident { name, span }));
        }
        Ok(None)
    }

    fn parse_statement(&mut self) -> Result<Stmt> {
        let span = self.peek().span;
        match self.peek_kind().clone() {
            TokenKind::Keyword(Keyword::Create) => self.parse_create(),
            TokenKind::Keyword(Keyword::Drop) => self.parse_drop(),
            TokenKind::Keyword(Keyword::Insert) => self.parse_insert(),
            TokenKind::Keyword(Keyword::Update) => self.parse_update(),
            TokenKind::Keyword(Keyword::Delete) => self.parse_delete(),
            TokenKind::Keyword(Keyword::Select) => Ok(Stmt::Select(Box::new(self.parse_select()?))),
            TokenKind::Keyword(Keyword::Explain) => self.parse_explain(),
            TokenKind::Keyword(Keyword::Begin) => self.parse_begin(),
            TokenKind::Keyword(Keyword::Commit) => {
                self.bump();
                self.accept_keyword(Keyword::Transaction);
                Ok(Stmt::Commit)
            }
            TokenKind::Keyword(Keyword::Rollback) => {
                self.bump();
                self.accept_keyword(Keyword::Transaction);
                Ok(Stmt::Rollback)
            }
            TokenKind::Keyword(Keyword::Analyze) => {
                self.bump();
                let table = if let TokenKind::Ident(_) = self.peek_kind() {
                    Some(self.ident()?)
                } else {
                    None
                };
                Ok(Stmt::Analyze { table })
            }
            _ => Err(KestrelError::parse(
                format!("expected a SQL statement, found {}", self.peek().kind),
                span,
            )),
        }
    }

    fn parse_if_not_exists(&mut self) -> Result<bool> {
        if self.accept_keyword(Keyword::If) {
            self.expect_keyword(Keyword::Not)?;
            self.expect_keyword(Keyword::Exists)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_if_exists(&mut self) -> Result<bool> {
        if self.accept_keyword(Keyword::If) {
            self.expect_keyword(Keyword::Exists)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_create(&mut self) -> Result<Stmt> {
        self.expect_keyword(Keyword::Create)?;
        let unique = self.accept_keyword(Keyword::Unique);
        if self.accept_keyword(Keyword::Table) {
            let if_not_exists = self.parse_if_not_exists()?;
            let name = self.ident()?;
            self.expect(&TokenKind::LParen)?;
            let mut columns = Vec::new();
            let mut table_pk = Vec::new();
            loop {
                if self.accept_keyword(Keyword::Primary) {
                    self.expect_keyword(Keyword::Key)?;
                    self.expect(&TokenKind::LParen)?;
                    loop {
                        table_pk.push(self.ident()?);
                        if !self.accept(&TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect(&TokenKind::RParen)?;
                } else {
                    columns.push(self.parse_column_def()?);
                }
                if self.accept(&TokenKind::Comma) {
                    continue;
                }
                self.expect(&TokenKind::RParen)?;
                break;
            }
            Ok(Stmt::CreateTable {
                name,
                columns,
                table_pk,
                if_not_exists,
            })
        } else {
            self.expect_keyword(Keyword::Index)?;
            let if_not_exists = self.parse_if_not_exists()?;
            let name = self.ident()?;
            self.expect_keyword(Keyword::On)?;
            let table = self.ident()?;
            self.expect(&TokenKind::LParen)?;
            let mut columns = Vec::new();
            loop {
                columns.push(self.ident()?);
                if self.accept_keyword(Keyword::Asc) || self.accept_keyword(Keyword::Desc) {
                    // Direction is accepted for compatibility and ignored;
                    // every index key is stored ascending.
                }
                if !self.accept(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RParen)?;
            Ok(Stmt::CreateIndex {
                name,
                table,
                columns,
                unique,
                if_not_exists,
            })
        }
    }

    fn parse_column_def(&mut self) -> Result<ColumnDef> {
        let name = self.ident()?;
        let data_type = self.parse_data_type()?;
        let mut constraints = Vec::new();
        loop {
            if self.accept_keyword(Keyword::Not) {
                self.expect_keyword(Keyword::Null)?;
                constraints.push(ColumnConstraint::NotNull);
            } else if self.accept_keyword(Keyword::Primary) {
                self.expect_keyword(Keyword::Key)?;
                constraints.push(ColumnConstraint::PrimaryKey);
            } else {
                break;
            }
        }
        Ok(ColumnDef {
            name,
            data_type,
            constraints,
        })
    }

    fn parse_data_type(&mut self) -> Result<DataType> {
        let kw = match self.peek_kind() {
            TokenKind::Keyword(kw) => *kw,
            _ => return Err(self.unexpected("expected a data type")),
        };
        match kw {
            Keyword::Int | Keyword::Integer => {
                self.bump();
                Ok(DataType::Int)
            }
            Keyword::Bigint => {
                self.bump();
                Ok(DataType::BigInt)
            }
            Keyword::Text => {
                self.bump();
                Ok(DataType::Text)
            }
            Keyword::Double => {
                self.bump();
                Ok(DataType::Double)
            }
            Keyword::Bool | Keyword::Boolean => {
                self.bump();
                Ok(DataType::Bool)
            }
            Keyword::Varchar => {
                self.bump();
                self.expect(&TokenKind::LParen)?;
                let n = match self.peek_kind().clone() {
                    TokenKind::Int(text) => {
                        self.bump();
                        text.parse::<u32>().map_err(|_| {
                            KestrelError::parse("VARCHAR length out of range", self.peek().span)
                        })?
                    }
                    _ => return Err(self.unexpected("expected VARCHAR length")),
                };
                self.expect(&TokenKind::RParen)?;
                Ok(DataType::Varchar(n))
            }
            _ => Err(self.unexpected("expected a data type")),
        }
    }

    fn parse_drop(&mut self) -> Result<Stmt> {
        self.expect_keyword(Keyword::Drop)?;
        self.expect_keyword(Keyword::Table)?;
        let if_exists = self.parse_if_exists()?;
        let name = self.ident()?;
        Ok(Stmt::DropTable { name, if_exists })
    }

    fn parse_insert(&mut self) -> Result<Stmt> {
        self.expect_keyword(Keyword::Insert)?;
        self.expect_keyword(Keyword::Into)?;
        let table = self.ident()?;
        let columns = if self.accept(&TokenKind::LParen) {
            let mut cols = Vec::new();
            loop {
                cols.push(self.ident()?);
                if !self.accept(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RParen)?;
            Some(cols)
        } else {
            None
        };
        self.expect_keyword(Keyword::Values)?;
        let mut rows = Vec::new();
        loop {
            self.expect(&TokenKind::LParen)?;
            let mut row = Vec::new();
            loop {
                row.push(self.parse_expr()?);
                if !self.accept(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RParen)?;
            rows.push(row);
            if !self.accept(&TokenKind::Comma) {
                break;
            }
        }
        Ok(Stmt::Insert {
            table,
            columns,
            rows,
        })
    }

    fn parse_update(&mut self) -> Result<Stmt> {
        self.expect_keyword(Keyword::Update)?;
        let table = self.ident()?;
        self.expect_keyword(Keyword::Set)?;
        let mut assignments = Vec::new();
        loop {
            let col = self.ident()?;
            self.expect(&TokenKind::Eq)?;
            let value = self.parse_expr()?;
            assignments.push((col, value));
            if !self.accept(&TokenKind::Comma) {
                break;
            }
        }
        let selection = if self.accept_keyword(Keyword::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Stmt::Update {
            table,
            assignments,
            selection,
        })
    }

    fn parse_delete(&mut self) -> Result<Stmt> {
        self.expect_keyword(Keyword::Delete)?;
        self.expect_keyword(Keyword::From)?;
        let table = self.ident()?;
        let selection = if self.accept_keyword(Keyword::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Stmt::Delete { table, selection })
    }

    fn parse_explain(&mut self) -> Result<Stmt> {
        self.expect_keyword(Keyword::Explain)?;
        let analyze = self.accept_keyword(Keyword::Analyze);
        let stmt = self.parse_statement()?;
        Ok(Stmt::Explain {
            analyze,
            stmt: Box::new(stmt),
        })
    }

    fn parse_begin(&mut self) -> Result<Stmt> {
        self.expect_keyword(Keyword::Begin)?;
        self.accept_keyword(Keyword::Transaction);
        let mut isolation = IsolationLevel::Snapshot;
        if self.accept_keyword(Keyword::Isolation) {
            self.expect_keyword(Keyword::Level)?;
            if self.accept_keyword(Keyword::Read) {
                self.expect_keyword(Keyword::Committed)?;
                isolation = IsolationLevel::ReadCommitted;
            } else if self.accept_keyword(Keyword::Snapshot) {
                isolation = IsolationLevel::Snapshot;
            } else {
                return Err(self.unexpected("expected READ COMMITTED or SNAPSHOT"));
            }
        }
        Ok(Stmt::Begin { isolation })
    }

    fn parse_select(&mut self) -> Result<SelectStmt> {
        self.expect_keyword(Keyword::Select)?;
        let distinct = self.accept_keyword(Keyword::Distinct);
        let mut items = Vec::new();
        loop {
            items.push(self.parse_select_item()?);
            if !self.accept(&TokenKind::Comma) {
                break;
            }
        }
        let mut from = Vec::new();
        if self.accept_keyword(Keyword::From) {
            from.push(self.parse_table_ref()?);
            loop {
                match self.peek_kind() {
                    TokenKind::Comma => {
                        self.bump();
                        let next = self.parse_table_ref()?;
                        from.push(TableRef {
                            join: Some((JoinKind::Inner, None)),
                            ..next
                        });
                    }
                    TokenKind::Keyword(Keyword::Inner)
                    | TokenKind::Keyword(Keyword::Left)
                    | TokenKind::Keyword(Keyword::Join) => {
                        let kind = self.parse_join_kind()?;
                        let next = self.parse_table_ref()?;
                        let on = if self.accept_keyword(Keyword::On) {
                            Some(self.parse_expr()?)
                        } else {
                            None
                        };
                        from.push(TableRef {
                            join: Some((kind, on)),
                            ..next
                        });
                    }
                    _ => break,
                }
            }
        }
        let selection = if self.accept_keyword(Keyword::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let mut group_by = Vec::new();
        if self.accept_keyword(Keyword::Group) {
            self.expect_keyword(Keyword::By)?;
            loop {
                group_by.push(self.parse_expr()?);
                if !self.accept(&TokenKind::Comma) {
                    break;
                }
            }
        }
        let having = if self.accept_keyword(Keyword::Having) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let mut order_by = Vec::new();
        if self.accept_keyword(Keyword::Order) {
            self.expect_keyword(Keyword::By)?;
            loop {
                let expr = self.parse_expr()?;
                let asc = if self.accept_keyword(Keyword::Desc) {
                    false
                } else {
                    self.accept_keyword(Keyword::Asc);
                    true
                };
                order_by.push(OrderKey { expr, asc });
                if !self.accept(&TokenKind::Comma) {
                    break;
                }
            }
        }
        let mut limit = None;
        let mut offset = None;
        if self.accept_keyword(Keyword::Limit) {
            limit = Some(self.parse_expr()?);
            if self.accept_keyword(Keyword::Offset) {
                offset = Some(self.parse_expr()?);
            }
        } else if self.accept_keyword(Keyword::Offset) {
            offset = Some(self.parse_expr()?);
        }
        Ok(SelectStmt {
            distinct,
            items,
            from,
            selection,
            group_by,
            having,
            order_by,
            limit,
            offset,
        })
    }

    fn parse_select_item(&mut self) -> Result<SelectItem> {
        if *self.peek_kind() == TokenKind::Star {
            self.bump();
            return Ok(SelectItem::Star { table: None });
        }
        if let TokenKind::Ident(name) = self.peek_kind() {
            let name = name.clone();
            if matches!(
                self.tokens.get(self.pos + 1).map(|t| &t.kind),
                Some(TokenKind::Dot)
            ) && matches!(
                self.tokens.get(self.pos + 2).map(|t| &t.kind),
                Some(TokenKind::Star)
            ) {
                let span = self.bump().span;
                self.bump();
                self.bump();
                return Ok(SelectItem::Star {
                    table: Some(Ident { name, span }),
                });
            }
        }
        let expr = self.parse_expr()?;
        let alias = self.maybe_alias()?;
        Ok(SelectItem::Expr { expr, alias })
    }

    fn parse_join_kind(&mut self) -> Result<JoinKind> {
        if self.accept_keyword(Keyword::Left) {
            self.accept_keyword(Keyword::Outer);
            self.expect_keyword(Keyword::Join)?;
            return Ok(JoinKind::Left);
        }
        self.accept_keyword(Keyword::Inner);
        self.expect_keyword(Keyword::Join)?;
        Ok(JoinKind::Inner)
    }

    fn parse_table_ref(&mut self) -> Result<TableRef> {
        let name = self.ident()?;
        let alias = self.maybe_alias()?;
        Ok(TableRef {
            name,
            alias,
            join: None,
        })
    }

    fn parse_expr(&mut self) -> Result<Expr> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> Result<Expr> {
        let mut left = self.parse_and()?;
        while *self.peek_kind() == TokenKind::Keyword(Keyword::Or) {
            let span = self.bump().span;
            let right = self.parse_and()?;
            left = Expr::Binary {
                op: BinOp::Or,
                left: Box::new(left),
                right: Box::new(right),
                span,
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr> {
        let mut left = self.parse_not()?;
        while *self.peek_kind() == TokenKind::Keyword(Keyword::And) {
            let span = self.bump().span;
            let right = self.parse_not()?;
            left = Expr::Binary {
                op: BinOp::And,
                left: Box::new(left),
                right: Box::new(right),
                span,
            };
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Expr> {
        if *self.peek_kind() == TokenKind::Keyword(Keyword::Not) {
            let span = self.bump().span;
            let expr = self.parse_not()?;
            return Ok(Expr::Unary {
                op: UnOp::Not,
                expr: Box::new(expr),
                span,
            });
        }
        self.parse_comparison()
    }

    fn parse_comparison(&mut self) -> Result<Expr> {
        let mut left = self.parse_additive()?;
        loop {
            let op = match self.peek_kind() {
                TokenKind::Eq => Some(BinOp::Eq),
                TokenKind::Ne => Some(BinOp::Ne),
                TokenKind::Lt => Some(BinOp::Lt),
                TokenKind::Le => Some(BinOp::Le),
                TokenKind::Gt => Some(BinOp::Gt),
                TokenKind::Ge => Some(BinOp::Ge),
                _ => None,
            };
            if let Some(op) = op {
                let span = self.bump().span;
                let right = self.parse_additive()?;
                left = Expr::Binary {
                    op,
                    left: Box::new(left),
                    right: Box::new(right),
                    span,
                };
                continue;
            }
            let negated = if *self.peek_kind() == TokenKind::Keyword(Keyword::Not) {
                self.bump();
                true
            } else {
                false
            };
            if self.accept_keyword(Keyword::Is) {
                let is_not = self.accept_keyword(Keyword::Not);
                self.expect_keyword(Keyword::Null)?;
                let span = left.span();
                left = Expr::IsNull {
                    expr: Box::new(left),
                    negated: is_not,
                    span,
                };
                continue;
            }
            if self.accept_keyword(Keyword::Between) {
                let span = left.span();
                let low = self.parse_additive()?;
                self.expect_keyword(Keyword::And)?;
                let high = self.parse_additive()?;
                left = Expr::Between {
                    expr: Box::new(left),
                    low: Box::new(low),
                    high: Box::new(high),
                    negated,
                    span,
                };
                continue;
            }
            if self.accept_keyword(Keyword::Like) {
                let span = left.span();
                let pattern = self.parse_additive()?;
                left = Expr::Like {
                    expr: Box::new(left),
                    pattern: Box::new(pattern),
                    negated,
                    span,
                };
                continue;
            }
            if self.accept_keyword(Keyword::In) {
                let span = left.span();
                self.expect(&TokenKind::LParen)?;
                if *self.peek_kind() == TokenKind::Keyword(Keyword::Select) {
                    return Err(KestrelError::parse(
                        "IN (SELECT ...) subqueries are not supported; use a scalar subquery",
                        span,
                    ));
                }
                let mut list = Vec::new();
                loop {
                    list.push(self.parse_expr()?);
                    if !self.accept(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RParen)?;
                left = Expr::In {
                    expr: Box::new(left),
                    list,
                    negated,
                    span,
                };
                continue;
            }
            if negated {
                return Err(self.unexpected("expected BETWEEN, LIKE, or IN after NOT"));
            }
            return Ok(left);
        }
    }

    fn parse_additive(&mut self) -> Result<Expr> {
        let mut left = self.parse_term()?;
        loop {
            let op = match self.peek_kind() {
                TokenKind::Plus => BinOp::Add,
                TokenKind::Minus => BinOp::Sub,
                _ => return Ok(left),
            };
            let span = self.bump().span;
            let right = self.parse_term()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
                span,
            };
        }
    }

    fn parse_term(&mut self) -> Result<Expr> {
        let mut left = self.parse_unary()?;
        loop {
            let op = match self.peek_kind() {
                TokenKind::Star => BinOp::Mul,
                TokenKind::Slash => BinOp::Div,
                TokenKind::Percent => BinOp::Mod,
                _ => return Ok(left),
            };
            let span = self.bump().span;
            let right = self.parse_unary()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
                span,
            };
        }
    }

    fn parse_unary(&mut self) -> Result<Expr> {
        match self.peek_kind() {
            TokenKind::Minus => {
                let span = self.bump().span;
                let expr = self.parse_unary()?;
                Ok(Expr::Unary {
                    op: UnOp::Neg,
                    expr: Box::new(expr),
                    span,
                })
            }
            TokenKind::Plus => {
                self.bump();
                self.parse_unary()
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<Expr> {
        let span = self.peek().span;
        match self.peek_kind().clone() {
            TokenKind::Int(text) => {
                self.bump();
                let value = text.parse::<i64>().map_err(|_| {
                    KestrelError::parse(
                        format!("integer literal {text} does not fit in 64 bits"),
                        span,
                    )
                })?;
                Ok(Expr::Literal {
                    value: Value::Int(value),
                    span,
                })
            }
            TokenKind::Float(text) => {
                self.bump();
                let value: f64 = text.parse().map_err(|_| {
                    KestrelError::parse(format!("invalid float literal {text}"), span)
                })?;
                Ok(Expr::Literal {
                    value: Value::Double(value),
                    span,
                })
            }
            TokenKind::Str(s) => {
                self.bump();
                Ok(Expr::Literal {
                    value: Value::Text(s),
                    span,
                })
            }
            TokenKind::Keyword(Keyword::True) => {
                self.bump();
                Ok(Expr::Literal {
                    value: Value::Bool(true),
                    span,
                })
            }
            TokenKind::Keyword(Keyword::False) => {
                self.bump();
                Ok(Expr::Literal {
                    value: Value::Bool(false),
                    span,
                })
            }
            TokenKind::Keyword(Keyword::Null) => {
                self.bump();
                Ok(Expr::Literal {
                    value: Value::Null,
                    span,
                })
            }
            TokenKind::Keyword(Keyword::Case) => self.parse_case(),
            TokenKind::LParen => {
                self.bump();
                if *self.peek_kind() == TokenKind::Keyword(Keyword::Select) {
                    let stmt = self.parse_select()?;
                    self.expect(&TokenKind::RParen)?;
                    return Ok(Expr::Subquery {
                        stmt: Box::new(stmt),
                        span,
                    });
                }
                let expr = self.parse_expr()?;
                self.expect(&TokenKind::RParen)?;
                Ok(expr)
            }
            TokenKind::Ident(name) => {
                self.bump();
                if *self.peek_kind() == TokenKind::LParen {
                    self.bump();
                    if *self.peek_kind() == TokenKind::Star {
                        let star_span = self.bump().span;
                        self.expect(&TokenKind::RParen)?;
                        if !name.eq_ignore_ascii_case("count") {
                            return Err(KestrelError::parse(
                                "'*' is only a valid argument to COUNT",
                                star_span,
                            ));
                        }
                        return Ok(Expr::Func {
                            name: "COUNT".to_string(),
                            args: vec![Expr::Literal {
                                value: Value::Int(1),
                                span: star_span,
                            }],
                            span,
                        });
                    }
                    let mut args = Vec::new();
                    if *self.peek_kind() != TokenKind::RParen {
                        loop {
                            args.push(self.parse_expr()?);
                            if !self.accept(&TokenKind::Comma) {
                                break;
                            }
                        }
                    }
                    self.expect(&TokenKind::RParen)?;
                    let canonical = name.to_ascii_uppercase();
                    return Ok(Expr::Func {
                        name: canonical,
                        args,
                        span,
                    });
                }
                if *self.peek_kind() == TokenKind::Dot {
                    self.bump();
                    let col = self.ident()?;
                    return Ok(Expr::Column {
                        table: Some(name),
                        name: col.name,
                        span,
                    });
                }
                Ok(Expr::Column {
                    table: None,
                    name,
                    span,
                })
            }
            _ => Err(self.unexpected("expected an expression")),
        }
    }

    fn parse_case(&mut self) -> Result<Expr> {
        let span = self.expect_keyword(Keyword::Case)?;
        let operand = if *self.peek_kind() != TokenKind::Keyword(Keyword::When) {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        let mut branches = Vec::new();
        while self.accept_keyword(Keyword::When) {
            let when = self.parse_expr()?;
            self.expect_keyword(Keyword::Then)?;
            let then = self.parse_expr()?;
            branches.push((when, then));
        }
        if branches.is_empty() {
            return Err(self.unexpected("expected at least one WHEN branch"));
        }
        let else_expr = if self.accept_keyword(Keyword::Else) {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        self.expect_keyword(Keyword::End)?;
        Ok(Expr::Case {
            operand,
            branches,
            else_expr,
            span,
        })
    }
}
