// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Equivalence classes over plan column positions.
//!
//! Join predicates of the form `a = b` put two columns in the same class.
//! The closure is used in two places: the join-order search gains the
//! transitive edges (`a = b`, `b = c` implies `a = c`), and the selectivity
//! estimate for a multi-predicate join counts each class pair once instead
//! of multiplying the same equality several times. Constants propagate too:
//! `a = b` and `a = 5` let the planner push `b = 5` down to the other input.

use std::collections::HashMap;

use crate::binder::BoundExpr;
use crate::sql::ast::BinOp;
use crate::types::Value;

#[derive(Debug, Clone)]
pub struct EquivalenceClasses {
    parent: Vec<usize>,
    constants: Vec<(usize, Value)>,
}

impl EquivalenceClasses {
    pub fn new(width: usize) -> Self {
        Self {
            parent: (0..width).collect(),
            constants: Vec::new(),
        }
    }

    pub fn from_conjuncts(conjuncts: &[BoundExpr], width: usize) -> Self {
        let mut classes = Self::new(width);
        for c in conjuncts {
            let BoundExpr::Binary {
                op: BinOp::Eq,
                left,
                right,
            } = c
            else {
                continue;
            };
            match (left.as_ref(), right.as_ref()) {
                (BoundExpr::Column { idx: l, .. }, BoundExpr::Column { idx: r, .. }) => {
                    classes.add_equality(*l, *r);
                }
                (BoundExpr::Column { idx, .. }, BoundExpr::Literal { value }) => {
                    classes.add_constant(*idx, value.clone());
                }
                (BoundExpr::Literal { value }, BoundExpr::Column { idx, .. }) => {
                    classes.add_constant(*idx, value.clone());
                }
                _ => {}
            }
        }
        classes
    }

    pub fn add_equality(&mut self, left: usize, right: usize) {
        if left >= self.parent.len() || right >= self.parent.len() {
            return;
        }
        let a = self.find(left);
        let b = self.find(right);
        if a != b {
            self.parent[b] = a;
        }
    }

    pub fn add_constant(&mut self, column: usize, value: Value) {
        if column >= self.parent.len() || value.is_null() {
            return;
        }
        if self
            .constants
            .iter()
            .any(|(c, v)| self.find(*c) == self.find(column) && same_value(v, &value))
        {
            return;
        }
        if self
            .constants
            .iter()
            .any(|(c, _)| self.find(*c) == self.find(column))
        {
            // Contradictory constants make the block empty; the first value
            // is kept so the planner still has something to push down.
            return;
        }
        self.constants.push((column, value));
    }

    pub fn class_of(&self, column: usize) -> usize {
        self.find(column)
    }

    pub fn constant_for(&self, column: usize) -> Option<&Value> {
        let class = self.find(column);
        self.constants
            .iter()
            .find(|(c, _)| self.find(*c) == class)
            .map(|(_, v)| v)
    }

    /// Columns grouped by class, sorted by class representative and column.
    pub fn classes(&self) -> Vec<Vec<usize>> {
        let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
        for col in 0..self.parent.len() {
            groups.entry(self.find(col)).or_default().push(col);
        }
        let mut out: Vec<Vec<usize>> = groups.into_values().collect();
        for group in &mut out {
            group.sort_unstable();
        }
        out.sort_by_key(|g| g[0]);
        out
    }

    /// Equalities implied by the class closure that `existing` does not
    /// already contain. Every pair is normalized to (min, max).
    pub fn derived_equalities(&self, existing: &[(usize, usize)]) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        for group in self.classes() {
            for (i, &l) in group.iter().enumerate() {
                for &r in group.iter().skip(i + 1) {
                    let (a, b) = if l < r { (l, r) } else { (r, l) };
                    if !existing.contains(&(a, b)) {
                        out.push((a, b));
                    }
                }
            }
        }
        out
    }

    /// Constant equalities implied by the class closure that `existing`
    /// columns do not already have.
    pub fn derived_constants(&self, existing: &[usize]) -> Vec<(usize, Value)> {
        let mut out = Vec::new();
        for group in self.classes() {
            let Some(value) = group.iter().find_map(|c| self.constant_for(*c)) else {
                continue;
            };
            for &col in &group {
                if !existing.contains(&col) {
                    out.push((col, value.clone()));
                }
            }
        }
        out
    }

    fn find(&self, mut x: usize) -> usize {
        while self.parent[x] != x {
            x = self.parent[x];
        }
        x
    }
}

fn same_value(a: &Value, b: &Value) -> bool {
    a.total_cmp(b) == std::cmp::Ordering::Equal
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Span;
    use crate::types::DataType;

    fn col(idx: usize) -> BoundExpr {
        BoundExpr::Column {
            idx,
            name: format!("c{idx}"),
            data_type: DataType::Int,
            nullable: false,
            span: Span::start(),
        }
    }

    fn eq(l: BoundExpr, r: BoundExpr) -> BoundExpr {
        BoundExpr::Binary {
            op: BinOp::Eq,
            left: Box::new(l),
            right: Box::new(r),
        }
    }

    fn lit(v: i64) -> BoundExpr {
        BoundExpr::Literal {
            value: Value::Int(v),
        }
    }

    #[test]
    fn transitive_equality_is_derived() {
        let conjuncts = vec![eq(col(0), col(2)), eq(col(2), col(4))];
        let classes = EquivalenceClasses::from_conjuncts(&conjuncts, 5);
        assert_eq!(classes.class_of(0), classes.class_of(4));
        let derived = classes.derived_equalities(&[(0, 2), (2, 4)]);
        assert_eq!(derived, vec![(0, 4)]);
        assert_eq!(classes.classes(), vec![vec![0, 2, 4], vec![1], vec![3]]);
    }

    #[test]
    fn constants_propagate_across_classes() {
        let conjuncts = vec![eq(col(0), col(1)), eq(col(0), lit(7)), eq(col(1), lit(7))];
        let classes = EquivalenceClasses::from_conjuncts(&conjuncts, 3);
        assert_eq!(classes.constant_for(1), Some(&Value::Int(7)));
        assert_eq!(classes.derived_constants(&[0]), vec![(1, Value::Int(7))]);
    }

    #[test]
    fn contradictory_constant_keeps_the_first_value() {
        let conjuncts = vec![eq(col(0), lit(1)), eq(col(0), lit(2))];
        let classes = EquivalenceClasses::from_conjuncts(&conjuncts, 1);
        assert_eq!(classes.constant_for(0), Some(&Value::Int(1)));
    }

    #[test]
    fn out_of_range_positions_are_ignored() {
        let mut classes = EquivalenceClasses::new(2);
        classes.add_equality(0, 9);
        classes.add_constant(9, Value::Int(1));
        assert_eq!(classes.class_of(0), 0);
        assert!(classes.constant_for(0).is_none());
    }
}
