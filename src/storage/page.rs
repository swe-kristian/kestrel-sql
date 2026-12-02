// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! 4 KB page format with checksums.
//!
//! Layout: crc32 over bytes 4..4096, then page id, then the last LSN of the
//! WAL record that touched the page, then 4080 bytes of body. The checksum
//! detects torn writes when a page is read back.

use crc32fast::Hasher;

pub const PAGE_SIZE: usize = 4096;
pub const PAGE_HEADER: usize = 16;
pub const BODY_SIZE: usize = PAGE_SIZE - PAGE_HEADER;

pub const OFF_CRC: usize = 0;
pub const OFF_ID: usize = 4;
pub const OFF_LSN: usize = 8;

#[derive(Debug, Clone)]
pub struct Page {
    pub data: [u8; PAGE_SIZE],
}

impl Page {
    pub fn zeroed(id: u32) -> Self {
        let mut page = Self {
            data: [0u8; PAGE_SIZE],
        };
        page.set_id(id);
        page.recompute_crc();
        page
    }

    pub fn from_bytes(bytes: [u8; PAGE_SIZE]) -> Self {
        Self { data: bytes }
    }

    pub fn id(&self) -> u32 {
        be_u32(&self.data[OFF_ID..OFF_ID + 4])
    }

    pub fn set_id(&mut self, id: u32) {
        self.data[OFF_ID..OFF_ID + 4].copy_from_slice(&id.to_be_bytes());
    }

    pub fn lsn(&self) -> u64 {
        be_u64(&self.data[OFF_LSN..OFF_LSN + 8])
    }

    pub fn set_lsn(&mut self, lsn: u64) {
        self.data[OFF_LSN..OFF_LSN + 8].copy_from_slice(&lsn.to_be_bytes());
    }

    pub fn body(&self) -> &[u8] {
        &self.data[PAGE_HEADER..PAGE_SIZE]
    }

    pub fn body_mut(&mut self) -> &mut [u8] {
        &mut self.data[PAGE_HEADER..PAGE_SIZE]
    }

    pub fn stored_crc(&self) -> u32 {
        be_u32(&self.data[OFF_CRC..OFF_CRC + 4])
    }

    pub fn compute_crc(&self) -> u32 {
        let mut h = Hasher::new();
        h.update(&self.data[OFF_ID..PAGE_SIZE]);
        h.finalize()
    }

    pub fn recompute_crc(&mut self) {
        let crc = self.compute_crc();
        self.data[OFF_CRC..OFF_CRC + 4].copy_from_slice(&crc.to_be_bytes());
    }

    /// Verify the checksum. Returns false on a torn or corrupted page.
    pub fn verify(&self) -> bool {
        self.stored_crc() == self.compute_crc()
    }
}

fn be_u16(bytes: &[u8]) -> u16 {
    let mut b = [0u8; 2];
    b.copy_from_slice(bytes);
    u16::from_be_bytes(b)
}

fn be_u32(bytes: &[u8]) -> u32 {
    let mut b = [0u8; 4];
    b.copy_from_slice(bytes);
    u32::from_be_bytes(b)
}

fn be_u64(bytes: &[u8]) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(bytes);
    u64::from_be_bytes(b)
}

pub fn body_u16(body: &[u8], off: usize) -> u16 {
    be_u16(&body[off..off + 2])
}

pub fn body_put_u16(body: &mut [u8], off: usize, v: u16) {
    body[off..off + 2].copy_from_slice(&v.to_be_bytes());
}

pub fn body_u32(body: &[u8], off: usize) -> u32 {
    be_u32(&body[off..off + 4])
}

pub fn body_put_u32(body: &mut [u8], off: usize, v: u32) {
    body[off..off + 4].copy_from_slice(&v.to_be_bytes());
}

pub fn body_u64(body: &[u8], off: usize) -> u64 {
    be_u64(&body[off..off + 8])
}

pub fn body_put_u64(body: &mut [u8], off: usize, v: u64) {
    body[off..off + 8].copy_from_slice(&v.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_detects_corruption() {
        let mut p = Page::zeroed(7);
        assert!(p.verify());
        p.data[100] = 0xAB;
        assert!(!p.verify());
        p.recompute_crc();
        assert!(p.verify());
    }

    #[test]
    fn header_fields_round_trip() {
        let mut p = Page::zeroed(42);
        p.set_lsn(12345);
        p.recompute_crc();
        assert_eq!(p.id(), 42);
        assert_eq!(p.lsn(), 12345);
        assert!(p.verify());
    }
}
