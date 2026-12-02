// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! B+tree over 4 KB pages.
//!
//! Leaves hold (key, row id) pairs and are chained both ways for cursor
//! iteration. Duplicate keys are allowed, which is what secondary indexes
//! need; uniqueness is enforced by the caller. Interior nodes hold separator
//! keys and child pointers. Splits move the upper half of a node into a fresh
//! right sibling; deletes borrow from siblings or merge, shrinking the root
//! when it empties.
//!
//! Read paths pin pages with shared latches and release parents before
//! descending (latch crabbing). Write paths take the write latch only for the
//! duration of a page edit; statement-level serialization is provided by the
//! engine lock above this layer.

use crate::error::{KestrelError, Result};
use crate::storage::page::{body_u16, body_u32, BODY_SIZE};

use super::Storage;

pub const NODE_LEAF: u8 = 1;
pub const NODE_INTERIOR: u8 = 2;

const OFF_TYPE: usize = 0;
const OFF_COUNT: usize = 1;
const OFF_NEXT: usize = 3;
const OFF_PREV: usize = 7;
const OFF_CHILD0: usize = 3;
const OFF_LEAF_ENTRIES: usize = 11;
const OFF_INT_ENTRIES: usize = 7;

/// A node is underfull below this many entries, which triggers borrowing or
/// a merge. The threshold is deliberately lax: sparser trees keep the code
/// simple and merges still trigger under sustained deletes.
const MIN_ENTRIES: usize = 4;

/// Two underfull nodes plus a merge bridge must fit one page. With
/// MIN_ENTRIES=4 the worst merged interior holds 8 entries, which bounds
/// key length at 503 bytes; 500 leaves slack.
pub const MAX_KEY_LEN: usize = 500;

struct LeafEntry {
    key: Vec<u8>,
    rid: u64,
}

struct IntEntry {
    key: Vec<u8>,
    child: u32,
}

fn leaf_used(entries: &[LeafEntry]) -> usize {
    OFF_LEAF_ENTRIES + entries.iter().map(|e| 2 + e.key.len() + 8).sum::<usize>()
}

fn int_used(entries: &[IntEntry]) -> usize {
    OFF_INT_ENTRIES + entries.iter().map(|e| 2 + e.key.len() + 4).sum::<usize>()
}

fn read_leaf(storage: &mut Storage, page: u32) -> Result<(Vec<LeafEntry>, u32, u32)> {
    let fid = storage.pin_read(page)?;
    let body = storage.body(fid).to_vec();
    storage.unpin(fid)?;
    if body[OFF_TYPE] != NODE_LEAF {
        return Err(KestrelError::storage(format!("page {page} is not a leaf")));
    }
    let count = body_u16(&body, OFF_COUNT);
    let next = body_u32(&body, OFF_NEXT);
    let prev = body_u32(&body, OFF_PREV);
    let mut entries = Vec::with_capacity(count as usize);
    let mut off = OFF_LEAF_ENTRIES;
    for _ in 0..count {
        if off + 2 > BODY_SIZE {
            return Err(KestrelError::storage("corrupt leaf: short entry header"));
        }
        let klen = body_u16(&body, off) as usize;
        off += 2;
        if off + klen + 8 > BODY_SIZE {
            return Err(KestrelError::storage("corrupt leaf: entry overruns page"));
        }
        let key = body[off..off + klen].to_vec();
        off += klen;
        let rid = u64::from_be_bytes(
            body[off..off + 8]
                .try_into()
                .map_err(|_| KestrelError::storage("corrupt leaf: short row id"))?,
        );
        off += 8;
        entries.push(LeafEntry { key, rid });
    }
    Ok((entries, next, prev))
}

fn read_interior(storage: &mut Storage, page: u32) -> Result<(u32, Vec<IntEntry>)> {
    let fid = storage.pin_read(page)?;
    let body = storage.body(fid).to_vec();
    storage.unpin(fid)?;
    if body[OFF_TYPE] != NODE_INTERIOR {
        return Err(KestrelError::storage(format!(
            "page {page} is not an interior node"
        )));
    }
    let count = body_u16(&body, OFF_COUNT);
    let child0 = body_u32(&body, OFF_CHILD0);
    let mut entries = Vec::with_capacity(count as usize);
    let mut off = OFF_INT_ENTRIES;
    for _ in 0..count {
        let klen = body_u16(&body, off) as usize;
        off += 2;
        if off + klen + 4 > BODY_SIZE {
            return Err(KestrelError::storage("corrupt interior node"));
        }
        let key = body[off..off + klen].to_vec();
        off += klen;
        let child = body_u32(&body, off);
        off += 4;
        entries.push(IntEntry { key, child });
    }
    Ok((child0, entries))
}

fn encode_leaf_entries(entries: &[LeafEntry], out: &mut Vec<u8>) {
    for e in entries {
        out.extend_from_slice(&(e.key.len() as u16).to_be_bytes());
        out.extend_from_slice(&e.key);
        out.extend_from_slice(&e.rid.to_be_bytes());
    }
}

fn encode_int_entries(entries: &[IntEntry], out: &mut Vec<u8>) {
    for e in entries {
        out.extend_from_slice(&(e.key.len() as u16).to_be_bytes());
        out.extend_from_slice(&e.key);
        out.extend_from_slice(&e.child.to_be_bytes());
    }
}

fn write_leaf(
    storage: &mut Storage,
    page: u32,
    entries: &[LeafEntry],
    next: u32,
    prev: u32,
) -> Result<()> {
    let used = leaf_used(entries);
    if used > BODY_SIZE {
        return Err(KestrelError::storage(format!(
            "leaf node needs {used} bytes, page body is {BODY_SIZE}"
        )));
    }
    let mut buf = Vec::with_capacity(used);
    encode_leaf_entries(entries, &mut buf);
    storage.edit(page, |ed| {
        ed.put(OFF_TYPE, &[NODE_LEAF]);
        ed.put_u16(OFF_COUNT, entries.len() as u16);
        ed.put_u32(OFF_NEXT, next);
        ed.put_u32(OFF_PREV, prev);
        ed.put(OFF_LEAF_ENTRIES, &buf);
        Ok(())
    })?;
    Ok(())
}

fn write_interior(
    storage: &mut Storage,
    page: u32,
    child0: u32,
    entries: &[IntEntry],
) -> Result<()> {
    let used = int_used(entries);
    if used > BODY_SIZE {
        return Err(KestrelError::storage(format!(
            "interior node needs {used} bytes, page body is {BODY_SIZE}"
        )));
    }
    let mut buf = Vec::with_capacity(used);
    encode_int_entries(entries, &mut buf);
    storage.edit(page, |ed| {
        ed.put(OFF_TYPE, &[NODE_INTERIOR]);
        ed.put_u16(OFF_COUNT, entries.len() as u16);
        ed.put_u32(OFF_CHILD0, child0);
        ed.put(OFF_INT_ENTRIES, &buf);
        Ok(())
    })?;
    Ok(())
}

/// First child index whose subtree can contain `key` under the
/// "duplicates go left" split rule.
fn route(seps: &[IntEntry], key: &[u8]) -> usize {
    seps.iter().filter(|e| e.key.as_slice() <= key).count()
}

pub fn create(storage: &mut Storage) -> Result<u32> {
    let page = storage.alloc_page()?;
    write_leaf(storage, page, &[], 0, 0)?;
    Ok(page)
}

struct Split {
    sep: Vec<u8>,
    right: u32,
}

pub fn insert(storage: &mut Storage, root: &mut u32, key: &[u8], rid: u64) -> Result<()> {
    if key.len() > MAX_KEY_LEN {
        return Err(KestrelError::constraint(format!(
            "index key of {} bytes exceeds the {} byte limit",
            key.len(),
            MAX_KEY_LEN
        )));
    }
    if *root == 0 {
        *root = create(storage)?;
    }
    let split = insert_rec(storage, *root, key, rid)?;
    if let Some(split) = split {
        let new_root = storage.alloc_page()?;
        let entries = vec![IntEntry {
            key: split.sep,
            child: split.right,
        }];
        write_interior(storage, new_root, *root, &entries)?;
        *root = new_root;
    }
    Ok(())
}

fn insert_rec(storage: &mut Storage, page: u32, key: &[u8], rid: u64) -> Result<Option<Split>> {
    let is_leaf = {
        let fid = storage.pin_read(page)?;
        let t = storage.body(fid)[OFF_TYPE];
        storage.unpin(fid)?;
        t == NODE_LEAF
    };
    if is_leaf {
        let (mut entries, next, prev) = read_leaf(storage, page)?;
        let pos = entries
            .iter()
            .position(|e| e.key.as_slice() > key)
            .unwrap_or(entries.len());
        entries.insert(
            pos,
            LeafEntry {
                key: key.to_vec(),
                rid,
            },
        );
        if leaf_used(&entries) <= BODY_SIZE {
            write_leaf(storage, page, &entries, next, prev)?;
            return Ok(None);
        }
        // Split by byte occupancy so pages stay balanced regardless of key
        // sizes. At least one entry remains on each side.
        let total = leaf_used(&entries) - OFF_LEAF_ENTRIES;
        let mut acc = 0usize;
        let mut split_at = entries.len() - 1;
        for (i, e) in entries.iter().enumerate() {
            acc += 2 + e.key.len() + 8;
            if acc >= total / 2 {
                split_at = (i + 1).max(1).min(entries.len() - 1);
                break;
            }
        }
        // Do not split inside a run of equal keys unless the run starts at
        // the first entry; search relies on duplicates clustering.
        if entries[split_at - 1].key == entries[split_at].key {
            let mut run_start = split_at;
            while run_start > 0 && entries[run_start - 1].key == entries[split_at].key {
                run_start -= 1;
            }
            if run_start > 0 {
                split_at = run_start;
            }
        }
        let right_entries = entries.split_off(split_at);
        let sep = right_entries[0].key.clone();
        let right_page = storage.alloc_page()?;
        write_leaf(storage, right_page, &right_entries, next, page)?;
        write_leaf(storage, page, &entries, right_page, prev)?;
        // Fix the old next leaf's back pointer.
        if next != 0 {
            let (n_entries, n_next, _) = read_leaf(storage, next)?;
            write_leaf(storage, next, &n_entries, n_next, right_page)?;
        }
        Ok(Some(Split {
            sep,
            right: right_page,
        }))
    } else {
        let (child0, mut entries) = read_interior(storage, page)?;
        let idx = route(&entries, key);
        let child = if idx == 0 {
            child0
        } else {
            entries[idx - 1].child
        };
        let split = insert_rec(storage, child, key, rid)?;
        if let Some(split) = split {
            // The new separator sits immediately after the child that split so
            // equal separators keep their children in leaf-chain order.
            entries.insert(
                idx,
                IntEntry {
                    key: split.sep,
                    child: split.right,
                },
            );
            if int_used(&entries) <= BODY_SIZE {
                write_interior(storage, page, child0, &entries)?;
                return Ok(None);
            }
            let mid = entries.len() / 2;
            let sep = entries[mid].key.clone();
            let right_child0 = entries[mid].child;
            let right_entries = entries.split_off(mid + 1);
            entries.pop(); // the separator moves up with the right node
            let right_page = storage.alloc_page()?;
            write_interior(storage, page, child0, &entries)?;
            write_interior(storage, right_page, right_child0, &right_entries)?;
            Ok(Some(Split {
                sep,
                right: right_page,
            }))
        } else {
            Ok(None)
        }
    }
}

pub fn search(storage: &mut Storage, root: u32, key: &[u8]) -> Result<Vec<u64>> {
    let mut out = Vec::new();
    if root == 0 {
        return Ok(out);
    }
    let mut leaf = descend(storage, root, key)?;
    while leaf != 0 {
        let (entries, next, _) = read_leaf(storage, leaf)?;
        let mut past = false;
        for e in &entries {
            match e.key.as_slice().cmp(key) {
                std::cmp::Ordering::Less => continue,
                std::cmp::Ordering::Equal => out.push(e.rid),
                std::cmp::Ordering::Greater => {
                    past = true;
                    break;
                }
            }
        }
        if past || next == 0 {
            break;
        }
        leaf = next;
    }
    Ok(out)
}

fn descend(storage: &mut Storage, root: u32, key: &[u8]) -> Result<u32> {
    let mut page = root;
    loop {
        let fid = storage.pin_read(page)?;
        let body = storage.body(fid).to_vec();
        storage.unpin(fid)?;
        if body[OFF_TYPE] == NODE_LEAF {
            return walk_back_over_duplicates(storage, page, key);
        }
        let count = body_u16(&body, OFF_COUNT);
        let mut child = body_u32(&body, OFF_CHILD0);
        let mut off = OFF_INT_ENTRIES;
        for _ in 0..count {
            let klen = body_u16(&body, off) as usize;
            let k = &body[off + 2..off + 2 + klen];
            let c = body_u32(&body, off + 2 + klen);
            if k <= key {
                child = c;
            } else {
                break;
            }
            off += 2 + klen + 4;
        }
        page = child;
    }
}

/// Equal keys may straddle a leaf boundary when a split could not avoid it.
/// Routing sends a key equal to a separator to the right child, so the first
/// occurrence can live in an earlier leaf; step back while the previous leaf
/// still ends with the key.
fn walk_back_over_duplicates(storage: &mut Storage, leaf: u32, key: &[u8]) -> Result<u32> {
    let mut page = leaf;
    loop {
        let (_, _, prev) = read_leaf(storage, page)?;
        if prev == 0 {
            return Ok(page);
        }
        let (p_entries, _, _) = read_leaf(storage, prev)?;
        let continues = p_entries
            .last()
            .map(|e| e.key.as_slice() == key)
            .unwrap_or(false);
        if !continues {
            return Ok(page);
        }
        page = prev;
    }
}

/// Delete one (key, rid) pair. Returns false when the pair was not found.
pub fn delete(storage: &mut Storage, root: &mut u32, key: &[u8], rid: u64) -> Result<bool> {
    if *root == 0 {
        return Ok(false);
    }
    let mut path: Vec<(u32, usize)> = Vec::new();
    let path_leaf = descend_with_path(storage, *root, key, &mut path)?;
    let leaf = walk_back_over_duplicates(storage, path_leaf, key)?;
    let (mut entries, next, prev) = read_leaf(storage, leaf)?;
    let scan_from = entries
        .iter()
        .position(|e| e.key.as_slice() >= key)
        .unwrap_or(entries.len());
    let found = entries[scan_from..]
        .iter()
        .take_while(|e| e.key.as_slice() == key)
        .position(|e| e.rid == rid)
        .map(|p| p + scan_from);
    let Some(pos) = found else {
        return Ok(false);
    };
    entries.remove(pos);
    write_leaf(storage, leaf, &entries, next, prev)?;
    // A leaf reached through the duplicate chain is not on the descent path;
    // locate its parent so rebalancing still runs.
    let mut path = if leaf == path_leaf {
        path
    } else {
        path_to_leaf(storage, *root, leaf, &path)?
    };
    rebalance(storage, root, leaf, &mut path)?;
    Ok(true)
}

/// Descent path to `leaf`: the parent's child index is patched in when the
/// leaf is a sibling of the descent's leaf, otherwise the interior nodes are
/// searched for the pointer to it.
fn path_to_leaf(
    storage: &mut Storage,
    root: u32,
    leaf: u32,
    hint: &[(u32, usize)],
) -> Result<Vec<(u32, usize)>> {
    if let Some(&(parent, _)) = hint.last() {
        let idx = child_index(storage, parent, leaf)?;
        if let Some(idx) = idx {
            let mut path = hint[..hint.len() - 1].to_vec();
            path.push((parent, idx));
            return Ok(path);
        }
    }
    let mut path = Vec::new();
    if !search_interiors(storage, root, leaf, &mut path)? {
        return Err(KestrelError::storage(format!(
            "page {leaf} is not reachable from the root"
        )));
    }
    Ok(path)
}

fn child_index(storage: &mut Storage, parent: u32, child: u32) -> Result<Option<usize>> {
    let (child0, entries) = read_interior(storage, parent)?;
    Ok(std::iter::once(child0)
        .chain(entries.iter().map(|e| e.child))
        .position(|c| c == child))
}

fn search_interiors(
    storage: &mut Storage,
    page: u32,
    target: u32,
    path: &mut Vec<(u32, usize)>,
) -> Result<bool> {
    if let Some(idx) = child_index(storage, page, target)? {
        path.push((page, idx));
        return Ok(true);
    }
    let (child0, entries) = read_interior(storage, page)?;
    let children: Vec<u32> = std::iter::once(child0)
        .chain(entries.iter().map(|e| e.child))
        .collect();
    for (idx, c) in children.iter().enumerate() {
        if is_leaf_node(storage, *c)? {
            continue;
        }
        path.push((page, idx));
        if search_interiors(storage, *c, target, path)? {
            return Ok(true);
        }
        path.pop();
    }
    Ok(false)
}

fn descend_with_path(
    storage: &mut Storage,
    root: u32,
    key: &[u8],
    path: &mut Vec<(u32, usize)>,
) -> Result<u32> {
    let mut page = root;
    loop {
        let fid = storage.pin_read(page)?;
        let body = storage.body(fid).to_vec();
        storage.unpin(fid)?;
        if body[OFF_TYPE] == NODE_LEAF {
            return Ok(page);
        }
        let count = body_u16(&body, OFF_COUNT);
        let mut child = body_u32(&body, OFF_CHILD0);
        let mut idx = 0usize;
        let mut off = OFF_INT_ENTRIES;
        for i in 0..count {
            let klen = body_u16(&body, off) as usize;
            let k = &body[off + 2..off + 2 + klen];
            let c = body_u32(&body, off + 2 + klen);
            if k <= key {
                child = c;
                idx = i as usize + 1;
            } else {
                break;
            }
            off += 2 + klen + 4;
        }
        path.push((page, idx));
        page = child;
    }
}

fn node_count(storage: &mut Storage, node: u32, is_leaf: bool) -> Result<usize> {
    if is_leaf {
        Ok(read_leaf(storage, node)?.0.len())
    } else {
        Ok(read_interior(storage, node)?.1.len())
    }
}

fn is_leaf_node(storage: &mut Storage, node: u32) -> Result<bool> {
    let fid = storage.pin_read(node)?;
    let t = storage.body(fid)[OFF_TYPE];
    storage.unpin(fid)?;
    Ok(t == NODE_LEAF)
}

fn rebalance(
    storage: &mut Storage,
    root: &mut u32,
    node: u32,
    path: &mut Vec<(u32, usize)>,
) -> Result<()> {
    let leaf = is_leaf_node(storage, node)?;
    if node_count(storage, node, leaf)? >= MIN_ENTRIES {
        return Ok(());
    }
    let Some(&(parent, idx)) = path.last() else {
        if !leaf {
            let (child0, entries) = read_interior(storage, node)?;
            if entries.is_empty() {
                let old = *root;
                *root = child0;
                storage.free_page(old)?;
            }
        } else if node_count(storage, node, leaf)? == 0 {
            storage.free_page(*root)?;
            *root = 0;
        }
        return Ok(());
    };
    let (p_child0, p_entries) = read_interior(storage, parent)?;
    let siblings: Vec<u32> = std::iter::once(p_child0)
        .chain(p_entries.iter().map(|e| e.child))
        .collect();
    let left = if idx > 0 {
        Some(siblings[idx - 1])
    } else {
        None
    };
    let right = if idx + 1 < siblings.len() {
        Some(siblings[idx + 1])
    } else {
        None
    };

    if leaf {
        if let Some(l) = left {
            if let Some(new_sep) = borrow_leaf(storage, l, node, true)? {
                return update_separator(storage, parent, idx - 1, &new_sep);
            }
        }
        if let Some(r) = right {
            if let Some(new_sep) = borrow_leaf(storage, r, node, false)? {
                return update_separator(storage, parent, idx, &new_sep);
            }
        }
        let (target, moving, sep_idx) = match (left, right) {
            (Some(l), _) => (l, node, idx - 1),
            (None, Some(r)) => (node, r, idx),
            _ => return Err(KestrelError::internal("leaf without siblings")),
        };
        merge_leaves(storage, target, moving)?;
        storage.free_page(moving)?;
        remove_parent_entry(storage, parent, sep_idx)?;
        path.pop();
        return rebalance(storage, root, parent, path);
    }

    if let Some(l) = left {
        if let Some(new_sep) = borrow_interior(storage, l, node, true, idx, &p_entries)? {
            return update_separator(storage, parent, idx - 1, &new_sep);
        }
    }
    if let Some(r) = right {
        if let Some(new_sep) = borrow_interior(storage, r, node, false, idx, &p_entries)? {
            return update_separator(storage, parent, idx, &new_sep);
        }
    }
    let (target, moving, sep_idx) = match (left, right) {
        (Some(l), _) => (l, node, idx - 1),
        (None, Some(r)) => (node, r, idx),
        _ => return Err(KestrelError::internal("node without siblings")),
    };
    let parent_sep = p_entries[sep_idx].key.clone();
    merge_interiors(storage, target, moving, &parent_sep)?;
    storage.free_page(moving)?;
    remove_parent_entry(storage, parent, sep_idx)?;
    path.pop();
    rebalance(storage, root, parent, path)
}

fn update_separator(
    storage: &mut Storage,
    parent: u32,
    sep_idx: usize,
    new_key: &[u8],
) -> Result<()> {
    let (child0, mut entries) = read_interior(storage, parent)?;
    if sep_idx >= entries.len() {
        return Ok(());
    }
    entries[sep_idx].key = new_key.to_vec();
    write_interior(storage, parent, child0, &entries)
}

fn remove_parent_entry(storage: &mut Storage, parent: u32, sep_idx: usize) -> Result<()> {
    let (child0, mut entries) = read_interior(storage, parent)?;
    if sep_idx < entries.len() {
        entries.remove(sep_idx);
    }
    write_interior(storage, parent, child0, &entries)
}

/// Move the boundary entry from `donor` into `node`. Returns the key that
/// must replace the parent separator that sits between them.
fn borrow_leaf(
    storage: &mut Storage,
    donor: u32,
    node: u32,
    donor_is_left: bool,
) -> Result<Option<Vec<u8>>> {
    let (d_entries, d_next, d_prev) = read_leaf(storage, donor)?;
    if d_entries.len() <= MIN_ENTRIES {
        return Ok(None);
    }
    let (mut n_entries, n_next, n_prev) = read_leaf(storage, node)?;
    let mut d_entries = d_entries;
    if donor_is_left {
        let Some(moved) = d_entries.pop() else {
            return Err(KestrelError::internal("borrow from an empty leaf donor"));
        };
        n_entries.insert(0, moved);
        let sep = n_entries[0].key.clone();
        write_leaf(storage, donor, &d_entries, d_next, d_prev)?;
        write_leaf(storage, node, &n_entries, n_next, n_prev)?;
        Ok(Some(sep))
    } else {
        let moved = d_entries.remove(0);
        n_entries.push(moved);
        let sep = d_entries[0].key.clone();
        write_leaf(storage, donor, &d_entries, d_next, d_prev)?;
        write_leaf(storage, node, &n_entries, n_next, n_prev)?;
        Ok(Some(sep))
    }
}

/// Merge the right sibling `moving` into `target` and keep target's page.
/// The combined node always fits: both inputs are underfull and key length
/// is bounded at insert time.
fn merge_leaves(storage: &mut Storage, target: u32, moving: u32) -> Result<()> {
    let (t_entries, _, t_prev) = read_leaf(storage, target)?;
    let (m_entries, m_next, _) = read_leaf(storage, moving)?;
    let merged: Vec<LeafEntry> = t_entries.into_iter().chain(m_entries).collect();
    write_leaf(storage, target, &merged, m_next, t_prev)?;
    if m_next != 0 {
        let (n_entries, n_next, _) = read_leaf(storage, m_next)?;
        write_leaf(storage, m_next, &n_entries, n_next, target)?;
    }
    if t_prev != 0 {
        let (p_entries, _, p_prev) = read_leaf(storage, t_prev)?;
        write_leaf(storage, t_prev, &p_entries, target, p_prev)?;
    }
    Ok(())
}

fn borrow_interior(
    storage: &mut Storage,
    donor: u32,
    node: u32,
    donor_is_left: bool,
    node_idx: usize,
    parent_entries: &[IntEntry],
) -> Result<Option<Vec<u8>>> {
    let (d_child0, d_entries) = read_interior(storage, donor)?;
    if d_entries.len() <= MIN_ENTRIES {
        return Ok(None);
    }
    let (n_child0, mut n_entries) = read_interior(storage, node)?;
    let sep_idx = if donor_is_left {
        node_idx - 1
    } else {
        node_idx
    };
    let parent_sep = parent_entries[sep_idx].key.clone();
    let mut d_entries = d_entries;
    if donor_is_left {
        let Some(rotated) = d_entries.pop() else {
            return Err(KestrelError::internal(
                "borrow from an empty interior donor",
            ));
        };
        n_entries.insert(
            0,
            IntEntry {
                key: parent_sep,
                child: n_child0,
            },
        );
        write_interior(storage, donor, d_child0, &d_entries)?;
        write_interior(storage, node, rotated.child, &n_entries)?;
        Ok(Some(rotated.key))
    } else {
        let first = d_entries.remove(0);
        n_entries.push(IntEntry {
            key: parent_sep,
            child: d_child0,
        });
        write_interior(storage, donor, first.child, &d_entries)?;
        write_interior(storage, node, n_child0, &n_entries)?;
        Ok(Some(first.key))
    }
}

/// Merge the right sibling `moving` into `target`. The parent separator that
/// sat between them becomes a routing entry inside the merged node.
fn merge_interiors(
    storage: &mut Storage,
    target: u32,
    moving: u32,
    parent_sep: &[u8],
) -> Result<()> {
    let (t_child0, t_entries) = read_interior(storage, target)?;
    let (m_child0, m_entries) = read_interior(storage, moving)?;
    let bridge = IntEntry {
        key: parent_sep.to_vec(),
        child: m_child0,
    };
    let merged: Vec<IntEntry> = t_entries
        .into_iter()
        .chain(std::iter::once(bridge))
        .chain(m_entries)
        .collect();
    write_interior(storage, target, t_child0, &merged)
}

/// A B+tree whose root pointer lives in a dedicated header page, so root
/// splits are durable through one small WAL-logged edit instead of a catalog
/// rewrite.
pub struct IndexTree {
    pub header: u32,
}

impl IndexTree {
    /// Allocate the header page and an empty root leaf.
    pub fn create(storage: &mut Storage) -> Result<Self> {
        let header = storage.alloc_page()?;
        let root = create(storage)?;
        Self::write_root(storage, header, root)?;
        Ok(Self { header })
    }

    pub fn open(storage: &mut Storage, header: u32) -> Result<Self> {
        let root = Self::read_root(storage, header)?;
        if root == 0 {
            return Err(KestrelError::storage(format!(
                "index header {header} has no root"
            )));
        }
        Ok(Self { header })
    }

    fn read_root(storage: &mut Storage, header: u32) -> Result<u32> {
        let fid = storage.pin_read(header)?;
        let root = crate::storage::page::body_u32(storage.body(fid), 0);
        storage.unpin(fid)?;
        Ok(root)
    }

    fn write_root(storage: &mut Storage, header: u32, root: u32) -> Result<()> {
        storage.edit(header, |ed| {
            ed.put_u32(0, root);
            Ok(())
        })?;
        Ok(())
    }

    pub fn root(&self, storage: &mut Storage) -> Result<u32> {
        Self::read_root(storage, self.header)
    }

    pub fn insert(&self, storage: &mut Storage, key: &[u8], rid: u64) -> Result<()> {
        let mut root = self.root(storage)?;
        insert(storage, &mut root, key, rid)?;
        self.sync_root(storage, root)
    }

    pub fn delete(&self, storage: &mut Storage, key: &[u8], rid: u64) -> Result<bool> {
        let mut root = self.root(storage)?;
        let done = delete(storage, &mut root, key, rid)?;
        self.sync_root(storage, root)?;
        Ok(done)
    }

    pub fn search(&self, storage: &mut Storage, key: &[u8]) -> Result<Vec<u64>> {
        let root = self.root(storage)?;
        search(storage, root, key)
    }

    pub fn cursor(
        &self,
        storage: &mut Storage,
        low: Option<&[u8]>,
        high: Option<&[u8]>,
    ) -> Result<Cursor> {
        let root = self.root(storage)?;
        Cursor::seek(storage, root, low, high)
    }

    pub fn height(&self, storage: &mut Storage) -> Result<usize> {
        let root = self.root(storage)?;
        height(storage, root)
    }

    fn sync_root(&self, storage: &mut Storage, root: u32) -> Result<()> {
        if root != Self::read_root(storage, self.header)? {
            Self::write_root(storage, self.header, root)?;
        }
        Ok(())
    }
}

/// Free every page of the tree rooted at `root`. The caller flushes the WAL
/// before so freed pages never carry replayable deltas.
pub fn free_tree(storage: &mut Storage, root: u32) -> Result<()> {
    if root == 0 {
        return Ok(());
    }
    let fid = storage.pin_read(root)?;
    let body = storage.body(fid).to_vec();
    storage.unpin(fid)?;
    if body[OFF_TYPE] == NODE_INTERIOR {
        let (child0, entries) = read_interior(storage, root)?;
        free_tree(storage, child0)?;
        for e in entries {
            free_tree(storage, e.child)?;
        }
    }
    storage.free_page(root)
}

pub struct Cursor {
    leaf: u32,
    idx: usize,
    high: Option<Vec<u8>>,
    /// Entries of the leaf being read; reloaded only when crossing a leaf.
    entries: Vec<LeafEntry>,
    next_leaf: u32,
    exhausted: bool,
}

impl Cursor {
    /// Position the cursor at the first entry >= `low` (inclusive), bounded
    /// above by `high` (exclusive) when provided.
    pub fn seek(
        storage: &mut Storage,
        root: u32,
        low: Option<&[u8]>,
        high: Option<&[u8]>,
    ) -> Result<Self> {
        if root == 0 {
            return Ok(Self::empty(high));
        }
        let leaf = match low {
            Some(l) => descend(storage, root, l)?,
            None => leftmost(storage, root)?,
        };
        let (entries, next, _) = read_leaf(storage, leaf)?;
        let mut idx = 0usize;
        if let Some(l) = low {
            idx = entries
                .iter()
                .position(|e| e.key.as_slice() >= l)
                .unwrap_or(entries.len());
        }
        let mut cur = Self {
            leaf,
            idx,
            high: high.map(|h| h.to_vec()),
            entries,
            next_leaf: next,
            exhausted: false,
        };
        if cur.idx >= cur.entries.len() {
            cur.load_next_leaf(storage)?;
        }
        Ok(cur)
    }

    fn empty(high: Option<&[u8]>) -> Self {
        Self {
            leaf: 0,
            idx: 0,
            high: high.map(|h| h.to_vec()),
            entries: Vec::new(),
            next_leaf: 0,
            exhausted: true,
        }
    }

    fn load_next_leaf(&mut self, storage: &mut Storage) -> Result<()> {
        if self.next_leaf == 0 {
            self.exhausted = true;
            self.entries.clear();
            self.idx = 0;
            return Ok(());
        }
        let (entries, next, _) = read_leaf(storage, self.next_leaf)?;
        self.leaf = self.next_leaf;
        self.entries = entries;
        self.next_leaf = next;
        self.idx = 0;
        Ok(())
    }

    pub fn next(&mut self, storage: &mut Storage) -> Result<Option<(Vec<u8>, u64)>> {
        loop {
            if self.exhausted {
                return Ok(None);
            }
            if self.idx < self.entries.len() {
                let e = &self.entries[self.idx];
                self.idx += 1;
                if let Some(high) = &self.high {
                    if e.key.as_slice() >= high.as_slice() {
                        self.exhausted = true;
                        return Ok(None);
                    }
                }
                return Ok(Some((e.key.clone(), e.rid)));
            }
            self.load_next_leaf(storage)?;
        }
    }
}

fn leftmost(storage: &mut Storage, root: u32) -> Result<u32> {
    let mut page = root;
    loop {
        let fid = storage.pin_read(page)?;
        let body = storage.body(fid).to_vec();
        storage.unpin(fid)?;
        if body[OFF_TYPE] == NODE_LEAF {
            return Ok(page);
        }
        page = body_u32(&body, OFF_CHILD0);
    }
}

pub fn height(storage: &mut Storage, root: u32) -> Result<usize> {
    let mut page = root;
    let mut h = 0;
    loop {
        if page == 0 {
            return Ok(h);
        }
        h += 1;
        let fid = storage.pin_read(page)?;
        let body = storage.body(fid).to_vec();
        storage.unpin(fid)?;
        if body[OFF_TYPE] == NODE_LEAF {
            return Ok(h);
        }
        page = body_u32(&body, OFF_CHILD0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }

    fn key(i: u64) -> Vec<u8> {
        format!("key-{i:08}").into_bytes()
    }

    #[test]
    fn point_lookups_after_splits() {
        let mut s = Storage::open(None, 64, false).unwrap();
        s.current_tx = Some(1);
        let mut root = 0;
        let n = 2000;
        for i in 0..n {
            insert(&mut s, &mut root, &key(i), i).unwrap();
        }
        assert!(height(&mut s, root).unwrap() >= 2);
        for i in 0..n {
            let hits = search(&mut s, root, &key(i)).unwrap();
            assert_eq!(hits, vec![i], "key {i}");
        }
        assert!(search(&mut s, root, b"key-99999999").unwrap().is_empty());
    }

    /// Recursive structural check: every leaf at the same depth, separator
    /// keys sandwiched between the key ranges of their neighbours, and the
    /// leaf chain visiting every leaf in key order.
    fn check_invariants(
        s: &mut Storage,
        page: u32,
        depth: usize,
        leaf_depth: &mut Option<usize>,
        leaves: &mut Vec<u32>,
    ) -> (Vec<u8>, Vec<u8>) {
        let fid = s.pin_read(page).unwrap();
        let body = s.body(fid).to_vec();
        s.unpin(fid).unwrap();
        if body[OFF_TYPE] == NODE_LEAF {
            let (entries, _, _) = read_leaf(s, page).unwrap();
            assert!(!entries.is_empty(), "empty leaf {page}");
            for w in entries.windows(2) {
                assert!(w[0].key <= w[1].key, "leaf {page} out of order");
            }
            match leaf_depth {
                None => *leaf_depth = Some(depth),
                Some(d) => assert_eq!(*d, depth, "leaf depth mismatch"),
            }
            leaves.push(page);
            return (entries[0].key.clone(), entries.last().unwrap().key.clone());
        }
        let (child0, entries) = read_interior(s, page).unwrap();
        let mut bounds = check_invariants(s, child0, depth + 1, leaf_depth, leaves);
        for e in &entries {
            let right = check_invariants(s, e.child, depth + 1, leaf_depth, leaves);
            assert!(
                bounds.1 <= e.key,
                "separator {:?} below left max {:?}",
                e.key,
                bounds.1
            );
            assert!(
                right.0 >= e.key,
                "separator {:?} above right min {:?}",
                e.key,
                right.0
            );
            bounds.1 = right.1;
        }
        bounds
    }

    fn assert_tree_ok(s: &mut Storage, root: u32, expected: usize) {
        if root == 0 {
            assert_eq!(expected, 0);
            return;
        }
        let mut leaf_depth = None;
        let mut leaves = Vec::new();
        check_invariants(s, root, 0, &mut leaf_depth, &mut leaves);
        let mut chain = Vec::new();
        let mut back = Vec::new();
        let mut page = leaves[0];
        let mut prev = 0u32;
        loop {
            chain.push(page);
            let (_, next, p) = read_leaf(s, page).unwrap();
            assert_eq!(p, prev, "prev pointer of leaf {page}");
            back.push(next);
            if next == 0 {
                break;
            }
            prev = page;
            page = next;
        }
        assert_eq!(chain, leaves, "leaf chain differs from tree order");
        let mut n = 0;
        let mut cur = Cursor::seek(s, root, None, None).unwrap();
        while cur.next(s).unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, expected, "entry count");
        let mut prev: Option<Vec<u8>> = None;
        let mut cur = Cursor::seek(s, root, None, None).unwrap();
        while let Some((k, _)) = cur.next(s).unwrap() {
            if let Some(p) = &prev {
                assert!(p <= &k);
            }
            prev = Some(k);
        }
    }

    #[test]
    fn fuzz_against_btreemap() {
        let mut s = Storage::open(None, 128, false).unwrap();
        s.current_tx = Some(1);
        let mut root = 0;
        let mut model: BTreeMap<Vec<u8>, std::collections::BTreeSet<u64>> = BTreeMap::new();
        let mut rng = Lcg(42);
        let mut live = 0usize;
        for step in 0..8000u64 {
            let i = rng.next() % 400;
            let k = key(i);
            if step % 3 == 0 {
                if let Some(set) = model.get_mut(&k) {
                    let rid = *set.iter().next().unwrap();
                    assert!(
                        delete(&mut s, &mut root, &k, rid).unwrap(),
                        "delete {k:?} {rid}"
                    );
                    set.remove(&rid);
                    if set.is_empty() {
                        model.remove(&k);
                    }
                    live -= 1;
                }
            } else {
                let rid = i * 10 + (step % 5);
                if model.entry(k.clone()).or_default().insert(rid) {
                    insert(&mut s, &mut root, &k, rid).unwrap();
                    live += 1;
                }
            }
            if step % 211 == 0 {
                assert_tree_ok(&mut s, root, live);
                for (mk, mv) in model.iter() {
                    let hits = search(&mut s, root, mk).unwrap();
                    assert_eq!(hits.len(), mv.len(), "key {mk:?}");
                    for v in mv {
                        assert!(hits.contains(v), "missing {mk:?}/{v} at step {step}");
                    }
                }
            }
        }
        assert_tree_ok(&mut s, root, live);
        for (mk, mv) in &model {
            assert_eq!(search(&mut s, root, mk).unwrap().len(), mv.len());
        }
    }

    #[test]
    fn deleting_a_whole_duplicate_run_shrinks_the_tree() {
        let mut s = Storage::open(None, 64, false).unwrap();
        s.current_tx = Some(1);
        let mut root = 0;
        let dup = b"dup-key".to_vec();
        let mut rids = Vec::new();
        for rid in 0..400u64 {
            insert(&mut s, &mut root, &dup, rid).unwrap();
            rids.push(rid);
        }
        for rid in 0..100u64 {
            insert(
                &mut s,
                &mut root,
                &format!("aaa-{rid:04}").into_bytes(),
                rid,
            )
            .unwrap();
        }
        assert!(height(&mut s, root).unwrap() >= 2);
        assert_tree_ok(&mut s, root, 500);
        for (n, rid) in rids.iter().enumerate() {
            assert!(
                delete(&mut s, &mut root, &dup, *rid).unwrap(),
                "delete dup {rid}"
            );
            if n % 50 == 49 {
                assert_tree_ok(&mut s, root, 500 - n - 1);
            }
        }
        assert_tree_ok(&mut s, root, 100);
        assert!(search(&mut s, root, &dup).unwrap().is_empty());
    }

    #[test]
    fn delete_triggers_merges_and_shrinks_height() {
        let mut s = Storage::open(None, 128, false).unwrap();
        s.current_tx = Some(1);
        let mut root = 0;
        for i in 0..3000u64 {
            insert(&mut s, &mut root, &key(i), i).unwrap();
        }
        let tall = height(&mut s, root).unwrap();
        for i in 0..2995u64 {
            assert!(delete(&mut s, &mut root, &key(i), i).unwrap(), "delete {i}");
        }
        let short = height(&mut s, root).unwrap();
        assert!(short < tall, "height {tall} did not shrink to {short}");
        for i in 2995..3000u64 {
            assert_eq!(search(&mut s, root, &key(i)).unwrap(), vec![i]);
        }
        for i in 0..2995u64 {
            assert!(search(&mut s, root, &key(i)).unwrap().is_empty());
        }
    }

    #[test]
    fn cursor_range_scan_with_duplicates() {
        let mut s = Storage::open(None, 64, false).unwrap();
        s.current_tx = Some(1);
        let mut root = 0;
        for i in 0..500u64 {
            insert(&mut s, &mut root, &key(i / 2), i).unwrap();
        }
        let mut cur = Cursor::seek(&mut s, root, Some(&key(10)), Some(&key(20))).unwrap();
        let mut got = Vec::new();
        while let Some((k, rid)) = cur.next(&mut s).unwrap() {
            got.push((k, rid));
        }
        assert_eq!(got.len(), 20);
        assert_eq!(got[0].1, 20);
        assert_eq!(got[19].1, 39);
        for w in got.windows(2) {
            assert!(w[0].0 <= w[1].0);
        }
    }

    #[test]
    fn full_scan_matches_count() {
        let mut s = Storage::open(None, 64, false).unwrap();
        s.current_tx = Some(1);
        let mut root = 0;
        for i in 0..777u64 {
            insert(&mut s, &mut root, &key(i), i).unwrap();
        }
        let mut cur = Cursor::seek(&mut s, root, None, None).unwrap();
        let mut n = 0;
        let mut prev: Option<Vec<u8>> = None;
        while let Some((k, _)) = cur.next(&mut s).unwrap() {
            if let Some(p) = &prev {
                assert!(p <= &k);
            }
            prev = Some(k);
            n += 1;
        }
        assert_eq!(n, 777);
    }
}
