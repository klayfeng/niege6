//! Everything specific to the title: its container formats, build
//! identities, and the hooks we place in its code (located by per-build
//! offsets or byte-pattern signatures). What may and may not be stored here
//! is defined in docs/asset-policy.md.

pub mod sgd5;

/// A specific build of the title executable we know how to run.
#[derive(Debug, Clone, Copy)]
pub struct KnownBuild {
    /// Our own label, e.g. "1.0.0 retail".
    pub label: &'static str,
    /// BLAKE3 of the original executable, hex.
    pub blake3: &'static str,
}

/// Builds we support. Empty until the executable is available.
pub const KNOWN_BUILDS: &[KnownBuild] = &[];

/// Looks up a build by the BLAKE3 hash of its executable.
pub fn identify(blake3_hex: &str) -> Option<&'static KnownBuild> {
    KNOWN_BUILDS
        .iter()
        .find(|b| b.blake3.eq_ignore_ascii_case(blake3_hex))
}

/// High-level player input context used to drive automatic keyboard/mouse
/// control-scheme switching without storing any proprietary title bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputContext {
    OnFoot,
    Driving,
    Flying,
    Menu,
}

/// Declarative specification for probing a title's runtime input state flag
/// from process memory (`VICTORY_INPUT_STATE_ADDR=<hex>[:<drive_mask>:<fly_mask>[:<menu_mask>]]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputContextProbe {
    pub address: usize,
    pub driving_mask: u32,
    pub flying_mask: u32,
    pub menu_mask: u32,
}

impl InputContextProbe {
    /// Parses `hex_addr[:driving_mask[:flying_mask[:menu_mask]]]`.
    /// Default masks: bit 0 = driving (`0x1`), bit 1 = flying (`0x2`), bit 2 = menu (`0x4`).
    pub fn parse(spec: &str) -> Option<Self> {
        let mut parts = spec.trim().split(':');
        let parse_hex = |s: &str| {
            let trimmed = s.trim();
            let clean = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
                .unwrap_or(trimmed);
            u64::from_str_radix(clean, 16).ok()
        };
        let address = usize::try_from(parse_hex(parts.next()?)?).ok()?;
        if address == 0 {
            return None;
        }
        let driving_mask = parts.next().and_then(parse_hex).map_or(0x1, |v| v as u32);
        let flying_mask = parts.next().and_then(parse_hex).map_or(0x2, |v| v as u32);
        let menu_mask = parts.next().and_then(parse_hex).map_or(0x4, |v| v as u32);
        Some(Self {
            address,
            driving_mask,
            flying_mask,
            menu_mask,
        })
    }

    /// Reads `VICTORY_INPUT_STATE_ADDR` from the environment.
    pub fn from_env() -> Option<Self> {
        let raw = std::env::var("VICTORY_INPUT_STATE_ADDR").ok()?;
        Self::parse(&raw)
    }

    /// Decodes a raw 32-bit state word read from `self.address`.
    pub fn classify(&self, flags: u32) -> InputContext {
        if self.menu_mask != 0 && (flags & self.menu_mask) != 0 {
            InputContext::Menu
        } else if self.flying_mask != 0 && (flags & self.flying_mask) != 0 {
            InputContext::Flying
        } else if self.driving_mask != 0 && (flags & self.driving_mask) != 0 {
            InputContext::Driving
        } else {
            InputContext::OnFoot
        }
    }
}

#[cfg(test)]
mod input_probe_tests {
    use super::*;

    #[test]
    fn parses_input_state_probe_and_classifies_modes() {
        let probe = InputContextProbe::parse("0x14088a120:0x01:0x02:0x08").unwrap();
        assert_eq!(probe.address, 0x14088a120);
        assert_eq!(probe.classify(0), InputContext::OnFoot);
        assert_eq!(probe.classify(0x01), InputContext::Driving);
        assert_eq!(probe.classify(0x02), InputContext::Flying);
        assert_eq!(probe.classify(0x03), InputContext::Flying);
        assert_eq!(probe.classify(0x08), InputContext::Menu);
        assert!(InputContextProbe::parse("0x0").is_none());
        assert!(InputContextProbe::parse("invalid").is_none());
    }
}
