// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Regression test for the delete/merge bug: deleting keys in insertion order
//! from a multi-level tree must shrink the tree without losing entries, and
//! the leaf chain must stay consistent with the interior routing.

use kestrel_sql::storage::btree::{delete, insert, search, Cursor};
use kestrel_sql::storage::Storage;

fn key(i: u64) -> Vec<u8> {
    format!("key-{i:08}").into_bytes()
}

fn count(s: &mut Storage, root: u32) -> usize {
    let mut cur = Cursor::seek(s, root, None, None).unwrap();
    let mut n = 0;
    while cur.next(s).unwrap().is_some() {
        n += 1;
    }
    n
}

fn leaves(s: &mut Storage, root: u32) -> usize {
    let mut page = root;
    loop {
        let fid = s.pin_read(page).unwrap();
        let body = s.body(fid).to_vec();
        s.unpin(fid).unwrap();
        if body[0] == kestrel_sql::storage::btree::NODE_INTERIOR {
            // Interior layout: type, count, then the first child pointer.
            page = u32::from_be_bytes(body[3..7].try_into().unwrap());
            continue;
        }
        break;
    }
    let mut n = 0;
    loop {
        n += 1;
        let fid = s.pin_read(page).unwrap();
        let body = s.body(fid).to_vec();
        s.unpin(fid).unwrap();
        let next = u32::from_be_bytes(body[3..7].try_into().unwrap());
        if next == 0 {
            return n;
        }
        page = next;
    }
}

#[test]
fn sequential_delete_keeps_every_remaining_entry() {
    let mut s = Storage::open(None, 16, false).unwrap();
    s.current_tx = Some(1);
    let mut root = 0;
    for i in 0..3000u64 {
        insert(&mut s, &mut root, &key(i), i).unwrap();
    }
    assert_eq!(count(&mut s, root), 3000);
    assert!(leaves(&mut s, root) > 10);
    let mut prev = 3000usize;
    for i in 0..2990u64 {
        assert!(delete(&mut s, &mut root, &key(i), i).unwrap(), "delete {i}");
        if i % 25 == 24 {
            let c = count(&mut s, root);
            assert_eq!(c, prev - 25, "count after deleting {i}");
            prev = c;
            for j in [i + 1, (i + 3000) / 2, 2999] {
                assert_eq!(
                    search(&mut s, root, &key(j)).unwrap(),
                    vec![j],
                    "key {j} lost"
                );
            }
            for j in [0, i / 2, i] {
                assert!(
                    search(&mut s, root, &key(j)).unwrap().is_empty(),
                    "key {j} resurrected"
                );
            }
        }
    }
    assert_eq!(count(&mut s, root), 10);
    assert!(
        leaves(&mut s, root) <= 2,
        "ten entries must not span many leaves"
    );
    for i in 2990..3000u64 {
        assert_eq!(search(&mut s, root, &key(i)).unwrap(), vec![i]);
    }
}

#[test]
fn reinsert_after_shrink_reuses_the_tree() {
    let mut s = Storage::open(None, 16, false).unwrap();
    s.current_tx = Some(1);
    let mut root = 0;
    for i in 0..1500u64 {
        insert(&mut s, &mut root, &key(i), i).unwrap();
    }
    for i in 0..1500u64 {
        assert!(delete(&mut s, &mut root, &key(i), i).unwrap());
    }
    assert_eq!(root, 0, "tree must collapse to an empty root");
    assert!(!delete(&mut s, &mut root, &key(1), 1).unwrap());
    for i in 0..1500u64 {
        insert(&mut s, &mut root, &key(i), i + 7).unwrap();
    }
    assert_eq!(count(&mut s, root), 1500);
    for i in [0usize, 750, 1499] {
        assert_eq!(
            search(&mut s, root, &key(i as u64)).unwrap(),
            vec![i as u64 + 7]
        );
    }
}
