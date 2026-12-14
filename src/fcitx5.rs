//! Direct Fcitx5 D-Bus Frontend Bridge for Linux (`org.fcitx.Fcitx.InputMethod1` /
//! `org.fcitx.Fcitx.InputContext1`).
//!
//! ## Why this exists
//! On Linux (especially Wayland compositors such as GNOME Mutter, labwc, wayfire, or Sway with
//! an On-Screen Keyboard like `squeekboard`), `winit 0.30`'s Wayland backend only implements
//! `zwp_text_input_v3`. In those environments:
//! - The compositor's `zwp_text_input_v3` is often bound to the On-Screen Keyboard (or IBus)
//!   rather than Fcitx5 (Wayland's `zwp_input_method_v2` permits only one client per seat, and
//!   GNOME Mutter doesn't expose `zwp_input_method_v2` to Fcitx5 at all).
//! - As a result, enabling `winit`'s built-in IME (`window.set_ime_allowed(true)`) pops up the
//!   On-Screen Keyboard while Fcitx5 receives no focus or key events at all.
//! - Conversely, disabling `winit`'s built-in IME (`PlatformOutput::ime = None`) to hide the
//!   On-Screen Keyboard also disables `winit`'s IME channel.
//! - Even on X11/XWayland, `winit 0.30.13`'s `Ime::set_ime_allowed(true)` recreates the XIC
//!   without calling `XSetICFocus`, leaving Fcitx5's XIM server unfocused.
//!
//! Standard Linux toolkits (`GTK_IM_MODULE=fcitx`, `QT_IM_MODULE=fcitx`, SDL2's `SDL_fcitx.c`)
//! talk directly to Fcitx5 over session D-Bus via `org.fcitx.Fcitx.InputMethod1` and
//! `org.fcitx.Fcitx.InputContext1`.
//!
//! By speaking this same D-Bus protocol directly:
//! 1. `Super (Meta / Win) + normal key` shortcuts (as well as `Ctrl+Space`, `Zenkaku_Hankaku`,
//!    etc.) are forwarded to Fcitx5 with `FcitxKeyState::Super (1 << 6)` via `ProcessKeyEvent`,
//!    so input-method switching works reliably even though `winit` / `egui` never bubble unhandled
//!    keys back to the compositor.
//! 2. Preedit (`UpdateFormattedPreedit` / `UpdateClientSideUI`) and committed text (`CommitString`)
//!    arrive via D-Bus signals and are injected as `egui::Event::Ime(egui::ImeEvent::...)`.
//! 3. Fcitx5 Japanese input works completely independently of Wayland's `zwp_text_input_v3`,
//!    so the Wayland On-Screen Keyboard can be kept hidden (`osk_hidden = true`, suppressing
//!    `PlatformOutput::ime`) while Fcitx5 hardware-keyboard input works seamlessly.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::ops::Range;

/// Fcitx5 modifier bitmask flags (`fcitx::KeyState`).
pub const FCITX_STATE_SHIFT: u32 = 1 << 0;
pub const FCITX_STATE_CTRL: u32 = 1 << 2;
pub const FCITX_STATE_ALT: u32 = 1 << 3;
pub const FCITX_STATE_SUPER: u32 = 1 << 6;

/// Fcitx5 input context capability flags (`fcitx::CapabilityFlag`).
pub const FCITX_CAPABILITY_PREEDIT: u64 = 1 << 1;
pub const FCITX_CAPABILITY_CLIENT_SIDE_CONTROL_STATE: u64 = 1 << 2;
pub const FCITX_CAPABILITY_FORMATTED_PREEDIT: u64 = 1 << 4;
pub const FCITX_DEFAULT_CAPABILITIES: u64 = FCITX_CAPABILITY_PREEDIT | FCITX_CAPABILITY_FORMATTED_PREEDIT;

/// Builds the Fcitx5 `state` modifier bitmask from `egui::Modifiers` and tracked `Super` state.
pub fn fcitx_modifier_state(modifiers: egui::Modifiers, super_down: bool) -> u32 {
    let mut state = 0u32;
    if modifiers.shift {
        state |= FCITX_STATE_SHIFT;
    }
    if modifiers.ctrl || (!cfg!(target_os = "macos") && modifiers.command) {
        state |= FCITX_STATE_CTRL;
    }
    if modifiers.alt {
        state |= FCITX_STATE_ALT;
    }
    if super_down || modifiers.mac_cmd {
        state |= FCITX_STATE_SUPER;
    }
    state
}

/// Computes the X11/Wayland/Fcitx5 `state` bitmask *before* `key` is pressed or released.
///
/// In X11 / Wayland / Fcitx5 `ProcessKeyEvent(keyval, keycode, state, is_release, time)`:
/// - On a modifier key **press** (`pressed == true`), its own modifier bit is NOT set yet
///   (unless the opposite side's key of the same modifier is already held).
/// - On a modifier key **release** (`pressed == false`), its own modifier bit IS set
///   (reflecting the state immediately before release).
///
/// `egui-winit` can deliver `ModifiersChanged` either before or after `KeyboardInput`, so
/// normalizing the key's own modifier bit here prevents both missing `Super` bits on release
/// and premature modifier bits on press.
pub fn fcitx_modifier_state_for_key(
    key: egui::Key,
    physical_key: Option<egui::Key>,
    pressed: bool,
    modifiers: egui::Modifiers,
    super_down_before: bool,
) -> u32 {
    let mut state = fcitx_modifier_state(modifiers, super_down_before);
    let effective = physical_key.unwrap_or(key);
    let own_bit = match effective {
        egui::Key::ShiftLeft | egui::Key::ShiftRight => Some(FCITX_STATE_SHIFT),
        egui::Key::ControlLeft | egui::Key::ControlRight => Some(FCITX_STATE_CTRL),
        egui::Key::AltLeft | egui::Key::AltRight => Some(FCITX_STATE_ALT),
        egui::Key::SuperLeft | egui::Key::SuperRight => Some(FCITX_STATE_SUPER),
        _ => match key {
            egui::Key::ShiftLeft | egui::Key::ShiftRight => Some(FCITX_STATE_SHIFT),
            egui::Key::ControlLeft | egui::Key::ControlRight => Some(FCITX_STATE_CTRL),
            egui::Key::AltLeft | egui::Key::AltRight => Some(FCITX_STATE_ALT),
            egui::Key::SuperLeft | egui::Key::SuperRight => Some(FCITX_STATE_SUPER),
            _ => None,
        },
    };
    if let Some(bit) = own_bit {
        if pressed {
            state &= !bit;
        } else {
            state |= bit;
        }
    }
    state
}

/// Returns `true` when `key` / `physical_key` is a left or right Super (Meta / Win) key.
pub fn is_super_key_event(key: egui::Key, physical_key: Option<egui::Key>) -> bool {
    key == egui::Key::SuperLeft
        || physical_key == Some(egui::Key::SuperLeft)
        || key == egui::Key::SuperRight
        || physical_key == Some(egui::Key::SuperRight)
}

/// Returns `true` when a key event should be forwarded to Fcitx5 even if no `egui::TextEdit`
/// currently holds focus (e.g. IM switching triggers such as `Super + <key>`, `Ctrl + Space`,
/// `Shift + Space`, `Alt + <key>`).
pub fn should_forward_key_to_fcitx(
    window_focused: bool,
    wants_kb: bool,
    key: egui::Key,
    physical_key: Option<egui::Key>,
    modifiers: egui::Modifiers,
    super_down: bool,
) -> bool {
    if !window_focused {
        return false;
    }
    if wants_kb || super_down || is_super_key_event(key, physical_key) {
        return true;
    }
    // Allow modifier keys and modifier-combo triggers (e.g. Ctrl+Space, Shift+Space, Alt+`)
    // to toggle Fcitx5 even when focus is momentarily outside a TextEdit (e.g. right after
    // opening a note or clicking a tab/tree item).
    let is_modifier_key = matches!(
        physical_key.unwrap_or(key),
        egui::Key::ShiftLeft
            | egui::Key::ShiftRight
            | egui::Key::ControlLeft
            | egui::Key::ControlRight
            | egui::Key::AltLeft
            | egui::Key::AltRight
    );
    is_modifier_key || modifiers.ctrl || modifiers.alt || modifiers.command || (modifiers.shift && key == egui::Key::Space)
}

/// Converts an `egui::Key` (plus `shift` state and optional text payload from the same frame)
/// into an X11 `(keysym, evdev_x11_keycode)` pair suitable for `org.fcitx.Fcitx.InputContext1.ProcessKeyEvent`.
///
/// X11 keycodes on Linux (evdev + 8) are used by Fcitx5 to distinguish physical keys (e.g. left/right
/// modifiers or layout-specific bindings), while `keysym` carries the logical X11 KeySym.
pub fn egui_key_to_x11_keysym_and_keycode(
    key: egui::Key,
    physical_key: Option<egui::Key>,
    shift: bool,
    text_hint: Option<&str>,
) -> (u32, u32) {
    let phys = physical_key.unwrap_or(key);
    let keycode = egui_key_to_x11_keycode(phys);

    // If a single ASCII printable char came in `text_hint` and matches a shifted/layout symbol
    // (when no Super/Ctrl/Alt is active), we still compute the canonical X11 keysym first so
    // `Super + key` (where `text_hint` may be present or absent) always gets a valid keysym.
    let keysym = match key {
        egui::Key::A => if shift { 0x0041 } else { 0x0061 },
        egui::Key::B => if shift { 0x0042 } else { 0x0062 },
        egui::Key::C => if shift { 0x0043 } else { 0x0063 },
        egui::Key::D => if shift { 0x0044 } else { 0x0064 },
        egui::Key::E => if shift { 0x0045 } else { 0x0065 },
        egui::Key::F => if shift { 0x0046 } else { 0x0066 },
        egui::Key::G => if shift { 0x0047 } else { 0x0067 },
        egui::Key::H => if shift { 0x0048 } else { 0x0068 },
        egui::Key::I => if shift { 0x0049 } else { 0x0069 },
        egui::Key::J => if shift { 0x004a } else { 0x006a },
        egui::Key::K => if shift { 0x004b } else { 0x006b },
        egui::Key::L => if shift { 0x004c } else { 0x006c },
        egui::Key::M => if shift { 0x004d } else { 0x006d },
        egui::Key::N => if shift { 0x004e } else { 0x006e },
        egui::Key::O => if shift { 0x004f } else { 0x006f },
        egui::Key::P => if shift { 0x0050 } else { 0x0070 },
        egui::Key::Q => if shift { 0x0051 } else { 0x0071 },
        egui::Key::R => if shift { 0x0052 } else { 0x0072 },
        egui::Key::S => if shift { 0x0053 } else { 0x0073 },
        egui::Key::T => if shift { 0x0054 } else { 0x0074 },
        egui::Key::U => if shift { 0x0055 } else { 0x0075 },
        egui::Key::V => if shift { 0x0056 } else { 0x0076 },
        egui::Key::W => if shift { 0x0057 } else { 0x0077 },
        egui::Key::X => if shift { 0x0058 } else { 0x0078 },
        egui::Key::Y => if shift { 0x0059 } else { 0x0079 },
        egui::Key::Z => if shift { 0x005a } else { 0x007a },

        egui::Key::Num0 => char_hint_or(text_hint, if shift { 0x0029 } else { 0x0030 }),
        egui::Key::Num1 => char_hint_or(text_hint, if shift { 0x0021 } else { 0x0031 }),
        egui::Key::Num2 => char_hint_or(text_hint, if shift { 0x0040 } else { 0x0032 }),
        egui::Key::Num3 => char_hint_or(text_hint, if shift { 0x0023 } else { 0x0033 }),
        egui::Key::Num4 => char_hint_or(text_hint, if shift { 0x0024 } else { 0x0034 }),
        egui::Key::Num5 => char_hint_or(text_hint, if shift { 0x0025 } else { 0x0035 }),
        egui::Key::Num6 => char_hint_or(text_hint, if shift { 0x005e } else { 0x0036 }),
        egui::Key::Num7 => char_hint_or(text_hint, if shift { 0x0026 } else { 0x0037 }),
        egui::Key::Num8 => char_hint_or(text_hint, if shift { 0x002a } else { 0x0038 }),
        egui::Key::Num9 => char_hint_or(text_hint, if shift { 0x0028 } else { 0x0039 }),

        egui::Key::Space => 0x0020,
        egui::Key::Minus => char_hint_or(text_hint, if shift { 0x005f } else { 0x002d }),
        egui::Key::Plus => 0x002b,
        egui::Key::Equals => char_hint_or(text_hint, if shift { 0x002b } else { 0x003d }),
        egui::Key::OpenBracket => char_hint_or(text_hint, if shift { 0x007b } else { 0x005b }),
        egui::Key::CloseBracket => char_hint_or(text_hint, if shift { 0x007d } else { 0x005d }),
        egui::Key::Backslash | egui::Key::IntlBackslash => {
            char_hint_or(text_hint, if shift { 0x007c } else { 0x005c })
        }
        egui::Key::Semicolon => char_hint_or(text_hint, if shift { 0x003a } else { 0x003b }),
        egui::Key::Colon => 0x003a,
        egui::Key::Quote => char_hint_or(text_hint, if shift { 0x0022 } else { 0x0027 }),
        egui::Key::Backtick => char_hint_or(text_hint, if shift { 0x007e } else { 0x0060 }),
        egui::Key::Comma => char_hint_or(text_hint, if shift { 0x003c } else { 0x002c }),
        egui::Key::Period => char_hint_or(text_hint, if shift { 0x003e } else { 0x002e }),
        egui::Key::Slash => char_hint_or(text_hint, if shift { 0x003f } else { 0x002f }),
        egui::Key::Pipe => 0x007c,
        egui::Key::Questionmark => 0x003f,
        egui::Key::Exclamationmark => 0x0021,
        egui::Key::OpenCurlyBracket => 0x007b,
        egui::Key::CloseCurlyBracket => 0x007d,

        egui::Key::Backspace => 0xff08,
        egui::Key::Tab => if shift { 0xfe20 } else { 0xff09 }, // XK_ISO_Left_Tab when shifted
        egui::Key::Enter => 0xff0d,
        egui::Key::Escape => 0xff1b,
        egui::Key::Insert => 0xff63,
        egui::Key::Delete => 0xffff,
        egui::Key::Home => 0xff50,
        egui::Key::ArrowLeft => 0xff51,
        egui::Key::ArrowUp => 0xff52,
        egui::Key::ArrowRight => 0xff53,
        egui::Key::ArrowDown => 0xff54,
        egui::Key::PageUp => 0xff55,
        egui::Key::PageDown => 0xff56,
        egui::Key::End => 0xff57,

        egui::Key::F1 => 0xffbe,
        egui::Key::F2 => 0xffbf,
        egui::Key::F3 => 0xffc0,
        egui::Key::F4 => 0xffc1,
        egui::Key::F5 => 0xffc2,
        egui::Key::F6 => 0xffc3,
        egui::Key::F7 => 0xffc4,
        egui::Key::F8 => 0xffc5,
        egui::Key::F9 => 0xffc6,
        egui::Key::F10 => 0xffc7,
        egui::Key::F11 => 0xffc8,
        egui::Key::F12 => 0xffc9,
        egui::Key::F13 => 0xffca,
        egui::Key::F14 => 0xffcb,
        egui::Key::F15 => 0xffcc,
        egui::Key::F16 => 0xffcd,
        egui::Key::F17 => 0xffce,
        egui::Key::F18 => 0xffcf,
        egui::Key::F19 => 0xffd0,
        egui::Key::F20 => 0xffd1,
        egui::Key::F21 => 0xffd2,
        egui::Key::F22 => 0xffd3,
        egui::Key::F23 => 0xffd4,
        egui::Key::F24 => 0xffd5,
        egui::Key::F25 => 0xffd6,
        egui::Key::F26 => 0xffd7,
        egui::Key::F27 => 0xffd8,
        egui::Key::F28 => 0xffd9,
        egui::Key::F29 => 0xffda,
        egui::Key::F30 => 0xffdb,
        egui::Key::F31 => 0xffdc,
        egui::Key::F32 => 0xffdd,
        egui::Key::F33 => 0xffde,
        egui::Key::F34 => 0xffdf,
        egui::Key::F35 => 0xffe0,

        egui::Key::ShiftLeft => 0xffe1,
        egui::Key::ShiftRight => 0xffe2,
        egui::Key::ControlLeft => 0xffe3,
        egui::Key::ControlRight => 0xffe4,
        egui::Key::AltLeft => 0xffe9,
        egui::Key::AltRight => 0xffea,
        egui::Key::SuperLeft => 0xffeb,
        egui::Key::SuperRight => 0xffec,

        egui::Key::Copy | egui::Key::Cut | egui::Key::Paste | egui::Key::BrowserBack => 0,
    };

    (keysym, keycode)
}

fn char_hint_or(text_hint: Option<&str>, fallback_keysym: u32) -> u32 {
    if let Some(s) = text_hint {
        let mut chars = s.chars();
        if let (Some(c), None) = (chars.next(), chars.next()) {
            let code = c as u32;
            if (0x20..=0x7e).contains(&code) {
                return code;
            }
        }
    }
    fallback_keysym
}

/// Maps `egui::Key` to standard Linux X11 / xkbcommon keycodes (`evdev scancode + 8`).
pub fn egui_key_to_x11_keycode(key: egui::Key) -> u32 {
    match key {
        egui::Key::Escape => 9,
        egui::Key::Num1 | egui::Key::Exclamationmark => 10,
        egui::Key::Num2 => 11,
        egui::Key::Num3 => 12,
        egui::Key::Num4 => 13,
        egui::Key::Num5 => 14,
        egui::Key::Num6 => 15,
        egui::Key::Num7 => 16,
        egui::Key::Num8 => 17,
        egui::Key::Num9 => 18,
        egui::Key::Num0 => 19,
        egui::Key::Minus => 20,
        egui::Key::Equals | egui::Key::Plus => 21,
        egui::Key::Backspace => 22,
        egui::Key::Tab => 23,
        egui::Key::Q => 24,
        egui::Key::W => 25,
        egui::Key::E => 26,
        egui::Key::R => 27,
        egui::Key::T => 28,
        egui::Key::Y => 29,
        egui::Key::U => 30,
        egui::Key::I => 31,
        egui::Key::O => 32,
        egui::Key::P => 33,
        egui::Key::OpenBracket | egui::Key::OpenCurlyBracket => 34,
        egui::Key::CloseBracket | egui::Key::CloseCurlyBracket => 35,
        egui::Key::Enter => 36,
        egui::Key::ControlLeft => 37,
        egui::Key::A => 38,
        egui::Key::S => 39,
        egui::Key::D => 40,
        egui::Key::F => 41,
        egui::Key::G => 42,
        egui::Key::H => 43,
        egui::Key::J => 44,
        egui::Key::K => 45,
        egui::Key::L => 46,
        egui::Key::Semicolon | egui::Key::Colon => 47,
        egui::Key::Quote => 48,
        egui::Key::Backtick => 49,
        egui::Key::ShiftLeft => 50,
        egui::Key::Backslash | egui::Key::Pipe => 51,
        egui::Key::Z => 52,
        egui::Key::X => 53,
        egui::Key::C => 54,
        egui::Key::V => 55,
        egui::Key::B => 56,
        egui::Key::N => 57,
        egui::Key::M => 58,
        egui::Key::Comma => 59,
        egui::Key::Period => 60,
        egui::Key::Slash | egui::Key::Questionmark => 61,
        egui::Key::ShiftRight => 62,
        egui::Key::AltLeft => 64,
        egui::Key::Space => 65,
        egui::Key::F1 => 67,
        egui::Key::F2 => 68,
        egui::Key::F3 => 69,
        egui::Key::F4 => 70,
        egui::Key::F5 => 71,
        egui::Key::F6 => 72,
        egui::Key::F7 => 73,
        egui::Key::F8 => 74,
        egui::Key::F9 => 75,
        egui::Key::F10 => 76,
        egui::Key::IntlBackslash => 94,
        egui::Key::F11 => 95,
        egui::Key::F12 => 96,
        egui::Key::ControlRight => 105,
        egui::Key::AltRight => 108,
        egui::Key::Home => 110,
        egui::Key::ArrowUp => 111,
        egui::Key::PageUp => 112,
        egui::Key::ArrowLeft => 113,
        egui::Key::ArrowRight => 114,
        egui::Key::End => 115,
        egui::Key::ArrowDown => 116,
        egui::Key::PageDown => 117,
        egui::Key::Insert => 118,
        egui::Key::Delete => 119,
        egui::Key::SuperLeft => 133,
        egui::Key::SuperRight => 134,
        _ => 0,
    }
}

/// Converts Fcitx5's `UpdateFormattedPreedit(a(si), i)` payload into `(full_text, active_range_chars)`.
///
/// In Fcitx5's D-Bus protocol, `cursor_pos_bytes` is a byte offset into the concatenated UTF-8
/// preedit string (or negative when no cursor should be shown). `egui::ImeEvent::Preedit` expects
/// `active_range_chars` in Unicode scalar (`char`) indices.
pub fn parse_formatted_preedit(
    segments: &[(String, i32)],
    cursor_pos_bytes: i32,
) -> (String, Option<Range<usize>>) {
    let mut full_text = String::new();
    for (seg, _fmt) in segments {
        full_text.push_str(seg);
    }
    if full_text.is_empty() {
        return (full_text, None);
    }
    let active_range_chars = if cursor_pos_bytes >= 0 {
        let byte_idx = (cursor_pos_bytes as usize).min(full_text.len());
        let char_idx = full_text
            .get(..byte_idx)
            .map(|s| s.chars().count())
            .unwrap_or_else(|| full_text.chars().count());
        Some(char_idx..char_idx)
    } else {
        None
    };
    (full_text, active_range_chars)
}

#[cfg(target_os = "linux")]
mod linux_dbus {
    use super::*;
    use std::sync::mpsc::{self, Receiver};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use zbus::blocking::{Connection, MessageIterator};
    use zbus::MatchRule;
    use zbus::zvariant::OwnedObjectPath;

    const FCITX_IM_IFACE: &str = "org.fcitx.Fcitx.InputMethod1";
    const FCITX_IC_IFACE: &str = "org.fcitx.Fcitx.InputContext1";

    /// Candidate `(service_name, object_path)` endpoints exposed by Fcitx5's D-Bus frontend.
    const FCITX_ENDPOINTS: &[(&str, &str)] = &[
        ("org.freedesktop.portal.Fcitx", "/org/freedesktop/portal/inputmethod"),
        ("org.fcitx.Fcitx5", "/org/freedesktop/portal/inputmethod"),
        ("org.fcitx.Fcitx5", "/inputmethod"),
    ];

    fn debug_ime_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("KOTOSHELF_DEBUG_IME")
                .map(|v| !v.is_empty() && v != "0")
                .unwrap_or(false)
        })
    }

    struct ActiveContext {
        conn: Connection,
        service: &'static str,
        ic_path: String,
        rx: Receiver<egui::ImeEvent>,
        focused: bool,
        last_cursor_rect: Option<(i32, i32, i32, i32)>,
        preedit_active: bool,
    }

    /// Direct D-Bus client for Fcitx5 (`org.fcitx.Fcitx.InputContext1`).
    pub struct Fcitx5Bridge {
        active: Option<ActiveContext>,
        last_connect_attempt: Option<Instant>,
        egui_ctx: Arc<Mutex<Option<egui::Context>>>,
    }

    impl Default for Fcitx5Bridge {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Fcitx5Bridge {
        pub fn new() -> Self {
            let mut bridge = Self {
                active: None,
                last_connect_attempt: None,
                egui_ctx: Arc::new(Mutex::new(None)),
            };
            bridge.try_connect();
            bridge
        }

        /// Returns `true` when connected to a running Fcitx5 D-Bus input context.
        pub fn is_connected(&self) -> bool {
            self.active.is_some()
        }

        fn ensure_connected(&mut self) -> bool {
            if self.active.is_some() {
                return true;
            }
            let should_retry = match self.last_connect_attempt {
                Some(last) => last.elapsed() >= Duration::from_secs(3),
                None => true,
            };
            if should_retry {
                self.try_connect();
            }
            self.active.is_some()
        }

        fn set_focus(&mut self, desired_focus: bool) -> bool {
            let mut disconnect = false;
            let result = {
                let Some(active) = &mut self.active else {
                    return false;
                };
                if desired_focus == active.focused {
                    return true;
                }
                let method = if desired_focus { "FocusIn" } else { "FocusOut" };
                if debug_ime_enabled() {
                    eprintln!("[kotoshelf-ime] {method} -> {} {}", active.service, active.ic_path);
                }
                match active.conn.call_method(
                    Some(active.service),
                    active.ic_path.as_str(),
                    Some(FCITX_IC_IFACE),
                    method,
                    &(),
                ) {
                    Ok(_) => {
                        active.focused = desired_focus;
                        true
                    }
                    Err(err) => {
                        if debug_ime_enabled() {
                            eprintln!("[kotoshelf-ime] {method} failed: {err}");
                        }
                        disconnect = true;
                        false
                    }
                }
            };
            if disconnect {
                self.active = None;
            }
            result
        }

        fn try_connect(&mut self) {
            self.last_connect_attempt = Some(Instant::now());
            let conn = match Connection::session() {
                Ok(c) => c,
                Err(err) => {
                    if debug_ime_enabled() {
                        eprintln!("[kotoshelf-ime] Connection::session failed: {err}");
                    }
                    return;
                }
            };
            let display_kind = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                "wayland"
            } else {
                "x11"
            };
            let args: Vec<(&str, &str)> = vec![("program", "kotoshelf"), ("display", display_kind)];

            for &(service, im_path) in FCITX_ENDPOINTS {
                let reply = conn.call_method(
                    Some(service),
                    im_path,
                    Some(FCITX_IM_IFACE),
                    "CreateInputContext",
                    &(args.as_slice(),),
                );
                let msg = match reply {
                    Ok(m) => m,
                    Err(err) => {
                        if debug_ime_enabled() {
                            eprintln!("[kotoshelf-ime] CreateInputContext failed on {service} {im_path}: {err}");
                        }
                        continue;
                    }
                };
                let ic_path_str = if let Ok((path, _uuid)) = msg.body().deserialize::<(OwnedObjectPath, Vec<u8>)>() {
                    path.to_string()
                } else if let Ok(path) = msg.body().deserialize::<OwnedObjectPath>() {
                    path.to_string()
                } else {
                    continue;
                };

                if debug_ime_enabled() {
                    eprintln!("[kotoshelf-ime] Connected to {service} {ic_path_str} (display={display_kind})");
                }

                // Enable Preedit + FormattedPreedit so Fcitx5 sends UpdateFormattedPreedit signals
                let _ = conn.call_method(
                    Some(service),
                    ic_path_str.as_str(),
                    Some(FCITX_IC_IFACE),
                    "SetCapability",
                    &(FCITX_DEFAULT_CAPABILITIES,),
                );

                // Subscribe to signals on the newly created InputContext1 path
                let Ok(rule) = MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .interface(FCITX_IC_IFACE)
                    .and_then(|b| b.path(ic_path_str.as_str()))
                    .map(|b| b.build())
                else {
                    continue;
                };
                let Ok(iter) = MessageIterator::for_match_rule(rule, &conn, Some(64)) else {
                    continue;
                };

                let (tx, rx) = mpsc::channel();
                let egui_ctx = Arc::clone(&self.egui_ctx);
                std::thread::spawn(move || {
                    let request_repaint = |ctx_slot: &Arc<Mutex<Option<egui::Context>>>| {
                        if let Ok(guard) = ctx_slot.lock() {
                            if let Some(ctx) = guard.as_ref() {
                                ctx.request_repaint();
                            }
                        }
                    };
                    for msg_res in iter {
                        let Ok(signal_msg) = msg_res else {
                            break;
                        };
                        let signal_header = signal_msg.header();
                        let Some(member) = signal_header.member().map(|m| m.as_str()) else {
                            continue;
                        };
                        match member {
                            "CommitString" => {
                                if let Ok(text) = signal_msg.body().deserialize::<String>() {
                                    if debug_ime_enabled() {
                                        eprintln!("[kotoshelf-ime] signal CommitString({text:?})");
                                    }
                                    let _ = tx.send(egui::ImeEvent::Commit(text));
                                    request_repaint(&egui_ctx);
                                }
                            }
                            "UpdateFormattedPreedit" => {
                                if let Ok((segments, cursor_pos)) =
                                    signal_msg.body().deserialize::<(Vec<(String, i32)>, i32)>()
                                {
                                    let (text, active_range_chars) =
                                        parse_formatted_preedit(&segments, cursor_pos);
                                    if debug_ime_enabled() {
                                        eprintln!(
                                            "[kotoshelf-ime] signal UpdateFormattedPreedit({text:?}, {active_range_chars:?})"
                                        );
                                    }
                                    let _ = tx.send(egui::ImeEvent::Preedit {
                                        text,
                                        active_range_chars,
                                    });
                                    request_repaint(&egui_ctx);
                                }
                            }
                            "UpdateClientSideUI" => {
                                // Fallback for engines using UpdateClientSideUI:
                                // signature is `(a(si)ia(si)a(si)a(si)iibb)`
                                #[allow(clippy::type_complexity)]
                                type ClientSideUiBody = (
                                    Vec<(String, i32)>,
                                    i32,
                                    Vec<(String, i32)>,
                                    Vec<(String, i32)>,
                                    Vec<(String, i32)>,
                                    i32,
                                    i32,
                                    bool,
                                    bool,
                                );
                                if let Ok((preedit_segs, cursor_pos, ..)) =
                                    signal_msg.body().deserialize::<ClientSideUiBody>()
                                {
                                    let (text, active_range_chars) =
                                        parse_formatted_preedit(&preedit_segs, cursor_pos);
                                    let _ = tx.send(egui::ImeEvent::Preedit {
                                        text,
                                        active_range_chars,
                                    });
                                    request_repaint(&egui_ctx);
                                }
                            }
                            _ => {}
                        }
                    }
                });

                self.active = Some(ActiveContext {
                    conn,
                    service,
                    ic_path: ic_path_str,
                    rx,
                    focused: false,
                    last_cursor_rect: None,
                    preedit_active: false,
                });
                return;
            }
        }

        fn drain_signals_into(&mut self, events: &mut Vec<egui::Event>) {
            let Some(active) = &mut self.active else {
                return;
            };
            while let Ok(ime_ev) = active.rx.try_recv() {
                match &ime_ev {
                    egui::ImeEvent::Preedit { text, .. } => {
                        if text.is_empty() && !active.preedit_active {
                            continue;
                        }
                        active.preedit_active = !text.is_empty();
                    }
                    egui::ImeEvent::Commit(_) => {
                        active.preedit_active = false;
                    }
                    _ => {}
                }
                events.push(egui::Event::Ime(ime_ev));
            }
        }

        /// Processes raw input events at the start of an `egui` frame (`raw_input_hook`):
        /// 1. Drains any pending Fcitx5 signals (`CommitString` / `UpdateFormattedPreedit`).
        /// 2. Updates Fcitx5 `FocusIn` / `FocusOut` state based on window focus.
        /// 3. Forwards key presses/releases (and modifier/shortcut triggers even if no text edit
        ///    currently has focus) to Fcitx5 via `ProcessKeyEvent(keysym, keycode, state, is_release, 0)`.
        /// 4. Removes any non-Super key event (and its paired `Event::Text`) that Fcitx5 handled,
        ///    while keeping Super modifier key events intact so downstream `filter_super_key_events`
        ///    never loses track of Super press/release transitions.
        pub fn process_raw_input(
            &mut self,
            ctx: &egui::Context,
            raw_input: &mut egui::RawInput,
            super_left_down_before: bool,
            super_right_down_before: bool,
        ) {
            if let Ok(mut guard) = self.egui_ctx.lock() {
                if guard.is_none() {
                    *guard = Some(ctx.clone());
                }
            }
            if !self.ensure_connected() {
                return;
            }

            let wants_kb = ctx.egui_wants_keyboard_input();
            let mut is_window_focused = raw_input.focused;
            let mut super_left_down = is_window_focused && super_left_down_before;
            let mut super_right_down = is_window_focused && super_right_down_before;

            if !self.set_focus(is_window_focused) {
                return;
            }

            let mut out_events = Vec::with_capacity(raw_input.events.len() + 4);
            self.drain_signals_into(&mut out_events);

            let old_events = std::mem::take(&mut raw_input.events);
            let mut idx = 0;

            while idx < old_events.len() {
                let event = &old_events[idx];
                match event {
                    egui::Event::WindowFocused(false) => {
                        is_window_focused = false;
                        super_left_down = false;
                        super_right_down = false;
                        self.set_focus(false);
                        out_events.push(event.clone());
                        idx += 1;
                    }
                    egui::Event::WindowFocused(true) => {
                        is_window_focused = true;
                        self.set_focus(true);
                        out_events.push(event.clone());
                        idx += 1;
                    }
                    egui::Event::Key {
                        key,
                        physical_key,
                        pressed,
                        modifiers,
                        ..
                    } => {
                        let is_super_left = *key == egui::Key::SuperLeft
                            || *physical_key == Some(egui::Key::SuperLeft);
                        let is_super_right = *key == egui::Key::SuperRight
                            || *physical_key == Some(egui::Key::SuperRight);
                        let is_super_key = is_super_left || is_super_right;
                        let super_down = super_left_down || super_right_down;

                        // Peek ahead to see if `egui-winit` emitted a paired `Event::Text` right
                        // after this `Event::Key { pressed: true, .. }`.
                        let next_text = if *pressed {
                            match old_events.get(idx + 1) {
                                Some(egui::Event::Text(t)) => Some(t.as_str()),
                                _ => None,
                            }
                        } else {
                            None
                        };

                        let should_forward = should_forward_key_to_fcitx(
                            is_window_focused,
                            wants_kb,
                            *key,
                            *physical_key,
                            *modifiers,
                            super_down,
                        );
                        let mut handled_by_fcitx = false;

                        if should_forward && self.set_focus(true) {
                            let state_before_toggle = fcitx_modifier_state_for_key(
                                *key,
                                *physical_key,
                                *pressed,
                                *modifiers,
                                super_down,
                            );
                            let (keysym, keycode) = egui_key_to_x11_keysym_and_keycode(
                                *key,
                                *physical_key,
                                modifiers.shift,
                                next_text,
                            );

                            if keysym != 0 {
                                let mut disconnect = false;
                                if let Some(active) = &mut self.active {
                                    match active.conn.call_method(
                                        Some(active.service),
                                        active.ic_path.as_str(),
                                        Some(FCITX_IC_IFACE),
                                        "ProcessKeyEvent",
                                        &(keysym, keycode, state_before_toggle, !*pressed, 0u32),
                                    ) {
                                        Ok(reply) => {
                                            handled_by_fcitx =
                                                reply.body().deserialize::<bool>().unwrap_or(false);
                                            if debug_ime_enabled() {
                                                eprintln!(
                                                    "[kotoshelf-ime] ProcessKeyEvent(key={key:?}, phys={physical_key:?}, keysym=0x{keysym:x}, keycode={keycode}, state=0x{state_before_toggle:x}, release={}) -> {handled_by_fcitx}",
                                                    !*pressed
                                                );
                                            }
                                        }
                                        Err(err) => {
                                            if debug_ime_enabled() {
                                                eprintln!("[kotoshelf-ime] ProcessKeyEvent failed: {err}");
                                            }
                                            disconnect = true;
                                        }
                                    }
                                }
                                if disconnect {
                                    self.active = None;
                                }
                                // Drain any CommitString / UpdateFormattedPreedit signals emitted
                                // by Fcitx5 as a result of this key event right away.
                                self.drain_signals_into(&mut out_events);
                            }
                        }

                        if is_super_left {
                            super_left_down = *pressed;
                        }
                        if is_super_right {
                            super_right_down = *pressed;
                        }

                        if handled_by_fcitx && !is_super_key {
                            // Fcitx5 consumed the key (e.g. toggled input method on `Super + key`,
                            // updated preedit, or committed converted text). Drop the raw Key event
                            // and its paired `Event::Text` so `egui::TextEdit` doesn't double-insert
                            // raw romaji or shortcut characters.
                            // Never drop Super key events themselves so `filter_super_key_events`
                            // always sees both press and release transitions.
                            if next_text.is_some() {
                                idx += 2;
                            } else {
                                idx += 1;
                            }
                        } else {
                            out_events.push(event.clone());
                            idx += 1;
                        }
                    }
                    _ => {
                        out_events.push(event.clone());
                        idx += 1;
                    }
                }
            }

            self.drain_signals_into(&mut out_events);
            raw_input.events = out_events;
        }

        /// Updates Fcitx5's candidate window position (`SetCursorRect`) and focus state at the end
        /// of the UI frame, before `PlatformOutput::ime` is cleared for On-Screen Keyboard suppression.
        pub fn update_cursor_rect_and_focus(
            &mut self,
            ctx: &egui::Context,
            caret_rect_points: Option<egui::Rect>,
        ) {
            if self.active.is_none() {
                return;
            }
            let window_focused = ctx.input(|i| i.focused);
            if !self.set_focus(window_focused) {
                return;
            }

            let mut disconnect = false;
            if let (Some(active), Some(rect)) = (&mut self.active, caret_rect_points) {
                let ppp = ctx.pixels_per_point();
                let x = (rect.min.x * ppp).round() as i32;
                let y = (rect.min.y * ppp).round() as i32;
                let w = ((rect.width() * ppp).round() as i32).max(1);
                let h = ((rect.height() * ppp).round() as i32).max(1);
                let tuple = (x, y, w, h);
                if active.last_cursor_rect != Some(tuple) {
                    if let Err(err) = active.conn.call_method(
                        Some(active.service),
                        active.ic_path.as_str(),
                        Some(FCITX_IC_IFACE),
                        "SetCursorRect",
                        &tuple,
                    ) {
                        if debug_ime_enabled() {
                            eprintln!("[kotoshelf-ime] SetCursorRect failed: {err}");
                        }
                        disconnect = true;
                    } else {
                        active.last_cursor_rect = Some(tuple);
                    }
                }
            }
            if disconnect {
                self.active = None;
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux_dbus::Fcitx5Bridge;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fcitx_modifier_state_includes_super_bit_for_ime_switching() {
        let state = fcitx_modifier_state(egui::Modifiers::NONE, true);
        assert_eq!(state, FCITX_STATE_SUPER);

        let shift_super = fcitx_modifier_state(egui::Modifiers::SHIFT, true);
        assert_eq!(shift_super, FCITX_STATE_SUPER | FCITX_STATE_SHIFT);

        let ctrl_space = fcitx_modifier_state(egui::Modifiers::CTRL, false);
        assert_eq!(ctrl_space, FCITX_STATE_CTRL);
    }

    #[test]
    fn egui_key_to_x11_keysym_and_keycode_maps_letters_space_and_super() {
        // SuperLeft -> XK_Super_L (0xffeb), keycode 133
        assert_eq!(
            egui_key_to_x11_keysym_and_keycode(
                egui::Key::SuperLeft,
                Some(egui::Key::SuperLeft),
                false,
                None,
            ),
            (0xffeb, 133)
        );
        // Unshifted 'j' -> XK_j (0x006a), keycode 44
        assert_eq!(
            egui_key_to_x11_keysym_and_keycode(
                egui::Key::J,
                Some(egui::Key::J),
                false,
                Some("j"),
            ),
            (0x006a, 44)
        );
        // Shifted 'J' -> XK_J (0x004a), keycode 44
        assert_eq!(
            egui_key_to_x11_keysym_and_keycode(
                egui::Key::J,
                Some(egui::Key::J),
                true,
                Some("J"),
            ),
            (0x004a, 44)
        );
        // Space -> XK_space (0x0020), keycode 65
        assert_eq!(
            egui_key_to_x11_keysym_and_keycode(
                egui::Key::Space,
                Some(egui::Key::Space),
                false,
                Some(" "),
            ),
            (0x0020, 65)
        );
    }

    #[test]
    fn parse_formatted_preedit_converts_utf8_byte_cursor_to_char_range() {
        // "にほんご" is 4 chars, 12 UTF-8 bytes (3 bytes per hiragana).
        // Cursor after "にほ" (6 bytes) -> char index 2..2.
        let segments = vec![("にほ".to_string(), 0), ("んご".to_string(), 0)];
        let (text, range) = parse_formatted_preedit(&segments, 6);
        assert_eq!(text, "にほんご");
        assert_eq!(range, Some(2..2));

        // Empty preedit returns None range
        let (empty_text, empty_range) = parse_formatted_preedit(&[], 0);
        assert!(empty_text.is_empty());
        assert_eq!(empty_range, None);
    }

    #[test]
    fn fcitx_modifier_state_for_key_normalizes_press_and_release_bits() {
        // SuperLeft press: own Super bit must be cleared even if super_down_before was true.
        assert_eq!(
            fcitx_modifier_state_for_key(
                egui::Key::SuperLeft,
                Some(egui::Key::SuperLeft),
                true,
                egui::Modifiers::NONE,
                true,
            ),
            0
        );
        // SuperLeft release: own Super bit must be set (pre-release state).
        assert_eq!(
            fcitx_modifier_state_for_key(
                egui::Key::SuperLeft,
                Some(egui::Key::SuperLeft),
                false,
                egui::Modifiers::NONE,
                false,
            ),
            FCITX_STATE_SUPER
        );
        // ControlLeft press when egui already set Modifiers::CTRL before the key event:
        // own Ctrl bit must be cleared so Fcitx5 sees pre-press state.
        assert_eq!(
            fcitx_modifier_state_for_key(
                egui::Key::ControlLeft,
                Some(egui::Key::ControlLeft),
                true,
                egui::Modifiers::CTRL,
                false,
            ),
            0
        );
        // ControlLeft release when egui already cleared Modifiers::CTRL:
        // own Ctrl bit must be set so Fcitx5 sees pre-release state.
        assert_eq!(
            fcitx_modifier_state_for_key(
                egui::Key::ControlLeft,
                Some(egui::Key::ControlLeft),
                false,
                egui::Modifiers::NONE,
                false,
            ),
            FCITX_STATE_CTRL
        );
        // Super + Space press: preserves FCITX_STATE_SUPER.
        assert_eq!(
            fcitx_modifier_state_for_key(
                egui::Key::Space,
                Some(egui::Key::Space),
                true,
                egui::Modifiers::NONE,
                true,
            ),
            FCITX_STATE_SUPER
        );
    }

    #[test]
    fn is_super_key_event_detects_logical_and_physical_super_keys() {
        assert!(is_super_key_event(egui::Key::SuperLeft, None));
        assert!(is_super_key_event(egui::Key::SuperRight, None));
        assert!(is_super_key_event(egui::Key::Space, Some(egui::Key::SuperLeft)));
        assert!(!is_super_key_event(egui::Key::Space, Some(egui::Key::Space)));
    }

    #[test]
    fn should_forward_key_to_fcitx_forwards_triggers_without_text_focus_and_blocks_unfocused() {
        // Window unfocused: never forward anything.
        assert!(!should_forward_key_to_fcitx(
            false,
            true,
            egui::Key::Space,
            Some(egui::Key::Space),
            egui::Modifiers::CTRL,
            true,
        ));

        // Window focused, no TextEdit focused (`wants_kb = false`):
        // Plain unmodified keys stay with the app (not forwarded to Fcitx5).
        assert!(!should_forward_key_to_fcitx(
            true,
            false,
            egui::Key::A,
            Some(egui::Key::A),
            egui::Modifiers::NONE,
            false,
        ));
        assert!(!should_forward_key_to_fcitx(
            true,
            false,
            egui::Key::F2,
            Some(egui::Key::F2),
            egui::Modifiers::NONE,
            false,
        ));

        // IM trigger shortcuts ARE forwarded even when `wants_kb = false`:
        assert!(should_forward_key_to_fcitx(
            true,
            false,
            egui::Key::SuperLeft,
            Some(egui::Key::SuperLeft),
            egui::Modifiers::NONE,
            false,
        ));
        assert!(should_forward_key_to_fcitx(
            true,
            false,
            egui::Key::Space,
            Some(egui::Key::Space),
            egui::Modifiers::NONE,
            true,
        ));
        assert!(should_forward_key_to_fcitx(
            true,
            false,
            egui::Key::Space,
            Some(egui::Key::Space),
            egui::Modifiers::CTRL,
            false,
        ));
        assert!(should_forward_key_to_fcitx(
            true,
            false,
            egui::Key::Space,
            Some(egui::Key::Space),
            egui::Modifiers::SHIFT,
            false,
        ));
        assert!(should_forward_key_to_fcitx(
            true,
            false,
            egui::Key::Backtick,
            Some(egui::Key::Backtick),
            egui::Modifiers::ALT,
            false,
        ));

        // Window focused + TextEdit focused (`wants_kb = true`): normal keys are forwarded.
        assert!(should_forward_key_to_fcitx(
            true,
            true,
            egui::Key::A,
            Some(egui::Key::A),
            egui::Modifiers::NONE,
            false,
        ));
    }
}
