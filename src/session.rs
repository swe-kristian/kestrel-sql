// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Session state carried between statements: the explicit transaction, if
//! any. Statements outside a transaction run in an implicit one.

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Session {
    pub tx: Option<u64>,
}

impl Session {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn in_transaction(&self) -> bool {
        self.tx.is_some()
    }
}
