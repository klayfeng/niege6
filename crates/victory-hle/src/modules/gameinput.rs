//! `gameinput.dll`: input devices from the host. Gamepads come from XInput
//! (host slots 0-3) and from Sony pads on raw HID (DualShock 4, DualSense,
//! DualSense Edge: [`hid`], in the slots XInput leaves free;
//! `VICTORY_HID_PADS=0`: XInput only); while none is connected, the keyboard
//! drives one stand-in gamepad (`FALLBACK_BUTTONS`). The keyboard is a device
//! of its own too. A poll thread turns host state into readings (a new one
//! per change) and runs device callbacks on connect and disconnect.
#![allow(non_snake_case)]
// Title code calls these through the objects, passing pointers the real API
// would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use super::xasync::{E_INVALIDARG, E_NOTIMPL};
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleExport, HleModule};

mod hid;

/// The documented errors.
pub const DEVICE_DISCONNECTED: HRESULT = 0x838A_0001_u32 as i32;
pub const DEVICE_NOT_FOUND: HRESULT = 0x838A_0002_u32 as i32;
pub const READING_NOT_FOUND: HRESULT = 0x838A_0003_u32 as i32;
pub const REFERENCE_TOO_OLD: HRESULT = 0x838A_0004_u32 as i32;
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;

/// Input kinds (bits) our devices have.
const KEYBOARD_KIND: u32 = 0x10;
const GAMEPAD_KIND: u32 = 0x4_0000;
/// Device status of a connected device: connected, input enabled.
const STATUS_CONNECTED: u32 = 0x3;
const ASYNC_ENUMERATION: u32 = 1;

/// Gamepad buttons; the title maps each bit to one of its pad buttons.
const MENU: u32 = 0x1;
const VIEW: u32 = 0x2;
const A: u32 = 0x4;
const B: u32 = 0x8;
const X: u32 = 0x10;
const Y: u32 = 0x20;
const UP: u32 = 0x40;
const DOWN: u32 = 0x80;
const LEFT: u32 = 0x100;
const RIGHT: u32 = 0x200;
const LEFT_SHOULDER: u32 = 0x400;
const RIGHT_SHOULDER: u32 = 0x800;
const LEFT_STICK: u32 = 0x1000;
const RIGHT_STICK: u32 = 0x2000;

/// Devices: host pad slots, the keyboard's stand-in pad, the keyboard.
const PADS: usize = 4;
const FALLBACK: usize = PADS;
const KEYBOARD: usize = PADS + 1;
const DEVICES: usize = PADS + 2;

/// Readings kept per device for next/previous lookups (1024 prevents dropped inputs during frame hitches).
const HISTORY: usize = 1024;

/// Host input polling interval (`VICTORY_INPUT_POLL_MS`, default 2 ms = 500 Hz, clamped 1..=16 ms).
fn poll_interval() -> Duration {
    static INTERVAL: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *INTERVAL.get_or_init(|| {
        let ms = std::env::var("VICTORY_INPUT_POLL_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(2)
            .clamp(1, 16);
        Duration::from_millis(ms)
    })
}

/// The keyboard's stand-in gamepad (virtual key, button); README lists it.
/// Sticks: W/A/S/D left, I/J/K/L right; triggers Z and C.
const FALLBACK_BUTTONS: [(u8, u32); 14] = [
    (0x1B, MENU), // Esc
    (0x09, VIEW), // Tab
    (0x0D, A),    // Enter
    (0x08, B),    // Backspace
    (b'X', X),
    (b'Y', Y),
    (0x26, UP), // arrows
    (0x28, DOWN),
    (0x25, LEFT),
    (0x27, RIGHT),
    (b'Q', LEFT_SHOULDER),
    (b'E', RIGHT_SHOULDER),
    (b'F', LEFT_STICK),
    (b'H', RIGHT_STICK),
];

/// A gamepad reading: triggers 0 to 1, sticks -1 to 1 (up positive).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PadState {
    buttons: u32,
    left_trigger: f32,
    right_trigger: f32,
    left_x: f32,
    left_y: f32,
    right_x: f32,
    right_y: f32,
}

/// One key held down: scan code (0xE0xx when extended), character, key.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct KeyState {
    scan_code: u32,
    code_point: u32,
    virtual_key: u8,
    dead_key: bool,
}

const _: () = assert!(size_of::<KeyState>() == 12 && size_of::<PadState>() == 28);

/// Host input, or a fake in tests.
trait Source: Send {
    /// The pad in host slot `slot`, `None` when the slot is empty.
    fn pad(&mut self, slot: usize) -> Option<PadState>;
    /// Keys held down; none while the title's window lacks focus.
    fn keys(&mut self) -> Vec<KeyState>;
    /// Motor speeds: low frequency (left), high frequency (right).
    fn rumble(&mut self, slot: usize, low: u16, high: u16);
    /// The mouse, as `c` says to read it; nothing while the title's window
    /// lacks focus.
    fn mouse(&mut self, _c: &Controls) -> Mouse {
        Mouse::default()
    }
}

/// The stand-in pad's functions as the controls file names them, in its
/// order: what each does on the pad, and its keys by default (two per
/// function: virtual keys, 0 for none; 0x01, 0x02, 0x04, 0x05 and 0x06 are
/// the mouse's left, right, middle and side buttons).
const FUNCTIONS: [(&str, Does, [u8; 2]); 24] = [
    ("menu", Does::Button(MENU), [0x1B, 0]),
    ("view", Does::Button(VIEW), [0x09, 0]),
    ("a", Does::Button(A), [0x0D, 0x20]),
    ("b", Does::Button(B), [0x08, 0]),
    ("x", Does::Button(X), [b'X', 0]),
    ("y", Does::Button(Y), [b'Y', 0]),
    ("up", Does::Button(UP), [0x26, 0]),
    ("down", Does::Button(DOWN), [0x28, 0]),
    ("left", Does::Button(LEFT), [0x25, 0]),
    ("right", Does::Button(RIGHT), [0x27, 0]),
    ("lb", Does::Button(LEFT_SHOULDER), [b'Q', 0]),
    ("rb", Does::Button(RIGHT_SHOULDER), [b'E', 0]),
    ("ls", Does::Button(LEFT_STICK), [b'F', 0x10]),
    ("rs", Does::Button(RIGHT_STICK), [b'H', 0x04]),
    ("lt", Does::LeftTrigger, [b'Z', 0x02]),
    ("rt", Does::RightTrigger, [b'C', 0x01]),
    ("move_up", Does::Left(0, 1), [b'W', 0]),
    ("move_down", Does::Left(0, -1), [b'S', 0]),
    ("move_left", Does::Left(-1, 0), [b'A', 0]),
    ("move_right", Does::Left(1, 0), [b'D', 0]),
    ("look_up", Does::Right(0, 1), [b'I', 0]),
    ("look_down", Does::Right(0, -1), [b'K', 0]),
    ("look_left", Does::Right(-1, 0), [b'J', 0]),
    ("look_right", Does::Right(1, 0), [b'L', 0]),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Does {
    Button(u32),
    LeftTrigger,
    RightTrigger,
    /// A stick direction (x, y; up positive).
    Left(i8, i8),
    Right(i8, i8),
}

/// Built-in keyboard/mouse mapping preset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Preset {
    /// Original direct pad-letter stand-in (backwards-compatible default for legacy configs/tests).
    #[default]
    Legacy,
    /// Full GTA V PC keyboard & mouse scheme with OnFoot / Driving / Flying state machine,
    /// wheel-stick accumulator, scroll wheel pulses, chords, long-press macros, and ramps.
    Gta5,
}

/// Active contextual mapping mode under [`Preset::Gta5`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InputMode {
    #[default]
    OnFoot,
    Driving,
    Flying,
}

impl InputMode {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::OnFoot),
            2 => Some(Self::Driving),
            3 => Some(Self::Flying),
            _ => None,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Self::OnFoot => 1,
            Self::Driving => 2,
            Self::Flying => 3,
        }
    }

    #[cfg_attr(test, allow(dead_code))]
    fn label(self) -> &'static str {
        match self {
            Self::OnFoot => "OnFoot",
            Self::Driving => "Driving",
            Self::Flying => "Flying",
        }
    }
}

/// Optional external auto-mode override (0 = manual/auto-F, 1 = OnFoot, 2 = Driving, 3 = Flying).
static AUTO_MODE: AtomicU8 = AtomicU8::new(0);
/// Most recently active mode (for diagnostics / UI status queries).
static ACTIVE_MODE: AtomicU8 = AtomicU8::new(1);
/// Whether the user temporarily released cursor capture (`Right Alt` / `F10`).
static CURSOR_FREE: AtomicBool = AtomicBool::new(false);

/// Allows an external memory probe (e.g. `victory-game::InputContextProbe`) to
/// drive the active input mode automatically. Pass `None` to return to manual/auto-F mode.
pub fn set_auto_mode(mode: Option<InputMode>) {
    AUTO_MODE.store(mode.map_or(0, InputMode::to_u8), Ordering::Relaxed);
}

/// Returns the currently active input mode.
pub fn current_mode() -> InputMode {
    InputMode::from_u8(ACTIVE_MODE.load(Ordering::Relaxed)).unwrap_or(InputMode::OnFoot)
}

pub(crate) fn cursor_free() -> bool {
    CURSOR_FREE.load(Ordering::Relaxed)
}

pub(crate) fn toggle_cursor_free() -> bool {
    let prev = CURSOR_FREE.fetch_xor(true, Ordering::Relaxed);
    !prev
}

/// GTA V PC default On-Foot key table (indices match [`FUNCTIONS`]).
const GTA5_ONFOOT_KEYS: [[u8; 2]; 24] = [
    [0x1B, b'P'], // menu: Esc, P
    [b'V', 0],    // view: V (camera toggle; M triggers long-hold view macro)
    [0x10, 0x0D], // a: Shift (sprint), Enter (confirm)
    [b'R', 0x08], // b: R (reload / light melee), Backspace (back)
    [0x20, 0],    // x: Space (jump / climb / dodge)
    [b'F', 0],    // y: F (enter / exit vehicle)
    [0x26, 0x04], // up: Up arrow, Middle mouse (phone)
    [0x28, 0],    // down: Down arrow (Left Alt long-hold triggers character wheel)
    [0x25, b'G'], // left: Left arrow, G (quick grenade / detonate)
    [0x27, b'E'], // right: Right arrow, E (context interact / accessory)
    [0x09, 0],    // lb: Tab (weapon wheel + wheel accumulator)
    [b'Q', 0],    // rb: Q (cover)
    [0x11, 0],    // ls: Ctrl (stealth / crouch)
    [b'C', 0],    // rs: C (look behind)
    [0x02, 0],    // lt: Right mouse (aim / lock-on)
    [0x01, 0],    // rt: Left mouse (fire / heavy melee)
    [b'W', 0],    // move_up
    [b'S', 0],    // move_down
    [b'A', 0],    // move_left
    [b'D', 0],    // move_right
    [b'I', 0],    // look_up (keyboard fallback)
    [b'K', 0],    // look_down
    [b'J', 0],    // look_left
    [b'L', 0],    // look_right
];

/// GTA V PC default Driving key table (indices match [`FUNCTIONS`]).
const GTA5_DRIVING_KEYS: [[u8; 2]; 24] = [
    [0x1B, b'P'], // menu: Esc, P
    [b'V', 0],    // view: V (camera)
    [0x0D, 0],    // a: Enter (Space added if handbrake_a=true)
    [b'R', 0x08], // b: R (cinematic cam), Backspace (back)
    [0x09, 0],    // x: Tab (cycle vehicle weapon)
    [b'F', 0],    // y: F (exit vehicle)
    [0x26, 0x04], // up: Up arrow, Middle mouse (phone)
    [0x28, 0],    // down: Down arrow
    [0x25, b'Q'], // left: Left arrow, Q (radio wheel)
    [0x27, b'H'], // right: Right arrow, H (headlights / convertible)
    [0x02, 0x01], // lb: RMB aim / LMB drive-by fire
    [0x20, 0],    // rb: Space handbrake (or LMB drive-by fire when handbrake_a=true)
    [b'E', 0],    // ls: E (horn)
    [b'C', 0],    // rs: C (look behind)
    [b'S', 0],    // lt: S (brake / reverse)
    [b'W', 0],    // rt: W (accelerate)
    [0x10, 0],    // move_up: Shift (lean forward / pitch down)
    [0x11, 0],    // move_down: Ctrl (lean back / wheelie)
    [b'A', 0],    // move_left: A (steer left, ramped)
    [b'D', 0],    // move_right: D (steer right, ramped)
    [b'I', 0],    // look_up
    [b'K', 0],    // look_down
    [b'J', 0],    // look_left
    [b'L', 0],    // look_right
];

/// GTA V PC default Flying key table (indices match [`FUNCTIONS`]).
const GTA5_FLYING_KEYS: [[u8; 2]; 24] = [
    [0x1B, b'P'], // menu
    [b'V', 0],    // view
    [0x20, 0x0D], // a: Space (fire weapons), Enter
    [b'R', 0x08], // b: cinematic cam / back
    [0x09, 0],    // x: Tab (cycle aircraft weapons)
    [b'F', 0],    // y: F (exit / bail out)
    [0x26, 0x04], // up: phone
    [0x28, 0],    // down
    [0x25, b'Q'], // left: radio / countermeasures
    [0x27, b'H'], // right: headlights / landing lights
    [b'A', 0],    // lb: A (yaw left)
    [b'D', 0],    // rb: D (yaw right)
    [b'G', 0],    // ls: G (landing gear)
    [b'C', 0],    // rs: C (look behind)
    [b'S', 0],    // lt: S (throttle down)
    [b'W', 0],    // rt: W (throttle up)
    [0x68, 0],    // move_up: Numpad 8 (pitch forward/down)
    [0x65, 0],    // move_down: Numpad 5 (pitch back/up)
    [0x64, 0],    // move_left: Numpad 4 (roll left)
    [0x66, 0],    // move_right: Numpad 6 (roll right)
    [b'I', 0],    // look_up
    [b'K', 0],    // look_down
    [b'J', 0],    // look_left
    [b'L', 0],    // look_right
];

/// The keyboard and mouse controls (`VICTORY_CONTROLS_FILE`, written by the
/// launcher; read again when it changes): keys per pad function, and the
/// mouse moving the right stick.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Controls {
    pub(crate) preset: Preset,
    keys: [[u8; 2]; 24],
    driving_keys: [[u8; 2]; 24],
    flying_keys: [[u8; 2]; 24],
    /// The mouse turns the camera (the right stick), and the cursor is
    /// hidden and kept in the window while the title is in front.
    pub(crate) mouse: bool,
    /// Mouse counts a second that push the stick all the way, at 1.0: 1200.
    sensitivity: f32,
    /// Vertical sensitivity multiplier relative to horizontal.
    sens_y_ratio: f32,
    /// Sensitivity multiplier while aiming (LT held).
    ads_scale: f32,
    /// Nonlinear response curve exponent (1.0 = legacy linear, ~1.45 = fine micro-aim + fast turn).
    mouse_curve: f32,
    invert_y: bool,
    /// The least deflection the stick is given when the mouse moves at all:
    /// a title ignores small ones (its own dead zone).
    deadzone: f32,
    /// Mouse displacement multiplier while a radial wheel is held open.
    wheel_sens: f32,
    /// Automatically toggle OnFoot <-> Driving on pressing the enter/exit key (`F`).
    mode_auto_f: bool,
    /// Use `A` instead of `RB` as the driving handbrake (`Space`) and move drive-by fire to `RB`.
    handbrake_a: bool,
    /// When > 0, holding Shift pulses `A` every N ms for tap-to-sprint console configs (0 = hold A).
    sprint_turbo_ms: u32,
    /// Driving steering ramp-up time (ms) from 0 to full lock.
    steer_ramp_ms: f32,
    /// Driving steering return-to-center time (ms).
    steer_return_ms: f32,
    /// Driving throttle/brake ramp-up time (ms).
    throttle_ramp_ms: f32,
    /// Left-stick scale when holding the walk modifier on foot.
    walk_scale: f32,
    /// Enable mouse scroll wheel bindings (zoom while aiming, cycle weapons otherwise).
    scroll_mode: bool,
    /// Allow holding LMB in Flying mode to steer pitch/roll with the mouse.
    mouse_flight: bool,
    /// Extended GTA V special bindings (virtual keys, 0 = disabled).
    special_ability_vk: u8,
    interaction_menu_vk: u8,
    walk_mod_vk: u8,
    weapon_wheel_vk: u8,
    char_wheel_vk: u8,
    radio_wheel_vk: u8,
    mode_onfoot_vk: u8,
    mode_driving_vk: u8,
    mode_flying_vk: u8,
    cursor_toggle_vk: u8,
}

impl Default for Controls {
    fn default() -> Self {
        Controls {
            preset: Preset::Legacy,
            keys: FUNCTIONS.map(|(_, _, keys)| keys),
            driving_keys: GTA5_DRIVING_KEYS,
            flying_keys: GTA5_FLYING_KEYS,
            mouse: true,
            sensitivity: 1.0,
            sens_y_ratio: 1.0,
            ads_scale: 1.0,
            mouse_curve: 1.0,
            invert_y: false,
            deadzone: 0.2,
            wheel_sens: 1.0,
            mode_auto_f: false,
            handbrake_a: false,
            sprint_turbo_ms: 0,
            steer_ramp_ms: 0.0,
            steer_return_ms: 0.0,
            throttle_ramp_ms: 0.0,
            walk_scale: 0.45,
            scroll_mode: false,
            mouse_flight: false,
            special_ability_vk: 0,
            interaction_menu_vk: 0,
            walk_mod_vk: 0,
            weapon_wheel_vk: 0,
            char_wheel_vk: 0,
            radio_wheel_vk: 0,
            mode_onfoot_vk: 0,
            mode_driving_vk: 0,
            mode_flying_vk: 0,
            cursor_toggle_vk: 0xA5, // Right Alt
        }
    }
}

impl Controls {
    /// Complete GTA V PC keyboard & mouse preset.
    pub(crate) fn gta5_default() -> Self {
        Controls {
            preset: Preset::Gta5,
            keys: GTA5_ONFOOT_KEYS,
            driving_keys: GTA5_DRIVING_KEYS,
            flying_keys: GTA5_FLYING_KEYS,
            mouse: true,
            sensitivity: 1.0,
            sens_y_ratio: 0.85,
            ads_scale: 0.55,
            mouse_curve: 1.45,
            invert_y: false,
            deadzone: 0.18,
            wheel_sens: 1.0,
            mode_auto_f: true,
            handbrake_a: false,
            sprint_turbo_ms: 0,
            steer_ramp_ms: 120.0,
            steer_return_ms: 70.0,
            throttle_ramp_ms: 80.0,
            walk_scale: 0.45,
            scroll_mode: true,
            mouse_flight: true,
            special_ability_vk: 0x14, // Caps Lock -> LS + RS
            interaction_menu_vk: b'M', // M -> long-hold View (650 ms)
            walk_mod_vk: b'Z',         // Z -> slow walk (0.45 stick scale)
            weapon_wheel_vk: 0x09,     // Tab -> LB + radial wheel stick
            char_wheel_vk: 0xA4,       // Left Alt -> long-hold D-Pad Down + radial wheel stick
            radio_wheel_vk: b'Q',      // Q (driving) -> D-Pad Left + radial wheel stick
            mode_onfoot_vk: 0x74,      // F5
            mode_driving_vk: 0x75,     // F6
            mode_flying_vk: 0x76,      // F7
            cursor_toggle_vk: 0xA5,    // Right Alt
        }
    }

    pub(crate) fn cursor_toggle_vk(&self) -> u8 {
        self.cursor_toggle_vk
    }

    fn apply_handbrake_layout(&mut self) {
        if self.preset != Preset::Gta5 {
            return;
        }
        // Index 2 = a, 10 = lb, 11 = rb.
        if self.handbrake_a {
            self.driving_keys[2] = [0x20, 0x0D]; // Space = A handbrake
            self.driving_keys[10] = [0x02, 0];   // RMB = LB drive-by aim
            self.driving_keys[11] = [0x01, 0];   // LMB = RB drive-by fire
        }
    }

    /// Parses legacy and extended GTA V `controls.txt` directives.
    /// Lines: `<function> <hex> [<hex>]`, `driving.<function> ...`, `flying.<function> ...`,
    /// `preset gta5|legacy`, `mouse 0|1`, `sensitivity <x>`, `sens_y <x>`, `ads_scale <x>`,
    /// `mouse_curve <x>`, `invert_y 0|1`, `deadzone <x>`, `wheel_sens <x>`, `mode_auto_f 0|1`,
    /// `handbrake rb|a`, `sprint_turbo_ms <n>`, `steer_ramp_ms <x>`, `steer_return_ms <x>`,
    /// `throttle_ramp_ms <x>`, `walk_scale <x>`, `scroll_mode 0|1`, `mouse_flight 0|1`,
    /// and extended virtual-key bindings.
    fn parse(text: &str) -> Controls {
        // Pre-scan for `preset` so explicit overrides always win regardless of line order.
        let mut preset = Preset::Legacy;
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let mut words = trimmed.split_whitespace();
            if words.next() == Some("preset") && let Some(val) = words.next() {
                if val.eq_ignore_ascii_case("gta5") {
                    preset = Preset::Gta5;
                } else if val.eq_ignore_ascii_case("legacy") {
                    preset = Preset::Legacy;
                }
            }
        }
        let mut c = match preset {
            Preset::Gta5 => Controls::gta5_default(),
            Preset::Legacy => Controls::default(),
        };
        let mut explicit_driving_rb_or_a = false;
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let mut words = trimmed.split_whitespace();
            let Some(name) = words.next() else { continue };
            let number = |w: Option<&str>| w.and_then(|v| v.parse::<f32>().ok()).filter(|v| v.is_finite());
            let hex_vk = |w: Option<&str>| w.and_then(|v| u8::from_str_radix(v, 16).ok());
            match name {
                "preset" => {}
                "mouse" => c.mouse = words.next() != Some("0"),
                "invert_y" => c.invert_y = words.next() == Some("1"),
                "sensitivity" => c.sensitivity = number(words.next()).map_or(c.sensitivity, |v| v.clamp(0.05, 20.0)),
                "sens_y" => c.sens_y_ratio = number(words.next()).map_or(c.sens_y_ratio, |v| v.clamp(0.1, 4.0)),
                "ads_scale" => c.ads_scale = number(words.next()).map_or(c.ads_scale, |v| v.clamp(0.1, 2.0)),
                "mouse_curve" => c.mouse_curve = number(words.next()).map_or(c.mouse_curve, |v| v.clamp(0.5, 3.0)),
                "deadzone" => c.deadzone = number(words.next()).map_or(c.deadzone, |v| v.clamp(0.0, 0.9)),
                "wheel_sens" => c.wheel_sens = number(words.next()).map_or(c.wheel_sens, |v| v.clamp(0.1, 10.0)),
                "mode_auto_f" => c.mode_auto_f = words.next() != Some("0"),
                "handbrake" => c.handbrake_a = words.next().is_some_and(|w| w.eq_ignore_ascii_case("a")),
                "sprint_turbo_ms" => {
                    if let Some(ms) = words.next().and_then(|v| v.parse::<u32>().ok()) {
                        c.sprint_turbo_ms = ms.min(500);
                    }
                }
                "steer_ramp_ms" => c.steer_ramp_ms = number(words.next()).map_or(c.steer_ramp_ms, |v| v.clamp(0.0, 1000.0)),
                "steer_return_ms" => c.steer_return_ms = number(words.next()).map_or(c.steer_return_ms, |v| v.clamp(0.0, 1000.0)),
                "throttle_ramp_ms" => c.throttle_ramp_ms = number(words.next()).map_or(c.throttle_ramp_ms, |v| v.clamp(0.0, 1000.0)),
                "walk_scale" => c.walk_scale = number(words.next()).map_or(c.walk_scale, |v| v.clamp(0.15, 1.0)),
                "scroll_mode" => c.scroll_mode = words.next() != Some("0"),
                "mouse_flight" => c.mouse_flight = words.next() != Some("0"),
                "special_ability" => c.special_ability_vk = hex_vk(words.next()).unwrap_or(0),
                "interaction_menu" => c.interaction_menu_vk = hex_vk(words.next()).unwrap_or(0),
                "walk_mod" => c.walk_mod_vk = hex_vk(words.next()).unwrap_or(0),
                "weapon_wheel" => c.weapon_wheel_vk = hex_vk(words.next()).unwrap_or(0),
                "char_wheel" => c.char_wheel_vk = hex_vk(words.next()).unwrap_or(0),
                "radio_wheel" => c.radio_wheel_vk = hex_vk(words.next()).unwrap_or(0),
                "mode_onfoot" => c.mode_onfoot_vk = hex_vk(words.next()).unwrap_or(0),
                "mode_driving" => c.mode_driving_vk = hex_vk(words.next()).unwrap_or(0),
                "mode_flying" => c.mode_flying_vk = hex_vk(words.next()).unwrap_or(0),
                "cursor_toggle" => c.cursor_toggle_vk = hex_vk(words.next()).unwrap_or(0),
                _ => {
                    let (target, func_name) = if let Some(rest) = name.strip_prefix("driving.") {
                        if matches!(rest, "a" | "rb" | "lb") {
                            explicit_driving_rb_or_a = true;
                        }
                        (&mut c.driving_keys, rest)
                    } else if let Some(rest) = name.strip_prefix("flying.") {
                        (&mut c.flying_keys, rest)
                    } else if let Some(rest) = name.strip_prefix("onfoot.") {
                        (&mut c.keys, rest)
                    } else {
                        (&mut c.keys, name)
                    };
                    if let Some(i) = FUNCTIONS.iter().position(|(n, ..)| *n == func_name) {
                        let mut keys = [0u8; 2];
                        for (key, word) in keys.iter_mut().zip(words) {
                            *key = u8::from_str_radix(word, 16).unwrap_or(0);
                        }
                        target[i] = keys;
                    }
                }
            }
        }
        if !explicit_driving_rb_or_a {
            c.apply_handbrake_layout();
        }
        c
    }
}

/// The controls in effect: the file's, looked at again every half second.
pub(crate) fn controls() -> Controls {
    struct Read {
        looked: Option<Instant>,
        stamp: Option<std::time::SystemTime>,
        controls: Controls,
    }
    static READ: LazyLock<Mutex<Read>> = LazyLock::new(|| {
        Mutex::new(Read {
            looked: None,
            stamp: None,
            controls: Controls::default(),
        })
    });
    let mut read = lock(&READ);
    if read.looked.is_none_or(|t| t.elapsed() >= Duration::from_millis(500)) {
        let first = read.looked.is_none();
        read.looked = Some(Instant::now());
        let path = std::env::var_os("VICTORY_CONTROLS_FILE");
        let stamp = path.as_ref().and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
        if first || stamp != read.stamp {
            read.stamp = stamp;
            read.controls = match path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()) {
                Some(text) => Controls::parse(&text),
                None => {
                    if std::env::var("VICTORY_CONTROLS_PRESET")
                        .ok()
                        .is_some_and(|v| v.trim().eq_ignore_ascii_case("gta5"))
                    {
                        Controls::gta5_default()
                    } else {
                        Controls::default()
                    }
                }
            };
            if !first {
                tracing::info!(preset = ?read.controls.preset, "controls read again from VICTORY_CONTROLS_FILE");
            }
        }
    }
    read.controls.clone()
}

/// The mouse as the stand-in pad sees it: buttons held, legacy right-stick
/// vector, plus raw displacement/velocity/wheel deltas for the GTA V state machine.
#[derive(Clone, Debug, Default, PartialEq)]
struct Mouse {
    buttons: Vec<u8>,
    x: f32,
    y: f32,
    dx: i32,
    dy: i32,
    vx: f32,
    vy: f32,
    wheel: i32,
    dt: f32,
}

/// Mouse movement the title's window was told of since the last poll
/// (raw input, `lifecycle`).
static MOUSE_MOVED: [AtomicI32; 2] = [const { AtomicI32::new(0) }; 2];
/// Mouse wheel delta accumulated from `WM_MOUSEWHEEL` (`lifecycle`).
static MOUSE_WHEEL: AtomicI32 = AtomicI32::new(0);

pub(crate) fn mouse_moved(dx: i32, dy: i32) {
    MOUSE_MOVED[0].fetch_add(dx, Ordering::Relaxed);
    MOUSE_MOVED[1].fetch_add(dy, Ordering::Relaxed);
}

pub(crate) fn mouse_wheeled(delta: i32) {
    MOUSE_WHEEL.fetch_add(delta, Ordering::Relaxed);
}

/// Mouse velocity (counts a second, smoothed over about 25 ms) to a stick:
/// at least `deadzone` when it moves at all, all the way at 1200 counts a
/// second times `sensitivity`, shaped by `mouse_curve` and optional `scale`.
fn mouse_stick_scaled(vx: f32, vy: f32, c: &Controls, scale: f32) -> (f32, f32) {
    let sx = vx * scale;
    let sy = vy * c.sens_y_ratio * scale;
    let speed = sx.hypot(sy);
    let push = speed * c.sensitivity / 1200.0;
    if push < 0.01 {
        return (0.0, 0.0);
    }
    let shaped = push.min(1.0).powf(c.mouse_curve);
    let m = c.deadzone + (1.0 - c.deadzone) * shaped;
    let flip = if c.invert_y { 1.0 } else { -1.0 };
    (m * sx / speed, flip * m * sy / speed)
}

fn mouse_stick(vx: f32, vy: f32, c: &Controls) -> (f32, f32) {
    mouse_stick_scaled(vx, vy, c, 1.0)
}

fn key_is_down(keys: &[KeyState], mouse: &Mouse, vk: u8) -> bool {
    let has = |code: u8| keys.iter().any(|k| k.virtual_key == code);
    match vk {
        0 => false,
        0x01..=0x06 => mouse.buttons.contains(&vk),
        0x10 => has(0xA0) || has(0xA1),
        0x11 => has(0xA2) || has(0xA3),
        0x12 => has(0xA4) || has(0xA5),
        _ => has(vk),
    }
}

fn eval_table(keys: &[KeyState], mouse: &Mouse, table: &[[u8; 2]; 24]) -> PadState {
    let mut pad = PadState::default();
    for (i, (_, does, _)) in FUNCTIONS.iter().enumerate() {
        if !table[i].iter().any(|&vk| key_is_down(keys, mouse, vk)) {
            continue;
        }
        match *does {
            Does::Button(bit) => pad.buttons |= bit,
            Does::LeftTrigger => pad.left_trigger = 1.0,
            Does::RightTrigger => pad.right_trigger = 1.0,
            Does::Left(x, y) => {
                pad.left_x += f32::from(x);
                pad.left_y += f32::from(y);
            }
            Does::Right(x, y) => {
                pad.right_x += f32::from(x);
                pad.right_y += f32::from(y);
            }
        }
    }
    let clamp = |v: f32| v.clamp(-1.0, 1.0);
    (pad.left_x, pad.left_y) = (clamp(pad.left_x), clamp(pad.left_y));
    (pad.right_x, pad.right_y) = (clamp(pad.right_x), clamp(pad.right_y));
    pad
}

fn fallback_with(keys: &[KeyState], mouse: &Mouse, c: &Controls) -> PadState {
    let mut pad = eval_table(keys, mouse, &c.keys);
    // The mouse's stick where it is pushed further than the keys'.
    if mouse.x.hypot(mouse.y) > pad.right_x.hypot(pad.right_y) {
        (pad.right_x, pad.right_y) = (mouse.x, mouse.y);
    }
    pad
}

/// Optional safe runtime memory probe configured via
/// `VICTORY_INPUT_STATE_ADDR=<hex>[:<drive_mask>:<fly_mask>[:<menu_mask>]]`.
#[cfg(windows)]
fn poll_memory_context_probe() -> Option<InputMode> {
    struct Spec {
        addr: usize,
        drive_mask: u32,
        fly_mask: u32,
    }
    static SPEC: LazyLock<Option<Spec>> = LazyLock::new(|| {
        let raw = std::env::var("VICTORY_INPUT_STATE_ADDR").ok()?;
        let mut parts = raw.trim().split(':');
        let parse_hex = |s: &str| {
            let t = s.trim();
            let c = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
            u64::from_str_radix(c, 16).ok()
        };
        let addr = usize::try_from(parse_hex(parts.next()?)?).ok()?;
        if addr == 0 {
            return None;
        }
        let drive_mask = parts.next().and_then(parse_hex).map_or(0x1, |v| v as u32);
        let fly_mask = parts.next().and_then(parse_hex).map_or(0x2, |v| v as u32);
        Some(Spec { addr, drive_mask, fly_mask })
    });
    let spec = SPEC.as_ref()?;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
        PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, VirtualQuery,
    };
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: VirtualQuery validates that the address is committed and readable before reading.
    let ok = unsafe {
        VirtualQuery(
            spec.addr as *const c_void,
            &mut mbi,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if ok == 0 || mbi.State != MEM_COMMIT {
        return None;
    }
    let prot = mbi.Protect;
    let readable = matches!(
        prot & 0xFF,
        PAGE_READONLY | PAGE_READWRITE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE
    ) && (prot & (PAGE_GUARD | PAGE_NOACCESS)) == 0;
    if !readable {
        return None;
    }
    // SAFETY: verified committed & readable page; unaligned u32 read avoids alignment UB.
    let flags = unsafe { std::ptr::read_unaligned(spec.addr as *const u32) };
    if spec.fly_mask != 0 && (flags & spec.fly_mask) != 0 {
        Some(InputMode::Flying)
    } else if spec.drive_mask != 0 && (flags & spec.drive_mask) != 0 {
        Some(InputMode::Driving)
    } else {
        Some(InputMode::OnFoot)
    }
}

#[cfg(not(windows))]
fn poll_memory_context_probe() -> Option<InputMode> {
    None
}

/// Stateful GTA V keyboard & mouse translator supporting OnFoot / Driving /
/// Flying contexts, radial wheel stick accumulation, steering/throttle ramps,
/// chords, long-press macros, and discrete scroll-wheel pulses.
#[derive(Default)]
struct InputMachine {
    mode: InputMode,
    /// Previous pressed states for edge detection: `[enter_exit, onfoot, driving, flying, interact_menu]`.
    prev_edges: [bool; 5],
    /// Timestamp (us) when auto-F last toggled modes (400 ms debounce).
    last_auto_f_us: u64,
    /// Timestamp (us) when `char_wheel_vk` (Left Alt) was first held.
    char_wheel_since_us: Option<u64>,
    /// Active hold-macro deadline (us) for `M` -> long-hold View (650 ms).
    interaction_hold_until_us: u64,
    /// Radial wheel accumulated virtual right-stick position (unit disk, does not snap back while held).
    wheel_active: bool,
    wheel_x: f32,
    wheel_y: f32,
    wheel_release_grace: u8,
    /// Smooth steering and trigger ramp state for Driving mode.
    steer_val: f32,
    throttle_val: f32,
    brake_val: f32,
    /// Mouse-flight virtual stick state while holding LMB in Flying mode.
    flight_x: f32,
    flight_y: f32,
    /// Pending scroll wheel pulses: `(button_bit, expire_at_us)`.
    pulse_button: u32,
    pulse_until_us: u64,
    wheel_accum: i32,
    /// Last published status `(mode, cursor_free)` to avoid redundant file writes.
    last_published: Option<(InputMode, bool)>,
}

impl InputMachine {
    fn publish_status(&mut self, mode: InputMode, free: bool) {
        ACTIVE_MODE.store(mode.to_u8(), Ordering::Relaxed);
        if self.last_published == Some((mode, free)) {
            return;
        }
        self.last_published = Some((mode, free));
        #[cfg(not(test))]
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let dir = std::path::PathBuf::from(local).join("victory");
            let _ = std::fs::create_dir_all(&dir);
            let state = if free { "free" } else { "locked" };
            let _ = std::fs::write(dir.join("input-mode.txt"), format!("{}|{}\n", mode.label(), state));
        }
    }

    fn advance_ramp(cur: f32, target: f32, dt_ms: f32, up_ms: f32, return_ms: f32) -> f32 {
        if target.abs() < 0.01 {
            if return_ms <= 1.0 {
                return 0.0;
            }
            let step = dt_ms / return_ms;
            if cur > 0.0 {
                (cur - step).max(0.0)
            } else {
                (cur + step).min(0.0)
            }
        } else {
            // Instant counter-steer zero-crossing so reversing turn direction feels crisp.
            let base = if cur * target < 0.0 { 0.0 } else { cur };
            if up_ms <= 1.0 {
                return target;
            }
            let step = dt_ms / up_ms;
            if target > base {
                (base + step).min(target)
            } else {
                (base - step).max(target)
            }
        }
    }

    fn evaluate(&mut self, keys: &[KeyState], mouse: &Mouse, c: &Controls, now_us: u64) -> PadState {
        if c.preset == Preset::Legacy {
            self.publish_status(InputMode::OnFoot, cursor_free());
            return fallback_with(keys, mouse, c);
        }

        // 1. Resolve active context mode (external auto probe > manual F5/F6/F7 > auto-F toggle).
        let auto_external = InputMode::from_u8(AUTO_MODE.load(Ordering::Relaxed))
            .or_else(poll_memory_context_probe);
        if let Some(m) = auto_external {
            self.mode = m;
        } else {
            let onfoot_down = key_is_down(keys, mouse, c.mode_onfoot_vk);
            let driving_down = key_is_down(keys, mouse, c.mode_driving_vk);
            let flying_down = key_is_down(keys, mouse, c.mode_flying_vk);
            // Index 5 in FUNCTIONS is `y` (enter / exit vehicle, default `F`).
            let f_down = c.keys[5].iter().any(|&vk| key_is_down(keys, mouse, vk));

            if onfoot_down && !self.prev_edges[1] {
                self.mode = InputMode::OnFoot;
            } else if driving_down && !self.prev_edges[2] {
                self.mode = InputMode::Driving;
            } else if flying_down && !self.prev_edges[3] {
                self.mode = InputMode::Flying;
            } else if c.mode_auto_f && f_down && !self.prev_edges[0] && now_us.saturating_sub(self.last_auto_f_us) >= 400_000 {
                self.mode = match self.mode {
                    InputMode::OnFoot => InputMode::Driving,
                    InputMode::Driving | InputMode::Flying => InputMode::OnFoot,
                };
                self.last_auto_f_us = now_us;
                self.steer_val = 0.0;
                self.throttle_val = 0.0;
                self.brake_val = 0.0;
            }
            self.prev_edges[0] = f_down;
            self.prev_edges[1] = onfoot_down;
            self.prev_edges[2] = driving_down;
            self.prev_edges[3] = flying_down;
        }
        self.publish_status(self.mode, cursor_free());

        // 2. Evaluate base mode key table.
        let table = match self.mode {
            InputMode::OnFoot => &c.keys,
            InputMode::Driving => &c.driving_keys,
            InputMode::Flying => &c.flying_keys,
        };
        let mut pad = eval_table(keys, mouse, table);
        let dt_ms = (if mouse.dt > 0.0 { mouse.dt } else { 0.008 }) * 1000.0;

        // 3. Driving smooth ramps & On-Foot walk/sprint enhancements.
        match self.mode {
            InputMode::OnFoot => {
                self.steer_val = 0.0;
                self.throttle_val = 0.0;
                self.brake_val = 0.0;
                if key_is_down(keys, mouse, c.walk_mod_vk) {
                    pad.left_x *= c.walk_scale;
                    pad.left_y *= c.walk_scale;
                }
                // Optional tap-to-sprint turbo while holding Shift (`a` primary slot 0x10).
                if c.sprint_turbo_ms > 0
                    && key_is_down(keys, mouse, 0x10)
                    && !key_is_down(keys, mouse, 0x0D)
                {
                    let period_us = u64::from(c.sprint_turbo_ms.max(40)) * 1000;
                    let on_half = (now_us % period_us) < (period_us / 2);
                    if on_half {
                        pad.buttons |= A;
                    } else {
                        pad.buttons &= !A;
                    }
                }
            }
            InputMode::Driving => {
                self.steer_val = Self::advance_ramp(
                    self.steer_val,
                    pad.left_x,
                    dt_ms,
                    c.steer_ramp_ms,
                    c.steer_return_ms,
                );
                self.throttle_val = Self::advance_ramp(
                    self.throttle_val,
                    pad.right_trigger,
                    dt_ms,
                    c.throttle_ramp_ms,
                    20.0,
                );
                self.brake_val = Self::advance_ramp(
                    self.brake_val,
                    pad.left_trigger,
                    dt_ms,
                    c.throttle_ramp_ms,
                    20.0,
                );
                pad.left_x = self.steer_val;
                pad.right_trigger = self.throttle_val;
                pad.left_trigger = self.brake_val;
            }
            InputMode::Flying => {
                if c.mouse_flight && mouse.buttons.contains(&0x01) {
                    let gain = c.sensitivity / 260.0;
                    self.flight_x = (self.flight_x + mouse.dx as f32 * gain).clamp(-1.0, 1.0);
                    self.flight_y = (self.flight_y - mouse.dy as f32 * gain).clamp(-1.0, 1.0);
                    if self.flight_x.hypot(self.flight_y) > pad.left_x.hypot(pad.left_y) {
                        pad.left_x = self.flight_x;
                        pad.left_y = self.flight_y;
                    }
                } else {
                    self.flight_x = 0.0;
                    self.flight_y = 0.0;
                }
            }
        }

        // 4. Special ability chord (Caps Lock -> LS + RS).
        if key_is_down(keys, mouse, c.special_ability_vk) {
            pad.buttons |= LEFT_STICK | RIGHT_STICK;
        }

        // 5. Interaction menu long-press macro (M -> hold View for 650 ms).
        let interact_down = key_is_down(keys, mouse, c.interaction_menu_vk);
        if interact_down && !self.prev_edges[4] {
            self.interaction_hold_until_us = now_us.saturating_add(650_000);
        }
        self.prev_edges[4] = interact_down;
        if now_us < self.interaction_hold_until_us {
            pad.buttons |= VIEW;
        }

        // 6. Character wheel long-hold detection (Left Alt held > 180 ms -> D-Pad Down).
        let char_wheel_down = key_is_down(keys, mouse, c.char_wheel_vk);
        let mut char_wheel_open = false;
        if char_wheel_down {
            let since = *self.char_wheel_since_us.get_or_insert(now_us);
            if now_us.saturating_sub(since) >= 180_000 {
                pad.buttons |= DOWN;
                char_wheel_open = true;
            }
        } else {
            self.char_wheel_since_us = None;
        }

        // 7. Radial wheel stick accumulator (weapon wheel Tab, character wheel Alt, driving radio Q).
        let weapon_wheel_open = self.mode == InputMode::OnFoot && key_is_down(keys, mouse, c.weapon_wheel_vk);
        let radio_wheel_open = self.mode == InputMode::Driving && key_is_down(keys, mouse, c.radio_wheel_vk);
        let any_wheel_open = weapon_wheel_open || char_wheel_open || radio_wheel_open;

        if any_wheel_open {
            if !self.wheel_active {
                self.wheel_active = true;
                self.wheel_x = 0.0;
                self.wheel_y = 0.0;
            }
            self.wheel_release_grace = 2;
            let gain = c.wheel_sens * c.sensitivity / 220.0;
            self.wheel_x += mouse.dx as f32 * gain;
            let flip = if c.invert_y { 1.0 } else { -1.0 };
            self.wheel_y += flip * mouse.dy as f32 * gain;
            let mag = self.wheel_x.hypot(self.wheel_y);
            if mag > 1.0 {
                self.wheel_x /= mag;
                self.wheel_y /= mag;
            }
            pad.right_x = self.wheel_x;
            pad.right_y = self.wheel_y;
        } else if self.wheel_release_grace > 0 {
            // Keep final sector held briefly on release so the game registers the chosen slice.
            self.wheel_release_grace -= 1;
            pad.right_x = self.wheel_x;
            pad.right_y = self.wheel_y;
            if self.wheel_release_grace == 0 {
                self.wheel_active = false;
                self.wheel_x = 0.0;
                self.wheel_y = 0.0;
            }
        } else {
            self.wheel_active = false;
            // Regular camera look with nonlinear curve + ADS scaling.
            let is_aiming = self.mode == InputMode::OnFoot && pad.left_trigger > 0.5;
            let scale = if is_aiming { c.ads_scale } else { 1.0 };
            let (mx, my) = if mouse.vx != 0.0 || mouse.vy != 0.0 {
                mouse_stick_scaled(mouse.vx, mouse.vy, c, scale)
            } else {
                (mouse.x * scale, mouse.y * scale)
            };
            if mx.hypot(my) > pad.right_x.hypot(pad.right_y) {
                pad.right_x = mx;
                pad.right_y = my;
            }
        }

        // 8. Discrete mouse scroll-wheel pulse generator (45 ms pulse per detent).
        if c.scroll_mode {
            self.wheel_accum += mouse.wheel;
            if self.wheel_accum.abs() >= 120 {
                let up = self.wheel_accum > 0;
                self.wheel_accum %= 120;
                let aiming = self.mode == InputMode::OnFoot && pad.left_trigger > 0.5;
                self.pulse_button = if aiming {
                    if up { UP } else { DOWN }
                } else if self.mode == InputMode::Driving || self.mode == InputMode::Flying {
                    X
                } else if up {
                    LEFT
                } else {
                    RIGHT
                };
                self.pulse_until_us = now_us.saturating_add(45_000);
            }
            if now_us < self.pulse_until_us {
                pad.buttons |= self.pulse_button;
            }
        }

        pad
    }
}

/// Two pads as one: buttons of both, and of each axis and trigger the one
/// pushed further.
fn merged(a: PadState, b: PadState) -> PadState {
    let further = |x: f32, y: f32| if y.abs() > x.abs() { y } else { x };
    PadState {
        buttons: a.buttons | b.buttons,
        left_trigger: further(a.left_trigger, b.left_trigger),
        right_trigger: further(a.right_trigger, b.right_trigger),
        left_x: further(a.left_x, b.left_x),
        left_y: further(a.left_y, b.left_y),
        right_x: further(a.right_x, b.right_x),
        right_y: further(a.right_y, b.right_y),
    }
}

/// Whether the title sees one pad that is always there, fed by the keyboard
/// and by every host pad (on by default; `VICTORY_ONE_PAD=0` shows each host
/// pad as a device of its own, and the stand-in only while there is none).
/// The title keeps to the pad it started with: with the stand-in taken away
/// when a pad was switched on, it showed its controller-disconnected screen
/// until the pad was off again. It also keeps a pad the host lists twice (its
/// own slot and a remapper's) from being two players.
fn one_pad() -> bool {
    std::env::var_os("VICTORY_ONE_PAD").is_none_or(|v| v != "0")
}

#[repr(C)]
struct Table<const N: usize>([*const (); N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Table<N> {}

/// The input object; one per hub.
#[repr(C)]
pub struct Object {
    vtable: &'static Table<22>,
    hub: *const Hub,
}

#[repr(C)]
pub struct Device {
    vtable: &'static Table<21>,
    hub: *const Hub,
    index: usize,
    info: DeviceInfo,
}

/// What a device says about itself. The title reads `id` (+0x20); the rest
/// follows the public layout and is zero where we have nothing to say.
#[repr(C)]
#[derive(Default)]
#[allow(dead_code)] // read by title code
struct DeviceInfo {
    size: u32,
    vendor: u16,
    product: u16,
    revision: u16,
    interface: u8,
    collection: u8,
    usage: [u16; 2],
    versions: [u16; 8],
    id: [u8; 32],
    root_id: [u8; 32],
    family: i32,
    capabilities: u32,
    supported_input: u32,
    rumble_motors: u32,
    /// Counts and optional detail pointers.
    rest: [u64; 26],
}

const _: () = assert!(std::mem::offset_of!(DeviceInfo, id) == 0x20);

fn kind(index: usize) -> u32 {
    if index == KEYBOARD {
        KEYBOARD_KIND
    } else {
        GAMEPAD_KIND
    }
}

impl Device {
    fn new(index: usize) -> Device {
        let mut id = [0; 32];
        id[..7].copy_from_slice(b"victory");
        id[31] = index as u8 + 1;
        let info = DeviceInfo {
            size: size_of::<DeviceInfo>() as u32,
            id,
            root_id: id,
            supported_input: kind(index),
            // Low and high frequency.
            rumble_motors: if index <= FALLBACK { 0x3 } else { 0 },
            ..Default::default()
        };
        Device {
            vtable: &DEVICE,
            hub: std::ptr::null(),
            index,
            info,
        }
    }

    fn hub(&self) -> &'static Hub {
        // SAFETY: set by `Hub::new`; hubs are never freed.
        unsafe { &*self.hub }
    }
}

#[derive(PartialEq)]
enum Value {
    Pad(PadState),
    Keys(Vec<KeyState>),
}

#[repr(C)]
pub struct Reading {
    vtable: &'static Table<25>,
    refs: AtomicU32,
    device: *const Device,
    sequence: u64,
    timestamp: u64,
    value: Value,
}

impl Reading {
    fn kind(&self) -> u32 {
        match self.value {
            Value::Pad(_) => GAMEPAD_KIND,
            Value::Keys(_) => KEYBOARD_KIND,
        }
    }
}

/// A counted reference to a reading.
struct Ref(NonNull<Reading>);

impl Ref {
    fn new(reading: Reading) -> Ref {
        Ref(NonNull::from(Box::leak(Box::new(reading))))
    }

    /// Another reference, for the title.
    fn share(&self) -> *const Reading {
        reading_add_ref(self.0.as_ptr());
        self.0.as_ptr()
    }
}

impl Deref for Ref {
    type Target = Reading;
    fn deref(&self) -> &Reading {
        // SAFETY: we hold a reference, so it is alive.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for Ref {
    fn drop(&mut self) {
        reading_release(self.0.as_ptr());
    }
}

type DeviceCallback = extern "system" fn(u64, *mut c_void, *const Device, u64, u32, u32);

#[derive(Clone, Copy)]
struct Registration {
    token: u64,
    /// One device's address, or 0 for any.
    device: usize,
    kind: u32,
    status: u32,
    context: usize,
    callback: DeviceCallback,
}

impl Registration {
    fn matches(&self, devices: &[Device; DEVICES], index: usize) -> bool {
        kind(index) & self.kind != 0
            && (self.device == 0 || self.device == &devices[index] as *const Device as usize)
    }

    fn event(&self, device: usize, timestamp: u64, current: u32, previous: u32) -> Event {
        Event {
            registration: *self,
            device,
            timestamp,
            current,
            previous,
        }
    }
}

struct Event {
    registration: Registration,
    device: usize,
    timestamp: u64,
    current: u32,
    previous: u32,
}

#[derive(Default)]
struct Slot {
    connected: bool,
    sequence: u64,
    history: VecDeque<Ref>,
}

struct State {
    slots: [Slot; DEVICES],
    callbacks: Vec<Registration>,
    /// Asynchronous enumerations, delivered by the next poll.
    pending: Vec<Event>,
    /// Device callbacks running now: token and thread.
    running: Vec<(u64, ThreadId)>,
    /// Stateful GTA V keyboard & mouse translator.
    machine: InputMachine,
}

pub struct Hub {
    object: Object,
    devices: [Device; DEVICES],
    /// Apart from the state: XInput can be slow, and the title reads
    /// readings every frame.
    source: Mutex<Box<dyn Source>>,
    /// The title sees one pad ([`one_pad`]).
    one_pad: bool,
    state: Mutex<State>,
    /// A device callback returned.
    returned: Condvar,
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// SAFETY: the back pointers are set before the hub is shared and never
// change; what changes sits behind the mutex or is atomic.
unsafe impl Send for Hub {}
// SAFETY: as above.
unsafe impl Sync for Hub {}

static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Microseconds, the clock of every timestamp we hand out.
fn now() -> u64 {
    START.elapsed().as_micros() as u64
}

impl Hub {
    fn new(source: Box<dyn Source>, one_pad: bool) -> &'static Hub {
        let hub = Box::into_raw(Box::new(Hub {
            object: Object {
                vtable: &INPUT,
                hub: std::ptr::null(),
            },
            devices: std::array::from_fn(Device::new),
            source: Mutex::new(source),
            one_pad,
            state: Mutex::new(State {
                slots: Default::default(),
                callbacks: Vec::new(),
                pending: Vec::new(),
                running: Vec::new(),
                machine: InputMachine::default(),
            }),
            returned: Condvar::new(),
        }));
        // SAFETY: just allocated and never freed; nothing else sees it yet.
        unsafe {
            (*hub).object.hub = hub;
            for device in &mut (*hub).devices {
                device.hub = hub;
            }
            &*hub
        }
    }

    /// A hub over the host's input, polled from now on.
    fn start(source: Box<dyn Source>) -> &'static Hub {
        let hub = Hub::new(source, one_pad());
        hub.poll();
        std::thread::spawn(move || {
            #[cfg(windows)]
            {
                use windows_sys::Win32::System::Threading::{
                    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
                };
                // SAFETY: raising the lightweight input poll thread prevents dropped button presses
                // and mouse-look stutters when CPU cores are saturated by shader compilation.
                unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
            }
            loop {
                std::thread::sleep(poll_interval());
                hub.poll();
            }
        });
        hub
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Reads the host once; device callbacks run on the calling thread.
    fn poll(&self) {
        let c = controls();
        let (pads, keys, mouse) = {
            let mut source = lock(&self.source);
            let pads: [_; PADS] = std::array::from_fn(|slot| source.pad(slot));
            (pads, source.keys(), source.mouse(&c))
        };
        let events = self.state().poll(&self.devices, self.one_pad, pads, keys, &mouse, &c);
        self.deliver(events);
    }

    /// Runs callbacks, never under our lock: they call back into us. One
    /// unregistered since the event was taken does not run, and
    /// `UnregisterCallback` waits for one that runs.
    fn deliver(&self, events: Vec<Event>) {
        let me = std::thread::current().id();
        for e in events {
            let r = e.registration;
            {
                let mut state = self.state();
                if !state.callbacks.iter().any(|c| c.token == r.token) {
                    continue;
                }
                state.running.push((r.token, me));
            }
            (r.callback)(
                r.token,
                r.context as *mut c_void,
                &self.devices[e.device],
                e.timestamp,
                e.current,
                e.previous,
            );
            let mut state = self.state();
            if let Some(i) = state.running.iter().position(|&x| x == (r.token, me)) {
                state.running.swap_remove(i);
            }
            self.returned.notify_all();
        }
    }

    fn index(&self, device: *const Device) -> Option<usize> {
        self.devices.iter().position(|d| std::ptr::eq(d, device))
    }
}

impl State {
    fn poll(
        &mut self,
        devices: &[Device; DEVICES],
        one_pad: bool,
        pads: [Option<PadState>; PADS],
        keys: Vec<KeyState>,
        mouse: &Mouse,
        c: &Controls,
    ) -> Vec<Event> {
        let now = now();
        let mut events = std::mem::take(&mut self.pending);
        if one_pad {
            let stand_in = self.machine.evaluate(&keys, mouse, c, now);
            let pad = pads.into_iter().flatten().fold(stand_in, merged);
            self.update(devices, FALLBACK, Some(Value::Pad(pad)), now, &mut events);
            self.update(devices, KEYBOARD, Some(Value::Keys(keys)), now, &mut events);
            return events;
        }
        let any_pad = pads.iter().any(Option::is_some);
        for (slot, pad) in pads.into_iter().enumerate() {
            self.update(devices, slot, pad.map(Value::Pad), now, &mut events);
        }
        let fallback = (!any_pad).then(|| Value::Pad(self.machine.evaluate(&keys, mouse, c, now)));
        self.update(devices, FALLBACK, fallback, now, &mut events);
        self.update(devices, KEYBOARD, Some(Value::Keys(keys)), now, &mut events);
        events
    }

    /// Records a device's state: a reading when it changed, callbacks when
    /// the device came or went.
    fn update(
        &mut self,
        devices: &[Device; DEVICES],
        index: usize,
        value: Option<Value>,
        now: u64,
        events: &mut Vec<Event>,
    ) {
        let slot = &mut self.slots[index];
        let was = slot.connected;
        slot.connected = value.is_some();
        if let Some(value) = value
            && (!was || slot.history.back().is_none_or(|r| r.value != value))
        {
            slot.sequence += 1;
            if slot.history.len() == HISTORY {
                slot.history.pop_front();
            }
            slot.history.push_back(Ref::new(Reading {
                vtable: &READING,
                refs: AtomicU32::new(1),
                device: &devices[index],
                sequence: slot.sequence,
                timestamp: now,
                value,
            }));
        }
        if was != slot.connected {
            tracing::info!(device = index, connected = !was, "input device");
            let (current, previous) = if was {
                (0, STATUS_CONNECTED)
            } else {
                (STATUS_CONNECTED, 0)
            };
            events.extend(
                self.callbacks
                    .iter()
                    .filter(|r| r.matches(devices, index) && r.status & STATUS_CONNECTED != 0)
                    .map(|r| r.event(index, now, current, previous)),
            );
        }
    }
}

#[cfg(windows)]
fn host() -> Box<dyn Source> {
    Box::new(host::Host::default())
}

#[cfg(not(windows))]
fn host() -> Box<dyn Source> {
    struct Nothing;
    impl Source for Nothing {
        fn pad(&mut self, _: usize) -> Option<PadState> {
            None
        }
        fn keys(&mut self) -> Vec<KeyState> {
            Vec::new()
        }
        fn rumble(&mut self, _: usize, _: u16, _: u16) {}
    }
    Box::new(Nothing)
}

static HUB: LazyLock<&'static Hub> = LazyLock::new(|| Hub::start(host()));

type This = *const Object;
type Out = *mut *const c_void;

/// The DLL's only export (ordinal 1): the input object, static and shared.
pub extern "system" fn GameInputCreate(out: *mut This) -> HRESULT {
    tracing::info!("GameInputCreate");
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes room for a pointer.
    unsafe { out.write(&HUB.object) };
    S_OK
}

fn hub(this: This) -> &'static Hub {
    // SAFETY: `this` is a hub's object; hubs are never freed.
    unsafe { &*(*this).hub }
}

/// Clears a COM out pointer and returns `hr`.
fn fail(out: Out, hr: HRESULT) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a pointer.
        unsafe { out.write(std::ptr::null()) };
    }
    hr
}

/// Gives the title a reference to `reading`, or fails as with none.
fn hand(out: Out, reading: Option<&Ref>) -> HRESULT {
    match reading {
        _ if out.is_null() => E_INVALIDARG,
        Some(reading) => {
            // SAFETY: checked non-null; the title passes room for a pointer.
            unsafe { out.write(reading.share().cast()) };
            S_OK
        }
        None => fail(out, READING_NOT_FOUND),
    }
}

extern "system" fn no_interface(_: *const c_void, _iid: *const c_void, out: Out) -> HRESULT {
    tracing::warn!("input QueryInterface not implemented");
    fail(out, E_NOINTERFACE)
}
/// The input object and devices live as long as the process.
extern "system" fn add_ref(_: *const c_void) -> u32 {
    1
}

extern "system" fn timestamp(_: This) -> u64 {
    now()
}

extern "system" fn current_reading(
    this: This,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    let state = hub.state();
    let newest = |i: usize| {
        state.slots[i]
            .history
            .back()
            .filter(|r| r.kind() & kind != 0)
    };
    let found = if device.is_null() {
        (0..DEVICES)
            .filter(|&i| state.slots[i].connected)
            .filter_map(newest)
            .max_by_key(|r| r.timestamp)
    } else {
        match hub.index(device) {
            None => return fail(out, E_INVALIDARG),
            Some(i) if !state.slots[i].connected => return fail(out, DEVICE_DISCONNECTED),
            Some(i) => newest(i),
        }
    };
    tracing::trace!(
        kind = format_args!("{kind:#x}"),
        device = ?hub.index(device),
        sequence = found.map(|r| r.sequence),
        "current reading"
    );
    hand(out, found)
}

/// The reading after (`forward`) or before `reference` on its device.
fn relative(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
    forward: bool,
) -> HRESULT {
    if reference.is_null() {
        return fail(out, E_INVALIDARG);
    }
    let hub = hub(this);
    // SAFETY: a reading we handed out and the title still holds.
    let reference = unsafe { &*reference };
    // shortcut: with no device given only the reference's device is walked,
    // not every device's readings in time order; the title walks
    // only keyboard readings (one device) and the current pad's previous one.
    let Some(index) = hub.index(reference.device) else {
        return fail(out, E_INVALIDARG);
    };
    if !device.is_null() && !std::ptr::eq(device, reference.device) {
        return fail(out, E_INVALIDARG);
    }
    let state = hub.state();
    let history = &state.slots[index].history;
    if history
        .front()
        .is_none_or(|oldest| reference.sequence < oldest.sequence)
    {
        return fail(out, REFERENCE_TOO_OLD);
    }
    let wanted = |r: &&Ref| r.kind() & kind != 0;
    let found = if forward {
        history
            .iter()
            .filter(|r| r.sequence > reference.sequence)
            .find(wanted)
    } else {
        history
            .iter()
            .rev()
            .filter(|r| r.sequence < reference.sequence)
            .find(wanted)
    };
    hand(out, found)
}
extern "system" fn next_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, true)
}
extern "system" fn previous_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, false)
}
/// The device's reading at `time`, among those still kept.
extern "system" fn temporal_reading(
    this: This,
    time: u64,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    let Some(index) = hub.index(device) else {
        return fail(out, E_INVALIDARG);
    };
    let state = hub.state();
    let history = &state.slots[index].history;
    hand(out, history.iter().rev().find(|r| r.timestamp <= time))
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

fn token(out: *mut u64) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)) };
    }
    S_OK
}

// shortcut: reading callbacks never run; the title registers none
// (it polls).
extern "system" fn register_reading(
    _: This,
    _device: *const c_void,
    _kind: u32,
    _threshold: f32,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    tracing::warn!("input reading callbacks are never called");
    token(out)
}

/// Device callbacks run on our poll thread when a device comes or goes.
/// Enumeration reports the devices already there: blocking on the caller's
/// thread before we return (the title registers holding a lock its callback
/// takes again), asynchronous on the next poll.
extern "system" fn register_device(
    this: This,
    device: *const Device,
    kind: u32,
    status: u32,
    enumeration: u32,
    context: *mut c_void,
    callback: Option<DeviceCallback>,
    out: *mut u64,
) -> HRESULT {
    let Some(callback) = callback else {
        return E_INVALIDARG;
    };
    let hub = hub(this);
    let registration = Registration {
        token: NEXT_TOKEN.fetch_add(1, Ordering::Relaxed),
        device: device as usize,
        kind,
        status,
        context: context as usize,
        callback,
    };
    let mut found = Vec::new();
    {
        let mut state = hub.state();
        if enumeration != 0 && status & STATUS_CONNECTED != 0 {
            let now = now();
            found = (0..DEVICES)
                .filter(|&i| state.slots[i].connected && registration.matches(&hub.devices, i))
                .map(|i| registration.event(i, now, STATUS_CONNECTED, 0))
                .collect();
        }
        tracing::info!(
            kind = format_args!("{kind:#x}"),
            enumeration,
            devices = found.len(),
            "input device callback"
        );
        state.callbacks.push(registration);
        if enumeration == ASYNC_ENUMERATION {
            state.pending.append(&mut found);
        }
    }
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(registration.token) };
    }
    hub.deliver(found);
    S_OK
}
/// Guide button and keyboard layout callbacks: neither ever changes here.
extern "system" fn register_other(
    _: This,
    _device: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    token(out)
}

fn forget(this: This, token: u64) {
    let mut state = hub(this).state();
    state.callbacks.retain(|r| r.token != token);
    state.pending.retain(|e| e.registration.token != token);
}
extern "system" fn stop_callback(this: This, token: u64) {
    forget(this, token);
}
/// Stops the callback, then waits up to `timeout` µs for a call of it that
/// is running; false on time-out, or from inside that callback (it cannot
/// wait for itself), as documented. Either way it is never called again.
extern "system" fn unregister_callback(this: This, token: u64, timeout: u64) -> bool {
    forget(this, token);
    let hub = hub(this);
    let me = std::thread::current().id();
    let deadline = Instant::now().checked_add(Duration::from_micros(timeout));
    let mut state = hub.state();
    loop {
        let running = state.running.iter().filter(|r| r.0 == token);
        if running.clone().any(|r| r.1 == me) {
            return false;
        }
        if running.count() == 0 {
            return true;
        }
        state = match deadline {
            None => hub.returned.wait(state).unwrap_or_else(PoisonError::into_inner),
            Some(deadline) => {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let waited = hub.returned.wait_timeout(state, left);
                waited.unwrap_or_else(PoisonError::into_inner).0
            }
        };
    }
}

/// Dispatcher and aggregate device: no title of ours asks for them.
extern "system" fn create_dispatcher(_: This, out: Out) -> HRESULT {
    tracing::warn!("input dispatcher not implemented");
    fail(out, E_NOTIMPL)
}
extern "system" fn create_aggregate(_: This, _kind: u32, out: Out) -> HRESULT {
    tracing::warn!("aggregate input device not implemented");
    fail(out, E_NOTIMPL)
}
extern "system" fn find_by_id(this: This, id: *const [u8; 32], out: Out) -> HRESULT {
    if id.is_null() || out.is_null() {
        return fail(out, E_INVALIDARG);
    }
    // SAFETY: checked non-null; the title passes a device id.
    let id = unsafe { &*id };
    match hub(this).devices.iter().find(|d| d.info.id == *id) {
        Some(device) => {
            // SAFETY: checked non-null.
            unsafe { out.write((device as *const Device).cast()) };
            S_OK
        }
        None => fail(out, DEVICE_NOT_FOUND),
    }
}
/// Lookup by object, platform handle or platform string: our devices have
/// none of these.
extern "system" fn find_device(_: This, _value: *const c_void, out: Out) -> HRESULT {
    fail(out, DEVICE_NOT_FOUND)
}
extern "system" fn enable_oem_device(
    _: This,
    _vendor: u16,
    _product: u16,
    _interface: u8,
    _collection: u8,
) -> HRESULT {
    S_OK
}
extern "system" fn set_focus_policy(_: This, _policy: u32) {}

static INPUT: Table<22> = Table([
    no_interface as *const (),        // 0x00
    add_ref as *const (),             // 0x08 AddRef
    add_ref as *const (),             // 0x10 Release
    timestamp as *const (),           // 0x18
    current_reading as *const (),     // 0x20
    next_reading as *const (),        // 0x28
    previous_reading as *const (),    // 0x30
    temporal_reading as *const (),    // 0x38
    register_reading as *const (),    // 0x40
    register_device as *const (),     // 0x48
    register_other as *const (),      // 0x50 guide button
    register_other as *const (),      // 0x58 keyboard layout
    stop_callback as *const (),       // 0x60
    unregister_callback as *const (), // 0x68
    create_dispatcher as *const (),   // 0x70
    create_aggregate as *const (),    // 0x78
    find_by_id as *const (),          // 0x80
    find_device as *const (),         // 0x88 by object
    find_device as *const (),         // 0x90 by platform handle
    find_device as *const (),         // 0x98 by platform string
    enable_oem_device as *const (),   // 0xa0
    set_focus_policy as *const (),    // 0xa8
]);

extern "system" fn device_info(this: *const Device) -> *const DeviceInfo {
    // SAFETY: one of our devices.
    unsafe { &(*this).info }
}
extern "system" fn device_status(this: *const Device) -> u32 {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    if device.hub().state().slots[device.index].connected {
        STATUS_CONNECTED
    } else {
        0
    }
}
// shortcut: trigger motors are dropped (XInput has none). The host API that
// drives them without a redistributable is Windows.Gaming.Input (WinRT
// `Gamepad.Vibration`), which needs WinRT bindings this crate lacks outside
// diagnostics builds; the title sends trigger levels in slot 0x50.
extern "system" fn set_rumble(this: *const Device, params: *const [f32; 4]) {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    let one_pad = device.hub().one_pad;
    if device.index >= PADS && !(one_pad && device.index == FALLBACK) {
        return;
    }
    let [low, high, ..] = if params.is_null() {
        [0.0; 4]
    } else {
        // SAFETY: checked non-null; four motor levels.
        unsafe { *params }
    };
    let speed = |level: f32| (level.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16;
    let mut source = lock(&device.hub().source);
    if one_pad {
        // The one pad is every host pad.
        for slot in 0..PADS {
            if source.pad(slot).is_some() {
                source.rumble(slot, speed(low), speed(high));
            }
        }
    } else {
        source.rumble(device.index, speed(low), speed(high));
    }
}
extern "system" fn unsupported<const SLOT: usize>(_: *const c_void) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input device method not implemented"
    );
    E_NOTIMPL
}

static DEVICE: Table<21> = Table([
    no_interface as *const (),        // 0x00
    add_ref as *const (),             // 0x08 AddRef
    add_ref as *const (),             // 0x10 Release
    device_info as *const (),         // 0x18
    device_status as *const (),       // 0x20
    unsupported::<0x28> as *const (), // battery
    unsupported::<0x30> as *const (), // force feedback
    unsupported::<0x38> as *const (), //
    unsupported::<0x40> as *const (), //
    unsupported::<0x48> as *const (), // haptics
    set_rumble as *const (),          // 0x50
    unsupported::<0x58> as *const (), // input synchronization
    unsupported::<0x60> as *const (), //
    unsupported::<0x68> as *const (), // power off
    unsupported::<0x70> as *const (), // raw device access
    unsupported::<0x78> as *const (), //
    unsupported::<0x80> as *const (), //
    unsupported::<0x88> as *const (), //
    unsupported::<0x90> as *const (), //
    unsupported::<0x98> as *const (), //
    unsupported::<0xa0> as *const (), //
]);

fn reading<'a>(this: *const Reading) -> &'a Reading {
    // SAFETY: a reading we handed out and the title still holds.
    unsafe { &*this }
}
extern "system" fn reading_add_ref(this: *const Reading) -> u32 {
    reading(this).refs.fetch_add(1, Ordering::Relaxed) + 1
}
extern "system" fn reading_release(this: *const Reading) -> u32 {
    let left = reading(this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference is gone; `Ref::new` boxed it.
        drop(unsafe { Box::from_raw(this.cast_mut()) });
    }
    left
}
extern "system" fn input_kind(this: *const Reading) -> u32 {
    reading(this).kind()
}
extern "system" fn sequence_number(this: *const Reading, kind: u32) -> u64 {
    let reading = reading(this);
    if reading.kind() & kind != 0 {
        reading.sequence
    } else {
        0
    }
}
extern "system" fn reading_timestamp(this: *const Reading) -> u64 {
    reading(this).timestamp
}
extern "system" fn reading_device(this: *const Reading, out: *mut *const Device) {
    if !out.is_null() {
        // SAFETY: checked non-null; devices need no reference.
        unsafe { out.write(reading(this).device) };
    }
}
extern "system" fn key_count(this: *const Reading) -> u32 {
    match &reading(this).value {
        Value::Keys(keys) => keys.len() as u32,
        Value::Pad(_) => 0,
    }
}
extern "system" fn key_state(this: *const Reading, count: u32, out: *mut KeyState) -> u32 {
    let Value::Keys(keys) = &reading(this).value else {
        return 0;
    };
    if out.is_null() {
        return 0;
    }
    let n = keys.len().min(count as usize);
    // SAFETY: the title passes room for `count` keys.
    unsafe { std::ptr::copy_nonoverlapping(keys.as_ptr(), out, n) };
    n as u32
}
extern "system" fn gamepad_state(this: *const Reading, out: *mut PadState) -> bool {
    match &reading(this).value {
        Value::Pad(state) if !out.is_null() => {
            // SAFETY: checked non-null.
            unsafe { out.write(*state) };
            true
        }
        _ => false,
    }
}
/// Kinds our devices do not have: no count, no state.
extern "system" fn nothing(_: *const c_void) -> usize {
    0
}

static READING: Table<25> = Table([
    no_interface as *const (),      // 0x00
    reading_add_ref as *const (),   // 0x08
    reading_release as *const (),   // 0x10
    input_kind as *const (),        // 0x18
    sequence_number as *const (),   // 0x20
    reading_timestamp as *const (), // 0x28
    reading_device as *const (),    // 0x30
    nothing as *const (),           // 0x38 raw report
    nothing as *const (),           // 0x40 controller axes, buttons, switches
    nothing as *const (),           // 0x48
    nothing as *const (),           // 0x50
    nothing as *const (),           // 0x58
    nothing as *const (),           // 0x60
    nothing as *const (),           // 0x68
    key_count as *const (),         // 0x70
    key_state as *const (),         // 0x78
    nothing as *const (),           // 0x80 mouse
    nothing as *const (),           // 0x88 touch
    nothing as *const (),           // 0x90
    nothing as *const (),           // 0x98 motion
    nothing as *const (),           // 0xa0 arcade stick
    nothing as *const (),           // 0xa8 flight stick
    gamepad_state as *const (),     // 0xb0
    nothing as *const (),           // 0xb8 racing wheel
    nothing as *const (),           // 0xc0 UI navigation
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "gameinput",
        dlls: &["gameinput.dll"],
        // Titles import it by ordinal only.
        exports: vec![HleExport {
            name: "#1",
            address: GameInputCreate as *const () as usize,
        }],
    }
}

/// Host input: XInput pads, the keyboard while our process has focus.
#[cfg(windows)]
mod host {
    use std::time::{Duration, Instant};

    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW,
    };
    use windows_sys::Win32::UI::Input::XboxController::{
        XINPUT_GAMEPAD, XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_BACK,
        XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_LEFT, XINPUT_GAMEPAD_DPAD_RIGHT,
        XINPUT_GAMEPAD_DPAD_UP, XINPUT_GAMEPAD_LEFT_SHOULDER, XINPUT_GAMEPAD_LEFT_THUMB,
        XINPUT_GAMEPAD_RIGHT_SHOULDER, XINPUT_GAMEPAD_RIGHT_THUMB, XINPUT_GAMEPAD_START,
        XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y, XINPUT_STATE, XINPUT_VIBRATION, XInputGetState,
        XInputSetState,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    use super::*;

    /// Asking XInput about an empty slot is slow; look again this often.
    const EMPTY_SLOT_RECHECK: Duration = Duration::from_secs(1);

    const BUTTONS: [(u16, u32); 14] = [
        (XINPUT_GAMEPAD_START, MENU),
        (XINPUT_GAMEPAD_BACK, VIEW),
        (XINPUT_GAMEPAD_A, A),
        (XINPUT_GAMEPAD_B, B),
        (XINPUT_GAMEPAD_X, X),
        (XINPUT_GAMEPAD_Y, Y),
        (XINPUT_GAMEPAD_DPAD_UP, UP),
        (XINPUT_GAMEPAD_DPAD_DOWN, DOWN),
        (XINPUT_GAMEPAD_DPAD_LEFT, LEFT),
        (XINPUT_GAMEPAD_DPAD_RIGHT, RIGHT),
        (XINPUT_GAMEPAD_LEFT_SHOULDER, LEFT_SHOULDER),
        (XINPUT_GAMEPAD_RIGHT_SHOULDER, RIGHT_SHOULDER),
        (XINPUT_GAMEPAD_LEFT_THUMB, LEFT_STICK),
        (XINPUT_GAMEPAD_RIGHT_THUMB, RIGHT_STICK),
    ];

    /// Raw values, no dead zone: titles apply their own.
    pub(super) fn convert(pad: &XINPUT_GAMEPAD) -> PadState {
        let stick = |v: i16| (f32::from(v) / 32767.0).max(-1.0);
        PadState {
            buttons: BUTTONS
                .iter()
                .filter(|(host, _)| pad.wButtons & host != 0)
                .fold(0, |all, (_, bit)| all | bit),
            left_trigger: f32::from(pad.bLeftTrigger) / 255.0,
            right_trigger: f32::from(pad.bRightTrigger) / 255.0,
            left_x: stick(pad.sThumbLX),
            left_y: stick(pad.sThumbLY),
            right_x: stick(pad.sThumbRX),
            right_y: stick(pad.sThumbRY),
        }
    }

    #[derive(Default)]
    pub(super) struct Host {
        empty_until: [Option<Instant>; PADS],
        /// The mouse's velocity (counts a second) and when it was last read.
        mouse: (f32, f32, Option<Instant>),
        /// Sony pads on raw HID, in the slots XInput leaves free.
        hid: hid::devices::Pads,
        /// Which slots a HID pad answered last, so rumble reaches it.
        hid_slot: [bool; PADS],
    }

    impl Host {
        /// A Sony pad in `slot`, when XInput has none there and
        /// `VICTORY_HID_PADS` allows them.
        fn hid_pad(&mut self, slot: usize) -> Option<PadState> {
            static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if !*ON.get_or_init(|| std::env::var_os("VICTORY_HID_PADS").is_none_or(|v| v != "0")) {
                return None;
            }
            let mut pad = self.hid.pad(slot)?;
            self.hid_slot[slot] = true;
            if slot == 0 {
                for vk in scripted() {
                    if let Some(&(_, button)) = super::FALLBACK_BUTTONS.iter().find(|(key, _)| *key == vk) {
                        pad.buttons |= button;
                    }
                }
            }
            Some(pad)
        }
    }

    impl Source for Host {
        fn pad(&mut self, slot: usize) -> Option<PadState> {
            if self.empty_until[slot].is_some_and(|until| Instant::now() < until) {
                return self.hid_pad(slot);
            }
            let mut state = XINPUT_STATE::default();
            // SAFETY: room for the state.
            if unsafe { XInputGetState(slot as u32, &mut state) } != 0 {
                self.empty_until[slot] = Some(Instant::now() + EMPTY_SLOT_RECHECK);
                return self.hid_pad(slot);
            }
            self.empty_until[slot] = None;
            self.hid_slot[slot] = false;
            #[allow(unused_mut)]
            let mut pad = convert(&state.Gamepad);
            // The scripted keys (`VICTORY_KEYS`) also press the first
            // pad's buttons, by the stand-in pad's table: with a real pad
            // connected the stand-in is not there, and a title that listens
            // to the pad (the title's start screen) saw nothing.
            if slot == 0 {
                for vk in scripted() {
                    if let Some(&(_, button)) = super::FALLBACK_BUTTONS.iter().find(|(key, _)| *key == vk) {
                        pad.buttons |= button;
                    }
                }
            }
            Some(pad)
        }

        fn keys(&mut self) -> Vec<KeyState> {
            let mut down = scripted();
            if focused() {
                // Left/right modifier keys only, as devices report them; no
                // mouse buttons (below 0x08).
                let held: Vec<u8> = (0x08..=0xFE_u8)
                    .filter(|vk| !(0x10..=0x12).contains(vk) && !down.contains(vk))
                    // SAFETY: plain queries.
                    .filter(|&vk| unsafe { GetAsyncKeyState(i32::from(vk)) } < 0)
                    .collect();
                down.extend(held);
            }
            down.into_iter()
                .map(|vk| KeyState {
                    // SAFETY: plain query.
                    scan_code: unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX) },
                    virtual_key: vk,
                    // shortcut: no characters (code point 0);
                    // the title reads scan codes and virtual keys only.
                    ..Default::default()
                })
                .collect()
        }

        fn mouse(&mut self, c: &Controls) -> Mouse {
            use std::sync::atomic::Ordering::Relaxed;
            let (dx, dy) = (MOUSE_MOVED[0].swap(0, Relaxed), MOUSE_MOVED[1].swap(0, Relaxed));
            let wheel = MOUSE_WHEEL.swap(0, Relaxed);
            let now = Instant::now();
            let dt = self.mouse.2.map_or(0.008, |t| now.duration_since(t).as_secs_f32()).clamp(0.001, 0.1);
            self.mouse.2 = Some(now);
            if !focused() || cursor_free() {
                self.mouse.0 = 0.0;
                self.mouse.1 = 0.0;
                return Mouse { dt, ..Default::default() };
            }
            let buttons = [0x01_u8, 0x02, 0x04, 0x05, 0x06]
                .into_iter()
                // SAFETY: plain queries.
                .filter(|&vk| unsafe { GetAsyncKeyState(i32::from(vk)) } < 0)
                .collect();
            if !c.mouse {
                return Mouse { buttons, wheel, dt, ..Default::default() };
            }
            // Smoothed over about 25 ms: the title reads the pad once a frame.
            let a = (dt / 0.025).min(1.0);
            self.mouse.0 += (dx as f32 / dt - self.mouse.0) * a;
            self.mouse.1 += (dy as f32 / dt - self.mouse.1) * a;
            let (x, y) = mouse_stick(self.mouse.0, self.mouse.1, c);
            Mouse { buttons, x, y, dx, dy, vx: self.mouse.0, vy: self.mouse.1, wheel, dt }
        }

        fn rumble(&mut self, slot: usize, low: u16, high: u16) {
            if self.hid_slot[slot] {
                self.hid.rumble(slot, (low >> 8) as u8, (high >> 8) as u8);
                return;
            }
            let speeds = XINPUT_VIBRATION {
                wLeftMotorSpeed: low,
                wRightMotorSpeed: high,
            };
            // SAFETY: a valid vibration; an empty slot just fails.
            unsafe { XInputSetState(slot as u32, &speeds) };
        }
    }

    /// A scripted key's virtual key: a letter, a digit, or `Enter`, `Esc`,
    /// `Tab`, `Back`, `Up`, `Down`, `Left`, `Right`.
    fn key_code(name: &str) -> Option<u8> {
        Some(match name.trim() {
            "Enter" => 0x0D,
            "Esc" => 0x1B,
            "Tab" => 0x09,
            "Back" => 0x08,
            "Up" => 0x26,
            "Down" => 0x28,
            "Left" => 0x25,
            "Right" => 0x27,
            k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => k.as_bytes()[0].to_ascii_uppercase(),
            _ => return None,
        })
    }

    /// Debugging aid: `VICTORY_KEYS=<seconds>:<key>,...` holds each key for
    /// 0.2 s that long after input starts (`<from>-<to>:<key>`: all that
    /// time), with or without focus. Keys as [`key_code`] names them (the
    /// stand-in pad's table maps them to buttons). Also the keys of
    /// [`live`] (`VICTORY_KEYS_FILE`).
    fn scripted() -> Vec<u8> {
        static SCRIPT: LazyLock<(Instant, Vec<(Duration, Duration, u8)>)> = LazyLock::new(|| {
            let list = std::env::var("VICTORY_KEYS").unwrap_or_default();
            let keys = list.split(',').filter_map(|entry| {
                let (at, key) = entry.split_once(':')?;
                let vk = key_code(key)?;
                let time = |t: &str| Duration::try_from_secs_f64(t.trim().parse().ok()?).ok();
                let (from, to) = match at.split_once('-') {
                    Some((from, to)) => (time(from)?, time(to)?),
                    None => (time(at)?, time(at)? + Duration::from_millis(200)),
                };
                Some((from, to, vk))
            });
            (Instant::now(), keys.collect())
        });
        let (start, keys) = &*SCRIPT;
        let now = start.elapsed();
        let mut down: Vec<u8> = keys
            .iter()
            .filter(|&&(from, to, _)| (from..to).contains(&now))
            .map(|&(_, _, vk)| vk)
            .collect();
        for vk in live() {
            if !down.contains(&vk) {
                down.push(vk);
            }
        }
        down
    }

    /// A key [`live`] holds: from `from` for `hold`.
    struct LiveKey {
        from: Instant,
        hold: Duration,
        vk: u8,
    }

    /// One line of `VICTORY_KEYS_FILE`: `<key> [<hold s> [<after s>]]`, held
    /// 0.2 s by default, starting `after` seconds after it is read (0 by
    /// default). `None` for a line that says nothing of the kind.
    fn live_line(line: &str, read: Instant) -> Option<LiveKey> {
        let mut words = line.split_whitespace();
        let vk = key_code(words.next()?)?;
        let mut seconds = || words.next().and_then(|w| w.parse::<f64>().ok()).and_then(|s| Duration::try_from_secs_f64(s).ok());
        let hold = seconds().unwrap_or(Duration::from_millis(200)).min(Duration::from_secs(60));
        let after = seconds().unwrap_or_default().min(Duration::from_secs(600));
        Some(LiveKey { from: read + after, hold, vk })
    }

    /// Debugging aid for a driver outside the process:
    /// `VICTORY_KEYS_FILE=<file>`, a text file the driver appends lines to
    /// while the title runs, each `<key> [<hold seconds> [<after seconds>]]`
    /// (keys as [`key_code`] names them), e.g. `Enter`, `W 3` (walk ahead for
    /// three seconds) or `Enter 0.2 5`. A thread of ours reads what was
    /// appended every 50 ms; lines in the file before the run are skipped.
    /// With or without focus, as [`scripted`]. The keys held now.
    fn live() -> Vec<u8> {
        use std::io::{Read, Seek, SeekFrom};
        use std::sync::Mutex;
        static KEYS: Mutex<Vec<LiveKey>> = Mutex::new(Vec::new());
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let Some(path) = std::env::var_os("VICTORY_KEYS_FILE") else { return };
            tracing::info!(file = %std::path::Path::new(&path).display(), "keys are read from a file as it grows (VICTORY_KEYS_FILE)");
            let _ = std::thread::Builder::new().name("victory-keys-file".into()).spawn(move || {
                // Skip what is there already.
                let mut at = std::fs::metadata(&path).map_or(0, |m| m.len());
                let mut rest = String::new();
                loop {
                    std::thread::sleep(Duration::from_millis(50));
                    let Ok(mut file) = std::fs::File::open(&path) else { continue };
                    let len = file.metadata().map_or(0, |m| m.len());
                    if len < at {
                        // Emptied or replaced: read it from the start.
                        at = 0;
                        rest.clear();
                    }
                    if len == at || file.seek(SeekFrom::Start(at)).is_err() {
                        continue;
                    }
                    let mut bytes = Vec::new();
                    let Ok(n) = file.read_to_end(&mut bytes) else { continue };
                    at += n as u64;
                    rest.push_str(&String::from_utf8_lossy(&bytes));
                    let read = Instant::now();
                    // Whole lines only; a line still being written waits.
                    let Some(end) = rest.rfind('\n') else { continue };
                    let lines: String = rest.drain(..=end).collect();
                    let mut keys = KEYS.lock().unwrap_or_else(|e| e.into_inner());
                    for line in lines.lines().filter(|l| !l.trim().is_empty()) {
                        match live_line(line, read) {
                            Some(key) => keys.push(key),
                            None => tracing::warn!(line, "VICTORY_KEYS_FILE: not a key line"),
                        }
                    }
                }
            });
        });
        let now = Instant::now();
        let mut keys = KEYS.lock().unwrap_or_else(|e| e.into_inner());
        keys.retain(|k| now < k.from + k.hold);
        keys.iter().filter(|k| k.from <= now).map(|k| k.vk).collect()
    }

    #[test]
    fn live_key_lines() {
        let t = Instant::now();
        let k = live_line("Enter", t).unwrap();
        assert_eq!((k.vk, k.from, k.hold), (0x0D, t, Duration::from_millis(200)));
        let k = live_line("  w 3  ", t).unwrap();
        assert_eq!((k.vk, k.hold), (b'W', Duration::from_secs(3)));
        let k = live_line("Up 0.5 2", t).unwrap();
        assert_eq!((k.vk, k.from, k.hold), (0x26, t + Duration::from_secs(2), Duration::from_millis(500)));
        // Holds are kept to a minute; unknown keys and bad numbers say nothing or fall back.
        assert_eq!(live_line("S 999", t).unwrap().hold, Duration::from_secs(60));
        assert_eq!(live_line("D x", t).unwrap().hold, Duration::from_millis(200));
        assert!(live_line("Shift", t).is_none());
        assert!(live_line("", t).is_none());
    }

    /// The foreground window is one of ours (the title's or our fallback).
    fn focused() -> bool {
        let mut process = 0;
        // SAFETY: plain queries; a null window gives process 0.
        unsafe {
            GetWindowThreadProcessId(GetForegroundWindow(), &mut process);
            process == GetCurrentProcessId()
        }
    }

    #[test]
    fn host_pads_convert_to_console_pads() {
        let pad = XINPUT_GAMEPAD {
            wButtons: XINPUT_GAMEPAD_A | XINPUT_GAMEPAD_START | XINPUT_GAMEPAD_DPAD_LEFT,
            bLeftTrigger: 255,
            sThumbLX: -32768,
            sThumbLY: 32767,
            ..Default::default()
        };
        let state = convert(&pad);
        assert_eq!(state.buttons, A | MENU | LEFT);
        assert_eq!(
            (
                state.left_trigger,
                state.left_x,
                state.left_y,
                state.right_x
            ),
            (1.0, -1.0, 1.0, 0.0)
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::HleResolver;
    use crate::HostPolicy;
    use victory_loader::Provenance;
    use victory_pe::ImportSymbol;

    #[derive(Default)]
    struct FakeHost {
        pads: [Option<PadState>; PADS],
        keys: Vec<KeyState>,
        rumble: Vec<(usize, u16, u16)>,
    }

    struct Fake(Arc<Mutex<FakeHost>>);

    impl Source for Fake {
        fn pad(&mut self, slot: usize) -> Option<PadState> {
            self.0.lock().unwrap().pads[slot]
        }
        fn keys(&mut self) -> Vec<KeyState> {
            self.0.lock().unwrap().keys.clone()
        }
        fn rumble(&mut self, slot: usize, low: u16, high: u16) {
            self.0.lock().unwrap().rumble.push((slot, low, high));
        }
    }

    fn fake() -> (&'static Hub, Arc<Mutex<FakeHost>>) {
        fake_with(false)
    }

    fn fake_with(one_pad: bool) -> (&'static Hub, Arc<Mutex<FakeHost>>) {
        let host = Arc::new(Mutex::new(FakeHost::default()));
        let hub = Hub::new(Box::new(Fake(Arc::clone(&host))), one_pad);
        hub.poll();
        (hub, host)
    }

    fn key(virtual_key: u8) -> KeyState {
        KeyState {
            scan_code: u32::from(virtual_key) + 0x100,
            virtual_key,
            ..Default::default()
        }
    }

    fn slot<F: Copy, T>(object: *const T, offset: usize) -> F {
        // SAFETY: our objects start with their table, which has the slot.
        let f = unsafe { *(*(object as *const *const *const ())).add(offset / 8) };
        // SAFETY: the caller names the slot's signature.
        unsafe { std::mem::transmute_copy(&f) }
    }

    /// Device callbacks seen: device index, current and previous status.
    type Log = Mutex<Vec<(usize, u32, u32)>>;

    extern "system" fn record(
        _token: u64,
        context: *mut c_void,
        device: *const Device,
        _timestamp: u64,
        current: u32,
        previous: u32,
    ) {
        // SAFETY: the test passes its log and one of the hub's devices.
        let (log, index) = unsafe { (&*(context as *const Log), (*device).index) };
        log.lock().unwrap().push((index, current, previous));
    }

    fn register(hub: &Hub, kind: u32, enumeration: u32, log: &Log) -> u64 {
        type Register = extern "system" fn(
            This,
            *const Device,
            u32,
            u32,
            u32,
            *mut c_void,
            Option<DeviceCallback>,
            *mut u64,
        ) -> HRESULT;
        let mut token = 0;
        let context = log as *const Log as *mut c_void;
        let register = slot::<Register, _>(&hub.object, 0x48);
        let hr = register(
            &hub.object,
            std::ptr::null(),
            kind,
            1,
            enumeration,
            context,
            Some(record),
            &mut token,
        );
        assert_eq!(hr, S_OK);
        assert_ne!(token, 0);
        token
    }

    fn result(hr: HRESULT, out: *const c_void) -> Result<*const Reading, HRESULT> {
        if hr == S_OK {
            Ok(out.cast())
        } else {
            assert!(out.is_null());
            Err(hr)
        }
    }

    fn current(hub: &Hub, kind: u32, device: usize) -> Result<*const Reading, HRESULT> {
        type Current = extern "system" fn(This, u32, *const Device, Out) -> HRESULT;
        let mut out = std::ptr::null();
        let hr = slot::<Current, _>(&hub.object, 0x20)(
            &hub.object,
            kind,
            &hub.devices[device],
            &mut out,
        );
        result(hr, out)
    }

    fn walk(hub: &Hub, offset: usize, from: *const Reading) -> Result<*const Reading, HRESULT> {
        type Walk = extern "system" fn(This, *const Reading, u32, *const Device, Out) -> HRESULT;
        let mut out = std::ptr::null();
        let device = reading(from).device;
        let hr =
            slot::<Walk, _>(&hub.object, offset)(&hub.object, from, GAMEPAD_KIND, device, &mut out);
        result(hr, out)
    }

    fn pad(reading: *const Reading) -> PadState {
        let mut state = PadState::default();
        let get =
            slot::<extern "system" fn(*const Reading, *mut PadState) -> bool, _>(reading, 0xb0);
        assert!(get(reading, &mut state));
        state
    }

    fn stamp(reading: *const Reading) -> (u64, u64) {
        let time = slot::<extern "system" fn(*const Reading) -> u64, _>(reading, 0x28);
        let sequence = slot::<extern "system" fn(*const Reading, u32) -> u64, _>(reading, 0x20);
        (time(reading), sequence(reading, GAMEPAD_KIND))
    }

    fn release(reading: *const Reading) {
        slot::<extern "system" fn(*const Reading) -> u32, _>(reading, 0x10)(reading);
    }

    #[test]
    fn ordinal_one_resolves_to_create() {
        let r = HleResolver::new(HostPolicy::none());
        assert_eq!(
            r.classify("GameInput.dll", &ImportSymbol::Ordinal(1)),
            Some(Provenance::Hle)
        );
        assert_eq!(r.classify("GameInput.dll", &ImportSymbol::Ordinal(2)), None);
    }

    #[test]
    fn pads_connect_report_and_disconnect() {
        let (hub, host) = fake();
        let log = Log::default();
        register(hub, GAMEPAD_KIND, 2, &log);
        // Blocking enumeration ran before registration returned: with no
        // host pad the keyboard's stand-in is the only one.
        assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

        host.lock().unwrap().pads[1] = Some(PadState {
            buttons: A,
            left_x: 0.5,
            ..Default::default()
        });
        hub.poll();
        assert_eq!(
            log.lock().unwrap()[1..],
            [(1, STATUS_CONNECTED, 0), (FALLBACK, 0, STATUS_CONNECTED)]
        );

        let first = current(hub, GAMEPAD_KIND, 1).unwrap();
        assert_eq!(pad(first).buttons, A);
        assert_eq!(pad(first).left_x, 0.5);
        // No change, no new reading.
        hub.poll();
        let again = current(hub, GAMEPAD_KIND, 1).unwrap();
        assert_eq!(again, first);
        release(again);

        std::thread::sleep(Duration::from_millis(2));
        host.lock().unwrap().pads[1].as_mut().unwrap().buttons = B;
        hub.poll();
        let second = current(hub, GAMEPAD_KIND, 1).unwrap();
        assert_eq!(pad(second).buttons, B);
        let (t1, s1) = stamp(first);
        let (t2, s2) = stamp(second);
        assert!(t2 > t1 && s2 == s1 + 1);
        assert!(t2 <= now());

        // The title's edge check: previous of current, and back again.
        assert_eq!(walk(hub, 0x30, second), Ok(first));
        assert_eq!(walk(hub, 0x28, first), Ok(second));
        assert_eq!(walk(hub, 0x28, second), Err(READING_NOT_FOUND));
        assert_eq!(walk(hub, 0x30, first), Err(READING_NOT_FOUND));
        for r in [first, first, second, second] {
            release(r);
        }

        host.lock().unwrap().pads[1] = None;
        hub.poll();
        assert_eq!(
            log.lock().unwrap()[3..],
            [(1, 0, STATUS_CONNECTED), (FALLBACK, STATUS_CONNECTED, 0)]
        );
        assert_eq!(current(hub, GAMEPAD_KIND, 1), Err(DEVICE_DISCONNECTED));
        // The stand-in is back, at rest.
        let rest = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
        assert_eq!(pad(rest), PadState::default());
        release(rest);
    }

    #[test]
    fn the_controls_file_rebinds_keys_and_sets_the_mouse() {
        let c = Controls::parse("a 20\nrt 43 2\nmouse 0\nsensitivity 2.5\ninvert_y 1\nmove_up 57 26\nnonsense 1\n");
        let i = |name: &str| FUNCTIONS.iter().position(|(n, ..)| *n == name).unwrap();
        assert_eq!(c.keys[i("a")], [0x20, 0]);
        assert_eq!(c.keys[i("rt")], [0x43, 0x02]);
        assert_eq!(c.keys[i("move_up")], [b'W', 0x26]);
        assert_eq!(c.keys[i("b")], [0x08, 0], "what is not in the file keeps its default");
        assert!(!c.mouse && c.invert_y && c.sensitivity == 2.5);
        // Space presses A now, Enter no longer; the right mouse button pulls
        // the right trigger; Shift is either Shift key.
        let mouse = Mouse { buttons: vec![0x02], ..Default::default() };
        let p = fallback_with(&[key(0x20), key(0x26)], &mouse, &c);
        // (Up stays the d-pad's too.)
        assert_eq!((p.buttons, p.right_trigger, p.left_y), (A | UP, 1.0, 1.0));
        assert_eq!(fallback_with(&[key(0x0D)], &Mouse::default(), &c).buttons, 0);
        let shift = Controls::parse("ls 10");
        assert_eq!(fallback_with(&[key(0xA1)], &Mouse::default(), &shift).buttons, LEFT_STICK);
    }

    #[test]
    fn the_mouse_moves_the_right_stick_past_the_dead_zone() {
        let c = Controls::default();
        assert_eq!(mouse_stick(0.0, 0.0, &c), (0.0, 0.0));
        // Slow movement still gets past the title's dead zone.
        let (x, y) = mouse_stick(60.0, 0.0, &c);
        assert!(x > c.deadzone && x < 0.3 && y == 0.0, "{x}");
        // Fast movement pushes it all the way; down on the mouse is down on the stick.
        let (x, y) = mouse_stick(0.0, 5000.0, &c);
        assert!(x == 0.0 && (y + 1.0).abs() < 1e-6, "{y}");
        let inverted = Controls { invert_y: true, ..Controls::default() };
        assert!(mouse_stick(0.0, 5000.0, &inverted).1 > 0.99);
        // A moving mouse beats keys held for the right stick, a still one does not.
        let held = [key(b'L')];
        assert_eq!(fallback_with(&held, &Mouse::default(), &c).right_x, 1.0);
        let moving = Mouse { x: 0.0, y: -1.0, ..Default::default() };
        let still = fallback_with(&held, &moving, &c);
        assert_eq!((still.right_x, still.right_y), (1.0, 0.0), "equal pushes keep the keys'");
        let fast = Mouse { x: -0.6, y: -0.9, ..Default::default() };
        let p = fallback_with(&held, &fast, &c);
        assert_eq!((p.right_x, p.right_y), (-0.6, -0.9));
    }

    #[test]
    fn keys_feed_the_keyboard_and_the_stand_in_pad() {
        let (hub, host) = fake();
        let log = Log::default();
        register(hub, KEYBOARD_KIND, 2, &log);
        assert_eq!(*log.lock().unwrap(), [(KEYBOARD, STATUS_CONNECTED, 0)]);

        let keys = vec![key(b'W'), key(0x0D), key(b'L'), key(b'C')];
        host.lock().unwrap().keys = keys.clone();
        hub.poll();
        let r = current(hub, KEYBOARD_KIND, KEYBOARD).unwrap();
        let count = slot::<extern "system" fn(*const Reading) -> u32, _>(r, 0x70);
        let state =
            slot::<extern "system" fn(*const Reading, u32, *mut KeyState) -> u32, _>(r, 0x78);
        assert_eq!(count(r), 4);
        let mut got = [KeyState::default(); 8];
        assert_eq!(state(r, 8, got.as_mut_ptr()), 4);
        assert_eq!(got[..4], keys[..]);
        release(r);

        let r = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
        assert_eq!(
            pad(r),
            PadState {
                buttons: A,
                left_y: 1.0,
                right_x: 1.0,
                right_trigger: 1.0,
                ..Default::default()
            }
        );
        release(r);
        // A keyboard reading is no gamepad reading.
        assert_eq!(current(hub, GAMEPAD_KIND, KEYBOARD), Err(READING_NOT_FOUND));
    }

    #[test]
    fn a_host_pad_feeds_the_one_pad_which_never_goes() {
        let (hub, host) = fake_with(true);
        let log = Log::default();
        register(hub, GAMEPAD_KIND, 2, &log);
        assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);
        let pad = |hub: &Hub| match &hub.state().slots[FALLBACK].history.back().unwrap().value {
            Value::Pad(p) => *p,
            Value::Keys(_) => unreachable!(),
        };
        host.lock().unwrap().keys = vec![key(b'D')];
        hub.poll();
        assert_eq!(pad(hub).left_x, 1.0);
        // A pad is switched on, in any slot: its input arrives, beside the
        // keyboard's, and no device comes or goes.
        host.lock().unwrap().pads[2] = Some(PadState { buttons: A, left_y: -0.5, ..Default::default() });
        hub.poll();
        let p = pad(hub);
        assert_eq!((p.buttons, p.left_x, p.left_y), (A, 1.0, -0.5));
        let device: *const Device = &hub.devices[FALLBACK];
        set_rumble(device, &[1.0, 0.0, 0.0, 0.0]);
        assert_eq!(host.lock().unwrap().rumble, [(2, u16::MAX, 0)]);
        // And off again.
        host.lock().unwrap().pads[2] = None;
        host.lock().unwrap().keys.clear();
        hub.poll();
        assert_eq!(pad(hub), PadState::default());
        assert_eq!(log.lock().unwrap().len(), 1);
        assert!(!hub.state().slots[2].connected);
    }

    #[test]
    fn async_enumeration_waits_for_the_poll_and_unregistering_stops_callbacks() {
        let (hub, host) = fake();
        let log = Log::default();
        let token = register(hub, GAMEPAD_KIND, ASYNC_ENUMERATION, &log);
        assert!(log.lock().unwrap().is_empty());
        hub.poll();
        assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

        let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(&hub.object, 0x68);
        assert!(unregister(&hub.object, token, 5000));
        host.lock().unwrap().pads[0] = Some(PadState::default());
        hub.poll();
        assert_eq!(log.lock().unwrap().len(), 1);
    }

    #[test]
    fn unregistering_waits_for_a_running_callback() {
        use std::sync::atomic::AtomicBool;
        static INSIDE: AtomicBool = AtomicBool::new(false);
        static LEAVE: AtomicBool = AtomicBool::new(false);
        static FROM_INSIDE: AtomicU32 = AtomicU32::new(0);
        extern "system" fn slow(
            token: u64,
            context: *mut c_void,
            _: *const Device,
            _: u64,
            _: u32,
            _: u32,
        ) {
            // From inside its own callback, unregistering fails at once.
            let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(context, 0x68);
            if !unregister(context.cast(), token, 0) {
                FROM_INSIDE.fetch_add(1, Ordering::SeqCst);
            }
            INSIDE.store(true, Ordering::SeqCst);
            while !LEAVE.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let (hub, host) = fake();
        type Register = extern "system" fn(
            This,
            *const Device,
            u32,
            u32,
            u32,
            *mut c_void,
            Option<DeviceCallback>,
            *mut u64,
        ) -> HRESULT;
        let register = slot::<Register, _>(&hub.object, 0x48);
        let mut token = 0;
        let context = (&raw const hub.object).cast_mut().cast();
        assert_eq!(
            register(&hub.object, std::ptr::null(), GAMEPAD_KIND, 1, 0, context, Some(slow), &mut token),
            S_OK
        );
        host.lock().unwrap().pads[1] = Some(PadState::default());
        let poller = std::thread::spawn(|| hub.poll());
        while !INSIDE.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(&hub.object, 0x68);
        assert!(!unregister(&hub.object, token, 5000), "times out while it runs");
        let leave = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            LEAVE.store(true, Ordering::SeqCst);
        });
        let start = Instant::now();
        assert!(unregister(&hub.object, token, u64::MAX), "waits for it");
        assert!(start.elapsed() >= Duration::from_millis(40));
        assert_eq!(FROM_INSIDE.load(Ordering::SeqCst), 1);
        poller.join().unwrap();
        leave.join().unwrap();
    }

    #[test]
    fn devices_are_found_by_id_and_rumble_reaches_the_host() {
        let (hub, host) = fake();
        host.lock().unwrap().pads[2] = Some(PadState::default());
        hub.poll();
        let device = &hub.devices[2] as *const Device;
        let info = slot::<extern "system" fn(*const Device) -> *const u8, _>(device, 0x18);
        // SAFETY: the info has the id at +0x20.
        let id = unsafe { *(info(device).add(0x20) as *const [u8; 32]) };
        assert_ne!(id, [0; 32]);

        type Find = extern "system" fn(This, *const [u8; 32], Out) -> HRESULT;
        let find = slot::<Find, _>(&hub.object, 0x80);
        let mut out = std::ptr::null();
        assert_eq!(find(&hub.object, &id, &mut out), S_OK);
        assert_eq!(out, device.cast());
        assert_eq!(find(&hub.object, &[1; 32], &mut out), DEVICE_NOT_FOUND);
        assert!(out.is_null());

        type Rumble = extern "system" fn(*const Device, *const [f32; 4]);
        let rumble = slot::<Rumble, _>(device, 0x50);
        rumble(device, &[0.5, 1.0, 1.0, 1.0]);
        rumble(&hub.devices[FALLBACK], &[1.0; 4]);
        rumble(device, std::ptr::null());
        assert_eq!(host.lock().unwrap().rumble, [(2, 32767, 65535), (2, 0, 0)]);
    }

    #[test]
    fn gta5_preset_switches_onfoot_driving_flying_and_ramps_steering() {
        let c = Controls::parse("preset gta5\nsteer_ramp_ms 100\nthrottle_ramp_ms 100\n");
        let mut m = InputMachine::default();
        let dt_mouse = Mouse { dt: 0.05, ..Default::default() };

        // OnFoot: W moves left stick up, Space jumps (X), Shift sprints (A), RMB aims (LT), LMB fires (RT).
        let aim_fire = Mouse { buttons: vec![0x01, 0x02], dt: 0.05, ..Default::default() };
        let p = m.evaluate(&[key(b'W'), key(0x20), key(0xA0)], &aim_fire, &c, 100_000);
        assert_eq!(p.left_y, 1.0);
        assert_eq!(p.buttons & (X | A), X | A);
        assert_eq!((p.left_trigger, p.right_trigger), (1.0, 1.0));

        // Walk modifier Z scales left stick to walk_scale (0.45).
        let p_walk = m.evaluate(&[key(b'W'), key(b'Z')], &dt_mouse, &c, 150_000);
        assert!((p_walk.left_y - 0.45).abs() < 1e-4);

        // Press F (enter vehicle) -> sends Y and toggles into Driving mode.
        let p_enter = m.evaluate(&[key(b'F')], &dt_mouse, &c, 500_000);
        assert_ne!(p_enter.buttons & Y, 0);
        assert_eq!(m.mode, InputMode::Driving);
        // Release F.
        let _ = m.evaluate(&[], &dt_mouse, &c, 550_000);

        // Driving: W ramps RT (throttle), D ramps left_x (steering), Space hits RB (handbrake), E hits LS (horn).
        let p_drv1 = m.evaluate(&[key(b'W'), key(b'D'), key(0x20), key(b'E')], &dt_mouse, &c, 600_000);
        assert!((p_drv1.right_trigger - 0.5).abs() < 1e-4);
        assert!((p_drv1.left_x - 0.5).abs() < 1e-4);
        assert_eq!(p_drv1.buttons & (RIGHT_SHOULDER | LEFT_STICK), RIGHT_SHOULDER | LEFT_STICK);
        let p_drv2 = m.evaluate(&[key(b'W'), key(b'D')], &dt_mouse, &c, 650_000);
        assert!((p_drv2.right_trigger - 1.0).abs() < 1e-4);
        assert!((p_drv2.left_x - 1.0).abs() < 1e-4);

        // Press F7 -> switch directly to Flying mode: A/D = LB/RB yaw, W = RT throttle, G = LS gear.
        let _ = m.evaluate(&[key(0x76)], &dt_mouse, &c, 700_000);
        assert_eq!(m.mode, InputMode::Flying);
        let p_fly = m.evaluate(&[key(b'A'), key(b'W'), key(b'G')], &dt_mouse, &c, 750_000);
        assert_eq!(p_fly.buttons & (LEFT_SHOULDER | LEFT_STICK), LEFT_SHOULDER | LEFT_STICK);
        assert_eq!(p_fly.right_trigger, 1.0);
    }

    #[test]
    fn gta5_wheel_stick_accumulates_and_chords_macros_scroll_work() {
        let c = Controls::gta5_default();
        let mut m = InputMachine::default();

        // Hold Tab (weapon wheel LB) and nudge mouse right-up -> stick accumulates and stays locked even when dx=dy=0.
        let move_ru = Mouse { dx: 150, dy: -150, dt: 0.016, ..Default::default() };
        let p1 = m.evaluate(&[key(0x09)], &move_ru, &c, 100_000);
        assert_ne!(p1.buttons & LEFT_SHOULDER, 0);
        assert!(p1.right_x > 0.5 && p1.right_y > 0.5);
        let still = Mouse { dt: 0.016, ..Default::default() };
        let p2 = m.evaluate(&[key(0x09)], &still, &c, 116_000);
        assert!((p2.right_x - p1.right_x).abs() < 1e-5 && (p2.right_y - p1.right_y).abs() < 1e-5);
        // Release Tab -> grace frames keep sector for registration, then snap back to 0.
        let p3 = m.evaluate(&[], &still, &c, 132_000);
        assert!(p3.right_x > 0.5);
        let _ = m.evaluate(&[], &still, &c, 148_000);
        let p5 = m.evaluate(&[], &still, &c, 164_000);
        assert_eq!((p5.right_x, p5.right_y), (0.0, 0.0));

        // Caps Lock -> LS + RS chord; M -> 650 ms View hold macro.
        let p_chord = m.evaluate(&[key(0x14), key(b'M')], &still, &c, 200_000);
        assert_eq!(p_chord.buttons & (LEFT_STICK | RIGHT_STICK | VIEW), LEFT_STICK | RIGHT_STICK | VIEW);
        let p_hold = m.evaluate(&[], &still, &c, 500_000);
        assert_ne!(p_hold.buttons & VIEW, 0, "M macro holds View for 650 ms");
        let p_done = m.evaluate(&[], &still, &c, 900_000);
        assert_eq!(p_done.buttons & VIEW, 0);

        // Scroll up while aiming (RMB) pulses D-Pad Up (sniper zoom) for 45 ms.
        let scroll_aim = Mouse { buttons: vec![0x02], wheel: 120, dt: 0.016, ..Default::default() };
        let p_zoom = m.evaluate(&[], &scroll_aim, &c, 1_000_000);
        assert_ne!(p_zoom.buttons & UP, 0);
        let p_zoom_end = m.evaluate(&[], &still, &c, 1_060_000);
        assert_eq!(p_zoom_end.buttons & UP, 0);
    }

    #[test]
    fn gta5_ads_scaling_and_nonlinear_curve_soften_micro_aim() {
        let c = Controls::gta5_default();
        let (hip_x, _) = mouse_stick_scaled(300.0, 0.0, &c, 1.0);
        let (ads_x, _) = mouse_stick_scaled(300.0, 0.0, &c, c.ads_scale);
        assert!(hip_x > ads_x && ads_x >= c.deadzone);
        // Curve > 1.0 gives gentler push than linear (curve = 1.0) at low velocity.
        let linear = Controls { mouse_curve: 1.0, ..c.clone() };
        let (lin_x, _) = mouse_stick_scaled(300.0, 0.0, &linear, 1.0);
        assert!(hip_x < lin_x);
    }
}
