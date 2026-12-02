// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Heap storage: slotted 4 KB pages chained per table.
//!
//! Body layout: next page pointer, slot count, free-space fence, then a slot
//! array growing upward while row bytes grow downward from the page end.
//! Every row begins with a 24 byte MVCC header (xmin, xmax, previous version
//! row id). Deleted slots become tombstones; slot reuse is future work.

use crate::error::{KestrelError, Result};

use super::page::{body_u16, body_u32, BODY_SIZE};
use super::Storage;

pub const OFF_NEXT: usize = 0;
pub const OFF_SLOT_COUNT: usize = 4;
pub const OFF_FREE_END: usize = 6;
pub const SLOTS_START: usize = 8;
pub const ROW_HEADER: usize = 24;

pub const TOMBSTONE: u16 = 0xFFFF;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RowId {
    pub page: u32,
    pub slot: u16,
}

impl RowId {
    pub const NONE: RowId = RowId { page: 0, slot: 0 };

    pub fn pack(self) -> u64 {
        ((self.page as u64) << 16) | self.slot as u64
    }

    pub fn unpack(v: u64) -> Self {
        Self {
            page: (v >> 16) as u32,
            slot: (v & 0xFFFF) as u16,
        }
    }

    pub fn is_none(self) -> bool {
        self.page == 0 && self.slot == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowHeader {
    pub xmin: u64,
    pub xmax: u64,
    pub prev: RowId,
}

impl RowHeader {
    pub const SIZE: usize = ROW_HEADER;

    pub fn encode_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.xmin.to_be_bytes());
        out.extend_from_slice(&self.xmax.to_be_bytes());
        out.extend_from_slice(&self.prev.pack().to_be_bytes());
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < ROW_HEADER {
            return Err(KestrelError::storage("short heap row"));
        }
        let u64_at = |at: usize| -> Result<u64> {
            Ok(u64::from_be_bytes(
                bytes[at..at + 8]
                    .try_into()
                    .map_err(|_| KestrelError::storage("short heap row"))?,
            ))
        };
        Ok(Self {
            xmin: u64_at(0)?,
            xmax: u64_at(8)?,
            prev: RowId::unpack(u64_at(16)?),
        })
    }
}

pub fn init_page(storage: &mut Storage, page_id: u32, next: u32) -> Result<()> {
    storage.edit(page_id, |ed| {
        ed.put_u32(OFF_NEXT, next);
        ed.put_u16(OFF_SLOT_COUNT, 0);
        ed.put_u16(OFF_FREE_END, BODY_SIZE as u16);
        Ok(())
    })?;
    Ok(())
}

fn slot_offset(slot: u16) -> usize {
    SLOTS_START + slot as usize * 4
}

fn free_space(body: &[u8], slot_count: u16) -> usize {
    let used = SLOTS_START + slot_count as usize * 4;
    body_u16(body, OFF_FREE_END) as usize - used
}

/// A table's heap header page: first and last page of the row chain.
pub const HEAP_FIRST: usize = 0;
pub const HEAP_LAST: usize = 4;

pub fn create_heap(storage: &mut Storage) -> Result<u32> {
    let page = storage.alloc_page()?;
    storage.edit(page, |ed| {
        ed.put_u32(HEAP_FIRST, 0);
        ed.put_u32(HEAP_LAST, 0);
        Ok(())
    })?;
    Ok(page)
}

pub fn read_heap_head(storage: &mut Storage, heap_page: u32) -> Result<(u32, u32)> {
    let fid = storage.pin_read(heap_page)?;
    let body = storage.body(fid).to_vec();
    storage.unpin(fid)?;
    Ok((body_u32(&body, HEAP_FIRST), body_u32(&body, HEAP_LAST)))
}

pub fn write_heap_head(storage: &mut Storage, heap_page: u32, first: u32, last: u32) -> Result<()> {
    storage.edit(heap_page, |ed| {
        ed.put_u32(HEAP_FIRST, first);
        ed.put_u32(HEAP_LAST, last);
        Ok(())
    })?;
    Ok(())
}

/// Free every page of a heap chain, header excluded.
pub fn free_heap(storage: &mut Storage, first_page: u32) -> Result<()> {
    let mut pages = Vec::new();
    let mut cur = first_page;
    while cur != 0 {
        pages.push(cur);
        let fid = storage.pin_read(cur)?;
        let next = body_u32(storage.body(fid), OFF_NEXT);
        storage.unpin(fid)?;
        cur = next;
    }
    storage.wal.flush()?;
    for p in pages {
        storage.free_page(p)?;
    }
    Ok(())
}

/// Append a row to the table heap, allocating a fresh page when needed.
pub fn insert(
    storage: &mut Storage,
    first_page: &mut u32,
    last_page: &mut u32,
    row: &[u8],
) -> Result<RowId> {
    let need = row.len() + 4;
    if need + SLOTS_START > BODY_SIZE {
        return Err(KestrelError::constraint(format!(
            "row of {} bytes exceeds the 4 KB page limit",
            row.len()
        )));
    }
    // Walk back from the append hint; new pages are only allocated when the
    // tail has no room.
    let mut page = *last_page;
    let mut target = None;
    let mut hops = 0;
    while page != 0 && hops < 64 {
        let fid = storage.pin_read(page)?;
        let body = storage.body(fid).to_vec();
        storage.unpin(fid)?;
        let slots = body_u16(&body, OFF_SLOT_COUNT);
        if free_space(&body, slots) >= need {
            target = Some(page);
            break;
        }
        page = body_u32(&body, OFF_NEXT);
        hops += 1;
    }
    let page_id = match target {
        Some(p) => p,
        None => {
            let fresh = storage.alloc_page()?;
            init_page(storage, fresh, 0)?;
            if *last_page != 0 {
                let prev_last = *last_page;
                storage.edit(prev_last, |ed| {
                    ed.put_u32(OFF_NEXT, fresh);
                    Ok(())
                })?;
            }
            if *first_page == 0 {
                *first_page = fresh;
            }
            *last_page = fresh;
            fresh
        }
    };
    let fid = storage.pin_write(page_id)?;
    let slot = {
        let body = storage.body(fid).to_vec();
        body_u16(&body, OFF_SLOT_COUNT)
    };
    let free_end = {
        let body = storage.body(fid).to_vec();
        body_u16(&body, OFF_FREE_END) as usize
    };
    let start = free_end - row.len();
    storage.edit_pinned(fid, |ed| {
        ed.put_u16(OFF_SLOT_COUNT, slot + 1);
        ed.put_u16(OFF_FREE_END, start as u16);
        ed.put_u16(slot_offset(slot), start as u16);
        ed.put_u16(slot_offset(slot) + 2, row.len() as u16);
        ed.put(start, row);
        Ok(())
    })?;
    storage.pool.unlatch(fid);
    storage.pool.unpin(fid)?;
    Ok(RowId {
        page: page_id,
        slot,
    })
}

/// Read raw row bytes (MVCC header included) for a row id.
pub fn read_row(storage: &mut Storage, rid: RowId) -> Result<Vec<u8>> {
    let fid = storage.pin_read(rid.page)?;
    let body = storage.body(fid).to_vec();
    storage.unpin(fid)?;
    let slot_count = body_u16(&body, OFF_SLOT_COUNT);
    if rid.slot >= slot_count {
        return Err(KestrelError::storage("slot out of range"));
    }
    let start = body_u16(&body, slot_offset(rid.slot)) as usize;
    let len = body_u16(&body, slot_offset(rid.slot) + 2) as usize;
    if len == TOMBSTONE as usize || start + len > BODY_SIZE {
        return Err(KestrelError::storage("read of a tombstoned slot"));
    }
    Ok(body[start..start + len].to_vec())
}

/// Overwrite the row stored at an existing slot. Used by in-place xmax
/// updates.
pub fn overwrite_row(storage: &mut Storage, rid: RowId, row: &[u8]) -> Result<()> {
    let fid = storage.pin_read(rid.page)?;
    let meta = {
        let body = storage.body(fid).to_vec();
        let start = body_u16(&body, slot_offset(rid.slot)) as usize;
        let len = body_u16(&body, slot_offset(rid.slot) + 2) as usize;
        (start, len)
    };
    storage.unpin(fid)?;
    if row.len() != meta.1 {
        return Err(KestrelError::storage("overwrite must preserve row length"));
    }
    storage.edit(rid.page, |ed| {
        ed.put(meta.0, row);
        Ok(())
    })?;
    Ok(())
}

/// Set xmax on the current version of a row.
pub fn set_xmax(storage: &mut Storage, rid: RowId, xmax: u64) -> Result<()> {
    let fid = storage.pin_read(rid.page)?;
    let start = {
        let body = storage.body(fid).to_vec();
        body_u16(&body, slot_offset(rid.slot)) as usize
    };
    storage.unpin(fid)?;
    storage.edit(rid.page, |ed| {
        ed.put_u64(start + 8, xmax);
        Ok(())
    })?;
    Ok(())
}

pub fn get_xmax(storage: &mut Storage, rid: RowId) -> Result<u64> {
    let row = read_row(storage, rid)?;
    let header = RowHeader::decode(&row)?;
    Ok(header.xmax)
}

/// Sequential heap cursor. Rows are returned with their MVCC headers so the
/// caller can apply snapshot visibility.
pub struct HeapScan {
    next_page: u32,
    next_slot: u16,
}

impl HeapScan {
    pub fn new(first_page: u32) -> Self {
        Self {
            next_page: first_page,
            next_slot: 0,
        }
    }

    pub fn next(&mut self, storage: &mut Storage) -> Result<Option<(RowId, Vec<u8>)>> {
        loop {
            if self.next_page == 0 {
                return Ok(None);
            }
            let page = self.next_page;
            let fid = storage.pin_read(page)?;
            let body = storage.body(fid).to_vec();
            storage.unpin(fid)?;
            let slot_count = body_u16(&body, OFF_SLOT_COUNT);
            while self.next_slot < slot_count {
                let slot = self.next_slot;
                self.next_slot += 1;
                let start = body_u16(&body, slot_offset(slot)) as usize;
                let len = body_u16(&body, slot_offset(slot) + 2) as usize;
                if len == TOMBSTONE as usize {
                    continue;
                }
                return Ok(Some((
                    RowId { page, slot },
                    body[start..start + len].to_vec(),
                )));
            }
            self.next_page = body_u32(&body, OFF_NEXT);
            self.next_slot = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open() -> Storage {
        Storage::open(None, 16, false).unwrap()
    }

    fn row(xmin: u64, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        RowHeader {
            xmin,
            xmax: 0,
            prev: RowId::NONE,
        }
        .encode_into(&mut out);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn insert_and_scan() {
        let mut s = open();
        s.current_tx = Some(1);
        let (mut first, mut last) = (0u32, 0u32);
        let mut ids = Vec::new();
        for i in 0..50u64 {
            let rid = insert(&mut s, &mut first, &mut last, &row(i, b"payload")).unwrap();
            ids.push(rid);
        }
        let mut scan = HeapScan::new(first);
        let mut count = 0;
        while let Some((rid, bytes)) = scan.next(&mut s).unwrap() {
            assert_eq!(rid, ids[count]);
            let h = RowHeader::decode(&bytes).unwrap();
            assert_eq!(h.xmin, count as u64);
            count += 1;
        }
        assert_eq!(count, 50);
    }

    #[test]
    fn spill_across_pages() {
        let mut s = open();
        s.current_tx = Some(1);
        let (mut first, mut last) = (0u32, 0u32);
        let big = vec![7u8; 512];
        for i in 0..40 {
            insert(&mut s, &mut first, &mut last, &row(i, &big)).unwrap();
        }
        assert!(last > first, "40 x 512B rows must span multiple pages");
        let mut scan = HeapScan::new(first);
        let mut n = 0;
        while scan.next(&mut s).unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, 40);
    }

    #[test]
    fn xmax_update_in_place() {
        let mut s = open();
        s.current_tx = Some(1);
        let (mut first, mut last) = (0u32, 0u32);
        let rid = insert(&mut s, &mut first, &mut last, &row(1, b"x")).unwrap();
        set_xmax(&mut s, rid, 9).unwrap();
        assert_eq!(get_xmax(&mut s, rid).unwrap(), 9);
        let bytes = read_row(&mut s, rid).unwrap();
        assert_eq!(RowHeader::decode(&bytes).unwrap().xmax, 9);
    }

    #[test]
    fn rowid_pack_round_trip() {
        let rid = RowId {
            page: 12345,
            slot: 77,
        };
        assert_eq!(RowId::unpack(rid.pack()), rid);
        assert!(RowId::NONE.is_none());
    }

    #[test]
    fn oversized_row_rejected() {
        let mut s = open();
        s.current_tx = Some(1);
        let (mut first, mut last) = (0u32, 0u32);
        let big = vec![0u8; BODY_SIZE];
        assert!(insert(&mut s, &mut first, &mut last, &row(1, &big)).is_err());
    }
}
