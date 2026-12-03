//! GFX10.3 RB+ GPU Compute Texture Detiler (`VICTORY_GPU_DETILE=1`).
//!
//! Replaces CPU-side detiling for large (`>= 256 KiB`), non-XOR, thin 2D / 2D-Array
//! textures whose source physical pages reside in a contiguous `Cover::Run` inside an
//! opened `SEC_COMMIT` section heap. The compute shader reads swizzled texels directly
//! from the zero-shadow section buffer using precomputed GFX10.3 RB+ micro/macro-tile
//! lookup tables (covering `256B / 4KB / 64KB` `S` and `D` modes across `1/2/4/8/16 B`
//! elements, array slices, reverse mip placement, and mip tails), packs `1B` and `2B`
//! elements into aligned `4B` stores so no atomic writes or out-of-bounds stores occur,
//! and writes a D3D12 linear scratch buffer followed by `UAV -> COPY_SOURCE` barrier
//! and `CopyTextureRegion`.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use victory_formats::texture::{Dimension, Layout, Swizzle};

/// Minimum texture upload byte size eligible for GPU compute detiling (256 KiB).
pub const MIN_GPU_DETILE_BYTES: usize = 256 * 1024;

/// Number of supported `(kind, block_size, element_size)` LUT slots:
/// `2 kinds (S/D) * 3 block sizes (256B/4KB/64KB) * 5 element sizes (1/2/4/8/16 B)`.
pub const LUT_MODES: usize = 30;

/// Entries per axis inside each LUT slot (max block width/height is 256 for 64 KiB @ 1 B).
pub const LUT_AXIS_LEN: usize = 256;

/// `u32` entries per mode in the packed GPU LUT buffer (`256 X + 256 Y`).
pub const LUT_STRIDE_U32: usize = LUT_AXIS_LEN * 2;

/// Total `u32` entries in the GPU LUT buffer (`30 * 512 = 15,360` uints = 60 KiB).
pub const LUT_TOTAL_U32: usize = LUT_MODES * LUT_STRIDE_U32;

/// Whether GPU compute detiling is enabled (`VICTORY_GPU_DETILE=1`; off by default).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_GPU_DETILE").is_some_and(|v| v == "1"))
}

/// Telemetry counters: `[jobs_dispatched, subresources_dispatched, bytes_detiled, fallbacks]`.
pub static STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Thin 2D GFX10.3 RB+ micro-tile (256 B) bit patterns by `[kind][element_log2]`,
/// matching `victory_formats::texture::Layout` (`GFX10_SW_256_S_RBPLUS` and
/// `GFX10_SW_256_D_RBPLUS`).
const MICRO_THIN: [[&[u8; 16]; 5]; 2] = [
    // Kind 0: Standard (`SW_*_S`)
    [
        b"x0x1x2x3y0y1y2y3",
        b"--x0x1x2y0y1y2x3",
        b"----x0x1y0y1y2x2",
        b"------x0y0y1x1x2",
        b"--------y0y1x0x1",
    ],
    // Kind 1: Display (`SW_*_D`)
    [
        b"x0x1x2y1y0y2x3y3",
        b"--x0x1x2y0y1y2x3",
        b"----x0x1y0y1x2y2",
        b"------x0y0x1x2y1",
        b"--------x0y0x1y1",
    ],
];

/// Maps `(swizzle, element_bytes)` to `(mode_index, block_log2, block_w, block_h)`
/// for non-XOR thin `256B / 4KB / 64KB` `S` and `D` swizzle modes.
pub fn mode_info(swizzle: Swizzle, element_bytes: u32) -> Option<(u32, u32, u32, u32)> {
    if swizzle.xor() {
        return None;
    }
    let (kind, block_idx, block_log2) = match swizzle {
        Swizzle::SW_256B_S => (0u32, 0u32, 8u32),
        Swizzle::SW_256B_D => (1u32, 0u32, 8u32),
        Swizzle::SW_4KB_S => (0u32, 1u32, 12u32),
        Swizzle::SW_4KB_D => (1u32, 1u32, 12u32),
        Swizzle::SW_64KB_S => (0u32, 2u32, 16u32),
        Swizzle::SW_64KB_D => (1u32, 2u32, 16u32),
        _ => return None,
    };
    let element_log2 = match element_bytes {
        1 => 0u32,
        2 => 1u32,
        4 => 2u32,
        8 => 3u32,
        16 => 4u32,
        _ => return None,
    };
    let elements_log2 = block_log2 - element_log2;
    let w_bits = (elements_log2 + 1) / 2;
    let h_bits = elements_log2 - w_bits;
    let mode_idx = (kind * 3 + block_idx) * 5 + element_log2;
    Some((mode_idx, block_log2, 1u32 << w_bits, 1u32 << h_bits))
}

/// Returns whether a texture [`Layout`] is supported by the GFX10.3 RB+ GPU compute detiler.
pub fn layout_supported(layout: &Layout) -> bool {
    let d = &layout.desc;
    !layout.thick
        && d.dimension == Dimension::Tex2d
        && d.samples == 1
        && !d.swizzle.xor()
        && layout.addressable()
        && mode_info(d.swizzle, d.element_bytes).is_some()
}

/// Computes the address bit mapping for one thin 2D mode `(kind, element_log2, block_log2)`.
fn thin_pattern_bits(kind: usize, element_log2: usize, block_log2: u32) -> [Vec<u32>; 2] {
    let mut axes: [Vec<u32>; 2] = Default::default();
    let micro = MICRO_THIN[kind][element_log2];
    for bit in 0..8u32 {
        let axis = match micro[2 * bit as usize] {
            b'x' => 0,
            b'y' => 1,
            _ => continue,
        };
        let index = usize::from(micro[2 * bit as usize + 1] - b'0');
        let to = &mut axes[axis];
        if to.len() <= index {
            to.resize(index + 1, 0);
        }
        to[index] = bit;
    }
    // Macro-tile bits above 256 B alternate Y then X.
    for (bit, &axis) in (8..block_log2).zip([1usize, 0usize].iter().cycle()) {
        axes[axis].push(bit);
    }
    axes
}

/// Expands bit positions into a per-coordinate byte-offset LUT.
fn spread_axis(bits: &[u32]) -> Vec<u32> {
    (0..1u32 << bits.len())
        .map(|coord| {
            bits.iter()
                .enumerate()
                .map(|(i, &dst_bit)| ((coord >> i) & 1) << dst_bit)
                .sum()
        })
        .collect()
}

/// Builds the complete 60 KiB (`30 * 512` `u32`) GFX10.3 RB+ GPU lookup table covering
/// every thin `256B / 4KB / 64KB` `S` and `D` swizzle mode across `1/2/4/8/16 B` elements.
///
/// For `mode_index`, `table[mode_index * 512 + x]` holds the X-axis in-tile byte offset
/// and `table[mode_index * 512 + 256 + y]` holds the Y-axis in-tile byte offset.
pub fn build_lut_table() -> Vec<u32> {
    let mut table = vec![0u32; LUT_TOTAL_U32];
    let block_log2s = [8u32, 12u32, 16u32];
    for kind in 0..2usize {
        for (block_idx, &block_log2) in block_log2s.iter().enumerate() {
            for element_log2 in 0..5usize {
                let mode_idx = (kind * 3 + block_idx) * 5 + element_log2;
                let base = mode_idx * LUT_STRIDE_U32;
                let [x_bits, y_bits] = thin_pattern_bits(kind, element_log2, block_log2);
                let x_lut = spread_axis(&x_bits);
                let y_lut = spread_axis(&y_bits);
                debug_assert!(x_lut.len() <= LUT_AXIS_LEN);
                debug_assert!(y_lut.len() <= LUT_AXIS_LEN);
                table[base..base + x_lut.len()].copy_from_slice(&x_lut);
                table[base + LUT_AXIS_LEN..base + LUT_AXIS_LEN + y_lut.len()]
                    .copy_from_slice(&y_lut);
            }
        }
    }
    table
}

/// Root-constant parameter block (`16 x u32 = 64 B`) bound to `cbuffer DetileParams : register(b0)`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetileParams {
    /// Mip width in elements (texels, or 4x4 blocks for BC formats).
    pub width_elements: u32,
    /// Mip height in elements.
    pub height_elements: u32,
    /// Padded mip pitch in elements.
    pub mip_pitch_elements: u32,
    /// Destination linear row pitch in bytes (D3D12 256-byte aligned).
    pub dst_row_pitch: u32,
    /// Source byte offset inside `src_tiled` (`placed.bias + slice * slice_size + mip.offset`).
    pub src_base_bytes: u32,
    /// Destination byte offset inside `dst_linear` (`footprint.Offset`).
    pub dst_base_bytes: u32,
    /// Bytes per element (`1, 2, 4, 8, or 16`).
    pub element_bytes: u32,
    /// LUT mode slot (`0..30`).
    pub mode_index: u32,
    /// Tile width in elements (`bw`, power of two, `4..=256`).
    pub block_w: u32,
    /// Tile height in elements (`bh`, power of two, `4..=256`).
    pub block_h: u32,
    /// `log2(block_bytes)` (`8`, `12`, or `16`).
    pub block_log2: u32,
    /// Mip-tail byte offset inside the tail block (`0` for standard mips).
    pub tail_offset: u32,
    /// Mip-tail X shift in elements (`0` for standard mips).
    pub tail_x: u32,
    /// Mip-tail Y shift in elements (`0` for standard mips).
    pub tail_y: u32,
    /// Number of tiles per row (`mip.pitch / block_w` for standard mips, `1` in tail).
    pub blocks_per_row: u32,
    /// Packed shifts & flags: `bits[0..8] = log2(block_w)`, `bits[8..16] = log2(block_h)`,
    /// `bit[16] = in_mip_tail`.
    pub shifts_and_flags: u32,
}

const _: () = assert!(size_of::<DetileParams>() == 64);

/// Compute thread-group dispatch dimensions (`[numthreads(8, 8, 1)]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispatchArgs {
    pub groups_x: u32,
    pub groups_y: u32,
    pub groups_z: u32,
}

/// Computes `DetileParams` and `DispatchArgs` for one `(mip, slice)` subresource of `layout`.
///
/// For `1B` elements each X thread processes 4 consecutive elements into one 4B store;
/// for `2B` elements each X thread processes 2 consecutive elements into one 4B store.
pub fn params_for_subresource(
    layout: &Layout,
    mip: u32,
    slice: u32,
    src_bias: u64,
    dst_base_bytes: u64,
    dst_row_pitch: u32,
) -> Option<(DetileParams, DispatchArgs)> {
    if !layout_supported(layout) || src_bias % 16 != 0 || dst_base_bytes % 4 != 0 || dst_row_pitch % 4 != 0 {
        return None;
    }
    let m = layout.mips.get(mip as usize)?;
    if slice >= layout.slices || m.width == 0 || m.height == 0 {
        return None;
    }
    let (mode_index, block_log2, block_w, block_h) =
        mode_info(layout.desc.swizzle, layout.desc.element_bytes)?;
    if layout.block[0] != block_w || layout.block[1] != block_h {
        return None;
    }
    let slice_offset = u64::from(slice).checked_mul(layout.slice_size)?;
    let src_base = src_bias.checked_add(slice_offset)?.checked_add(m.offset)?;
    let src_end = src_bias.checked_add(layout.size)?;
    if src_end > u64::from(u32::MAX) || dst_base_bytes > u64::from(u32::MAX) {
        return None;
    }
    let (tail_offset, tail_x, tail_y, in_tail) = match m.tail {
        Some(t) => (t.offset, t.x, t.y, 1u32),
        None => (0, 0, 0, 0u32),
    };
    let blocks_per_row = if in_tail != 0 {
        1
    } else {
        (m.pitch / block_w).max(1)
    };
    let shifts_and_flags = block_w.trailing_zeros()
        | (block_h.trailing_zeros() << 8)
        | (in_tail << 16);

    let element_bytes = layout.desc.element_bytes;
    let min_row_bytes = m.width.checked_mul(element_bytes)?.next_multiple_of(4);
    if dst_row_pitch < min_row_bytes {
        return None;
    }
    let elems_per_thread_x = match element_bytes {
        1 => 4u32,
        2 => 2u32,
        _ => 1u32,
    };
    let threads_x = m.width.div_ceil(elems_per_thread_x);
    let dispatch = DispatchArgs {
        groups_x: threads_x.div_ceil(8).max(1),
        groups_y: m.height.div_ceil(8).max(1),
        groups_z: 1,
    };
    let params = DetileParams {
        width_elements: m.width,
        height_elements: m.height,
        mip_pitch_elements: m.pitch,
        dst_row_pitch,
        src_base_bytes: src_base as u32,
        dst_base_bytes: dst_base_bytes as u32,
        element_bytes,
        mode_index,
        block_w,
        block_h,
        block_log2,
        tail_offset,
        tail_x,
        tail_y,
        blocks_per_row,
        shifts_and_flags,
    };
    Some((params, dispatch))
}

/// Embedded GFX10.3 RB+ table-driven Compute Shader (`cs_5_1`) compiled dynamically via `D3DCompile`.
pub const DETILE_RBPLUS_HLSL: &str = r#"
#define RS "RootConstants(num32BitConstants=16, b0), SRV(t0), SRV(t1), UAV(u0)"

cbuffer DetileParams : register(b0) {
    uint width_elements;
    uint height_elements;
    uint mip_pitch_elements;
    uint dst_row_pitch;
    uint src_base_bytes;
    uint dst_base_bytes;
    uint element_bytes;
    uint mode_index;
    uint block_w;
    uint block_h;
    uint block_log2;
    uint tail_offset;
    uint tail_x;
    uint tail_y;
    uint blocks_per_row;
    uint shifts_and_flags;
};

// 30 modes x 512 uints (256 X + 256 Y) precomputed GFX10.3 RB+ offset LUT.
ByteAddressBuffer lut : register(t0);
// Tiled source texture directly placed in a committed SEC_COMMIT section heap.
ByteAddressBuffer src_tiled : register(t1);
// Linear destination scratch buffer (4-byte aligned stores, then CopyTextureRegion).
RWByteAddressBuffer dst_linear : register(u0);

uint tiled_byte_offset(uint x, uint y) {
    uint tx = x + tail_x;
    uint ty = y + tail_y;
    uint bw_shift = shifts_and_flags & 0xFFu;
    uint bh_shift = (shifts_and_flags >> 8u) & 0xFFu;
    uint bx = tx >> bw_shift;
    uint by = ty >> bh_shift;
    uint tile_bytes = (by * blocks_per_row + bx) << block_log2;
    uint lx = tx & (block_w - 1u);
    uint ly = ty & (block_h - 1u);
    uint lut_base = mode_index * 512u;
    uint in_tile = lut.Load((lut_base + lx) * 4u) | lut.Load((lut_base + 256u + ly) * 4u);
    return src_base_bytes + tile_bytes + in_tile;
}

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main(uint3 tid : SV_DispatchThreadID) {
    uint y = tid.y;
    if (y >= height_elements) {
        return;
    }
    uint row_dst = dst_base_bytes + y * dst_row_pitch;

    if (element_bytes == 1u) {
        // Pack 4 adjacent 1-byte elements into one aligned 4-byte store (no atomics / no OOB).
        uint base_x = tid.x * 4u;
        if (base_x >= width_elements) {
            return;
        }
        uint packed = 0u;
        [unroll]
        for (uint k = 0u; k < 4u; k++) {
            uint x = base_x + k;
            if (x < width_elements) {
                uint off = tiled_byte_offset(x, y);
                uint word = src_tiled.Load(off & ~3u);
                uint b = (word >> ((off & 3u) * 8u)) & 0xFFu;
                packed |= (b << (k * 8u));
            }
        }
        dst_linear.Store(row_dst + tid.x * 4u, packed);
        return;
    }

    if (element_bytes == 2u) {
        // Pack 2 adjacent 2-byte elements into one aligned 4-byte store.
        uint base_x = tid.x * 2u;
        if (base_x >= width_elements) {
            return;
        }
        uint packed = 0u;
        [unroll]
        for (uint k = 0u; k < 2u; k++) {
            uint x = base_x + k;
            if (x < width_elements) {
                uint off = tiled_byte_offset(x, y);
                uint word = src_tiled.Load(off & ~3u);
                uint h = (word >> ((off & 3u) * 8u)) & 0xFFFFu;
                packed |= (h << (k * 16u));
            }
        }
        dst_linear.Store(row_dst + tid.x * 4u, packed);
        return;
    }

    uint x = tid.x;
    if (x >= width_elements) {
        return;
    }
    uint off = tiled_byte_offset(x, y);
    uint dst_off = row_dst + x * element_bytes;
    if (element_bytes == 4u) {
        dst_linear.Store(dst_off, src_tiled.Load(off));
    } else if (element_bytes == 8u) {
        dst_linear.Store2(dst_off, src_tiled.Load2(off));
    } else if (element_bytes == 16u) {
        dst_linear.Store4(dst_off, src_tiled.Load4(off));
    }
}
"#;

#[cfg(windows)]
mod gpu {
    use super::*;
    use std::sync::Arc;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::s;

    /// One `(mip, slice)` subresource prepared for GPU compute detiling + copy.
    #[derive(Clone)]
    pub(crate) struct GpuDetileSubresource {
        pub subresource_index: u32,
        pub footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        pub params: DetileParams,
        pub dispatch: DispatchArgs,
    }

    /// Complete GPU compute detile job retained on a `HostList` until its GPU fence completes.
    #[derive(Clone)]
    pub(crate) struct GpuDetileJob {
        pub copy: Arc<crate::resource::HostTexture>,
        pub placed_buffer: ID3D12Resource,
        pub _placed_heap: ID3D12Heap,
        pub scratch: ID3D12Resource,
        pub src_gpu_va: u64,
        pub scratch_gpu_va: u64,
        pub subresources: Vec<GpuDetileSubresource>,
        pub first_upload: bool,
        pub total_bytes: u64,
    }

    // SAFETY: D3D12 COM objects are free-threaded; `HostTexture` is `Send + Sync`.
    unsafe impl Send for GpuDetileJob {}
    // SAFETY: as above.
    unsafe impl Sync for GpuDetileJob {}

    /// Lazily initialized GFX10.3 RB+ GPU compute detiler (RootSignature + PSO + 60 KiB LUT SRV).
    pub(crate) struct GpuDetiler {
        root: ID3D12RootSignature,
        pso: ID3D12PipelineState,
        _lut_buffer: ID3D12Resource,
        lut_gpu_va: u64,
    }

    // SAFETY: D3D12 RootSignature, PipelineState, and read-only upload buffer are free-threaded.
    unsafe impl Send for GpuDetiler {}
    // SAFETY: as above.
    unsafe impl Sync for GpuDetiler {}

    impl GpuDetiler {
        /// Lazily compiles the RB+ HLSL compute shader, builds the RootSignature/PSO, and
        /// uploads the 60 KiB micro/macro-tile LUT buffer once per host device.
        pub(crate) fn global() -> Option<&'static GpuDetiler> {
            static DETILER: OnceLock<Option<GpuDetiler>> = OnceLock::new();
            DETILER
                .get_or_init(|| {
                    let host = crate::host::host()?;
                    match Self::init(host) {
                        Ok(d) => {
                            tracing::info!(
                                lut_bytes = LUT_TOTAL_U32 * 4,
                                modes = LUT_MODES,
                                "GFX10.3 RB+ GPU compute detiler initialized"
                            );
                            Some(d)
                        }
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                "GFX10.3 RB+ GPU compute detiler init failed; falling back to CPU detiling"
                            );
                            None
                        }
                    }
                })
                .as_ref()
        }

        fn init(host: &crate::host::Host) -> windows::core::Result<Self> {
            let code = crate::host::compile(DETILE_RBPLUS_HLSL, s!("main"), s!("cs_5_1"))?;
            let lut = build_lut_table();
            let lut_bytes = (lut.len() * size_of::<u32>()) as u64;
            let (lut_buffer, lut_ptr) = host
                .upload_buffer(lut_bytes)
                .ok_or_else(windows::core::Error::empty)?;
            // SAFETY: `lut_ptr` is mapped for at least `lut_bytes` bytes; `lut` has that exact size.
            unsafe {
                std::ptr::copy_nonoverlapping(lut.as_ptr().cast::<u8>(), lut_ptr, lut_bytes as usize);
            }
            crate::host::name(&lut_buffer, || "GFX10.3 RB+ detile LUT".into());
            // SAFETY: `code` embeds `[RootSignature(RS)]`; `lut_buffer` is a live upload buffer.
            unsafe {
                let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &code)?;
                let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: code.as_ptr().cast(),
                        BytecodeLength: code.len(),
                    },
                    ..Default::default()
                };
                let pso: ID3D12PipelineState = host.device.CreateComputePipelineState(&desc)?;
                let lut_gpu_va = lut_buffer.GetGPUVirtualAddress();
                Ok(Self {
                    root,
                    pso,
                    _lut_buffer: lut_buffer,
                    lut_gpu_va,
                })
            }
        }

        /// Prepares a [`GpuDetileJob`] for `copy` from a section-placed tiled source `placed`.
        /// Allocates the linear scratch UAV buffer up front so failure cleanly falls back to CPU.
        pub(crate) fn prepare_job(
            &self,
            host: &crate::host::Host,
            copy: Arc<crate::resource::HostTexture>,
            layout: &Layout,
            placed: crate::inplace::Placed,
            first_mip: u32,
            first_upload: bool,
        ) -> Option<GpuDetileJob> {
            if !layout_supported(layout) || placed.bias % 16 != 0 {
                return None;
            }
            // SAFETY: `copy.texture` is a live D3D12 texture resource.
            let desc = unsafe { copy.texture.GetDesc() };
            if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || desc.SampleDesc.Count != 1 {
                return None;
            }
            let level0 = copy.base;
            let host_mips = u32::from(desc.MipLevels);
            let array_slices = u32::from(desc.DepthOrArraySize);
            let total_mips = level0.checked_add(host_mips)?;
            if first_mip < level0 || first_mip >= total_mips {
                return None;
            }
            if layout.mips.len() < total_mips as usize || layout.slices < array_slices {
                return None;
            }
            // Require contiguous D3D12 subresource indexing (`first_mip == level0` or single slice).
            if first_mip > level0 && array_slices > 1 {
                return None;
            }
            let mips_to_copy = total_mips - first_mip;
            let count = mips_to_copy.checked_mul(array_slices)?;
            let first_subresource = first_mip - level0;
            let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); count as usize];
            let mut total_linear = 0u64;
            // SAFETY: outputs sized to `count` subresources of `desc`.
            unsafe {
                host.device.GetCopyableFootprints(
                    &desc,
                    first_subresource,
                    count,
                    0,
                    Some(footprints.as_mut_ptr()),
                    None,
                    None,
                    Some(&mut total_linear),
                );
            }
            if total_linear == 0 || total_linear > u64::from(u32::MAX) {
                return None;
            }
            let mut subresources = Vec::with_capacity(count as usize);
            for (i, fp) in footprints.into_iter().enumerate() {
                let i = i as u32;
                let (mip, slice) = (first_mip + i % mips_to_copy, i / mips_to_copy);
                let subresource_index = (mip - level0) + slice * host_mips;
                let (params, dispatch) = params_for_subresource(
                    layout,
                    mip,
                    slice,
                    placed.bias,
                    fp.Offset,
                    fp.Footprint.RowPitch,
                )?;
                subresources.push(GpuDetileSubresource {
                    subresource_index,
                    footprint: fp,
                    params,
                    dispatch,
                });
            }
            let scratch = host.uav_buffer(total_linear)?;
            // SAFETY: live D3D12 buffers.
            let (src_gpu_va, scratch_gpu_va) = unsafe {
                (
                    placed.buffer.GetGPUVirtualAddress(),
                    scratch.GetGPUVirtualAddress(),
                )
            };
            Some(GpuDetileJob {
                copy,
                placed_buffer: placed.buffer,
                _placed_heap: placed.heap,
                scratch,
                src_gpu_va,
                scratch_gpu_va,
                subresources,
                first_upload,
                total_bytes: total_linear,
            })
        }

        /// Records Compute detile dispatches, `UAV -> COPY_SOURCE` barrier on the scratch buffer,
        /// and `CopyTextureRegion` into `job.copy.texture` (caller ensures target is in `COPY_DEST`).
        pub(crate) fn record_job(&self, list: &ID3D12GraphicsCommandList, job: &GpuDetileJob) {
            let to_uav = crate::host::transition(
                &job.scratch,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            );
            let to_copy_src = crate::host::transition(
                &job.scratch,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            );
            // SAFETY: `list` is an open Direct or Compute command list; all buffers and textures
            // are retained alive by `job` inside `HostList` until the GPU fence completes.
            unsafe {
                list.ResourceBarrier(&[to_uav]);
                list.SetComputeRootSignature(&self.root);
                list.SetPipelineState(&self.pso);
                list.SetComputeRootShaderResourceView(1, self.lut_gpu_va);
                list.SetComputeRootShaderResourceView(2, job.src_gpu_va);
                list.SetComputeRootUnorderedAccessView(3, job.scratch_gpu_va);
                for sub in &job.subresources {
                    list.SetComputeRoot32BitConstants(
                        0,
                        16,
                        (&raw const sub.params).cast(),
                        0,
                    );
                    list.Dispatch(
                        sub.dispatch.groups_x,
                        sub.dispatch.groups_y,
                        sub.dispatch.groups_z,
                    );
                }
                list.ResourceBarrier(&[to_copy_src]);
                let dst_tex = &job.copy.texture;
                for sub in &job.subresources {
                    let to = D3D12_TEXTURE_COPY_LOCATION {
                        // SAFETY: borrowed COM pointer, never released through this struct.
                        pResource: std::mem::transmute_copy(dst_tex),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            SubresourceIndex: sub.subresource_index,
                        },
                    };
                    let from = D3D12_TEXTURE_COPY_LOCATION {
                        // SAFETY: as above.
                        pResource: std::mem::transmute_copy(&job.scratch),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            PlacedFootprint: sub.footprint,
                        },
                    };
                    list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                }
            }
            STATS[0].fetch_add(1, Ordering::Relaxed);
            STATS[1].fetch_add(job.subresources.len() as u64, Ordering::Relaxed);
            STATS[2].fetch_add(job.total_bytes, Ordering::Relaxed);
        }
    }
}

#[cfg(windows)]
pub(crate) use gpu::{GpuDetileJob, GpuDetiler};

#[cfg(test)]
mod tests {
    use super::*;
    use victory_formats::texture::{Desc, Layout};

    /// Pure-CPU emulation of `DETILE_RBPLUS_HLSL` operating on `build_lut_table()` and
    /// `DetileParams`, verifying bit-exact equivalence with `victory_formats::texture::Layout`.
    fn emulate_shader(
        lut: &[u32],
        params: &DetileParams,
        dispatch: DispatchArgs,
        src_tiled: &[u8],
        dst_linear: &mut [u8],
    ) {
        let tiled_offset = |x: u32, y: u32| -> usize {
            let tx = x + params.tail_x;
            let ty = y + params.tail_y;
            let bw_shift = params.shifts_and_flags & 0xFF;
            let bh_shift = (params.shifts_and_flags >> 8) & 0xFF;
            let bx = tx >> bw_shift;
            let by = ty >> bh_shift;
            let tile_bytes = (by * params.blocks_per_row + bx) << params.block_log2;
            let lx = tx & (params.block_w - 1);
            let ly = ty & (params.block_h - 1);
            let lut_base = (params.mode_index as usize) * LUT_STRIDE_U32;
            let in_tile = lut[lut_base + lx as usize] | lut[lut_base + LUT_AXIS_LEN + ly as usize];
            (params.src_base_bytes + tile_bytes + in_tile) as usize
        };
        let load_u32 = |buf: &[u8], off: usize| -> u32 {
            u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
        };
        let store_u32 = |buf: &mut [u8], off: usize, v: u32| {
            buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
        };

        for gy in 0..dispatch.groups_y {
            for gx in 0..dispatch.groups_x {
                for ly in 0..8u32 {
                    for lx in 0..8u32 {
                        let tx_id = gx * 8 + lx;
                        let y = gy * 8 + ly;
                        if y >= params.height_elements {
                            continue;
                        }
                        let row_dst = (params.dst_base_bytes + y * params.dst_row_pitch) as usize;
                        match params.element_bytes {
                            1 => {
                                let base_x = tx_id * 4;
                                if base_x >= params.width_elements {
                                    continue;
                                }
                                let mut packed = 0u32;
                                for k in 0..4u32 {
                                    let x = base_x + k;
                                    if x < params.width_elements {
                                        let off = tiled_offset(x, y);
                                        let word = load_u32(src_tiled, off & !3);
                                        let b = (word >> ((off & 3) * 8)) & 0xFF;
                                        packed |= b << (k * 8);
                                    }
                                }
                                store_u32(dst_linear, row_dst + (tx_id * 4) as usize, packed);
                            }
                            2 => {
                                let base_x = tx_id * 2;
                                if base_x >= params.width_elements {
                                    continue;
                                }
                                let mut packed = 0u32;
                                for k in 0..2u32 {
                                    let x = base_x + k;
                                    if x < params.width_elements {
                                        let off = tiled_offset(x, y);
                                        let word = load_u32(src_tiled, off & !3);
                                        let h = (word >> ((off & 3) * 8)) & 0xFFFF;
                                        packed |= h << (k * 16);
                                    }
                                }
                                store_u32(dst_linear, row_dst + (tx_id * 4) as usize, packed);
                            }
                            eb @ (4 | 8 | 16) => {
                                if tx_id >= params.width_elements {
                                    continue;
                                }
                                let off = tiled_offset(tx_id, y);
                                let dst_off = row_dst + (tx_id * eb) as usize;
                                dst_linear[dst_off..dst_off + eb as usize]
                                    .copy_from_slice(&src_tiled[off..off + eb as usize]);
                            }
                            _ => unreachable!(),
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn lut_covers_all_30_modes_and_is_bijective_within_each_tile() {
        let lut = build_lut_table();
        assert_eq!(lut.len(), LUT_TOTAL_U32);
        let modes = [
            Swizzle::SW_256B_S,
            Swizzle::SW_256B_D,
            Swizzle::SW_4KB_S,
            Swizzle::SW_4KB_D,
            Swizzle::SW_64KB_S,
            Swizzle::SW_64KB_D,
        ];
        for swizzle in modes {
            for eb in [1u32, 2, 4, 8, 16] {
                let (mode_idx, block_log2, bw, bh) = mode_info(swizzle, eb).expect("supported");
                let tile_bytes = 1usize << block_log2;
                let base = (mode_idx as usize) * LUT_STRIDE_U32;
                let mut seen = vec![false; tile_bytes / eb as usize];
                for y in 0..bh as usize {
                    for x in 0..bw as usize {
                        let ox = lut[base + x];
                        let oy = lut[base + LUT_AXIS_LEN + y];
                        assert_eq!(ox & oy, 0, "X and Y LUT bits must be disjoint");
                        let off = (ox | oy) as usize;
                        assert_eq!(off % eb as usize, 0);
                        assert!(off < tile_bytes);
                        let slot = off / eb as usize;
                        assert!(!seen[slot], "duplicate tile offset in {swizzle:?} eb={eb}");
                        seen[slot] = true;
                    }
                }
                assert!(seen.into_iter().all(|v| v));
            }
        }
    }

    #[test]
    fn shader_matches_victory_formats_across_modes_arrays_reverse_mips_and_mip_tails() {
        let lut = build_lut_table();
        let cases = [
            // 1B odd width with mip tail & array slices (tests 4-way packed 1B store + no OOB)
            (Swizzle::SW_4KB_S, 1u32, 1u32, 77u32, 53u32, 2u32, 6u32),
            // 2B odd width with 64KB_D + mip tail
            (Swizzle::SW_64KB_D, 2u32, 1u32, 131u32, 99u32, 2u32, 7u32),
            // 4B standard 64KB_S with reverse mips + tail
            (Swizzle::SW_64KB_S, 4u32, 1u32, 192u32, 160u32, 2u32, 8u32),
            // 8B BC1/BC4 4x4 block texture in 64KB_S
            (Swizzle::SW_64KB_S, 8u32, 4u32, 260u32, 132u32, 1u32, 6u32),
            // 16B BC7 4x4 block texture in 256B_D (no mip tail)
            (Swizzle::SW_256B_D, 16u32, 4u32, 64u32, 48u32, 3u32, 4u32),
            // 16B BC7 in 4KB_D with mip tail
            (Swizzle::SW_4KB_D, 16u32, 4u32, 128u32, 96u32, 2u32, 5u32),
        ];
        for (swizzle, eb, block, width, height, slices, mips) in cases {
            let desc = Desc {
                dimension: Dimension::Tex2d,
                width,
                height,
                depth: slices,
                mips,
                element_bytes: eb,
                block,
                samples: 1,
                swizzle,
            };
            let layout = Layout::new(desc).expect("valid layout");
            assert!(layout_supported(&layout));

            let bias = 4096u64; // non-zero 16B-aligned section bias
            let mut src_buf = vec![0u8; bias as usize + layout.size as usize];
            for (i, b) in src_buf.iter_mut().enumerate() {
                *b = ((i.wrapping_mul(131) ^ (i >> 7)) & 0xFF) as u8;
            }
            let tiled_slice = &src_buf[bias as usize..];

            for slice in 0..slices {
                for mip in 0..mips {
                    let m = &layout.mips[mip as usize];
                    let row_pitch = (m.width * eb).next_multiple_of(256);
                    let linear_size = (row_pitch * m.height) as usize;
                    let mut expected = vec![0u8; linear_size];
                    layout
                        .detile(tiled_slice, mip, slice, &mut expected, row_pitch as usize, linear_size)
                        .expect("reference detile");

                    let (params, dispatch) = params_for_subresource(
                        &layout,
                        mip,
                        slice,
                        bias,
                        0,
                        row_pitch,
                    )
                    .expect("params");
                    if let Some(t) = m.tail {
                        assert_eq!(params.tail_offset, t.offset);
                        assert_eq!(params.tail_x, t.x);
                        assert_eq!(params.tail_y, t.y);
                    }
                    let mut actual = vec![0u8; linear_size];
                    emulate_shader(&lut, &params, dispatch, &src_buf, &mut actual);

                    // Compare every valid texel byte in every row (padding bytes stay 0).
                    let active_row = (m.width * eb) as usize;
                    for y in 0..m.height as usize {
                        let off = y * row_pitch as usize;
                        assert_eq!(
                            &actual[off..off + active_row],
                            &expected[off..off + active_row],
                            "mismatch swizzle={swizzle:?} eb={eb} slice={slice} mip={mip} row={y}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn rejects_xor_linear_msaa_and_3d_layouts() {
        assert!(mode_info(Swizzle::LINEAR, 4).is_none());
        assert!(mode_info(Swizzle::SW_64KB_S_X, 4).is_none());
        assert!(mode_info(Swizzle::SW_64KB_D_T, 4).is_none());
        assert!(mode_info(Swizzle::SW_64KB_R_X, 4).is_none());
        assert!(mode_info(Swizzle::SW_64KB_S, 3).is_none());

        let xor_layout = Layout::new(Desc {
            dimension: Dimension::Tex2d,
            width: 256,
            height: 256,
            depth: 1,
            mips: 1,
            element_bytes: 4,
            block: 1,
            samples: 1,
            swizzle: Swizzle::SW_64KB_S_X,
        })
        .unwrap();
        assert!(!layout_supported(&xor_layout));

        let tex3d = Layout::new(Desc {
            dimension: Dimension::Tex3d,
            width: 64,
            height: 64,
            depth: 16,
            mips: 1,
            element_bytes: 4,
            block: 1,
            samples: 1,
            swizzle: Swizzle::SW_64KB_S,
        })
        .unwrap();
        assert!(!layout_supported(&tex3d));
    }
}
