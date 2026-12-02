// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Error type for the whole engine. Every error that originates in the SQL
//! front end carries a source span so the REPL can point at the offending
//! token.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub line: u32,
    pub column: u32,
}

impl Span {
    pub fn new(line: u32, column: u32) -> Self {
        Self { line, column }
    }

    pub fn start() -> Self {
        Self { line: 1, column: 1 }
    }
}

impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.column)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KestrelError {
    Lex { message: String, span: Span },
    Parse { message: String, span: Span },
    Type { message: String, span: Span },
    Resolve { message: String, span: Span },
    Catalog(String),
    Storage(String),
    Io(String),
    Transaction(String),
    Deadlock { victim: u64 },
    Constraint(String),
    Internal(String),
}

impl KestrelError {
    pub fn lex(message: impl Into<String>, span: Span) -> Self {
        Self::Lex {
            message: message.into(),
            span,
        }
    }

    pub fn parse(message: impl Into<String>, span: Span) -> Self {
        Self::Parse {
            message: message.into(),
            span,
        }
    }

    pub fn ty(message: impl Into<String>, span: Span) -> Self {
        Self::Type {
            message: message.into(),
            span,
        }
    }

    pub fn resolve(message: impl Into<String>, span: Span) -> Self {
        Self::Resolve {
            message: message.into(),
            span,
        }
    }

    pub fn catalog(message: impl Into<String>) -> Self {
        Self::Catalog(message.into())
    }

    pub fn storage(message: impl Into<String>) -> Self {
        Self::Storage(message.into())
    }

    pub fn tx(message: impl Into<String>) -> Self {
        Self::Transaction(message.into())
    }

    pub fn constraint(message: impl Into<String>) -> Self {
        Self::Constraint(message.into())
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }

    pub fn io_at(what: &str, e: &std::io::Error) -> Self {
        Self::Io(format!("{what}: {e}"))
    }

    pub fn span(&self) -> Option<Span> {
        match self {
            Self::Lex { span, .. }
            | Self::Parse { span, .. }
            | Self::Type { span, .. }
            | Self::Resolve { span, .. } => Some(*span),
            _ => None,
        }
    }
}

impl fmt::Display for KestrelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lex { message, span } => write!(f, "lex error at {span}: {message}"),
            Self::Parse { message, span } => write!(f, "parse error at {span}: {message}"),
            Self::Type { message, span } => write!(f, "type error at {span}: {message}"),
            Self::Resolve { message, span } => {
                write!(f, "resolution error at {span}: {message}")
            }
            Self::Catalog(m) => write!(f, "catalog error: {m}"),
            Self::Storage(m) => write!(f, "storage error: {m}"),
            Self::Io(m) => write!(f, "io error: {m}"),
            Self::Transaction(m) => write!(f, "transaction error: {m}"),
            Self::Deadlock { victim } => {
                write!(
                    f,
                    "deadlock detected, transaction {victim} was chosen as victim"
                )
            }
            Self::Constraint(m) => write!(f, "constraint violation: {m}"),
            Self::Internal(m) => write!(f, "internal error: {m}"),
        }
    }
}

impl std::error::Error for KestrelError {}

impl From<std::io::Error> for KestrelError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

pub type Result<T, E = KestrelError> = std::result::Result<T, E>;
