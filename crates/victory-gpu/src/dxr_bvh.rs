//! DXR 1.1 Hardware Ray Tracing BLAS/TLAS Translator, Static RDNA2 BVH Triangle
//! Extractor & Hybrid Shadow Pilot (`VICTORY_DXR_HW=1`).
//!
//! Translates console ray-tracing acceleration-structure build descriptors and instance
//! transforms onto native DirectX Raytracing 1.1 (RTX RT Cores / RDNA3-4 Ray Accelerators).
//! For the hybrid pilot, static RDNA2 BVH leaves (kinds 0-3) are unpacked into triangle
//! buffers for hardware BLAS construction, paired with per-frame TLAS instance sync,
//! targeting simple shadow-occlusion dispatches (`CS_RaytraceShadows*`) first.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32G32B32_FLOAT, DXGI_FORMAT_UNKNOWN};
use windows::core::Interface;

use crate::host::host;

/// Detected DirectX Raytracing tier on the host adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DxrTier {
    NotSupported,
    Tier1_0,
    Tier1_1,
}

/// Whether hardware DXR 1.1 hybrid shadow acceleration is requested (`VICTORY_DXR_HW=1`).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_DXR_HW").is_some_and(|v| v == "1"))
}

/// Probes the host D3D12 device for DXR 1.1 support via `D3D12_FEATURE_D3D12_OPTIONS5`.
pub fn probe_dxr_tier(device: &ID3D12Device) -> DxrTier {
    let mut opts = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
    // SAFETY: plain CheckFeatureSupport query into a properly sized struct.
    let ok = unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS5,
            (&raw mut opts).cast(),
            std::mem::size_of_val(&opts) as u32,
        )
    };
    if ok.is_err() {
        return DxrTier::NotSupported;
    }
    match opts.RaytracingTier {
        D3D12_RAYTRACING_TIER_1_1 => DxrTier::Tier1_1,
        D3D12_RAYTRACING_TIER_1_0 => DxrTier::Tier1_0,
        _ => DxrTier::NotSupported,
    }
}

/// Console TLAS instance record (row-major 3x4 transform + metadata).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ConsoleInstance {
    pub transform: [f32; 12],
    pub instance_id: u32,
    pub mask: u8,
    pub contribution_to_hit_group: u32,
    pub flags: u8,
    pub blas_gpu_va: u64,
}

/// Converts a console TLAS instance into a native `D3D12_RAYTRACING_INSTANCE_DESC`.
pub fn to_dxr_instance_desc(src: &ConsoleInstance) -> D3D12_RAYTRACING_INSTANCE_DESC {
    let id_and_mask = (src.instance_id & 0x00FF_FFFF) | ((src.mask as u32) << 24);
    let hit_and_flags = (src.contribution_to_hit_group & 0x00FF_FFFF) | ((src.flags as u32) << 24);
    D3D12_RAYTRACING_INSTANCE_DESC {
        Transform: src.transform,
        _bitfield1: id_and_mask,
        _bitfield2: hit_and_flags,
        AccelerationStructure: src.blas_gpu_va,
    }
}

/// Parses a 128-byte console TLAS instance descriptor (layout from `docs/fork-ray-tracing.md`:
/// dwords 0..11 = 3x4 row-major transform, dword 12 = id (24b) + mask (8b), dword 13 = flags,
/// dword 15 = 256-byte-aligned bottom-level title address).
pub fn parse_console_instance(record: &[u8; 128]) -> Option<ConsoleInstance> {
    let dw = |i: usize| -> u32 {
        u32::from_le_bytes(record[i * 4..i * 4 + 4].try_into().unwrap())
    };
    let mut transform = [0.0f32; 12];
    for (i, slot) in transform.iter_mut().enumerate() {
        let v = f32::from_bits(dw(i));
        if !v.is_finite() {
            return None;
        }
        *slot = v;
    }
    let id_mask = dw(12);
    let flags_dw = dw(13);
    let blas_units = dw(15);
    if blas_units == 0 {
        return None;
    }
    // Check basic non-degenerate 3x3 scale so random upload bytes are rejected.
    let diag = transform[0].abs() + transform[5].abs() + transform[10].abs();
    if !(1e-4..=1e6).contains(&diag) {
        return None;
    }
    Some(ConsoleInstance {
        transform,
        instance_id: id_mask & 0x00FF_FFFF,
        mask: ((id_mask >> 24) & 0xFF) as u8,
        contribution_to_hit_group: 0,
        flags: (flags_dw & 0xFF) as u8,
        blas_gpu_va: u64::from(blas_units) << 8,
    })
}

/// Vertex indices of triangles 0..3 inside a 64-byte RDNA2 5-vertex triangle node
/// (matches `victory_shader::bvh::TRIANGLE_VERTICES`).
const TRIANGLE_VERTICES: [[usize; 3]; 4] = [[0, 1, 2], [1, 3, 2], [2, 3, 4], [2, 4, 0]];
const BVH_NONE: u32 = 0xFFFF_FFFF;

/// Extracts flat triangle vertex positions (`3 * N` vertices) from an unpacked or
/// RDNA2-format bottom-level BVH byte slice (64-byte header, version 6).
/// Traverses kind 4 (FP16 4-box, 64B) and kind 5 (FP32 4-box, 128B) internal nodes
/// and unpacks kind 0..3 compressed 5-vertex triangle leaves.
pub fn extract_static_triangles(bytes: &[u8]) -> Vec<[f32; 3]> {
    if bytes.len() < 128 {
        return Vec::new();
    }
    let dw = |off: usize| -> u32 {
        u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap())
    };
    let version = dw(0) & 0xFFFF;
    if version != 6 {
        return Vec::new();
    }
    let root_ptr = dw(12 * 4);
    if root_ptr == BVH_NONE || root_ptr == 0 {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let mut stack = vec![root_ptr];
    const MAX_NODES_VISITED: usize = 65_536;
    const MAX_VERTS: usize = 196_608; // 65,536 triangles cap per BLAS

    while let Some(ptr) = stack.pop() {
        if ptr == BVH_NONE || visited.len() >= MAX_NODES_VISITED || out.len() >= MAX_VERTS {
            break;
        }
        let kind = ptr & 7;
        // Per RDNA2 node-pointer layout (`victory_shader::bvh`): bits [31:3] are 64-byte node indices.
        let offset = ((ptr >> 3) as usize) << 6;
        if !visited.insert((offset, kind)) {
            continue;
        }
        match kind {
            0..=3 => {
                if offset + 64 > bytes.len() {
                    continue;
                }
                let mut verts = [[0.0f32; 3]; 5];
                let mut finite = true;
                for (vi, v) in verts.iter_mut().enumerate() {
                    let base = offset + vi * 12;
                    for c in 0..3 {
                        let f = f32::from_bits(dw(base + c * 4));
                        if !f.is_finite() {
                            finite = false;
                        }
                        v[c] = f;
                    }
                }
                if !finite {
                    continue;
                }
                let tri = TRIANGLE_VERTICES[kind as usize];
                let tri_id_byte = (dw(offset + 60) >> (kind * 8)) & 0xFF;
                let rot_i = (tri_id_byte & 3) as usize;
                let rot_j = ((tri_id_byte >> 2) & 3) as usize;
                let ordered = if rot_i < 3 && rot_j < 3 && rot_i != rot_j {
                    let rot_0 = 3 - rot_i - rot_j;
                    [tri[rot_0], tri[rot_i], tri[rot_j]]
                } else {
                    tri
                };
                out.push(verts[ordered[0]]);
                out.push(verts[ordered[1]]);
                out.push(verts[ordered[2]]);
            }
            4 | 5 => {
                let node_size = if kind == 5 { 128 } else { 64 };
                if offset + node_size > bytes.len() {
                    continue;
                }
                for child_i in 0..4 {
                    let child = dw(offset + child_i * 4);
                    if child != BVH_NONE && child != 0 {
                        stack.push(child);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Returns true if a compute shader name belongs to the shadow ray-trace family
/// eligible for hybrid DXR 1.1 occlusion replacement.
pub fn is_shadow_trace_shader(name: &str) -> bool {
    name.contains("CS_RaytraceShadows") || name.contains("RaytraceShadow")
}

struct CachedBlas {
    _vertex_buf: ID3D12Resource,
    blas_buf: ID3D12Resource,
    _scratch_buf: ID3D12Resource,
    gpu_va: u64,
    vertex_count: u32,
    built: bool,
}

// SAFETY: D3D12 COM objects are thread-safe when synchronized by our mutex.
unsafe impl Send for CachedBlas {}

struct DxrShadowSystem {
    tier: Option<DxrTier>,
    blas_cache: HashMap<u64, CachedBlas>,
    pending_blas: Vec<u64>,
    frame_instances: Vec<D3D12_RAYTRACING_INSTANCE_DESC>,
    tlas_buf: Option<ID3D12Resource>,
    tlas_scratch: Option<ID3D12Resource>,
    tlas_instances_upload: Option<(ID3D12Resource, *mut u8, usize)>,
    tlas_gpu_va: u64,
    tlas_dirty: bool,
}

// SAFETY: mapped pointer is owned by `tlas_instances_upload` and accessed under mutex.
unsafe impl Send for DxrShadowSystem {}

static SYSTEM: LazyLock<Mutex<DxrShadowSystem>> = LazyLock::new(|| {
    Mutex::new(DxrShadowSystem {
        tier: None,
        blas_cache: HashMap::new(),
        pending_blas: Vec::new(),
        frame_instances: Vec::new(),
        tlas_buf: None,
        tlas_scratch: None,
        tlas_instances_upload: None,
        tlas_gpu_va: 0,
        tlas_dirty: false,
    })
});

/// Counters: `[blas_cached, blas_built, tlas_builds, shadow_hooks_ready]`.
pub static DXR_STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn create_buffer(
    device: &ID3D12Device,
    heap_type: D3D12_HEAP_TYPE,
    size: u64,
    flags: D3D12_RESOURCE_FLAGS,
    initial_state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: heap_type,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(256),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    };
    let mut out: Option<ID3D12Resource> = None;
    // SAFETY: valid D3D12 buffer creation parameters.
    unsafe {
        device
            .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, initial_state, None, &mut out)
            .ok()?;
    }
    out
}

impl DxrShadowSystem {
    fn ensure_tier(&mut self, device: &ID3D12Device) -> DxrTier {
        if let Some(t) = self.tier {
            return t;
        }
        let t = probe_dxr_tier(device);
        self.tier = Some(t);
        tracing::info!(?t, "DXR 1.1 hybrid shadow probe completed");
        t
    }
}

/// Feeds an unpacked static RDNA2 BVH blob from `memory.rs::land()` into the
/// DXR 1.1 BLAS cache when `VICTORY_DXR_HW=1`.
pub(crate) fn note_static_blas(title_addr: u64, bytes: &[u8]) {
    if !enabled() {
        return;
    }
    let Some(h) = host() else {
        return;
    };
    let mut sys = SYSTEM.lock().unwrap_or_else(|e| e.into_inner());
    if sys.ensure_tier(&h.device) != DxrTier::Tier1_1 {
        return;
    }
    if sys.blas_cache.contains_key(&title_addr) || sys.blas_cache.len() >= 2048 {
        return;
    }
    let verts = extract_static_triangles(bytes);
    if verts.len() < 3 {
        return;
    }
    let Ok(dev5) = h.device.cast::<ID3D12Device5>() else {
        return;
    };
    let vb_bytes = (verts.len() * size_of::<[f32; 3]>()) as u64;
    let Some(vb) = create_buffer(
        &h.device,
        D3D12_HEAP_TYPE_UPLOAD,
        vb_bytes,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_GENERIC_READ,
    ) else {
        return;
    };
    // SAFETY: upload heap buffer of `vb_bytes` mapped for CPU write of `verts`.
    unsafe {
        let mut ptr = std::ptr::null_mut();
        if vb.Map(0, None, Some(&mut ptr)).is_err() {
            return;
        }
        std::ptr::copy_nonoverlapping(verts.as_ptr().cast::<u8>(), ptr.cast::<u8>(), vb_bytes as usize);
        vb.Unmap(0, None);
    }
    // SAFETY: valid live upload buffer.
    let vb_va = unsafe { vb.GetGPUVirtualAddress() };
    let geom = D3D12_RAYTRACING_GEOMETRY_DESC {
        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
        Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE,
        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
            Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                Transform3x4: 0,
                IndexFormat: DXGI_FORMAT_UNKNOWN,
                VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                IndexCount: 0,
                VertexCount: verts.len() as u32,
                IndexBuffer: 0,
                VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                    StartAddress: vb_va,
                    StrideInBytes: size_of::<[f32; 3]>() as u64,
                },
            },
        },
    };
    let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
        NumDescs: 1,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
            pGeometryDescs: &geom,
        },
    };
    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: valid prebuild query on ID3D12Device5.
    unsafe { dev5.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
    if info.ResultDataMaxSizeInBytes == 0 || info.ScratchDataSizeInBytes == 0 {
        return;
    }
    let Some(blas_buf) = create_buffer(
        &h.device,
        D3D12_HEAP_TYPE_DEFAULT,
        info.ResultDataMaxSizeInBytes,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
    ) else {
        return;
    };
    let Some(scratch_buf) = create_buffer(
        &h.device,
        D3D12_HEAP_TYPE_DEFAULT,
        info.ScratchDataSizeInBytes,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_COMMON,
    ) else {
        return;
    };
    // SAFETY: valid live BLAS buffer.
    let gpu_va = unsafe { blas_buf.GetGPUVirtualAddress() };
    sys.blas_cache.insert(
        title_addr,
        CachedBlas {
            _vertex_buf: vb,
            blas_buf,
            _scratch_buf: scratch_buf,
            gpu_va,
            vertex_count: verts.len() as u32,
            built: false,
        },
    );
    sys.pending_blas.push(title_addr);
    DXR_STATS[0].fetch_add(1, Ordering::Relaxed);
}

/// Scans a console TLAS instance upload block and queues DXR instance descriptors
/// for every referenced static BLAS already cached by [`note_static_blas`].
pub(crate) fn note_tlas_instances(upload_bytes: &[u8]) {
    if !enabled() || upload_bytes.len() < 128 {
        return;
    }
    let mut sys = SYSTEM.lock().unwrap_or_else(|e| e.into_inner());
    if sys.blas_cache.is_empty() {
        return;
    }
    let mut collected = Vec::new();
    for chunk in upload_bytes.chunks_exact(128) {
        let rec: &[u8; 128] = chunk.try_into().unwrap();
        let Some(mut inst) = parse_console_instance(rec) else {
            continue;
        };
        if let Some(cached) = sys.blas_cache.get(&inst.blas_gpu_va)
            && cached.built
        {
            inst.blas_gpu_va = cached.gpu_va;
            collected.push(to_dxr_instance_desc(&inst));
            if collected.len() >= 4096 {
                break;
            }
        }
    }
    if !collected.is_empty() {
        sys.frame_instances = collected;
        sys.tlas_dirty = true;
    }
}

/// Records any queued static BLAS builds and per-frame TLAS rebuild onto `list`
/// using `ID3D12GraphicsCommandList4::BuildRaytracingAccelerationStructure`.
/// Returns the live TLAS GPU virtual address if ready for inline ray queries.
pub(crate) fn flush_builds(list: &ID3D12GraphicsCommandList) -> Option<u64> {
    if !enabled() {
        return None;
    }
    let h = host()?;
    let mut sys = SYSTEM.lock().unwrap_or_else(|e| e.into_inner());
    if sys.ensure_tier(&h.device) != DxrTier::Tier1_1 {
        return None;
    }
    let list4 = list.cast::<ID3D12GraphicsCommandList4>().ok()?;
    let dev5 = h.device.cast::<ID3D12Device5>().ok()?;

    // 1. Build pending static BLASes (capped per list to keep frame spikes bounded).
    let mut built_any = false;
    let take_n = sys.pending_blas.len().min(8);
    let batch: Vec<u64> = sys.pending_blas.drain(..take_n).collect();
    for addr in batch {
        let Some(entry) = sys.blas_cache.get_mut(&addr) else {
            continue;
        };
        if entry.built {
            continue;
        }
        // SAFETY: live vertex/BLAS/scratch buffers owned in `blas_cache`.
        let (vb_va, blas_va, scratch_va) = unsafe {
            (
                entry._vertex_buf.GetGPUVirtualAddress(),
                entry.blas_buf.GetGPUVirtualAddress(),
                entry._scratch_buf.GetGPUVirtualAddress(),
            )
        };
        let geom = D3D12_RAYTRACING_GEOMETRY_DESC {
            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
            Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE,
            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                    Transform3x4: 0,
                    IndexFormat: DXGI_FORMAT_UNKNOWN,
                    VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                    IndexCount: 0,
                    VertexCount: entry.vertex_count,
                    IndexBuffer: 0,
                    VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                        StartAddress: vb_va,
                        StrideInBytes: size_of::<[f32; 3]>() as u64,
                    },
                },
            },
        };
        let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: blas_va,
            Inputs: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
                Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
                NumDescs: 1,
                DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                    pGeometryDescs: &geom,
                },
            },
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: scratch_va,
        };
        // SAFETY: open direct command list supporting DXR 1.1 with valid descriptors.
        unsafe { list4.BuildRaytracingAccelerationStructure(&desc, None) };
        entry.built = true;
        built_any = true;
        DXR_STATS[1].fetch_add(1, Ordering::Relaxed);
    }

    if built_any {
        let uav = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            ..Default::default()
        };
        // SAFETY: valid UAV barrier synchronizing BLAS builds before TLAS build.
        unsafe { list.ResourceBarrier(&[uav]) };
    }

    // 2. Rebuild TLAS whenever instance list updated.
    if sys.tlas_dirty && !sys.frame_instances.is_empty() {
        let count = sys.frame_instances.len();
        let inst_bytes = count * size_of::<D3D12_RAYTRACING_INSTANCE_DESC>();
        let need_alloc = sys
            .tlas_instances_upload
            .as_ref()
            .is_none_or(|(_, _, cap)| *cap < inst_bytes);
        if need_alloc {
            let cap = inst_bytes.next_power_of_two().max(4096);
            if let Some(buf) = create_buffer(
                &h.device,
                D3D12_HEAP_TYPE_UPLOAD,
                cap as u64,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            ) {
                let mut ptr = std::ptr::null_mut();
                // SAFETY: persistently mapped upload buffer owned by `sys`.
                if unsafe { buf.Map(0, None, Some(&mut ptr)) }.is_ok() {
                    sys.tlas_instances_upload = Some((buf, ptr.cast::<u8>(), cap));
                }
            }
        }
        if let Some((inst_buf, ptr, _)) = &sys.tlas_instances_upload {
            // SAFETY: `cap >= inst_bytes` guaranteed above.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    sys.frame_instances.as_ptr().cast::<u8>(),
                    *ptr,
                    inst_bytes,
                );
            }
            // SAFETY: valid upload buffer.
            let inst_va = unsafe { inst_buf.GetGPUVirtualAddress() };
            let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
                Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
                NumDescs: count as u32,
                DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                    InstanceDescs: inst_va,
                },
            };
            let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
            // SAFETY: valid prebuild query.
            unsafe { dev5.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
            let tlas_ok = info.ResultDataMaxSizeInBytes > 0 && info.ScratchDataSizeInBytes > 0;
            if tlas_ok {
                let grow_tlas = sys
                    .tlas_buf
                    .as_ref()
                    .is_none_or(|b| unsafe { b.GetDesc().Width } < info.ResultDataMaxSizeInBytes);
                if grow_tlas {
                    sys.tlas_buf = create_buffer(
                        &h.device,
                        D3D12_HEAP_TYPE_DEFAULT,
                        info.ResultDataMaxSizeInBytes.next_power_of_two(),
                        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                        D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
                    );
                }
                let grow_scratch = sys
                    .tlas_scratch
                    .as_ref()
                    .is_none_or(|b| unsafe { b.GetDesc().Width } < info.ScratchDataSizeInBytes);
                if grow_scratch {
                    sys.tlas_scratch = create_buffer(
                        &h.device,
                        D3D12_HEAP_TYPE_DEFAULT,
                        info.ScratchDataSizeInBytes.next_power_of_two(),
                        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                        D3D12_RESOURCE_STATE_COMMON,
                    );
                }
                if let (Some(tlas), Some(scratch)) = (&sys.tlas_buf, &sys.tlas_scratch) {
                    // SAFETY: live TLAS and scratch buffers.
                    let (tlas_va, scratch_va) = unsafe {
                        (tlas.GetGPUVirtualAddress(), scratch.GetGPUVirtualAddress())
                    };
                    let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                        DestAccelerationStructureData: tlas_va,
                        Inputs: inputs,
                        SourceAccelerationStructureData: 0,
                        ScratchAccelerationStructureData: scratch_va,
                    };
                    // SAFETY: valid TLAS build on DXR 1.1 command list.
                    unsafe {
                        list4.BuildRaytracingAccelerationStructure(&desc, None);
                        let uav = D3D12_RESOURCE_BARRIER {
                            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                            ..Default::default()
                        };
                        list.ResourceBarrier(&[uav]);
                    }
                    sys.tlas_gpu_va = tlas_va;
                    sys.tlas_dirty = false;
                    DXR_STATS[2].fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    if sys.tlas_gpu_va != 0 {
        DXR_STATS[3].fetch_add(1, Ordering::Relaxed);
        Some(sys.tlas_gpu_va)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_dxr_instance_desc_bitfields_accurately() {
        let inst = ConsoleInstance {
            transform: [1.0, 0.0, 0.0, 10.0, 0.0, 1.0, 0.0, 20.0, 0.0, 0.0, 1.0, 30.0],
            instance_id: 0x0012_3456,
            mask: 0xFF,
            contribution_to_hit_group: 0x0000_0042,
            flags: 0x01,
            blas_gpu_va: 0x0000_0008_0000_0000,
        };
        let desc = to_dxr_instance_desc(&inst);
        assert_eq!(desc._bitfield1 & 0x00FF_FFFF, 0x0012_3456);
        assert_eq!(desc._bitfield1 >> 24, 0xFF);
        assert_eq!(desc._bitfield2 & 0x00FF_FFFF, 0x42);
        assert_eq!(desc._bitfield2 >> 24, 0x01);
        assert_eq!(desc.AccelerationStructure, 0x0000_0008_0000_0000);
    }

    #[test]
    fn parses_128b_console_instance_and_extracts_rdna2_triangles() {
        // Synthetic 128B console instance record with identity transform & BLAS at 0x1000_0000.
        let mut rec = [0u8; 128];
        let set_f = |buf: &mut [u8], dw: usize, v: f32| {
            buf[dw * 4..dw * 4 + 4].copy_from_slice(&v.to_le_bytes());
        };
        let set_u = |buf: &mut [u8], dw: usize, v: u32| {
            buf[dw * 4..dw * 4 + 4].copy_from_slice(&v.to_le_bytes());
        };
        set_f(&mut rec, 0, 1.0);
        set_f(&mut rec, 5, 1.0);
        set_f(&mut rec, 10, 1.0);
        set_u(&mut rec, 12, 0xFF00_0042);
        set_u(&mut rec, 13, 0x01);
        set_u(&mut rec, 15, 0x0010_0000); // << 8 = 0x1000_0000
        let parsed = parse_console_instance(&rec).expect("valid instance");
        assert_eq!(parsed.instance_id, 0x42);
        assert_eq!(parsed.mask, 0xFF);
        assert_eq!(parsed.blas_gpu_va, 0x1000_0000);

        // Synthetic 192B static RDNA2 BVH:
        //   0..64: header (version=6, root_ptr -> box node at offset 64, kind 4)
        //   64..128: FP16 box node pointing to triangle 0 & triangle 1 at offset 128
        //   128..192: 5-vertex triangle node
        let mut bvh = vec![0u8; 192];
        set_u(&mut bvh, 0, 6);
        set_u(&mut bvh, 12, ((64u32 >> 6) << 3) | 4); // root box at byte 64 (node 1), kind 4
        set_u(&mut bvh, 16, ((128u32 >> 6) << 3) | 0); // child 0: tri 0 at byte 128 (node 2)
        set_u(&mut bvh, 17, ((128u32 >> 6) << 3) | 1); // child 1: tri 1 at byte 128 (node 2)
        set_u(&mut bvh, 18, BVH_NONE);
        set_u(&mut bvh, 19, BVH_NONE);
        let verts = [
            [0.0f32, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [1.0, 1.0, 0.0],
            [0.5, 0.5, 1.0],
        ];
        for (i, v) in verts.iter().enumerate() {
            for c in 0..3 {
                set_f(&mut bvh, 32 + i * 3 + c, v[c]);
            }
        }
        let tris = extract_static_triangles(&bvh);
        assert_eq!(tris.len(), 6, "2 triangles = 6 vertices");
        assert!(is_shadow_trace_shader("CS_RaytraceShadows_Sun"));
        assert!(!is_shadow_trace_shader("CS_ScreenProbeResolve"));
    }
}
