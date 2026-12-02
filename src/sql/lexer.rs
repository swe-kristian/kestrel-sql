// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Tokenizer. Produces tokens with line/column spans so later stages can
//! report errors that point at real input positions.

use std::fmt;

use crate::error::{KestrelError, Result, Span};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Keyword {
    Select,
    From,
    Where,
    Group,
    By,
    Having,
    Order,
    Limit,
    Offset,
    As,
    And,
    Or,
    Not,
    In,
    Between,
    Like,
    Is,
    Null,
    Case,
    When,
    Then,
    Else,
    End,
    Distinct,
    Inner,
    Left,
    Outer,
    Join,
    On,
    Insert,
    Into,
    Values,
    Update,
    Set,
    Delete,
    Create,
    Table,
    Drop,
    Index,
    Unique,
    Primary,
    Key,
    If,
    Exists,
    Int,
    Integer,
    Bigint,
    Text,
    Varchar,
    Double,
    Bool,
    Boolean,
    True,
    False,
    Asc,
    Desc,
    Explain,
    Analyze,
    Begin,
    Commit,
    Rollback,
    Transaction,
    Isolation,
    Level,
    Read,
    Snapshot,
    Committed,
}

const KEYWORDS: &[(&str, Keyword)] = &[
    ("SELECT", Keyword::Select),
    ("FROM", Keyword::From),
    ("WHERE", Keyword::Where),
    ("GROUP", Keyword::Group),
    ("BY", Keyword::By),
    ("HAVING", Keyword::Having),
    ("ORDER", Keyword::Order),
    ("LIMIT", Keyword::Limit),
    ("OFFSET", Keyword::Offset),
    ("AS", Keyword::As),
    ("AND", Keyword::And),
    ("OR", Keyword::Or),
    ("NOT", Keyword::Not),
    ("IN", Keyword::In),
    ("BETWEEN", Keyword::Between),
    ("LIKE", Keyword::Like),
    ("IS", Keyword::Is),
    ("NULL", Keyword::Null),
    ("CASE", Keyword::Case),
    ("WHEN", Keyword::When),
    ("THEN", Keyword::Then),
    ("ELSE", Keyword::Else),
    ("END", Keyword::End),
    ("DISTINCT", Keyword::Distinct),
    ("INNER", Keyword::Inner),
    ("LEFT", Keyword::Left),
    ("OUTER", Keyword::Outer),
    ("JOIN", Keyword::Join),
    ("ON", Keyword::On),
    ("INSERT", Keyword::Insert),
    ("INTO", Keyword::Into),
    ("VALUES", Keyword::Values),
    ("UPDATE", Keyword::Update),
    ("SET", Keyword::Set),
    ("DELETE", Keyword::Delete),
    ("CREATE", Keyword::Create),
    ("TABLE", Keyword::Table),
    ("DROP", Keyword::Drop),
    ("INDEX", Keyword::Index),
    ("UNIQUE", Keyword::Unique),
    ("PRIMARY", Keyword::Primary),
    ("KEY", Keyword::Key),
    ("IF", Keyword::If),
    ("EXISTS", Keyword::Exists),
    ("INT", Keyword::Int),
    ("INTEGER", Keyword::Integer),
    ("BIGINT", Keyword::Bigint),
    ("TEXT", Keyword::Text),
    ("VARCHAR", Keyword::Varchar),
    ("DOUBLE", Keyword::Double),
    ("BOOL", Keyword::Bool),
    ("BOOLEAN", Keyword::Boolean),
    ("TRUE", Keyword::True),
    ("FALSE", Keyword::False),
    ("ASC", Keyword::Asc),
    ("DESC", Keyword::Desc),
    ("EXPLAIN", Keyword::Explain),
    ("ANALYZE", Keyword::Analyze),
    ("BEGIN", Keyword::Begin),
    ("COMMIT", Keyword::Commit),
    ("ROLLBACK", Keyword::Rollback),
    ("TRANSACTION", Keyword::Transaction),
    ("ISOLATION", Keyword::Isolation),
    ("LEVEL", Keyword::Level),
    ("READ", Keyword::Read),
    ("SNAPSHOT", Keyword::Snapshot),
    ("COMMITTED", Keyword::Committed),
];

pub fn lookup_keyword(word: &str) -> Option<Keyword> {
    let upper = word.to_ascii_uppercase();
    KEYWORDS
        .iter()
        .find(|(kw, _)| *kw == upper)
        .map(|(_, kw)| *kw)
}

#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    Ident(String),
    Keyword(Keyword),
    Int(String),
    Float(String),
    Str(String),
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    LParen,
    RParen,
    Comma,
    Semi,
    Dot,
    Eof,
}

impl fmt::Display for TokenKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ident(s) => write!(f, "identifier '{s}'"),
            Self::Keyword(kw) => write!(f, "keyword {kw:?}"),
            Self::Int(s) => write!(f, "integer {s}"),
            Self::Float(s) => write!(f, "float {s}"),
            Self::Str(_) => write!(f, "string literal"),
            Self::Eq => write!(f, "'='"),
            Self::Ne => write!(f, "'<>'"),
            Self::Lt => write!(f, "'<'"),
            Self::Le => write!(f, "'<='"),
            Self::Gt => write!(f, "'>'"),
            Self::Ge => write!(f, "'>='"),
            Self::Plus => write!(f, "'+'"),
            Self::Minus => write!(f, "'-'"),
            Self::Star => write!(f, "'*'"),
            Self::Slash => write!(f, "'/'"),
            Self::Percent => write!(f, "'%'"),
            Self::LParen => write!(f, "'('"),
            Self::RParen => write!(f, "')'"),
            Self::Comma => write!(f, "','"),
            Self::Semi => write!(f, "';'"),
            Self::Dot => write!(f, "'.'"),
            Self::Eof => write!(f, "end of input"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

pub struct Lexer<'a> {
    input: &'a [u8],
    pos: usize,
    line: u32,
    col: u32,
}

impl<'a> Lexer<'a> {
    pub fn new(input: &'a str) -> Self {
        Self {
            input: input.as_bytes(),
            pos: 0,
            line: 1,
            col: 1,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    fn peek_at(&self, n: usize) -> Option<u8> {
        self.input.get(self.pos + n).copied()
    }

    fn advance(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        if b == b'\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(b)
    }

    fn span(&self) -> Span {
        Span::new(self.line, self.col)
    }

    fn skip_ws_and_comments(&mut self) -> Result<()> {
        loop {
            match self.peek() {
                Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n') => {
                    self.advance();
                }
                Some(b'-') if self.peek_at(1) == Some(b'-') => {
                    while let Some(b) = self.peek() {
                        self.advance();
                        if b == b'\n' {
                            break;
                        }
                    }
                }
                Some(b'/') if self.peek_at(1) == Some(b'*') => {
                    let start = self.span();
                    self.advance();
                    self.advance();
                    let mut closed = false;
                    while self.peek().is_some() {
                        if self.peek() == Some(b'*') && self.peek_at(1) == Some(b'/') {
                            self.advance();
                            self.advance();
                            closed = true;
                            break;
                        }
                        self.advance();
                    }
                    if !closed {
                        return Err(KestrelError::lex("unterminated block comment", start));
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    pub fn tokenize(mut self) -> Result<Vec<Token>> {
        let mut out = Vec::new();
        loop {
            self.skip_ws_and_comments()?;
            let span = self.span();
            let Some(b) = self.peek() else {
                out.push(Token {
                    kind: TokenKind::Eof,
                    span,
                });
                return Ok(out);
            };
            let kind = match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'_' => {
                    let start = self.pos;
                    while matches!(
                        self.peek(),
                        Some(b'A'..=b'Z') | Some(b'a'..=b'z') | Some(b'0'..=b'9') | Some(b'_')
                    ) {
                        self.advance();
                    }
                    let word = std::str::from_utf8(&self.input[start..self.pos])
                        .map_err(|_| KestrelError::lex("invalid UTF-8 in identifier", span))?;
                    match lookup_keyword(word) {
                        Some(kw) => TokenKind::Keyword(kw),
                        None => TokenKind::Ident(word.to_string()),
                    }
                }
                b'0'..=b'9' => {
                    let start = self.pos;
                    let mut float = false;
                    while matches!(self.peek(), Some(b'0'..=b'9')) {
                        self.advance();
                    }
                    if self.peek() == Some(b'.') && matches!(self.peek_at(1), Some(b'0'..=b'9')) {
                        float = true;
                        self.advance();
                        while matches!(self.peek(), Some(b'0'..=b'9')) {
                            self.advance();
                        }
                    }
                    let exponent = matches!(self.peek(), Some(b'e') | Some(b'E'))
                        && (matches!(self.peek_at(1), Some(b'0'..=b'9'))
                            || (matches!(self.peek_at(1), Some(b'+') | Some(b'-'))
                                && matches!(self.peek_at(2), Some(b'0'..=b'9'))));
                    if exponent {
                        float = true;
                        self.advance();
                        if matches!(self.peek(), Some(b'+') | Some(b'-')) {
                            self.advance();
                        }
                        while matches!(self.peek(), Some(b'0'..=b'9')) {
                            self.advance();
                        }
                    }
                    let text = std::str::from_utf8(&self.input[start..self.pos])
                        .map_err(|_| KestrelError::lex("invalid number", span))?
                        .to_string();
                    if float {
                        TokenKind::Float(text)
                    } else {
                        TokenKind::Int(text)
                    }
                }
                b'\'' => {
                    self.advance();
                    let mut s = String::new();
                    loop {
                        match self.peek() {
                            None => {
                                return Err(KestrelError::lex("unterminated string literal", span));
                            }
                            Some(b'\'') => {
                                self.advance();
                                if self.peek() == Some(b'\'') {
                                    s.push('\'');
                                    self.advance();
                                } else {
                                    break;
                                }
                            }
                            Some(_) => {
                                let start = self.pos;
                                while let Some(c) = self.peek() {
                                    if c == b'\'' {
                                        break;
                                    }
                                    self.advance();
                                }
                                s.push_str(
                                    std::str::from_utf8(&self.input[start..self.pos]).map_err(
                                        |_| KestrelError::lex("invalid UTF-8 in string", span),
                                    )?,
                                );
                            }
                        }
                    }
                    TokenKind::Str(s)
                }
                b'=' => {
                    self.advance();
                    TokenKind::Eq
                }
                b'<' => {
                    self.advance();
                    match self.peek() {
                        Some(b'=') => {
                            self.advance();
                            TokenKind::Le
                        }
                        Some(b'>') => {
                            self.advance();
                            TokenKind::Ne
                        }
                        _ => TokenKind::Lt,
                    }
                }
                b'>' => {
                    self.advance();
                    if self.peek() == Some(b'=') {
                        self.advance();
                        TokenKind::Ge
                    } else {
                        TokenKind::Gt
                    }
                }
                b'!' => {
                    self.advance();
                    if self.peek() == Some(b'=') {
                        self.advance();
                        TokenKind::Ne
                    } else {
                        return Err(KestrelError::lex("unexpected character '!'", span));
                    }
                }
                b'+' => {
                    self.advance();
                    TokenKind::Plus
                }
                b'-' => {
                    self.advance();
                    TokenKind::Minus
                }
                b'*' => {
                    self.advance();
                    TokenKind::Star
                }
                b'/' => {
                    self.advance();
                    TokenKind::Slash
                }
                b'%' => {
                    self.advance();
                    TokenKind::Percent
                }
                b'(' => {
                    self.advance();
                    TokenKind::LParen
                }
                b')' => {
                    self.advance();
                    TokenKind::RParen
                }
                b',' => {
                    self.advance();
                    TokenKind::Comma
                }
                b';' => {
                    self.advance();
                    TokenKind::Semi
                }
                b'.' => {
                    self.advance();
                    TokenKind::Dot
                }
                other => {
                    return Err(KestrelError::lex(
                        format!("unexpected character '{}'", other as char),
                        span,
                    ));
                }
            };
            out.push(Token { kind, span });
        }
    }
}

pub fn tokenize(input: &str) -> Result<Vec<Token>> {
    Lexer::new(input).tokenize()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_case_insensitive_and_idents() {
        let toks = tokenize("select Foo FROM bar").unwrap();
        assert_eq!(toks[0].kind, TokenKind::Keyword(Keyword::Select));
        assert_eq!(toks[1].kind, TokenKind::Ident("Foo".to_string()));
        assert_eq!(toks[3].kind, TokenKind::Ident("bar".to_string()));
    }

    #[test]
    fn numbers_and_strings() {
        let toks = tokenize("1 2.5 1e3 'it''s'").unwrap();
        assert_eq!(toks[0].kind, TokenKind::Int("1".into()));
        assert_eq!(toks[1].kind, TokenKind::Float("2.5".into()));
        assert_eq!(toks[2].kind, TokenKind::Float("1e3".into()));
        assert_eq!(toks[3].kind, TokenKind::Str("it's".into()));
    }

    #[test]
    fn comments_skipped() {
        let toks = tokenize("-- hi\nSELECT 1 /* block\ncomment */ ;").unwrap();
        assert_eq!(toks[0].kind, TokenKind::Keyword(Keyword::Select));
        assert_eq!(toks[2].kind, TokenKind::Semi);
    }

    #[test]
    fn spans_track_lines() {
        let toks = tokenize("SELECT\n  *").unwrap();
        assert_eq!(toks[1].span.line, 2);
        assert_eq!(toks[1].span.column, 3);
    }

    #[test]
    fn unterminated_string_reports_span() {
        let err = tokenize("SELECT 'abc").unwrap_err();
        match err {
            KestrelError::Lex { span, .. } => assert_eq!(span, Span::new(1, 8)),
            other => panic!("expected lex error, got {other:?}"),
        }
    }

    #[test]
    fn operators() {
        let toks = tokenize("<= >= <> != = < > + - * / % , . ; ( )").unwrap();
        let kinds: Vec<_> = toks.iter().map(|t| t.kind.clone()).collect();
        assert_eq!(kinds[0], TokenKind::Le);
        assert_eq!(kinds[1], TokenKind::Ge);
        assert_eq!(kinds[2], TokenKind::Ne);
        assert_eq!(kinds[3], TokenKind::Ne);
        assert_eq!(kinds[4], TokenKind::Eq);
        assert_eq!(kinds[5], TokenKind::Lt);
        assert_eq!(kinds[6], TokenKind::Gt);
    }
}
