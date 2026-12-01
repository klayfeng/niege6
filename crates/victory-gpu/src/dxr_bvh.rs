//! DXR 1.1 Hardware Ray Tracing BLAS/TLAS Translator & Capability Probe (`VICTORY_DXR_HW=1`).
//!
//! Translates console ray-tracing acceleration-structure build descriptors and instance
//! transforms onto native DirectX Raytracing 1.1 (RTX RT Cores / RDNA3-4 Ray Accelerators)
//! to replace slow software BVH traversal.

#![allow(dead_code)]

use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::*;

/// Detected DirectX Raytracing tier on the host adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DxrTier {
    NotSupported,
    Tier1_0,
    Tier1_1,
}

/// Whether hardware DXR 1.1 acceleration-structure translation is requested (`VICTORY_DXR_HW=1`).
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
#[derive(Clone, Copy, Debug)]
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
}
