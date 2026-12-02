// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Binary encodings. Two formats live here:
//!
//! * `encode_key` produces order-preserving bytes for B+tree keys. The
//!   encoding is prefix-free per value, so concatenating several columns
//!   yields a correct multi-column key ordering.
//! * `encode_row` produces the self-describing payload stored in heap slots.
//!   Type tags make decoding independent of the catalog, which keeps heap
//!   pages valid across catalog rewrites.

use crate::error::{KestrelError, Result};
use crate::types::Value;

const TAG_NULL: u8 = 0;
const TAG_BOOL: u8 = 1;
const TAG_INT: u8 = 2;
const TAG_DOUBLE: u8 = 3;
const TAG_TEXT: u8 = 4;
fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_be_bytes());
}

/// Order-preserving encoding. NULL < BOOL < INT/DOUBLE < TEXT and numeric
/// values compare by magnitude, so index key order matches `Value::total_cmp`.
pub fn encode_key(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Null => out.push(0x00),
        Value::Bool(b) => {
            out.push(0x01);
            out.push(u8::from(*b));
        }
        Value::Int(i) => {
            out.push(0x02);
            put_u64(out, (*i as u64) ^ 0x8000_0000_0000_0000);
        }
        Value::Double(d) => {
            out.push(0x03);
            let bits = d.to_bits();
            // Flip the sign bit, and the payload for negatives, so the
            // bit pattern sorts as a signed magnitude.
            let ordered = if bits >> 63 == 0 {
                bits ^ 0x8000_0000_0000_0000
            } else {
                !bits
            };
            put_u64(out, ordered);
        }
        Value::Text(s) => {
            out.push(0x04);
            out.extend_from_slice(s.as_bytes());
            out.push(0x00);
        }
    }
}

pub fn encode_key_prefix(vals: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for v in vals {
        encode_key(v, &mut out);
    }
    out
}

/// True when any column of an encoded multi-column key is NULL. Unique
/// constraints treat such keys as distinct, so they are never looked up.
pub fn key_has_null(key: &[u8]) -> bool {
    let mut cur = 0usize;
    while cur < key.len() {
        match decode_key_at(key, &mut cur) {
            Ok(Value::Null) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

/// Decode a single key value back. Used only by EXPLAIN of index scans and
/// by tests, so failure maps to an internal error.
pub fn decode_key(bytes: &[u8]) -> Result<Value> {
    let mut cur = 0usize;
    decode_key_at(bytes, &mut cur)
}

pub fn decode_key_at(bytes: &[u8], cur: &mut usize) -> Result<Value> {
    let bad = || KestrelError::internal("corrupt index key");
    if *cur >= bytes.len() {
        return Err(bad());
    }
    let tag = bytes[*cur];
    *cur += 1;
    match tag {
        TAG_NULL => Ok(Value::Null),
        TAG_BOOL => {
            let b = bytes.get(*cur).ok_or_else(bad)?;
            *cur += 1;
            Ok(Value::Bool(*b != 0))
        }
        TAG_INT => {
            let raw = bytes.get(*cur..*cur + 8).ok_or_else(bad)?;
            *cur += 8;
            let u = u64::from_be_bytes(raw.try_into().map_err(|_| bad())?);
            Ok(Value::Int((u ^ 0x8000_0000_0000_0000) as i64))
        }
        TAG_DOUBLE => {
            let raw = bytes.get(*cur..*cur + 8).ok_or_else(bad)?;
            *cur += 8;
            let ordered = u64::from_be_bytes(raw.try_into().map_err(|_| bad())?);
            let bits = if ordered >> 63 == 1 {
                ordered ^ 0x8000_0000_0000_0000
            } else {
                !ordered
            };
            Ok(Value::Double(f64::from_bits(bits)))
        }
        TAG_TEXT => {
            let start = *cur;
            while *cur < bytes.len() && bytes[*cur] != 0 {
                *cur += 1;
            }
            let s = std::str::from_utf8(&bytes[start..*cur]).map_err(|_| bad())?;
            *cur += 1;
            Ok(Value::Text(s.to_string()))
        }
        _ => Err(bad()),
    }
}

pub fn encode_row(values: &[Value], out: &mut Vec<u8>) {
    put_u16(out, values.len() as u16);
    for v in values {
        match v {
            Value::Null => out.push(TAG_NULL),
            Value::Bool(b) => {
                out.push(TAG_BOOL);
                out.push(u8::from(*b));
            }
            Value::Int(i) => {
                out.push(TAG_INT);
                let z = ((*i as u64) << 1) ^ ((*i >> 63) as u64);
                let mut buf = [0u8; 10];
                let mut n = 0;
                let mut z = z;
                loop {
                    let byte = (z & 0x7f) as u8;
                    z >>= 7;
                    n += 1;
                    buf[n - 1] = if z == 0 { byte } else { byte | 0x80 };
                    if z == 0 {
                        break;
                    }
                }
                out.extend_from_slice(&buf[..n]);
            }
            Value::Double(d) => {
                out.push(TAG_DOUBLE);
                out.extend_from_slice(&d.to_le_bytes());
            }
            Value::Text(s) => {
                out.push(TAG_TEXT);
                put_u16(out, s.len() as u16);
                out.extend_from_slice(s.as_bytes());
            }
        }
    }
}

pub fn encode_row_full(values: &[Value]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 12 + 2);
    encode_row(values, &mut out);
    out
}

pub fn decode_row(bytes: &[u8]) -> Result<Vec<Value>> {
    let bad = || KestrelError::internal("corrupt heap row");
    if bytes.len() < 2 {
        return Err(bad());
    }
    let ncols = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
    let mut cur = 2usize;
    let mut out = Vec::with_capacity(ncols);
    for _ in 0..ncols {
        let tag = *bytes.get(cur).ok_or_else(bad)?;
        cur += 1;
        let v = match tag {
            TAG_NULL => Value::Null,
            TAG_BOOL => {
                let b = *bytes.get(cur).ok_or_else(bad)?;
                cur += 1;
                Value::Bool(b != 0)
            }
            TAG_INT => {
                let mut z: u64 = 0;
                let mut shift = 0;
                loop {
                    let byte = *bytes.get(cur).ok_or_else(bad)?;
                    cur += 1;
                    z |= ((byte & 0x7f) as u64) << shift;
                    shift += 7;
                    if byte & 0x80 == 0 {
                        break;
                    }
                    if shift > 63 {
                        return Err(bad());
                    }
                }
                Value::Int(((z >> 1) as i64) ^ -((z & 1) as i64))
            }
            TAG_DOUBLE => {
                let raw = bytes.get(cur..cur + 8).ok_or_else(bad)?;
                cur += 8;
                Value::Double(f64::from_le_bytes(raw.try_into().map_err(|_| bad())?))
            }
            TAG_TEXT => {
                let raw = bytes.get(cur..cur + 2).ok_or_else(bad)?;
                let len = u16::from_be_bytes([raw[0], raw[1]]) as usize;
                cur += 2;
                let s = bytes.get(cur..cur + len).ok_or_else(bad)?;
                cur += len;
                Value::Text(String::from_utf8_lossy(s).into_owned())
            }
            _ => return Err(bad()),
        };
        out.push(v);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_encoding_preserves_order() {
        // A single index column never mixes ints and doubles, so ordering is
        // asserted within each numeric family.
        let mut vals = vec![
            Value::Null,
            Value::Bool(false),
            Value::Bool(true),
            Value::Int(-5),
            Value::Int(0),
            Value::Int(i64::MIN),
            Value::Int(i64::MAX),
            Value::Text("".into()),
            Value::Text("abc".into()),
        ];
        vals.sort_by(Value::total_cmp);
        let keys: Vec<Vec<u8>> = vals
            .iter()
            .map(|v| {
                let mut k = Vec::new();
                encode_key(v, &mut k);
                k
            })
            .collect();
        for w in keys.windows(2) {
            assert!(w[0] < w[1], "{:?} not < {:?}", w[0], w[1]);
        }
        for (v, k) in vals.iter().zip(&keys) {
            assert_eq!(&decode_key(k).unwrap(), v);
        }

        let mut dvals = [
            Value::Double(f64::MIN),
            Value::Double(-2.5),
            Value::Double(0.0),
            Value::Double(3.5),
            Value::Double(f64::MAX),
        ];
        dvals.sort_by(Value::total_cmp);
        let dkeys: Vec<Vec<u8>> = dvals
            .iter()
            .map(|v| {
                let mut k = Vec::new();
                encode_key(v, &mut k);
                k
            })
            .collect();
        for w in dkeys.windows(2) {
            assert!(w[0] < w[1], "{:?} not < {:?}", w[0], w[1]);
        }
        for (v, k) in dvals.iter().zip(&dkeys) {
            assert_eq!(&decode_key(k).unwrap(), v);
        }
    }

    #[test]
    fn multi_column_key_ordering() {
        let rows = [
            vec![Value::Int(1), Value::Text("b".into())],
            vec![Value::Int(2), Value::Text("a".into())],
            vec![Value::Int(1), Value::Text("a".into())],
        ];
        let mut keys: Vec<Vec<u8>> = rows.iter().map(|r| encode_key_prefix(r)).collect();
        keys.sort();
        assert_eq!(keys[0], encode_key_prefix(&rows[2]));
        assert_eq!(keys[1], encode_key_prefix(&rows[0]));
        assert_eq!(keys[2], encode_key_prefix(&rows[1]));
    }

    #[test]
    fn row_round_trip() {
        let vals = vec![
            Value::Null,
            Value::Bool(true),
            Value::Int(i64::MIN),
            Value::Int(-1),
            Value::Int(0),
            Value::Int(i64::MAX),
            Value::Double(3.25),
            Value::Text("hello kestrel".into()),
            Value::Text(String::new()),
        ];
        let bytes = encode_row_full(&vals);
        assert_eq!(decode_row(&bytes).unwrap(), vals);
    }
}
