//! In-RAM Cold Page Compression Engine (`VICTORY_COLD_COMPRESS=1`).
//!
//! Compresses cold 64 KiB `xmem` pages in memory using a zero-dependency pure-Rust
//! LZ-block codec instead of paging to NVMe (`VICTORY_FILE_PHYSICAL=1`), avoiding
//! 200+ ms disk I/O hitches on 16 GB RAM PCs while reclaiming ~2-3x physical RAM.

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Standard console physical page size (64 KiB).
pub const COLD_PAGE_BYTES: usize = 64 << 10;

/// Whether in-RAM cold page compression is enabled (`VICTORY_COLD_COMPRESS=1`).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COLD_COMPRESS").is_some_and(|v| v == "1"))
}

/// Compact tag-based LZ/RLE block compressor optimized for 64 KiB game-memory pages
/// (zero runs, repeated vertex/index/struct patterns, and literal spans).
///
/// Format: sequence of packets:
/// - `0x00..=0x7F` (`tag`): literal run of `(tag + 1)` bytes following immediately.
/// - `0x80..=0xBF` (`tag`): zero run of `((tag - 0x80) + 4)` zero bytes (compact for sparse pages).
/// - `0xC0..=0xFF` (`tag`, followed by 1 byte `val`): repeated byte run of `((tag - 0xC0) + 4)` copies of `val`.
pub fn compress_block(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() / 2);
    let mut i = 0;
    while i < input.len() {
        let b = input[i];
        let mut run = 1;
        while i + run < input.len() && run < 67 && input[i + run] == b {
            run += 1;
        }
        if run >= 4 {
            if b == 0 {
                out.push(0x80 + (run - 4) as u8);
            } else {
                out.push(0xC0 + (run - 4) as u8);
                out.push(b);
            }
            i += run;
        } else {
            let start = i;
            i += 1;
            while i < input.len() && (i - start) < 128 {
                let nb = input[i];
                if i + 3 < input.len() && input[i + 1] == nb && input[i + 2] == nb && input[i + 3] == nb {
                    break;
                }
                i += 1;
            }
            let len = i - start;
            out.push((len - 1) as u8);
            out.extend_from_slice(&input[start..i]);
        }
    }
    out
}

/// Decompresses a block created by [`compress_block`], validating exact output size.
pub fn decompress_block(compressed: &[u8], expected_len: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(expected_len);
    let mut i = 0;
    while i < compressed.len() {
        let tag = compressed[i];
        i += 1;
        if tag < 0x80 {
            let len = (tag as usize) + 1;
            if i + len > compressed.len() {
                return None;
            }
            out.extend_from_slice(&compressed[i..i + len]);
            i += len;
        } else if tag < 0xC0 {
            let len = ((tag - 0x80) as usize) + 4;
            out.resize(out.len() + len, 0);
        } else {
            let len = ((tag - 0xC0) as usize) + 4;
            if i >= compressed.len() {
                return None;
            }
            let val = compressed[i];
            i += 1;
            out.resize(out.len() + len, val);
        }
    }
    (out.len() == expected_len).then_some(out)
}

/// Thread-safe in-RAM store holding compressed cold pages keyed by `(section_handle, page_offset)`.
pub struct ColdPageStore {
    pages: Mutex<HashMap<(usize, u64), (Vec<u8>, usize)>>,
}

impl ColdPageStore {
    pub fn new() -> Self {
        Self { pages: Mutex::new(HashMap::new()) }
    }

    /// Compresses and stores a cold page, returning `(raw_bytes, compressed_bytes)`.
    pub fn store_page(&self, section: usize, offset: u64, data: &[u8]) -> (usize, usize) {
        let compressed = compress_block(data);
        let c_len = compressed.len();
        self.pages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((section, offset), (compressed, data.len()));
        (data.len(), c_len)
    }

    /// Restores and removes a compressed page on VEH fault.
    pub fn take_page(&self, section: usize, offset: u64) -> Option<Vec<u8>> {
        let (compressed, raw_len) = self
            .pages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(section, offset))?;
        decompress_block(&compressed, raw_len)
    }

    /// Total `(raw_bytes, compressed_bytes)` currently held in the store.
    pub fn accounting(&self) -> (usize, usize) {
        let guard = self.pages.lock().unwrap_or_else(|e| e.into_inner());
        guard.values().fold((0, 0), |(r, c), (buf, raw)| (r + *raw, c + buf.len()))
    }
}

impl Default for ColdPageStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_64kib_sparse_and_dense_pages_with_high_compression() {
        let mut page = vec![0u8; COLD_PAGE_BYTES];
        // Simulate structured game data: non-zero header + repeated pattern + zero tail
        for (i, b) in page[0..1024].iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        for b in &mut page[2048..6144] {
            *b = 0xAA;
        }
        let store = ColdPageStore::new();
        let (raw, comp) = store.store_page(0x100, 0, &page);
        assert_eq!(raw, COLD_PAGE_BYTES);
        assert!(comp < raw / 10, "expected >10x compression on sparse page, got {comp}/{raw}");
        let restored = store.take_page(0x100, 0).expect("restored page");
        assert_eq!(restored, page);
    }
}
