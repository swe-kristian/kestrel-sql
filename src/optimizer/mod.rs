// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Optimizer: rule-based rewrites followed by cost-based physical planning.
//!
//! The pipeline is constant folding, predicate pushdown, limit pushdown
//! (top-N sorts), projection pruning, and then physical planning, where
//! index selection and join ordering use catalog statistics.

pub mod equivalence;
pub mod explain;
pub mod physical;
pub mod rules;
pub mod stats;

use crate::binder::BoundQuery;
use crate::catalog::Catalog;
use crate::error::Result;
use crate::logical::LogicalPlan;

pub use physical::{Est, KeyBounds, PhysPlan, PlannerOptions};

#[derive(Debug, Clone)]
pub struct OptimizerOptions {
    pub enable_rules: bool,
    pub enable_index_scan: bool,
    pub enable_hash_join: bool,
    pub enable_join_reorder: bool,
    pub max_dp_relations: usize,
}

impl Default for OptimizerOptions {
    fn default() -> Self {
        Self {
            enable_rules: true,
            enable_index_scan: true,
            enable_hash_join: true,
            enable_join_reorder: true,
            max_dp_relations: 8,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Optimized {
    /// Plan exactly as bound, before any rewrite.
    pub bound: LogicalPlan,
    /// Plan after rule-based rewrites.
    pub rewritten: LogicalPlan,
    pub physical: PhysPlan,
    /// Subquery plans referenced by expressions in `bound`.
    pub subqueries: Vec<LogicalPlan>,
    pub subquery_plans: Vec<PhysPlan>,
}

impl Optimized {
    pub fn node_count(&self) -> usize {
        fn count(p: &PhysPlan) -> usize {
            1 + p.children().iter().map(|c| count(c)).sum::<usize>()
        }
        count(&self.physical) + self.subquery_plans.iter().map(count).sum::<usize>()
    }
}

#[derive(Debug, Clone, Default)]
pub struct Optimizer {
    pub options: OptimizerOptions,
}

impl Optimizer {
    pub fn new(options: OptimizerOptions) -> Self {
        Self { options }
    }

    pub fn optimize(&self, query: &BoundQuery, catalog: &Catalog) -> Result<Optimized> {
        self.optimize_impl(query, catalog, true)
    }

    /// Optimize without projection pruning. DML target scans read every
    /// column of the rows they modify, so pruning must not drop any.
    pub fn optimize_keep_columns(
        &self,
        query: &BoundQuery,
        catalog: &Catalog,
    ) -> Result<Optimized> {
        self.optimize_impl(query, catalog, false)
    }

    fn optimize_impl(
        &self,
        query: &BoundQuery,
        catalog: &Catalog,
        prune: bool,
    ) -> Result<Optimized> {
        let rewritten = if self.options.enable_rules {
            let folded = rules::fold_plan_constants(&query.plan);
            let pushed = rules::push_predicates(&folded);
            let limited = rules::push_limits(&pushed);
            if prune {
                rules::prune_columns(&limited, None).0
            } else {
                limited
            }
        } else {
            query.plan.clone()
        };
        let planner_options = PlannerOptions {
            enable_index_scan: self.options.enable_index_scan,
            enable_hash_join: self.options.enable_hash_join,
            enable_join_reorder: self.options.enable_join_reorder,
            max_dp_relations: self.options.max_dp_relations,
        };
        let tables = physical::collect_tables(&rewritten);
        let physical = physical::plan(&rewritten, catalog, &tables, &planner_options)?;
        let subqueries = query.subqueries.clone();
        let subquery_plans = subqueries
            .iter()
            .map(|sq| {
                let rewritten = if self.options.enable_rules {
                    let folded = rules::fold_plan_constants(sq);
                    let pushed = rules::push_predicates(&folded);
                    let limited = rules::push_limits(&pushed);
                    rules::prune_columns(&limited, None).0
                } else {
                    sq.clone()
                };
                let tables = physical::collect_tables(&rewritten);
                physical::plan(&rewritten, catalog, &tables, &planner_options)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Optimized {
            bound: query.plan.clone(),
            rewritten,
            physical,
            subqueries,
            subquery_plans,
        })
    }
}
