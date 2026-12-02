// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! SQL data types and runtime values.
//!
//! INT is stored as i64 internally but range-checked to 32 bits when assigned
//! to an INT column, which keeps arithmetic simple without losing the SQL
//! distinction between INT and BIGINT.

use std::cmp::Ordering;
use std::fmt;

use crate::error::{KestrelError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DataType {
    Int,
    BigInt,
    Double,
    Bool,
    Text,
    Varchar(u32),
}

impl DataType {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Int => "INT",
            Self::BigInt => "BIGINT",
            Self::Double => "DOUBLE",
            Self::Bool => "BOOL",
            Self::Text => "TEXT",
            Self::Varchar(_) => "VARCHAR",
        }
    }

    pub fn full_name(&self) -> String {
        match self {
            Self::Varchar(n) => format!("VARCHAR({n})"),
            other => other.name().to_string(),
        }
    }

    pub fn is_numeric(&self) -> bool {
        matches!(self, Self::Int | Self::BigInt | Self::Double)
    }

    pub fn is_text(&self) -> bool {
        matches!(self, Self::Text | Self::Varchar(_))
    }

    /// Types are comparable when SQL allows `a < b` between them.
    pub fn comparable_to(&self, other: &DataType) -> bool {
        if self.is_numeric() && other.is_numeric() {
            return true;
        }
        if self.is_text() && other.is_text() {
            return true;
        }
        self == other
    }

    /// Result type of a binary arithmetic expression.
    pub fn arithmetic_result(&self, other: &DataType) -> Option<DataType> {
        if !self.is_numeric() || !other.is_numeric() {
            return None;
        }
        if *self == Self::Double || *other == Self::Double {
            return Some(Self::Double);
        }
        if *self == Self::BigInt || *other == Self::BigInt {
            return Some(Self::BigInt);
        }
        Some(Self::Int)
    }

    /// Average column width in bytes used by the cost model.
    pub fn avg_width(&self) -> f64 {
        match self {
            Self::Bool => 1.0,
            Self::Int => 4.0,
            Self::BigInt | Self::Double => 8.0,
            Self::Text => 24.0,
            Self::Varchar(n) => (*n as f64 / 2.0).clamp(2.0, 64.0),
        }
    }
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.full_name())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Double(f64),
    Text(String),
}

impl Value {
    pub fn data_type(&self) -> DataType {
        match self {
            Self::Null => DataType::Text,
            Self::Bool(_) => DataType::Bool,
            Self::Int(_) => DataType::BigInt,
            Self::Double(_) => DataType::Double,
            Self::Text(_) => DataType::Text,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Total order used by ORDER BY, index keys, and MIN/MAX. NULL sorts
    /// before every other value.
    pub fn total_cmp(&self, other: &Value) -> Ordering {
        fn rank(v: &Value) -> u8 {
            match v {
                Value::Null => 0,
                Value::Bool(false) => 1,
                Value::Bool(true) => 2,
                Value::Int(_) => 3,
                Value::Double(_) => 3,
                Value::Text(_) => 4,
            }
        }
        let (ra, rb) = (rank(self), rank(other));
        if ra != rb {
            return ra.cmp(&rb);
        }
        match (self, other) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Int(a), Value::Int(b)) => a.cmp(b),
            (Value::Double(a), Value::Double(b)) => a.partial_cmp(b).unwrap_or(Ordering::Equal),
            (Value::Int(a), Value::Double(b)) => {
                (*a as f64).partial_cmp(b).unwrap_or(Ordering::Equal)
            }
            (Value::Double(a), Value::Int(b)) => {
                a.partial_cmp(&(*b as f64)).unwrap_or(Ordering::Equal)
            }
            (Value::Text(a), Value::Text(b)) => a.cmp(b),
            _ => Ordering::Equal,
        }
    }

    /// SQL three-valued comparison. Returns None when either side is NULL.
    pub fn sql_cmp(&self, other: &Value) -> Option<Ordering> {
        if self.is_null() || other.is_null() {
            return None;
        }
        Some(self.total_cmp(other))
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            Self::Double(d) => Some(*d as i64),
            Self::Bool(b) => Some(*b as i64),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(i) => Some(*i as f64),
            Self::Double(d) => Some(*d),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s),
            _ => None,
        }
    }

    /// Convert to a storage type, enforcing INT range and VARCHAR length.
    pub fn cast_to(&self, dt: &DataType) -> Result<Value> {
        match (self, dt) {
            (Value::Null, _) => Ok(Value::Null),
            (Value::Int(i), DataType::Int) => {
                if *i > i32::MAX as i64 || *i < i32::MIN as i64 {
                    Err(KestrelError::constraint(format!(
                        "value {i} out of range for INT"
                    )))
                } else {
                    Ok(self.clone())
                }
            }
            (Value::Int(_), DataType::BigInt) => Ok(self.clone()),
            (Value::Int(i), DataType::Double) => Ok(Value::Double(*i as f64)),
            (Value::Int(i), DataType::Text | DataType::Varchar(_)) => {
                Ok(Value::Text(i.to_string()))
            }
            (Value::Bool(_), DataType::Bool) => Ok(self.clone()),
            (Value::Bool(b), DataType::Int | DataType::BigInt) => Ok(Value::Int(*b as i64)),
            (Value::Double(_), DataType::Double) => Ok(self.clone()),
            (Value::Double(d), DataType::Int) => {
                let r = d.round();
                if r > i32::MAX as f64 || r < i32::MIN as f64 {
                    Err(KestrelError::constraint(format!(
                        "value {d} out of range for INT"
                    )))
                } else {
                    Ok(Value::Int(r as i64))
                }
            }
            (Value::Double(d), DataType::BigInt) => Ok(Value::Int(d.round() as i64)),
            (Value::Text(_), DataType::Text) => Ok(self.clone()),
            (Value::Text(s), DataType::Varchar(n)) => {
                let len = s.chars().count() as u32;
                if len > *n {
                    Err(KestrelError::constraint(format!(
                        "string length {len} exceeds VARCHAR({n})"
                    )))
                } else {
                    Ok(self.clone())
                }
            }
            (v, other) => Err(KestrelError::constraint(format!(
                "cannot coerce {} to {}",
                v.data_type(),
                other.full_name()
            ))),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => write!(f, "NULL"),
            Self::Bool(b) => write!(f, "{b}"),
            Self::Int(i) => write!(f, "{i}"),
            Self::Double(d) => write!(f, "{d}"),
            Self::Text(s) => write!(f, "{s}"),
        }
    }
}

/// SQL `%` and `_` LIKE matcher. Case sensitive. No escape character.
pub fn like_match(pattern: &str, text: &str) -> bool {
    fn go(p: &[u8], t: &[u8]) -> bool {
        if p.is_empty() {
            return t.is_empty();
        }
        match p[0] {
            b'%' => {
                for skip in 0..=t.len() {
                    if go(&p[1..], &t[skip..]) {
                        return true;
                    }
                }
                false
            }
            b'_' => !t.is_empty() && go(&p[1..], &t[1..]),
            c => !t.is_empty() && t[0] == c && go(&p[1..], &t[1..]),
        }
    }
    go(pattern.as_bytes(), text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn int_range_checked() {
        assert!(Value::Int(2_147_483_648).cast_to(&DataType::Int).is_err());
        assert_eq!(
            Value::Int(7).cast_to(&DataType::Int).unwrap(),
            Value::Int(7)
        );
    }

    #[test]
    fn varchar_length_checked() {
        assert!(Value::Text("abcde".into())
            .cast_to(&DataType::Varchar(4))
            .is_err());
        assert!(Value::Text("abcd".into())
            .cast_to(&DataType::Varchar(4))
            .is_ok());
    }

    #[test]
    fn total_order_nulls_first() {
        assert_eq!(Value::Null.total_cmp(&Value::Int(5)), Ordering::Less);
        assert_eq!(
            Value::Int(1).total_cmp(&Value::Double(0.5)),
            Ordering::Greater
        );
        assert_eq!(
            Value::Text("a".into()).total_cmp(&Value::Text("b".into())),
            Ordering::Less
        );
    }

    #[test]
    fn like_patterns() {
        assert!(like_match("a%", "abc"));
        assert!(like_match("%c", "abc"));
        assert!(like_match("a_c", "abc"));
        assert!(!like_match("aXc", "abc"));
        assert!(like_match("%", ""));
        assert!(like_match("", ""));
        assert!(!like_match("", "a"));
    }
}
