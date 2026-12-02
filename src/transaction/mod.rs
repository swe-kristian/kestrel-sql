// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Transaction manager: snapshot isolation, row-level write locks, and
//! wait-for-graph deadlock detection.
//!
//! Every row version carries xmin (creator) and xmax (deleter). A reader
//! sees a version when its creator committed before the reader's snapshot
//! and its deleter did not. Writers take an exclusive lock on the row id
//! they modify; a conflicting writer records a wait-for edge instead of
//! blocking, because the engine has no scheduler to wake a waiter. The
//! edge stays in the graph so the next conflicting request closes the
//! cycle and reports a deadlock with a chosen victim.

use std::collections::{HashMap, HashSet};

use crate::error::{KestrelError, Result};
use crate::sql::ast::IsolationLevel;
use crate::storage::heap::{RowHeader, RowId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// Transactions with id >= next_tx did not exist when the snapshot was taken.
    pub next_tx: u64,
    /// Transactions that were in progress when the snapshot was taken.
    pub active: HashSet<u64>,
}

#[derive(Debug, Clone)]
pub struct ActiveTx {
    pub id: u64,
    pub isolation: IsolationLevel,
    pub snapshot: Snapshot,
    /// Rows whose xmax this transaction set; rollback restores them.
    pub deleted: Vec<RowId>,
    /// Index entries of versions this transaction deleted or superseded,
    /// removed from the trees once the transaction commits and no older
    /// snapshot can still need them.
    pub deleted_keys: Vec<(u32, Vec<u8>, u64)>,
    /// (index id, key, rid) of every index entry this transaction added.
    pub inserted_keys: Vec<(u32, Vec<u8>, u64)>,
    pub inserted_rows: u64,
    pub updated_rows: u64,
    pub deleted_rows: u64,
}

#[derive(Debug, Default)]
pub struct TransactionManager {
    next_tx: u64,
    pub active: HashMap<u64, ActiveTx>,
    committed: HashSet<u64>,
    aborted: HashSet<u64>,
    locks: HashMap<RowId, u64>,
    waits_for: HashMap<u64, HashSet<u64>>,
    pub deadlocks_detected: u64,
}

impl TransactionManager {
    pub fn new() -> Self {
        Self {
            next_tx: 1,
            ..Default::default()
        }
    }

    pub fn next_tx(&self) -> u64 {
        self.next_tx
    }

    pub fn begin(&mut self, isolation: IsolationLevel) -> u64 {
        let id = self.next_tx;
        self.next_tx += 1;
        let snapshot = self.snapshot_now();
        self.active.insert(
            id,
            ActiveTx {
                id,
                isolation,
                snapshot,
                deleted: Vec::new(),
                deleted_keys: Vec::new(),
                inserted_keys: Vec::new(),
                inserted_rows: 0,
                updated_rows: 0,
                deleted_rows: 0,
            },
        );
        id
    }

    pub fn snapshot_now(&self) -> Snapshot {
        Snapshot {
            next_tx: self.next_tx,
            active: self.active.keys().copied().collect(),
        }
    }

    /// READ COMMITTED takes a new snapshot at every statement.
    pub fn refresh_snapshot(&mut self, tx: u64) {
        let snap = self.snapshot_now();
        if let Some(a) = self.active.get_mut(&tx) {
            a.snapshot = snap;
        }
    }

    pub fn tx(&self, tx: u64) -> Option<&ActiveTx> {
        self.active.get(&tx)
    }

    pub fn isolation(&self, tx: u64) -> Option<IsolationLevel> {
        self.active.get(&tx).map(|a| a.isolation)
    }

    pub fn is_active(&self, tx: u64) -> bool {
        self.active.contains_key(&tx)
    }

    pub fn is_committed(&self, tx: u64) -> bool {
        tx == 0 || self.committed.contains(&tx)
    }

    pub fn active_ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self.active.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// Remove the transaction and mark it committed. The caller must have
    /// persisted the commit record before calling this.
    pub fn commit(&mut self, tx: u64) -> Option<ActiveTx> {
        let info = self.active.remove(&tx);
        self.committed.insert(tx);
        self.release_locks(tx);
        self.waits_for.remove(&tx);
        info
    }

    /// Remove the transaction and mark it aborted. Returns what the
    /// transaction did so the engine can undo its deletes.
    pub fn abort(&mut self, tx: u64) -> Option<ActiveTx> {
        let info = self.active.remove(&tx);
        self.aborted.insert(tx);
        self.release_locks(tx);
        self.waits_for.remove(&tx);
        info
    }

    /// Rebuild state after crash recovery. Records after the last checkpoint
    /// add to the sets the checkpoint itself carried; the id counter only
    /// moves forward so a reopened database never reuses a transaction id.
    pub fn restore(&mut self, committed: HashSet<u64>, aborted: HashSet<u64>, next_tx: u64) {
        self.committed.extend(committed);
        self.aborted.extend(aborted);
        self.next_tx = self.next_tx.max(next_tx);
        self.active.clear();
        self.locks.clear();
        self.waits_for.clear();
    }

    pub fn committed_ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self.committed.iter().copied().collect();
        ids.sort_unstable();
        ids
    }

    pub fn aborted_ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self.aborted.iter().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// Current holder of a row's write lock.
    pub fn lock_holder(&self, rid: RowId) -> Option<u64> {
        self.locks.get(&rid).copied()
    }

    /// Take the write lock on `rid` for `tx`. A conflict either closes a
    /// wait-for cycle (deadlock, youngest transaction in the cycle is the
    /// victim) or records the edge and reports the blocking transaction.
    pub fn lock_row(&mut self, tx: u64, rid: RowId) -> Result<()> {
        if let Some(holder) = self.locks.get(&rid).copied() {
            if holder != tx {
                self.waits_for.entry(tx).or_default().insert(holder);
                if let Some(cycle) = self.find_cycle(tx) {
                    let victim = cycle.iter().copied().max().unwrap_or(tx);
                    self.deadlocks_detected += 1;
                    return Err(KestrelError::Deadlock { victim });
                }
                return Err(KestrelError::tx(format!(
                    "write-write conflict: row ({}, {}) is locked by transaction {holder}; this statement would wait",
                    rid.page, rid.slot
                )));
            }
            return Ok(());
        }
        self.locks.insert(rid, tx);
        Ok(())
    }

    pub fn release_locks(&mut self, tx: u64) {
        self.locks.retain(|_, holder| *holder != tx);
        for edges in self.waits_for.values_mut() {
            edges.remove(&tx);
        }
    }

    pub fn waits_for(&self) -> &HashMap<u64, HashSet<u64>> {
        &self.waits_for
    }

    fn find_cycle(&self, start: u64) -> Option<Vec<u64>> {
        let mut path = Vec::new();
        let mut seen = HashSet::new();
        fn dfs(
            graph: &HashMap<u64, HashSet<u64>>,
            node: u64,
            start: u64,
            path: &mut Vec<u64>,
            seen: &mut HashSet<u64>,
        ) -> Option<Vec<u64>> {
            if let Some(nexts) = graph.get(&node) {
                for &n in nexts {
                    if n == start {
                        path.push(n);
                        return Some(path.clone());
                    }
                    if seen.insert(n) {
                        path.push(n);
                        if let Some(c) = dfs(graph, n, start, path, seen) {
                            return Some(c);
                        }
                        path.pop();
                    }
                }
            }
            None
        }
        seen.insert(start);
        dfs(&self.waits_for, start, start, &mut path, &mut seen)
    }

    /// Snapshot visibility rule for a reader inside an active transaction.
    pub fn visible(&self, h: &RowHeader, reader: u64) -> bool {
        let Some(me) = self.active.get(&reader) else {
            return self.visible_latest(h);
        };
        if h.xmin == reader {
            return h.xmax != reader;
        }
        if h.xmin >= me.snapshot.next_tx
            || me.snapshot.active.contains(&h.xmin)
            || !self.committed.contains(&h.xmin)
        {
            return false;
        }
        if h.xmax == 0 {
            return true;
        }
        if h.xmax == reader {
            return false;
        }
        h.xmax >= me.snapshot.next_tx
            || me.snapshot.active.contains(&h.xmax)
            || !self.committed.contains(&h.xmax)
    }

    /// Whether a stored version still owns its unique key from the point of
    /// view of `writer`: committed or in-flight versions count unless the
    /// writer itself deleted them; versions of aborted or lost transactions
    /// are garbage.
    pub fn owns_unique_key(&self, h: &RowHeader, writer: u64) -> bool {
        let alive = h.xmin == writer
            || self.committed.contains(&h.xmin)
            || self.active.contains_key(&h.xmin);
        let removed = h.xmax != 0 && (h.xmax == writer || self.committed.contains(&h.xmax));
        alive && !removed
    }

    /// Visibility outside any transaction: committed inserts that no
    /// committed transaction has deleted.
    pub fn visible_latest(&self, h: &RowHeader) -> bool {
        if h.xmin == 0 || !self.committed.contains(&h.xmin) {
            return false;
        }
        h.xmax == 0 || !self.committed.contains(&h.xmax)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdr(xmin: u64, xmax: u64) -> RowHeader {
        RowHeader {
            xmin,
            xmax,
            prev: RowId::NONE,
        }
    }

    #[test]
    fn snapshot_ignores_later_committed_inserts() {
        let mut tm = TransactionManager::new();
        let t1 = tm.begin(IsolationLevel::Snapshot);
        let t2 = tm.begin(IsolationLevel::Snapshot);
        tm.commit(t2);
        let t3 = tm.begin(IsolationLevel::Snapshot);
        assert!(tm.visible(&hdr(t2, 0), t3));
        assert!(!tm.visible(&hdr(t2, 0), t1));
        assert!(!tm.visible(&hdr(t1, 0), t3));
        assert!(tm.visible(&hdr(t1, 0), t1));
    }

    #[test]
    fn aborted_deletes_keep_rows_visible() {
        let mut tm = TransactionManager::new();
        let t1 = tm.begin(IsolationLevel::Snapshot);
        tm.commit(t1);
        let t2 = tm.begin(IsolationLevel::Snapshot);
        let t3 = tm.begin(IsolationLevel::Snapshot);
        assert!(tm.visible(&hdr(t1, t2), t3));
        tm.abort(t2);
        assert!(tm.visible(&hdr(t1, t2), t3));
        assert!(tm.visible_latest(&hdr(t1, t2)));
    }

    #[test]
    fn read_committed_snapshot_refresh_sees_new_rows() {
        let mut tm = TransactionManager::new();
        let t1 = tm.begin(IsolationLevel::Snapshot);
        let rc = tm.begin(IsolationLevel::ReadCommitted);
        tm.commit(t1);
        assert!(!tm.visible(&hdr(t1, 0), rc));
        tm.refresh_snapshot(rc);
        assert!(tm.visible(&hdr(t1, 0), rc));
    }

    #[test]
    fn lock_conflict_then_deadlock_cycle() {
        let mut tm = TransactionManager::new();
        let a = tm.begin(IsolationLevel::Snapshot);
        let b = tm.begin(IsolationLevel::Snapshot);
        let r1 = RowId { page: 1, slot: 1 };
        let r2 = RowId { page: 1, slot: 2 };
        tm.lock_row(a, r1).unwrap();
        tm.lock_row(b, r2).unwrap();
        let err = tm.lock_row(a, r2).unwrap_err();
        assert!(matches!(err, KestrelError::Transaction(_)));
        let err = tm.lock_row(b, r1).unwrap_err();
        match err {
            KestrelError::Deadlock { victim } => assert_eq!(victim, b),
            other => panic!("expected deadlock, got {other}"),
        }
        assert_eq!(tm.deadlocks_detected, 1);
        tm.abort(b);
        assert_eq!(tm.lock_holder(r2), None);
        tm.lock_row(a, r2).unwrap();
    }
}
