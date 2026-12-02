// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Database engine: ties the SQL front end, optimizer, executor, storage, and
//! transaction manager together.
//!
//! Transactions follow snapshot isolation with first-updater-wins conflict
//! detection. Writes set xmax on the old version and insert a new version;
//! the commit record is flushed to the WAL before the transaction is marked
//! committed. Rollback is logical: xmax is cleared on versions the
//! transaction deleted, and index entries it added are removed. Crash
//! recovery redoes page deltas from the last checkpoint; versions of
//! transactions that never committed are hidden by visibility, so no undo
//! pass is needed. Index entries of committed-deleted versions are removed
//! once no older snapshot can still need them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use crate::binder::{Binder, BoundQuery, BoundStmt};
use crate::catalog::{Catalog, ColumnMeta, ColumnStats, IndexMeta, TableMeta};
use crate::encoding::encode_key_prefix;
use crate::error::{KestrelError, Result, Span};
use crate::exec::{build, collect, node_count, ExecContext, ExecStats, Row};
use crate::logical::LogicalPlan;
use crate::optimizer::explain::{logical_tree, physical_tree};
use crate::optimizer::{Optimized, Optimizer, OptimizerOptions, PhysPlan};
use crate::session::Session;
use crate::sql::ast::{ColumnConstraint, Ident, IsolationLevel, Stmt};
use crate::sql::parser::parse_statements;
use crate::storage::btree::IndexTree;
use crate::storage::heap::{self, RowHeader, RowId};
use crate::storage::{self, Storage, TxState};
use crate::transaction::TransactionManager;
use crate::types::Value;

const HISTOGRAM_BUCKETS: usize = crate::catalog::HISTOGRAM_BUCKETS;

#[derive(Debug, Clone)]
pub struct Config {
    pub path: Option<PathBuf>,
    pub buffer_frames: usize,
    /// fsync the WAL at every commit. Off for benchmarks and tests.
    pub sync_commits: bool,
    pub sort_budget_rows: usize,
    pub agg_budget_groups: usize,
    pub optimizer: OptimizerOptions,
    pub plan_cache_capacity: usize,
    /// Checkpoint once the WAL holds this many bytes and no transaction is
    /// open. Bounds both the log file and the in-memory copy.
    pub wal_auto_checkpoint_bytes: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            path: None,
            buffer_frames: 256,
            sync_commits: true,
            sort_budget_rows: 200_000,
            agg_budget_groups: 200_000,
            optimizer: OptimizerOptions::default(),
            plan_cache_capacity: 256,
            wal_auto_checkpoint_bytes: 4 * 1024 * 1024,
        }
    }
}

impl Config {
    pub fn on_disk(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(path.into()),
            ..Self::default()
        }
    }
}

/// Result of one statement. Row-producing statements fill `columns` and
/// `rows`; others carry a status `message`.
#[derive(Debug, Clone, Default)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub rows_affected: u64,
    pub message: Option<String>,
    /// Pre-formatted text the CLI prints verbatim (EXPLAIN output).
    pub raw: Option<String>,
    pub elapsed_ms: f64,
    pub stats: Option<ExecStats>,
}

impl QueryResult {
    fn status(message: impl Into<String>) -> Self {
        Self {
            message: Some(message.into()),
            ..Self::default()
        }
    }

    pub fn has_rows(&self) -> bool {
        !self.columns.is_empty()
    }
}

struct CachedPlan {
    catalog_version: u64,
    optimized: Arc<Optimized>,
}

pub struct Database {
    storage: Storage,
    catalog: Catalog,
    tm: TransactionManager,
    optimizer: Optimizer,
    plan_cache: HashMap<String, CachedPlan>,
    catalog_head: u32,
    pending_index_cleanup: Vec<(u32, Vec<u8>, u64)>,
    config: Config,
    pub recovery: Option<storage::Recovery>,
    pub plan_cache_hits: u64,
    pub plan_cache_misses: u64,
}

impl Database {
    pub fn open(path: Option<&Path>) -> Result<Self> {
        let config = Config {
            path: path.map(|p| p.to_path_buf()),
            ..Config::default()
        };
        Self::open_with(config)
    }

    pub fn open_with(config: Config) -> Result<Self> {
        let mut storage = Storage::open(
            config.path.as_deref(),
            config.buffer_frames,
            config.sync_commits,
        )?;
        let recovery = storage::recover(&mut storage)?;
        let tm = TransactionManager::new();
        let mut db = Self {
            storage,
            catalog: Catalog::new(),
            tm,
            optimizer: Optimizer::new(config.optimizer.clone()),
            plan_cache: HashMap::new(),
            catalog_head: 0,
            pending_index_cleanup: Vec::new(),
            config,
            recovery: Some(recovery),
            plan_cache_hits: 0,
            plan_cache_misses: 0,
        };
        if let Some(r) = db.recovery.as_ref() {
            if r.next_tx > 0 || r.checkpoint_found {
                let r = r.clone();
                db.tm.restore(r.committed, r.aborted, r.next_tx);
            }
        }
        db.load_catalog()?;
        Ok(db)
    }

    /// In-memory database without fsyncs, for tests and benchmarks.
    pub fn open_memory() -> Result<Self> {
        Self::open_with(Config::default())
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    pub fn transaction_manager(&self) -> &TransactionManager {
        &self.tm
    }

    pub fn storage_mut(&mut self) -> &mut Storage {
        &mut self.storage
    }

    pub fn path(&self) -> Option<&Path> {
        self.config.path.as_deref()
    }

    fn load_catalog(&mut self) -> Result<()> {
        self.catalog_head = self.storage.pager.catalog_head;
        if self.catalog_head != 0 {
            let bytes = storage::read_blob(&mut self.storage, self.catalog_head)?;
            self.catalog = Catalog::decode(&bytes)?;
        }
        let tables: Vec<(u32, u32)> = self
            .catalog
            .tables
            .iter()
            .map(|t| (t.id, t.heap_page))
            .collect();
        for (id, heap_page) in tables {
            let (first, last) = heap::read_heap_head(&mut self.storage, heap_page)?;
            if let Some(t) = self.catalog.table_by_id_mut(id) {
                t.first_page = first;
                t.last_page = last;
            }
        }
        let indexes: Vec<(u32, u32)> = self
            .catalog
            .indexes
            .iter()
            .map(|i| (i.id, i.header))
            .collect();
        for (id, header) in indexes {
            let tree = IndexTree::open(&mut self.storage, header)?;
            if let Some(i) = self.catalog.index_by_id_mut(id) {
                i.root = tree.root(&mut self.storage)?;
            }
        }
        Ok(())
    }

    /// Write the catalog blob, point the file header at it, then release the
    /// previous blob. The order keeps the catalog readable after a crash at
    /// any point.
    fn persist_catalog(&mut self) -> Result<()> {
        let bytes = self.catalog.encode();
        let old = self.catalog_head;
        let new = storage::write_blob(&mut self.storage, &bytes)?;
        self.storage.flush_wal()?;
        storage::set_catalog_head(&mut self.storage, new)?;
        self.catalog_head = new;
        if old != 0 && old != new {
            storage::free_blob(&mut self.storage, old)?;
        }
        Ok(())
    }

    pub fn checkpoint(&mut self) -> Result<usize> {
        self.persist_catalog()?;
        let state = TxState {
            active: self.tm.active_ids().into_iter().map(|t| (t, 0)).collect(),
            committed: self.tm.committed_ids(),
            aborted: self.tm.aborted_ids(),
            next_tx: self.tm.next_tx(),
        };
        self.storage.checkpoint(state)
    }

    /// Checkpoint between statements once the log passes the configured size.
    /// Only runs when nothing is open, so the restart never drops the commit
    /// record of a transaction that is still running.
    fn maybe_auto_checkpoint(&mut self, session: &Session) -> Result<()> {
        if session.tx.is_some()
            || !self.tm.active.is_empty()
            || self.storage.wal_bytes_since_checkpoint() < self.config.wal_auto_checkpoint_bytes
        {
            return Ok(());
        }
        self.checkpoint()?;
        Ok(())
    }

    /// Clean shutdown: persist the catalog, flush pages, record a checkpoint.
    pub fn close(&mut self) -> Result<()> {
        self.run_index_cleanup();
        self.checkpoint()?;
        Ok(())
    }

    /// Run SQL text holding zero or more `;`-separated statements.
    pub fn execute(&mut self, session: &mut Session, sql: &str) -> Result<Vec<QueryResult>> {
        let statements = parse_statements(sql)?;
        if session.tx.is_none() && self.tm.active.is_empty() {
            self.maybe_auto_checkpoint(session)?;
            self.run_index_cleanup();
        }
        let mut results = Vec::with_capacity(statements.len());
        for stmt in &statements {
            results.push(self.execute_stmt(session, stmt)?);
        }
        Ok(results)
    }

    /// Convenience for scripts and tests: a fresh autocommit session.
    pub fn execute_simple(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        let mut session = Session::new();
        self.execute(&mut session, sql)
    }

    fn execute_stmt(&mut self, session: &mut Session, stmt: &Stmt) -> Result<QueryResult> {
        let start = Instant::now();
        let mut result = self.dispatch(session, stmt)?;
        result.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        Ok(result)
    }

    fn dispatch(&mut self, session: &mut Session, stmt: &Stmt) -> Result<QueryResult> {
        if let Some(tx) = session.tx {
            if self.tm.isolation(tx) == Some(IsolationLevel::ReadCommitted) {
                self.tm.refresh_snapshot(tx);
            }
        }
        match stmt {
            Stmt::Select(_) | Stmt::Explain { .. } => self.run_select(session, stmt),
            Stmt::Insert { .. } | Stmt::Update { .. } | Stmt::Delete { .. } => {
                self.run_dml(session, stmt)
            }
            Stmt::CreateTable { .. }
            | Stmt::DropTable { .. }
            | Stmt::CreateIndex { .. }
            | Stmt::Analyze { .. } => {
                if session.tx.is_some() {
                    return Err(KestrelError::tx(
                        "DDL and ANALYZE run outside transactions; COMMIT or ROLLBACK first",
                    ));
                }
                self.run_ddl(stmt)
            }
            Stmt::Begin { isolation } => self.begin(session, *isolation),
            Stmt::Commit => self.commit(session),
            Stmt::Rollback => self.rollback(session),
        }
    }

    // Transactions

    fn begin(&mut self, session: &mut Session, isolation: IsolationLevel) -> Result<QueryResult> {
        if session.tx.is_some() {
            return Err(KestrelError::tx("a transaction is already in progress"));
        }
        self.storage.wal.append(&storage::wal::WalRecord::Begin {
            tx: self.tm.next_tx(),
        })?;
        let tx = self.tm.begin(isolation);
        self.storage.current_tx = Some(tx);
        session.tx = Some(tx);
        Ok(QueryResult::status("BEGIN"))
    }

    fn finish_tx(&mut self, tx: u64, commit: bool) -> Result<()> {
        let record = if commit {
            storage::wal::WalRecord::Commit { tx }
        } else {
            storage::wal::WalRecord::Abort { tx }
        };
        self.storage.wal.append(&record)?;
        self.storage.wal.flush()?;
        self.storage.tx_lsn.remove(&tx);
        self.storage.current_tx = None;
        let info = if commit {
            self.tm.commit(tx)
        } else {
            self.tm.abort(tx)
        };
        if let Some(info) = info {
            if commit {
                self.pending_index_cleanup.extend(info.deleted_keys);
                if self.tm.active.is_empty() {
                    self.run_index_cleanup();
                }
            } else {
                self.undo_tx(info)?;
            }
        }
        Ok(())
    }

    fn commit(&mut self, session: &mut Session) -> Result<QueryResult> {
        let Some(tx) = session.tx.take() else {
            return Err(KestrelError::tx("there is no transaction in progress"));
        };
        self.finish_tx(tx, true)?;
        Ok(QueryResult::status("COMMIT"))
    }

    fn rollback(&mut self, session: &mut Session) -> Result<QueryResult> {
        let Some(tx) = session.tx.take() else {
            return Err(KestrelError::tx("there is no transaction in progress"));
        };
        self.finish_tx(tx, false)?;
        Ok(QueryResult::status("ROLLBACK"))
    }

    /// Abort a transaction after a failed statement. Logical undo: restore
    /// xmax on deleted versions and drop index entries this transaction added.
    fn undo_tx(&mut self, info: crate::transaction::ActiveTx) -> Result<()> {
        let prev = self.storage.current_tx.replace(info.id);
        let outcome = (|| -> Result<()> {
            for rid in &info.deleted {
                heap::set_xmax(&mut self.storage, *rid, 0)?;
            }
            for (index_id, key, rid) in &info.inserted_keys {
                let Some(index) = self.catalog.indexes.iter().find(|i| i.id == *index_id) else {
                    continue;
                };
                let tree = IndexTree {
                    header: index.header,
                };
                tree.delete(&mut self.storage, key, *rid)?;
                let root = tree.root(&mut self.storage)?;
                if let Some(i) = self.catalog.index_by_id_mut(*index_id) {
                    i.root = root;
                }
            }
            Ok(())
        })();
        self.storage.current_tx = prev;
        outcome
    }

    /// Begin an implicit transaction for a DML statement when the session
    /// has none; returns (tx, implicit).
    fn tx_for_write(&mut self, session: &Session) -> Result<(u64, bool)> {
        match session.tx {
            Some(tx) => Ok((tx, false)),
            None => {
                self.storage.wal.append(&storage::wal::WalRecord::Begin {
                    tx: self.tm.next_tx(),
                })?;
                let tx = self.tm.begin(IsolationLevel::Snapshot);
                self.storage.current_tx = Some(tx);
                Ok((tx, true))
            }
        }
    }

    fn run_index_cleanup(&mut self) {
        if self.pending_index_cleanup.is_empty() {
            return;
        }
        let entries = std::mem::take(&mut self.pending_index_cleanup);
        let prev = self.storage.current_tx.take();
        let mut failed = Vec::new();
        for (index_id, key, rid) in entries {
            let Some(index) = self.catalog.indexes.iter().find(|i| i.id == index_id) else {
                continue;
            };
            let tree = IndexTree {
                header: index.header,
            };
            match tree.delete(&mut self.storage, &key, rid) {
                Ok(_) => {
                    if let (Ok(root), Some(i)) = (
                        tree.root(&mut self.storage),
                        self.catalog.index_by_id_mut(index_id),
                    ) {
                        i.root = root;
                    }
                }
                Err(e) => {
                    if !matches!(e, KestrelError::Storage(_)) {
                        failed.push((index_id, key, rid));
                    }
                }
            }
        }
        self.pending_index_cleanup = failed;
        self.storage.current_tx = prev;
    }

    // Planning and execution

    fn cached_plan(
        &mut self,
        key: &str,
        bind: impl FnOnce(&Catalog) -> Result<BoundQuery>,
    ) -> Result<Arc<Optimized>> {
        if let Some(c) = self.plan_cache.get(key) {
            if c.catalog_version == self.catalog.version {
                self.plan_cache_hits += 1;
                return Ok(c.optimized.clone());
            }
            self.plan_cache.remove(key);
        }
        self.plan_cache_misses += 1;
        let query = bind(&self.catalog)?;
        let optimized = Arc::new(self.optimizer.optimize(&query, &self.catalog)?);
        if self.plan_cache.len() >= self.config.plan_cache_capacity {
            self.plan_cache.clear();
        }
        self.plan_cache.insert(
            key.to_string(),
            CachedPlan {
                catalog_version: self.catalog.version,
                optimized: optimized.clone(),
            },
        );
        Ok(optimized)
    }

    fn invalidate_plans(&mut self) {
        self.plan_cache.clear();
    }

    fn eval_subqueries(&mut self, tx: u64, plans: &[PhysPlan]) -> Result<Vec<Value>> {
        let mut values = Vec::with_capacity(plans.len());
        for plan in plans {
            let rows = self.run_plan(tx, plan, &values)?;
            let value = match rows.len() {
                0 => Value::Null,
                1 => rows[0].values[0].clone(),
                n => {
                    return Err(KestrelError::constraint(format!(
                        "scalar subquery returned {n} rows; at most one row is allowed"
                    )))
                }
            };
            values.push(value);
        }
        Ok(values)
    }

    fn run_plan(
        &mut self,
        tx: u64,
        plan: &PhysPlan,
        subquery_values: &[Value],
    ) -> Result<Vec<Row>> {
        let nodes = node_count(plan);
        let Database {
            storage,
            catalog,
            tm,
            config,
            ..
        } = self;
        let mut ctx = ExecContext::new(storage, catalog, tm, tx, nodes);
        ctx.sort_budget_rows = config.sort_budget_rows;
        ctx.agg_budget_groups = config.agg_budget_groups;
        ctx.set_subqueries(subquery_values, &[]);
        let mut exec = build(plan, &mut ctx)?;
        collect(exec.as_mut(), &mut ctx)
    }

    fn run_plan_stats(
        &mut self,
        tx: u64,
        plan: &PhysPlan,
        subquery_values: &[Value],
    ) -> Result<(Vec<Row>, ExecStats)> {
        let nodes = node_count(plan);
        let Database {
            storage,
            catalog,
            tm,
            config,
            ..
        } = self;
        let mut ctx = ExecContext::new(storage, catalog, tm, tx, nodes);
        ctx.sort_budget_rows = config.sort_budget_rows;
        ctx.agg_budget_groups = config.agg_budget_groups;
        ctx.set_subqueries(subquery_values, &[]);
        let mut exec = build(plan, &mut ctx)?;
        let rows = collect(exec.as_mut(), &mut ctx)?;
        Ok((rows, ctx.stats))
    }

    fn run_select(&mut self, session: &Session, stmt: &Stmt) -> Result<QueryResult> {
        let (analyze, sel) = match stmt {
            Stmt::Select(sel) => (false, sel),
            Stmt::Explain { analyze, stmt } => {
                let Stmt::Select(sel) = &**stmt else {
                    return Err(KestrelError::parse(
                        "EXPLAIN supports SELECT statements",
                        Span::start(),
                    ));
                };
                (*analyze, sel)
            }
            _ => {
                return Err(KestrelError::internal(
                    "run_select called with a non-SELECT",
                ))
            }
        };
        let tx = session.tx.unwrap_or(0);
        let key = format!("{sel:?}");
        let optimized = self.cached_plan(&key, |c| Binder::new(c).bind_query(sel))?;
        let columns: Vec<String> = optimized
            .physical
            .schema()
            .iter()
            .map(|f| f.name.clone())
            .collect();
        let is_explain = matches!(stmt, Stmt::Explain { .. });
        let (rows, stats) = if is_explain && !analyze {
            (Vec::new(), None)
        } else {
            let values = self.eval_subqueries(tx, &optimized.subquery_plans)?;
            let (rows, stats) = self.run_plan_stats(tx, &optimized.physical, &values)?;
            (
                rows,
                if analyze || !is_explain {
                    Some(stats)
                } else {
                    None
                },
            )
        };
        let mut result = QueryResult {
            columns,
            rows: rows.iter().map(|r| r.values.clone()).collect(),
            ..QueryResult::default()
        };
        if is_explain {
            let text = format!(
                "logical plan:\n{}\nphysical plan:\n{}",
                logical_tree(&optimized.rewritten),
                physical_tree(&optimized.physical, &self.catalog, stats.as_ref())
            );
            result.raw = Some(text.clone());
            result.rows = text
                .lines()
                .map(|l| vec![Value::Text(l.to_string())])
                .collect();
            result.columns = vec!["plan".to_string()];
        }
        Ok(result)
    }

    // DML

    fn scan_targets(&mut self, tx: u64, query: &BoundQuery, table_id: u32) -> Result<Vec<Row>> {
        let optimized = self.optimizer.optimize_keep_columns(query, &self.catalog)?;
        let values = self.eval_subqueries(tx, &optimized.subquery_plans)?;
        let mut plan = optimized.physical;
        set_with_rid(&mut plan, table_id);
        self.run_plan(tx, &plan, &values)
    }

    fn run_dml(&mut self, session: &mut Session, stmt: &Stmt) -> Result<QueryResult> {
        let bound = Binder::new(&self.catalog).bind_statement(stmt)?;
        let (tx, implicit) = self.tx_for_write(session)?;
        let outcome = self.apply_dml(tx, bound, stmt);
        match (outcome, implicit) {
            (Ok(result), true) => {
                self.finish_tx(tx, true)?;
                Ok(result)
            }
            (Ok(result), false) => Ok(result),
            (Err(e), true) => {
                self.finish_tx(tx, false)?;
                Err(e)
            }
            (Err(e), false) => Err(e),
        }
    }

    fn apply_dml(&mut self, tx: u64, bound: BoundStmt, stmt: &Stmt) -> Result<QueryResult> {
        match bound {
            BoundStmt::Insert {
                table_id,
                targets,
                rows,
                subqueries,
            } => {
                let plans = self.optimize_subqueries(&subqueries)?;
                let values = self.eval_subqueries(tx, &plans)?;
                self.apply_insert(tx, table_id, &targets, &rows, &values)
            }
            BoundStmt::Update {
                table_id,
                assignments,
                selection,
                subqueries,
            } => {
                let plans = self.optimize_subqueries(&subqueries)?;
                let sub_values = self.eval_subqueries(tx, &plans)?;
                let table_name = match stmt {
                    Stmt::Update { table, .. } => table.name.clone(),
                    _ => String::new(),
                };
                let targets =
                    self.update_targets(tx, table_id, selection, &sub_values, &table_name)?;
                self.apply_update(tx, table_id, &assignments, targets, &sub_values)
            }
            BoundStmt::Delete {
                table_id,
                selection,
                subqueries,
            } => {
                let plans = self.optimize_subqueries(&subqueries)?;
                let sub_values = self.eval_subqueries(tx, &plans)?;
                let table_name = match stmt {
                    Stmt::Delete { table, .. } => table.name.clone(),
                    _ => String::new(),
                };
                let targets =
                    self.update_targets(tx, table_id, selection, &sub_values, &table_name)?;
                self.apply_delete(tx, table_id, targets)
            }
            BoundStmt::Select(_) | BoundStmt::Other => {
                Err(KestrelError::internal("bound statement kind mismatch"))
            }
        }
    }

    fn optimize_subqueries(&mut self, plans: &[LogicalPlan]) -> Result<Vec<PhysPlan>> {
        plans
            .iter()
            .map(|p| {
                let query = BoundQuery {
                    plan: p.clone(),
                    subqueries: Vec::new(),
                };
                Ok(self.optimizer.optimize(&query, &self.catalog)?.physical)
            })
            .collect()
    }

    fn apply_insert(
        &mut self,
        tx: u64,
        table_id: u32,
        targets: &[usize],
        rows: &[Vec<crate::binder::BoundExpr>],
        sub_values: &[Value],
    ) -> Result<QueryResult> {
        let meta = self
            .catalog
            .table_by_id(table_id)
            .cloned()
            .ok_or_else(|| KestrelError::internal("insert into unknown table"))?;
        let mut rids = Vec::with_capacity(rows.len());
        for row in rows {
            let mut values = vec![Value::Null; meta.columns.len()];
            for (expr, &target) in row.iter().zip(targets) {
                let v = crate::exec::eval(expr, &[], sub_values)?;
                values[target] = v.cast_to(&meta.columns[target].data_type)?;
            }
            self.validate_row(&meta, &values)?;
            let bytes = Self::encode_version(tx, RowId::NONE, &values);
            let rid = self.heap_insert(table_id, &bytes)?;
            self.insert_index_entries(tx, &meta, &values, rid)?;
            rids.push(rid);
        }
        self.note_row_change(table_id, rows.len() as i64);
        Ok(QueryResult {
            rows_affected: rows.len() as u64,
            ..QueryResult::default()
        })
    }

    fn update_targets(
        &mut self,
        tx: u64,
        table_id: u32,
        selection: Option<crate::binder::BoundExpr>,
        sub_values: &[Value],
        table_name: &str,
    ) -> Result<Vec<Row>> {
        let meta = self
            .catalog
            .table_by_id(table_id)
            .cloned()
            .ok_or_else(|| KestrelError::internal("unknown table in DML"))?;
        let _ = table_name;
        let schema = table_schema(&meta);
        let mut plan = LogicalPlan::Scan {
            table_id,
            alias: meta.name.clone(),
            columns: (0..meta.columns.len()).collect(),
            schema,
        };
        if let Some(pred) = selection {
            plan = LogicalPlan::Filter {
                input: Box::new(plan),
                predicate: pred,
            };
        }
        let query = BoundQuery {
            plan,
            subqueries: Vec::new(),
        };
        let mut rows = self.scan_targets(tx, &query, table_id)?;
        let _ = sub_values;
        rows.sort_by_key(|r| r.rid.pack());
        rows.dedup_by_key(|r| r.rid.pack());
        for r in &rows {
            self.lock_target(tx, r.rid)?;
        }
        Ok(rows)
    }

    /// Row-level write lock plus first-updater-wins check against versions
    /// a concurrent transaction already replaced.
    fn lock_target(&mut self, tx: u64, rid: RowId) -> Result<()> {
        self.tm.lock_row(tx, rid)?;
        let xmax = heap::get_xmax(&mut self.storage, rid)?;
        if xmax != 0 && xmax != tx && self.tm.is_committed(xmax) {
            return Err(KestrelError::tx(format!(
                "write-write conflict: row ({}, {}) was deleted or updated by transaction {xmax} after this transaction's snapshot",
                rid.page, rid.slot
            )));
        }
        Ok(())
    }

    fn apply_update(
        &mut self,
        tx: u64,
        table_id: u32,
        assignments: &[(usize, crate::binder::BoundExpr)],
        targets: Vec<Row>,
        sub_values: &[Value],
    ) -> Result<QueryResult> {
        let meta = self
            .catalog
            .table_by_id(table_id)
            .cloned()
            .ok_or_else(|| KestrelError::internal("unknown table in DML"))?;
        let count = targets.len() as u64;
        let mut moved = Vec::with_capacity(targets.len());
        for row in targets {
            let mut new_values = row.values.clone();
            for (col, expr) in assignments {
                let v = crate::exec::eval(expr, &row.values, sub_values)?;
                new_values[*col] = v.cast_to(&meta.columns[*col].data_type)?;
            }
            self.validate_row(&meta, &new_values)?;
            moved.push((row.rid, new_values));
        }
        for (old_rid, values) in moved {
            let old_bytes = heap::read_row(&mut self.storage, old_rid)?;
            let old_values = crate::encoding::decode_row(&old_bytes[heap::ROW_HEADER..])?;
            heap::set_xmax(&mut self.storage, old_rid, tx)?;
            self.record_deleted(tx, old_rid, &meta, &old_values);
            let bytes = Self::encode_version(tx, old_rid, &values);
            let new_rid = self.heap_insert(table_id, &bytes)?;
            self.insert_index_entries(tx, &meta, &values, new_rid)?;
        }
        Ok(QueryResult {
            rows_affected: count,
            ..QueryResult::default()
        })
    }

    fn apply_delete(&mut self, tx: u64, table_id: u32, targets: Vec<Row>) -> Result<QueryResult> {
        let meta = self
            .catalog
            .table_by_id(table_id)
            .cloned()
            .ok_or_else(|| KestrelError::internal("unknown table in DML"))?;
        for row in &targets {
            heap::set_xmax(&mut self.storage, row.rid, tx)?;
            self.record_deleted(tx, row.rid, &meta, &row.values);
        }
        let count = targets.len() as u64;
        self.note_row_change(table_id, -(count as i64));
        Ok(QueryResult {
            rows_affected: count,
            ..QueryResult::default()
        })
    }

    fn record_deleted(&mut self, tx: u64, rid: RowId, meta: &TableMeta, values: &[Value]) {
        if let Some(info) = self.tm.active.get_mut(&tx) {
            info.deleted.push(rid);
            for index in self.catalog.indexes_of(meta.id) {
                let key = index_key(&index.columns, values);
                info.deleted_keys.push((index.id, key, rid.pack()));
            }
        }
    }

    fn note_row_change(&mut self, table_id: u32, delta: i64) {
        if let Some(t) = self.catalog.table_by_id_mut(table_id) {
            t.note_row_change(delta);
        }
    }

    fn encode_version(tx: u64, prev: RowId, values: &[Value]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(heap::ROW_HEADER + 32 * values.len());
        RowHeader {
            xmin: tx,
            xmax: 0,
            prev,
        }
        .encode_into(&mut bytes);
        crate::encoding::encode_row(values, &mut bytes);
        bytes
    }

    fn validate_row(&self, meta: &TableMeta, values: &[Value]) -> Result<()> {
        for (i, c) in meta.columns.iter().enumerate() {
            if !c.nullable && values[i].is_null() {
                return Err(KestrelError::constraint(format!(
                    "NULL value in column '{}' of table '{}' violates NOT NULL",
                    c.name, meta.name
                )));
            }
        }
        Ok(())
    }

    fn heap_insert(&mut self, table_id: u32, row: &[u8]) -> Result<RowId> {
        let meta = self
            .catalog
            .table_by_id(table_id)
            .cloned()
            .ok_or_else(|| KestrelError::internal("unknown table in heap insert"))?;
        let (mut first, mut last) = (meta.first_page, meta.last_page);
        let rid = heap::insert(&mut self.storage, &mut first, &mut last, row)?;
        if first != meta.first_page || last != meta.last_page {
            heap::write_heap_head(&mut self.storage, meta.heap_page, first, last)?;
            if let Some(t) = self.catalog.table_by_id_mut(table_id) {
                t.first_page = first;
                t.last_page = last;
            }
        }
        Ok(rid)
    }

    /// Insert every index entry for a new version, enforcing unique
    /// constraints against versions that still own their key.
    fn insert_index_entries(
        &mut self,
        tx: u64,
        meta: &TableMeta,
        values: &[Value],
        rid: RowId,
    ) -> Result<()> {
        let indexes: Vec<IndexMeta> = self.catalog.indexes_of(meta.id).cloned().collect();
        for index in indexes {
            let key = index_key(&index.columns, values);
            if index.unique {
                self.check_unique(tx, &index, &key)?;
            }
            let tree = IndexTree {
                header: index.header,
            };
            tree.insert(&mut self.storage, &key, rid.pack())?;
            let root = tree.root(&mut self.storage)?;
            if let Some(i) = self.catalog.index_by_id_mut(index.id) {
                i.root = root;
            }
            if let Some(info) = self.tm.active.get_mut(&tx) {
                info.inserted_keys.push((index.id, key, rid.pack()));
            }
        }
        Ok(())
    }

    fn check_unique(&mut self, tx: u64, index: &IndexMeta, key: &[u8]) -> Result<()> {
        if crate::encoding::key_has_null(key) {
            return Ok(());
        }
        let tree = IndexTree {
            header: index.header,
        };
        let root = tree.root(&mut self.storage)?;
        let hits = storage::btree::search(&mut self.storage, root, key)?;
        for packed in hits {
            let rid = RowId::unpack(packed);
            let Ok(bytes) = heap::read_row(&mut self.storage, rid) else {
                continue;
            };
            let Ok(header) = RowHeader::decode(&bytes) else {
                continue;
            };
            if self.tm.owns_unique_key(&header, tx) {
                let what = if index.is_pk {
                    "primary key"
                } else {
                    "unique index"
                };
                return Err(KestrelError::constraint(format!(
                    "duplicate key value violates {what} '{}' ({})",
                    index.name,
                    describe_key(key)
                )));
            }
        }
        Ok(())
    }

    // DDL and ANALYZE

    fn run_ddl(&mut self, stmt: &Stmt) -> Result<QueryResult> {
        let prev = self.storage.current_tx.take();
        let outcome = self.apply_ddl(stmt);
        self.storage.current_tx = prev;
        if outcome.is_ok() {
            self.persist_catalog()?;
            self.invalidate_plans();
        }
        outcome
    }

    fn apply_ddl(&mut self, stmt: &Stmt) -> Result<QueryResult> {
        match stmt {
            Stmt::CreateTable {
                name,
                columns,
                table_pk,
                if_not_exists,
            } => self.create_table(name, columns, table_pk, *if_not_exists),
            Stmt::DropTable { name, if_exists } => self.drop_table(name, *if_exists),
            Stmt::CreateIndex {
                name,
                table,
                columns,
                unique,
                if_not_exists,
            } => self.create_index(name, table, columns, *unique, *if_not_exists),
            Stmt::Analyze { table } => self.analyze(table.as_ref()),
            _ => Err(KestrelError::internal("DDL dispatched a non-DDL statement")),
        }
    }

    fn create_table(
        &mut self,
        name: &Ident,
        columns: &[crate::sql::ast::ColumnDef],
        table_pk: &[Ident],
        if_not_exists: bool,
    ) -> Result<QueryResult> {
        if self.catalog.table(&name.name).is_some() {
            if if_not_exists {
                return Ok(QueryResult::status(format!(
                    "table '{}' already exists",
                    name.name
                )));
            }
            return Err(KestrelError::catalog(format!(
                "table '{}' already exists",
                name.name
            )));
        }
        let mut pk_columns = Vec::new();
        for pk in table_pk {
            let idx = columns
                .iter()
                .position(|c| c.name.name.eq_ignore_ascii_case(&pk.name))
                .ok_or_else(|| {
                    KestrelError::resolve(
                        format!("primary key column '{}' is not defined", pk.name),
                        pk.span,
                    )
                })?;
            if !pk_columns.contains(&idx) {
                pk_columns.push(idx);
            }
        }
        for (i, c) in columns.iter().enumerate() {
            let inline_pk = c
                .constraints
                .iter()
                .any(|x| *x == ColumnConstraint::PrimaryKey);
            if inline_pk && !pk_columns.contains(&i) {
                if !table_pk.is_empty() {
                    return Err(KestrelError::constraint(
                        "table has more than one primary key declaration",
                    ));
                }
                pk_columns.push(i);
            }
        }
        let metas: Vec<ColumnMeta> = columns
            .iter()
            .enumerate()
            .map(|(i, c)| ColumnMeta {
                name: c.name.name.clone(),
                data_type: c.data_type,
                nullable: !c.constraints.contains(&ColumnConstraint::NotNull)
                    && !c.constraints.contains(&ColumnConstraint::PrimaryKey)
                    && !pk_columns.contains(&i),
            })
            .collect();
        let table_name = name.name.clone();
        self.catalog
            .create_table(&table_name, metas, pk_columns.clone())?;
        let table_id = self.catalog.table(&table_name).map(|t| t.id).unwrap_or(0);
        let heap_page = heap::create_heap(&mut self.storage)?;
        if let Some(t) = self.catalog.table_by_id_mut(table_id) {
            t.heap_page = heap_page;
        }
        if !pk_columns.is_empty() {
            let names: Vec<String> = pk_columns
                .iter()
                .map(|&i| columns[i].name.name.clone())
                .collect();
            let index_name = format!("{}_pkey", table_name);
            self.catalog
                .create_index(&index_name, &table_name, names, true, true)?;
            self.build_index(&index_name)?;
        }
        Ok(QueryResult::status("CREATE TABLE"))
    }

    fn drop_table(&mut self, name: &Ident, if_exists: bool) -> Result<QueryResult> {
        let Some(meta) = self.catalog.table(&name.name).cloned() else {
            if if_exists {
                return Ok(QueryResult::status(format!(
                    "table '{}' does not exist",
                    name.name
                )));
            }
            return Err(KestrelError::catalog(format!(
                "table '{}' does not exist",
                name.name
            )));
        };
        if self.tm.active.values().any(|a| {
            a.deleted_keys.iter().any(|(id, _, _)| {
                self.catalog
                    .indexes
                    .iter()
                    .any(|i| i.id == *id && i.table_id == meta.id)
            })
        }) {
            return Err(KestrelError::tx(
                "cannot drop a table while transactions hold row locks on it",
            ));
        }
        self.storage.flush_wal()?;
        heap::free_heap(&mut self.storage, meta.first_page)?;
        self.storage.free_page(meta.heap_page)?;
        let indexes: Vec<IndexMeta> = self.catalog.indexes_of(meta.id).cloned().collect();
        for index in indexes {
            self.storage.flush_wal()?;
            storage::btree::free_tree(&mut self.storage, index.root)?;
            self.storage.free_page(index.header)?;
        }
        self.catalog.drop_table(&name.name)?;
        Ok(QueryResult::status("DROP TABLE"))
    }

    fn create_index(
        &mut self,
        name: &Ident,
        table: &Ident,
        columns: &[Ident],
        unique: bool,
        if_not_exists: bool,
    ) -> Result<QueryResult> {
        if self.catalog.index(&name.name).is_some() {
            if if_not_exists {
                return Ok(QueryResult::status(format!(
                    "index '{}' already exists",
                    name.name
                )));
            }
            return Err(KestrelError::catalog(format!(
                "index '{}' already exists",
                name.name
            )));
        }
        let names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
        self.catalog
            .create_index(&name.name, &table.name, names, unique, false)?;
        let index_name = name.name.clone();
        if let Err(e) = self.build_index(&index_name) {
            let removed = self.catalog.drop_index(&index_name);
            if let Some(index) = removed {
                if index.root != 0 {
                    let _ = storage::btree::free_tree(&mut self.storage, index.root);
                }
                if index.header != 0 {
                    let _ = self.storage.free_page(index.header);
                }
            }
            return Err(e);
        }
        Ok(QueryResult::status("CREATE INDEX"))
    }

    /// Build a newly cataloged index over the table's committed rows.
    fn build_index(&mut self, index_name: &str) -> Result<()> {
        let index = self
            .catalog
            .index(index_name)
            .cloned()
            .ok_or_else(|| KestrelError::internal("index missing after catalog insert"))?;
        let tree = IndexTree::create(&mut self.storage)?;
        let root = tree.root(&mut self.storage)?;
        if let Some(i) = self.catalog.index_by_id_mut(index.id) {
            i.header = tree.header;
            i.root = root;
        }
        let meta = self
            .catalog
            .table_by_id(index.table_id)
            .cloned()
            .ok_or_else(|| KestrelError::internal("index table missing"))?;
        let rows = self.scan_committed(&meta)?;
        // Insert in key order. Appending at the rightmost leaf logs a few
        // dozen bytes per entry; random insertion shifts a tail on every
        // write and inflated the log by two orders of magnitude on the
        // TPC-H date and supplier indexes. The tree starts empty, so equal
        // keys are adjacent and a unique index only has to compare neighbors.
        let mut entries: Vec<(Vec<u8>, u64)> = rows
            .iter()
            .map(|(rid, values)| (index_key(&index.columns, values), rid.pack()))
            .collect();
        entries.sort();
        let mut previous: Option<&[u8]> = None;
        for (key, packed) in &entries {
            if index.unique
                && previous == Some(key.as_slice())
                && !crate::encoding::key_has_null(key)
            {
                return Err(KestrelError::constraint(format!(
                    "duplicate key value violates unique index '{}' ({})",
                    index.name,
                    describe_key(key)
                )));
            }
            tree.insert(&mut self.storage, key, *packed)?;
            previous = Some(key.as_slice());
        }
        let root = tree.root(&mut self.storage)?;
        if let Some(i) = self.catalog.index_by_id_mut(index.id) {
            i.root = root;
        }
        Ok(())
    }

    /// Every version visible outside a transaction: (rid, values).
    fn scan_committed(&mut self, meta: &TableMeta) -> Result<Vec<(RowId, Vec<Value>)>> {
        let mut scan = heap::HeapScan::new(meta.first_page);
        let mut out = Vec::new();
        while let Some((rid, bytes)) = scan.next(&mut self.storage)? {
            let Ok(header) = RowHeader::decode(&bytes) else {
                continue;
            };
            if !self.tm.visible_latest(&header) {
                continue;
            }
            out.push((
                rid,
                crate::encoding::decode_row(&bytes[heap::ROW_HEADER..])?,
            ));
        }
        Ok(out)
    }

    fn analyze(&mut self, table: Option<&Ident>) -> Result<QueryResult> {
        let targets: Vec<u32> = match table {
            Some(t) => {
                let meta = self.catalog.table(&t.name).ok_or_else(|| {
                    KestrelError::resolve(format!("table '{}' does not exist", t.name), t.span)
                })?;
                vec![meta.id]
            }
            None => self.catalog.tables.iter().map(|t| t.id).collect(),
        };
        let mut names = Vec::new();
        for id in targets {
            let meta = self
                .catalog
                .table_by_id(id)
                .cloned()
                .ok_or_else(|| KestrelError::internal("analyze: table vanished"))?;
            let rows = self.scan_committed(&meta)?;
            let ncols = meta.columns.len();
            let mut columns: Vec<ColumnStats> =
                (0..ncols).map(|_| ColumnStats::default()).collect();
            let mut samples: Vec<Vec<Value>> = vec![Vec::new(); ncols];
            for (_, values) in &rows {
                for (ci, v) in values.iter().enumerate() {
                    let stats = &mut columns[ci];
                    if v.is_null() {
                        stats.null_count += 1;
                        continue;
                    }
                    samples[ci].push(v.clone());
                }
            }
            for (ci, stats) in columns.iter_mut().enumerate() {
                let vals = &mut samples[ci];
                let mut distinct = std::collections::HashSet::new();
                for v in vals.iter() {
                    distinct.insert(crate::exec::key_bytes(std::slice::from_ref(v), &[false]));
                }
                stats.distinct_count = distinct.len() as u64;
                if vals.is_empty() {
                    continue;
                }
                vals.sort_by(Value::total_cmp);
                stats.min = Some(vals[0].clone());
                stats.max = Some(vals[vals.len() - 1].clone());
                stats.histogram = Self::equi_depth_histogram(vals);
            }
            let count = rows.len() as u64;
            if let Some(t) = self.catalog.table_by_id_mut(id) {
                t.row_count = count;
                t.stats = crate::catalog::TableStats {
                    row_count: count,
                    columns,
                };
                t.stats_dirty = false;
                names.push(t.name.clone());
            }
        }
        Ok(QueryResult::status(format!("ANALYZE {}", names.join(", "))))
    }

    fn equi_depth_histogram(sorted: &[Value]) -> Vec<(Value, u64)> {
        let n = sorted.len();
        let buckets = HISTOGRAM_BUCKETS.min(n);
        let mut out: Vec<(Value, u64)> = Vec::with_capacity(buckets);
        for b in 1..=buckets {
            let end = (n * b) / buckets;
            let bound = sorted[end - 1].clone();
            if let Some(last) = out.last() {
                if last.0.total_cmp(&bound) == std::cmp::Ordering::Equal {
                    continue;
                }
            }
            out.push((bound, end as u64));
        }
        out
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        if std::thread::panicking() || self.storage.crash_on_drop {
            return;
        }
        let _ = self.close();
    }
}

/// Mark every sequential scan of `table_id` to emit row ids.
fn set_with_rid(plan: &mut PhysPlan, table_id: u32) {
    fn go(p: &mut PhysPlan, table_id: u32) {
        if let PhysPlan::SeqScan {
            table_id: t,
            with_rid,
            ..
        } = p
        {
            if *t == table_id {
                *with_rid = true;
            }
        }
        for c in p.children_mut() {
            go(c, table_id);
        }
    }
    go(plan, table_id);
}

pub(crate) fn table_schema(meta: &TableMeta) -> crate::logical::Schema {
    meta.columns
        .iter()
        .enumerate()
        .map(|(ci, c)| crate::logical::Field {
            name: c.name.clone(),
            data_type: c.data_type,
            nullable: c.nullable,
            source: Some(crate::logical::ColumnSource {
                table: 0,
                column: ci,
            }),
        })
        .collect()
}

fn index_key(columns: &[usize], values: &[Value]) -> Vec<u8> {
    encode_key_prefix(
        &columns
            .iter()
            .map(|&c| values[c].clone())
            .collect::<Vec<_>>(),
    )
}

fn describe_key(key: &[u8]) -> String {
    let mut cur = 0usize;
    let mut parts = Vec::new();
    while cur < key.len() {
        match crate::encoding::decode_key_at(key, &mut cur) {
            Ok(v) => parts.push(v.to_string()),
            Err(_) => break,
        }
    }
    parts.join(", ")
}
