//! Multi-Bus SHAPE Flowgraph Software Mixer & Comms/NPC Submix Router (`VICTORY_AUDIO_BUS=1`).
//!
//! Emulates missing console SHAPE audio flowgraph routing (Master, Dialogue/NPC,
//! Comms/Phone/Radio bandpass EQ, and SFX submixes) so voices routed through
//! console EQ/filter/submix graphs are mixed cleanly into host WASAPI instead of
//! remaining silent.

#![allow(dead_code)]

use std::sync::OnceLock;

/// Whether software multi-bus SHAPE submix routing is enabled (`VICTORY_AUDIO_BUS=1`).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_AUDIO_BUS").is_some_and(|v| v == "1"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusKind {
    Master = 0,
    Dialogue = 1,
    CommsRadio = 2,
    Sfx = 3,
}

/// Simple stateful first-order high-pass + low-pass filter for phone/radio comms coloration.
#[derive(Clone, Copy, Debug, Default)]
pub struct CommsFilter {
    hp_prev_in: f32,
    hp_prev_out: f32,
    lp_prev_out: f32,
}

impl CommsFilter {
    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        // Gentle telephony/radio bandpass (~300 Hz - 3.4 kHz at 48 kHz)
        let hp = 0.96 * (self.hp_prev_out + x - self.hp_prev_in);
        self.hp_prev_in = x;
        self.hp_prev_out = hp;
        let lp = self.lp_prev_out + 0.35 * (hp - self.lp_prev_out);
        self.lp_prev_out = lp;
        lp
    }
}

/// Four-bus stereo software mixer with soft-clipping master limiter.
pub struct AudioBusMixer {
    pub gains: [f32; 4],
    comms_l: CommsFilter,
    comms_r: CommsFilter,
}

impl AudioBusMixer {
    pub fn new() -> Self {
        Self {
            gains: [1.0, 1.0, 1.0, 1.0],
            comms_l: CommsFilter::default(),
            comms_r: CommsFilter::default(),
        }
    }

    /// Mixes an interleaved stereo `i16` voice buffer into a stereo `f32` accumulation buffer.
    pub fn mix_voice(&mut self, bus: BusKind, src_i16: &[i16], accum_f32: &mut [f32]) {
        let gain = self.gains[bus as usize] * self.gains[BusKind::Master as usize];
        let frames = (src_i16.len().min(accum_f32.len())) / 2;
        for f in 0..frames {
            let mut l = (src_i16[f * 2] as f32 / 32768.0) * gain;
            let mut r = (src_i16[f * 2 + 1] as f32 / 32768.0) * gain;
            if bus == BusKind::CommsRadio {
                l = self.comms_l.process(l);
                r = self.comms_r.process(r);
            }
            accum_f32[f * 2] += l;
            accum_f32[f * 2 + 1] += r;
        }
    }

    /// Finalizes `accum_f32` into interleaved `i16` output using tanh soft clipping (zero wraparound).
    pub fn finalize_i16(accum_f32: &[f32], dst_i16: &mut [i16]) {
        for (src, dst) in accum_f32.iter().zip(dst_i16.iter_mut()) {
            let limited = src.tanh();
            *dst = (limited * 32767.0).clamp(-32768.0, 32767.0) as i16;
        }
    }
}

impl Default for AudioBusMixer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixes_dialogue_and_comms_buses_without_clipping_wraparound() {
        let mut mixer = AudioBusMixer::new();
        let dialogue = [20000i16; 16];
        let comms = [20000i16; 16];
        let mut accum = [0.0f32; 16];
        mixer.mix_voice(BusKind::Dialogue, &dialogue, &mut accum);
        mixer.mix_voice(BusKind::CommsRadio, &comms, &mut accum);
        let mut out = [0i16; 16];
        AudioBusMixer::finalize_i16(&accum, &mut out);
        assert!(out.iter().all(|&s| s > 0), "all mixed samples should stay positive without wraparound");
        assert!(out.iter().any(|&s| s > 15000), "mixed dialogue + comms output must be audible");
    }
}
