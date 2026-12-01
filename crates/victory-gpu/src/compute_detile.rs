//! GPU Compute Detiling & Micro-Tile Swizzle Pipeline (`VICTORY_GPU_DETILE=1`).
//!
//! Offloads Xbox Series 64 KiB micro-tiled texture detiling from CPU worker threads
//! (`victory-formats`) directly to a D3D12 Compute Shader reading from shared
//! `OpenExistingHeapFromFileMapping` memory into the VRAM texture pool.

#![allow(dead_code)]

use std::sync::OnceLock;

/// Constant buffer layout passed to the GPU detile compute shader (32 bytes, 16-byte aligned).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetileParams {
    pub width_blocks: u32,
    pub height_blocks: u32,
    pub bytes_per_block: u32,
    pub src_byte_offset: u32,
    pub dst_row_pitch: u32,
    pub micro_tile_w: u32,
    pub micro_tile_h: u32,
    pub flags: u32,
}

/// Computed thread-group dispatch counts for `[numthreads(8, 8, 1)]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispatchArgs {
    pub groups_x: u32,
    pub groups_y: u32,
    pub groups_z: u32,
}

/// Whether GPU compute detiling is enabled (`VICTORY_GPU_DETILE=1`).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_GPU_DETILE").is_some_and(|v| v == "1"))
}

/// Computes `[numthreads(8, 8, 1)]` dispatch dimensions covering `(width_blocks, height_blocks)`.
pub const fn dispatch_for(width_blocks: u32, height_blocks: u32) -> DispatchArgs {
    DispatchArgs {
        groups_x: width_blocks.div_ceil(8),
        groups_y: height_blocks.div_ceil(8),
        groups_z: 1,
    }
}

/// Standard 2D Morton / Z-order interleave for 8x8 micro-tile coordinates `(lx, ly)` in `0..8`.
#[inline]
pub const fn morton_8x8(lx: u32, ly: u32) -> u32 {
    let x = lx & 7;
    let y = ly & 7;
    ((x & 1) | ((y & 1) << 1))
        | (((x & 2) << 1) | ((y & 2) << 2))
        | (((x & 4) << 2) | ((y & 4) << 3))
}

/// Computes the source byte offset of block `(bx, by)` in an 8x8 Morton micro-tiled surface.
pub const fn tiled_block_offset(bx: u32, by: u32, width_blocks: u32, bytes_per_block: u32) -> u64 {
    let tiles_x = width_blocks.div_ceil(8) as u64;
    let tx = (bx / 8) as u64;
    let ty = (by / 8) as u64;
    let local = morton_8x8(bx & 7, by & 7) as u64;
    ((ty * tiles_x + tx) * 64 + local) * bytes_per_block as u64
}

/// HLSL Compute Shader source for 8x8 Morton micro-tile detiling directly on the GPU.
pub const DETILE_HLSL: &str = r#"
cbuffer DetileParams : register(b0) {
    uint width_blocks;
    uint height_blocks;
    uint bytes_per_block;
    uint src_byte_offset;
    uint dst_row_pitch;
    uint micro_tile_w;
    uint micro_tile_h;
    uint flags;
};

ByteAddressBuffer src_tiled : register(t0);
RWByteAddressBuffer dst_linear : register(u0);

uint morton8(uint lx, uint ly) {
    uint x = lx & 7u;
    uint y = ly & 7u;
    return ((x & 1u) | ((y & 1u) << 1))
         | (((x & 2u) << 1) | ((y & 2u) << 2))
         | (((x & 4u) << 2) | ((y & 4u) << 3));
}

[numthreads(8, 8, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    if (tid.x >= width_blocks || tid.y >= height_blocks) return;
    uint tiles_x = (width_blocks + 7u) >> 3;
    uint tx = tid.x >> 3;
    uint ty = tid.y >> 3;
    uint local_idx = morton8(tid.x, tid.y);
    uint src_off = src_byte_offset + ((ty * tiles_x + tx) * 64u + local_idx) * bytes_per_block;
    uint dst_off = tid.y * dst_row_pitch + tid.x * bytes_per_block;
    for (uint b = 0u; b < bytes_per_block; b += 4u) {
        dst_linear.Store(dst_off + b, src_tiled.Load(src_off + b));
    }
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn morton_8x8_is_bijective_over_64_blocks() {
        let mut seen = [false; 64];
        for y in 0..8 {
            for x in 0..8 {
                let idx = morton_8x8(x, y) as usize;
                assert!(!seen[idx], "duplicate morton index {idx}");
                seen[idx] = true;
            }
        }
        assert!(seen.iter().all(|&v| v));
    }

    #[test]
    fn dispatch_and_offsets_align_for_bc7_surfaces() {
        let d = dispatch_for(256, 128);
        assert_eq!(d, DispatchArgs { groups_x: 32, groups_y: 16, groups_z: 1 });
        assert_eq!(tiled_block_offset(0, 0, 256, 16), 0);
        assert_eq!(tiled_block_offset(1, 0, 256, 16), 16);
        assert_eq!(tiled_block_offset(0, 1, 256, 16), 32);
        assert_eq!(tiled_block_offset(8, 0, 256, 16), 64 * 16);
    }
}
