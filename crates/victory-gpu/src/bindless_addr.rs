//! SM 6.6 Bindless 2-instruction 40-bit segment addressing (`VICTORY_BINDLESS_40BIT=1`).
//!
//! Replaces the 64 KiB CPU-maintained page directory and 6-8 GiB duplicated page arenas
//! (`memory.rs`) with a fixed-granularity 64 MiB (`1 << 26`) segment table mapped directly
//! into Shader Model 6.6 `ResourceDescriptorHeap`.
//!
//! Translated shaders resolve any 40-bit console pointer in 2 ALU instructions:
//! ```hlsl
//! uint seg_idx = (uint)(addr >> 26);
//! uint offset  = (uint)(addr & 0x3FFFFFFu);
//! ByteAddressBuffer seg = ResourceDescriptorHeap[SEGMENT_HEAP_BASE + seg_idx];
//! ```

#![allow(dead_code)]

use std::sync::{Mutex, OnceLock};

/// Segment size: 64 MiB (`1 << 26`).
pub const SEG_SHIFT: u32 = 26;
pub const SEG_BYTES: u64 = 1u64 << SEG_SHIFT;
pub const SEG_MASK: u64 = SEG_BYTES - 1;

/// Maximum 64 MiB segments tracked (1024 * 64 MiB = 64 GiB of 40-bit address space).
pub const MAX_SEGMENTS: usize = 1024;

/// Whether the Bindless 40-bit segment table is requested (`VICTORY_BINDLESS_40BIT=1`).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BINDLESS_40BIT").is_some_and(|v| v == "1"))
}

/// Decomposes a 40-bit title virtual address into `(segment_index, byte_offset)`.
#[inline]
pub const fn split_address(addr: u64) -> Option<(u32, u32)> {
    let seg = addr >> SEG_SHIFT;
    if seg >= MAX_SEGMENTS as u64 {
        return None;
    }
    Some((seg as u32, (addr & SEG_MASK) as u32))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentEntry {
    pub va_base: u64,
    pub section_handle: usize,
    pub descriptor_slot: u32,
    pub committed: bool,
}

/// Thread-safe registry mapping 64 MiB console virtual address segments to Bindless SRV/UAV slots.
pub struct SegmentTable {
    entries: Mutex<Vec<Option<SegmentEntry>>>,
}

impl SegmentTable {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(vec![None; MAX_SEGMENTS]),
        }
    }

    pub fn register(&self, va_base: u64, section_handle: usize, descriptor_slot: u32, committed: bool) -> Option<u32> {
        let (seg_idx, offset) = split_address(va_base)?;
        if offset != 0 {
            return None;
        }
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard[seg_idx as usize] = Some(SegmentEntry {
            va_base,
            section_handle,
            descriptor_slot,
            committed,
        });
        Some(seg_idx)
    }

    pub fn unregister_section(&self, section_handle: usize) -> usize {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let mut removed = 0;
        for slot in guard.iter_mut() {
            if slot.is_some_and(|e| e.section_handle == section_handle) {
                *slot = None;
                removed += 1;
            }
        }
        removed
    }

    pub fn lookup(&self, addr: u64) -> Option<(SegmentEntry, u32)> {
        let (seg_idx, offset) = split_address(addr)?;
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard[seg_idx as usize]?;
        Some((entry, offset))
    }

    pub fn active_count(&self) -> usize {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.iter().filter(|e| e.is_some()).count()
    }
}

impl Default for SegmentTable {
    fn default() -> Self {
        Self::new()
    }
}

/// Emits the SM 6.6 HLSL helper for 2-instruction 40-bit Bindless memory reads/writes.
pub fn emit_hlsl_helpers(segment_heap_base: u32) -> String {
    format!(
        "static const uint VICTORY_SEG_HEAP_BASE = {segment_heap_base}u;\n\
         uint victory_bindless_load_u32(uint64_t addr) {{\n\
             uint seg_idx = (uint)(addr >> 26);\n\
             uint offset  = (uint)(addr & 0x3FFFFFFu);\n\
             RWByteAddressBuffer seg = ResourceDescriptorHeap[VICTORY_SEG_HEAP_BASE + seg_idx];\n\
             return seg.Load(offset);\n\
         }}\n\
         void victory_bindless_store_u32(uint64_t addr, uint value) {{\n\
             uint seg_idx = (uint)(addr >> 26);\n\
             uint offset  = (uint)(addr & 0x3FFFFFFu);\n\
             RWByteAddressBuffer seg = ResourceDescriptorHeap[VICTORY_SEG_HEAP_BASE + seg_idx];\n\
             seg.Store(offset, value);\n\
         }}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_and_resolves_64mib_segments_in_constant_time() {
        let table = SegmentTable::new();
        let base = 5 * SEG_BYTES;
        assert_eq!(table.register(base, 0xABCD, 4096, true), Some(5));
        assert_eq!(table.register(base + 4096, 0xABCD, 4097, true), None); // unaligned rejected

        let (entry, offset) = table.lookup(base + 0x12340).expect("segment hit");
        assert_eq!(entry.descriptor_slot, 4096);
        assert_eq!(offset, 0x12340);
        assert_eq!(table.active_count(), 1);

        assert_eq!(table.unregister_section(0xABCD), 1);
        assert!(table.lookup(base + 0x12340).is_none());
    }

    #[test]
    fn rejects_addresses_past_table_limit() {
        assert!(split_address(MAX_SEGMENTS as u64 * SEG_BYTES).is_none());
        assert_eq!(split_address(SEG_BYTES + 128), Some((1, 128)));
    }
}
