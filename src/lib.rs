// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Kestrel SQL: an embedded SQL database engine.
//!
//! The crate is organized as a pipeline: SQL text is lexed and parsed into a
//! typed AST, bound against the catalog, rewritten into a logical plan, costed
//! into a physical plan, and executed by a row-at-a-time iterator pipeline over
//! a paged storage engine with MVCC and write-ahead logging.

pub mod binder;
pub mod catalog;
pub mod encoding;
pub mod engine;
pub mod error;
pub mod exec;
pub mod logical;
pub mod optimizer;
pub mod session;
pub mod sql;
pub mod storage;
pub mod tpch;
pub mod transaction;
pub mod types;

pub use engine::{Config, Database, QueryResult};
pub use error::{KestrelError, Result, Span};
pub use session::Session;
pub use types::{DataType, Value};
