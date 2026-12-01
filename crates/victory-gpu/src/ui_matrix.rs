//! Aspect-Ratio UI & Pause-Map Coordinate Rectifier (`VICTORY_UI_RECTIFY=1`).
//!
//! Fixes off-center pause maps and misaligned waypoint cursor hit-testing when running
//! at non-native resolutions or ultrawide aspect ratios (21:9, 32:9, 16:10) by computing
//! the exact centered 16:9 UI viewport transform and inverse cursor mapping.

#![allow(dead_code)]

use std::sync::OnceLock;

/// Whether dynamic UI/map coordinate rectification is enabled (`VICTORY_UI_RECTIFY=1`).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_UI_RECTIFY").is_some_and(|v| v == "1"))
}

/// Centered logical UI rectangle inside a physical swap-chain window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiRectifier {
    pub window_w: f32,
    pub window_h: f32,
    pub ui_x: f32,
    pub ui_y: f32,
    pub ui_w: f32,
    pub ui_h: f32,
}

impl UiRectifier {
    /// Computes the centered 16:9 UI viewport inside `(window_w, window_h)`.
    pub fn for_window(window_w: u32, window_h: u32) -> Self {
        let ww = window_w.max(1) as f32;
        let wh = window_h.max(1) as f32;
        let target_aspect = 16.0 / 9.0;
        let actual_aspect = ww / wh;
        if actual_aspect > target_aspect {
            // Ultrawide (e.g. 21:9, 32:9): pillarbox UI centered horizontally.
            let ui_w = wh * target_aspect;
            let ui_x = (ww - ui_w) * 0.5;
            Self { window_w: ww, window_h: wh, ui_x, ui_y: 0.0, ui_w, ui_h: wh }
        } else {
            // Tall aspect (e.g. 16:10, 4:3): letterbox UI centered vertically.
            let ui_h = ww / target_aspect;
            let ui_y = (wh - ui_h) * 0.5;
            Self { window_w: ww, window_h: wh, ui_x: 0.0, ui_y, ui_w: ww, ui_h }
        }
    }

    /// Maps physical window cursor coordinates `(px, py)` into normalized `[0.0, 1.0]` UI
    /// coordinates so pause-map waypoints land exactly where the player clicks.
    pub fn window_to_ui_norm(&self, px: f32, py: f32) -> (f32, f32) {
        let nx = ((px - self.ui_x) / self.ui_w).clamp(0.0, 1.0);
        let ny = ((py - self.ui_y) / self.ui_h).clamp(0.0, 1.0);
        (nx, ny)
    }

    /// Maps normalized `[0.0, 1.0]` UI coordinates back to physical window pixels.
    pub fn ui_norm_to_window(&self, nx: f32, ny: f32) -> (f32, f32) {
        (self.ui_x + nx * self.ui_w, self.ui_y + ny * self.ui_h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ultrawide_centers_map_and_roundtrips_cursor_clicks() {
        let r = UiRectifier::for_window(3440, 1440);
        assert!((r.ui_w - 2560.0).abs() < 0.5);
        assert!((r.ui_x - 440.0).abs() < 0.5);
        // Clicking dead center of 3440x1440 maps to (0.5, 0.5) on the pause map
        let (nx, ny) = r.window_to_ui_norm(1720.0, 720.0);
        assert!((nx - 0.5).abs() < 1e-4);
        assert!((ny - 0.5).abs() < 1e-4);
        let (px, py) = r.ui_norm_to_window(nx, ny);
        assert!((px - 1720.0).abs() < 0.5);
        assert!((py - 720.0).abs() < 0.5);
    }

    #[test]
    fn sixteen_by_ten_centers_vertically() {
        let r = UiRectifier::for_window(1920, 1200);
        assert!((r.ui_h - 1080.0).abs() < 0.5);
        assert!((r.ui_y - 60.0).abs() < 0.5);
        let (nx, ny) = r.window_to_ui_norm(960.0, 600.0);
        assert!((nx - 0.5).abs() < 1e-4);
        assert!((ny - 0.5).abs() < 1e-4);
    }
}
