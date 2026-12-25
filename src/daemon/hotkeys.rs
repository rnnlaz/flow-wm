//! Built-in Win32 `RegisterHotKey` manager for `flowd`.
//!
//! Registers hotkeys on the daemon main thread with `MOD_NOREPEAT` so `WM_HOTKEY`
//! messages arrive directly in the main Win32 message pump without low-level
//! `WH_KEYBOARD_LL` hooks. When `scoped_to_managed` is enabled, management
//! hotkeys are registered only while a managed tiled window is foreground and
//! unregistered as soon as focus leaves to any unmanaged, floating, or system
//! window.

use std::collections::HashMap;
use std::collections::HashSet;

use windows::Win32::UI::Input::KeyboardAndMouse::HOT_KEY_MODIFIERS;
use windows::Win32::UI::Input::KeyboardAndMouse::MOD_ALT;
use windows::Win32::UI::Input::KeyboardAndMouse::MOD_CONTROL;
use windows::Win32::UI::Input::KeyboardAndMouse::MOD_NOREPEAT;
use windows::Win32::UI::Input::KeyboardAndMouse::MOD_SHIFT;
use windows::Win32::UI::Input::KeyboardAndMouse::MOD_WIN;
use windows::Win32::UI::Input::KeyboardAndMouse::RegisterHotKey;
use windows::Win32::UI::Input::KeyboardAndMouse::UnregisterHotKey;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_BACK;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_DELETE;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_DOWN;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_F1;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_LEFT;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_OEM_COMMA;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_OEM_PERIOD;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_RETURN;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_RIGHT;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_SPACE;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_TAB;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_UP;

use crate::common::Direction;
use crate::config::types::HotkeyConfig;
use crate::ipc::message::SocketMessage;
use crate::ipc::message::WindowMode;

/// A single Win32 hotkey binding mapped to an internal [`SocketMessage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HotkeyBinding {
    /// Win32 hotkey identifier passed to `RegisterHotKey` / `UnregisterHotKey`.
    pub(super) id: i32,
    /// Modifier bitmask (without `MOD_NOREPEAT`, which is OR'd at registration).
    pub(super) modifiers: HOT_KEY_MODIFIERS,
    /// Win32 virtual-key code.
    pub(super) vk: u32,
    /// Human-readable label for warning/debug logs.
    pub(super) label: String,
    /// Daemon command dispatched when this hotkey fires.
    pub(super) message: SocketMessage,
}

/// Manages Win32 `RegisterHotKey` registrations on the daemon main thread.
///
/// Must live on the thread that runs the Win32 message pump (`FlowWM::run`).
/// All registered hotkey IDs are automatically unregistered on [`Drop`].
pub(super) struct HotkeyManager {
    enabled: bool,
    scoped_to_managed: bool,
    global_binding: Option<HotkeyBinding>,
    managed_bindings: Vec<HotkeyBinding>,
    registered_global_id: Option<i32>,
    registered_managed_ids: Vec<i32>,
    managed_active: bool,
    id_to_message: HashMap<i32, SocketMessage>,
}

impl HotkeyManager {
    /// Build a manager from configuration without registering Win32 hotkeys yet.
    ///
    /// Call [`activate`](Self::activate) on the daemon main thread to begin
    /// registering hotkeys.
    #[must_use]
    pub(super) fn new(config: &HotkeyConfig) -> Self {
        let (global_binding, managed_bindings) = if config.enabled {
            build_hotkey_bindings(config)
        } else {
            (None, Vec::new())
        };

        let mut id_to_message = HashMap::new();
        if let Some(ref binding) = global_binding {
            id_to_message.insert(binding.id, binding.message.clone());
        }
        for binding in &managed_bindings {
            id_to_message.insert(binding.id, binding.message.clone());
        }

        Self {
            enabled: config.enabled,
            scoped_to_managed: config.scoped_to_managed,
            global_binding,
            managed_bindings,
            registered_global_id: None,
            registered_managed_ids: Vec::new(),
            managed_active: false,
            id_to_message,
        }
    }

    /// Construct a disabled manager that never invokes Win32 hotkey APIs.
    #[cfg(test)]
    #[must_use]
    pub(super) fn disabled() -> Self {
        Self::new(&HotkeyConfig::default())
    }

    /// Whether built-in hotkeys are enabled in the active configuration.
    #[must_use]
    pub(super) fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Look up the [`SocketMessage`] associated with a `WM_HOTKEY` identifier.
    #[must_use]
    pub(super) fn message_for_id(&self, id: i32) -> Option<&SocketMessage> {
        self.id_to_message.get(&id)
    }

    /// Register the global hotkey and synchronize managed hotkeys for the
    /// initial foreground state.
    pub(super) fn activate(&mut self, foreground_is_managed_tiled: bool) {
        if !self.enabled {
            return;
        }
        self.register_global();
        self.set_managed_active(foreground_is_managed_tiled);
    }

    /// Synchronize managed-window hotkey registration with whether the current
    /// OS foreground window is a managed active tiled window.
    ///
    /// No-op when hotkeys are disabled or when the desired registration state
    /// already matches the current state.
    pub(super) fn set_managed_active(&mut self, foreground_is_managed_tiled: bool) {
        if !self.enabled {
            return;
        }
        let should_register = !self.scoped_to_managed || foreground_is_managed_tiled;
        if should_register == self.managed_active {
            return;
        }
        if should_register {
            self.register_managed();
        } else {
            self.unregister_managed();
        }
    }

    /// Unregister all active hotkeys, rebuild bindings from `config`, and
    /// re-activate according to `foreground_is_managed_tiled`.
    pub(super) fn reconfigure(&mut self, config: &HotkeyConfig, foreground_is_managed_tiled: bool) {
        self.unregister_all();
        *self = Self::new(config);
        self.activate(foreground_is_managed_tiled);
    }

    /// Unregister every hotkey currently registered with Win32.
    pub(super) fn unregister_all(&mut self) {
        self.unregister_managed();
        if let Some(id) = self.registered_global_id.take() {
            unregister_hotkey(id);
        }
    }

    fn register_global(&mut self) {
        if self.registered_global_id.is_some() {
            return;
        }
        if let Some(ref binding) = self.global_binding
            && register_hotkey(binding)
        {
            self.registered_global_id = Some(binding.id);
        }
    }

    fn register_managed(&mut self) {
        self.managed_active = true;
        for binding in &self.managed_bindings {
            if register_hotkey(binding) {
                self.registered_managed_ids.push(binding.id);
            }
        }
        log::debug!(
            "hotkeys: registered {} managed binding(s)",
            self.registered_managed_ids.len()
        );
    }

    fn unregister_managed(&mut self) {
        if !self.managed_active && self.registered_managed_ids.is_empty() {
            return;
        }
        let count = self.registered_managed_ids.len();
        for id in self.registered_managed_ids.drain(..) {
            unregister_hotkey(id);
        }
        self.managed_active = false;
        log::debug!("hotkeys: unregistered {count} managed binding(s)");
    }
}

impl Drop for HotkeyManager {
    fn drop(&mut self) {
        self.unregister_all();
    }
}

/// Register a single Win32 hotkey on the current thread with `MOD_NOREPEAT`.
fn register_hotkey(binding: &HotkeyBinding) -> bool {
    let mods = binding.modifiers | MOD_NOREPEAT;
    // SAFETY: `None` registers a thread-level hotkey delivered as `WM_HOTKEY`
    // to this thread's message queue; `id` is unique within this process.
    match unsafe { RegisterHotKey(None, binding.id, mods, binding.vk) } {
        Ok(()) => true,
        Err(e) => {
            log::warn!(
                "hotkeys: failed to register '{}' (id={}, vk={:#x}): {e}",
                binding.label,
                binding.id,
                binding.vk
            );
            false
        }
    }
}

/// Unregister a single Win32 hotkey ID from the current thread.
fn unregister_hotkey(id: i32) {
    // SAFETY: `None` matches the thread-level registration in `register_hotkey`.
    if let Err(e) = unsafe { UnregisterHotKey(None, id) } {
        log::debug!("hotkeys: UnregisterHotKey failed for id={id}: {e}");
    }
}

/// Hook point for the `o` column-width cycle hotkey.
///
/// Dispatches `ExpandColumn` on `master`; branches with a dedicated
/// `CycleColumnWidth` message can swap this single helper.
fn column_width_cycle_message() -> SocketMessage {
    SocketMessage::ExpandColumn
}

/// Parse a modifier specification such as `"win"`, `"ctrl+alt"`, or `"alt"`.
pub(super) fn parse_modifiers(spec: &str) -> Result<HOT_KEY_MODIFIERS, String> {
    let mut mods = HOT_KEY_MODIFIERS(0);
    let mut count = 0usize;

    for raw in spec.split('+') {
        let token = raw.trim().to_ascii_lowercase();
        if token.is_empty() {
            return Err(format!("empty modifier token in '{spec}'"));
        }
        let flag = match token.as_str() {
            "win" | "super" | "meta" | "lwin" | "rwin" => MOD_WIN,
            "ctrl" | "control" => MOD_CONTROL,
            "alt" => MOD_ALT,
            "shift" => MOD_SHIFT,
            _ => return Err(format!("unknown modifier '{token}' in '{spec}'")),
        };
        mods |= flag;
        count += 1;
    }

    if count == 0 || mods.0 == 0 {
        return Err(format!("modifier specification '{spec}' is empty"));
    }
    Ok(mods)
}

/// Parse a single key token into its Win32 virtual-key code.
pub(super) fn parse_vk(key: &str) -> Result<u32, String> {
    let token = key.trim().to_ascii_lowercase();
    if token.is_empty() {
        return Err("key token is empty".into());
    }

    if token.len() == 1 {
        let byte = token.as_bytes()[0];
        if byte.is_ascii_lowercase() {
            return Ok(u32::from(byte.to_ascii_uppercase()));
        }
        if byte.is_ascii_digit() {
            return Ok(u32::from(byte));
        }
        if byte == b',' {
            return Ok(u32::from(VK_OEM_COMMA.0));
        }
        if byte == b'.' {
            return Ok(u32::from(VK_OEM_PERIOD.0));
        }
    }

    let vk = match token.as_str() {
        "left" => u32::from(VK_LEFT.0),
        "up" => u32::from(VK_UP.0),
        "right" => u32::from(VK_RIGHT.0),
        "down" => u32::from(VK_DOWN.0),
        "comma" => u32::from(VK_OEM_COMMA.0),
        "period" => u32::from(VK_OEM_PERIOD.0),
        "space" => u32::from(VK_SPACE.0),
        "tab" => u32::from(VK_TAB.0),
        "enter" | "return" => u32::from(VK_RETURN.0),
        "esc" | "escape" => u32::from(VK_ESCAPE.0),
        "backspace" => u32::from(VK_BACK.0),
        "delete" | "del" => u32::from(VK_DELETE.0),
        _ => {
            if let Some(num) = token.strip_prefix('f').and_then(|s| s.parse::<u32>().ok())
                && (1..=24).contains(&num)
            {
                return Ok(u32::from(VK_F1.0) + (num - 1));
            }
            return Err(format!("unknown key '{key}'"));
        }
    };
    Ok(vk)
}

/// Parse a full hotkey chord such as `"ctrl+alt+d"` or `"win+shift+d"`.
pub(super) fn parse_hotkey_combo(spec: &str) -> Result<(HOT_KEY_MODIFIERS, u32), String> {
    let parts: Vec<&str> = spec.split('+').map(str::trim).collect();
    if parts.len() < 2 {
        return Err(format!(
            "hotkey '{spec}' must include at least one modifier and a key"
        ));
    }

    let (key_part, mod_parts) = parts
        .split_last()
        .ok_or_else(|| format!("hotkey '{spec}' is empty"))?;
    let mod_spec = mod_parts.join("+");
    let mods = parse_modifiers(&mod_spec)?;
    let vk = parse_vk(key_part)?;
    Ok((mods, vk))
}

/// Build the global toggle binding and managed-window bindings from config.
///
/// Deduplicates `(modifiers, vk)` pairs so configurations like `modifier = "ctrl+alt"`
/// (where `base | MOD_CONTROL == base`) or a `toggle_key` that collides with a
/// managed chord never attempt duplicate Win32 registrations.
pub(super) fn build_hotkey_bindings(
    config: &HotkeyConfig,
) -> (Option<HotkeyBinding>, Vec<HotkeyBinding>) {
    let mut next_id = 1i32;
    let mut seen: HashSet<(u32, u32)> = HashSet::new();

    let global_binding = match parse_hotkey_combo(&config.toggle_key) {
        Ok((modifiers, vk)) => {
            let id = next_id;
            next_id += 1;
            seen.insert((modifiers.0, vk));
            Some(HotkeyBinding {
                id,
                modifiers,
                vk,
                label: config.toggle_key.clone(),
                message: SocketMessage::SetWindow {
                    mode: WindowMode::Cycle,
                },
            })
        }
        Err(e) => {
            log::warn!("hotkeys: invalid toggle_key '{}': {e}", config.toggle_key);
            None
        }
    };

    let base = match parse_modifiers(&config.modifier) {
        Ok(m) => m,
        Err(e) => {
            log::warn!("hotkeys: invalid modifier '{}': {e}", config.modifier);
            return (global_binding, Vec::new());
        }
    };

    let base_label = config.modifier.trim();
    let mut managed = Vec::new();
    let mut push = |extra: HOT_KEY_MODIFIERS, suffix: &str, vk: u32, message: SocketMessage| {
        let modifiers = base | extra;
        if !seen.insert((modifiers.0, vk)) {
            log::debug!("hotkeys: skipping duplicate binding '{base_label}+{suffix}'");
            return;
        }
        let id = next_id;
        next_id += 1;
        managed.push(HotkeyBinding {
            id,
            modifiers,
            vk,
            label: format!("{base_label}+{suffix}"),
            message,
        });
    };

    let none = HOT_KEY_MODIFIERS(0);
    let shift = MOD_SHIFT;
    let ctrl = MOD_CONTROL;
    let ctrl_shift = MOD_CONTROL | MOD_SHIFT;

    // Horizontal navigation, move, merge, promote (j/Left and k/Right).
    for (name, vk) in [("j", u32::from(b'J')), ("left", u32::from(VK_LEFT.0))] {
        push(none, name, vk, SocketMessage::FocusLeft);
        push(
            shift,
            &format!("shift+{name}"),
            vk,
            SocketMessage::MoveWindow {
                direction: Direction::Left,
            },
        );
        push(
            ctrl,
            &format!("ctrl+{name}"),
            vk,
            SocketMessage::MergeColumn {
                direction: Direction::Left,
            },
        );
        push(
            ctrl_shift,
            &format!("ctrl+shift+{name}"),
            vk,
            SocketMessage::Promote {
                direction: Direction::Left,
            },
        );
    }

    for (name, vk) in [("k", u32::from(b'K')), ("right", u32::from(VK_RIGHT.0))] {
        push(none, name, vk, SocketMessage::FocusRight);
        push(
            shift,
            &format!("shift+{name}"),
            vk,
            SocketMessage::MoveWindow {
                direction: Direction::Right,
            },
        );
        push(
            ctrl,
            &format!("ctrl+{name}"),
            vk,
            SocketMessage::MergeColumn {
                direction: Direction::Right,
            },
        );
        push(
            ctrl_shift,
            &format!("ctrl+shift+{name}"),
            vk,
            SocketMessage::Promote {
                direction: Direction::Right,
            },
        );
    }

    // Vertical navigation and move (Up / Down).
    push(none, "up", u32::from(VK_UP.0), SocketMessage::FocusUp);
    push(
        shift,
        "shift+up",
        u32::from(VK_UP.0),
        SocketMessage::MoveWindow {
            direction: Direction::Up,
        },
    );
    push(none, "down", u32::from(VK_DOWN.0), SocketMessage::FocusDown);
    push(
        shift,
        "shift+down",
        u32::from(VK_DOWN.0),
        SocketMessage::MoveWindow {
            direction: Direction::Down,
        },
    );

    // Column width, center, close.
    push(
        none,
        ",",
        u32::from(VK_OEM_COMMA.0),
        SocketMessage::ShrinkColumn,
    );
    push(
        none,
        ".",
        u32::from(VK_OEM_PERIOD.0),
        SocketMessage::ExpandColumn,
    );
    push(none, "o", u32::from(b'O'), column_width_cycle_message());
    push(none, "c", u32::from(b'C'), SocketMessage::Center);
    push(none, "q", u32::from(b'Q'), SocketMessage::CloseWindow);

    // Workspaces 1..=9 and 0 -> 10.
    for workspace_id in 1..=10u32 {
        let key_char = if workspace_id == 10 {
            '0'
        } else {
            char::from(b'0' + workspace_id as u8)
        };
        let vk = u32::from(key_char as u8);
        push(
            none,
            &key_char.to_string(),
            vk,
            SocketMessage::SwitchWorkspace { workspace_id },
        );
        push(
            shift,
            &format!("shift+{key_char}"),
            vk,
            SocketMessage::MoveWindowToWorkspace { workspace_id },
        );
    }

    (global_binding, managed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_modifiers_supports_single_and_combined() {
        assert_eq!(parse_modifiers("win"), Ok(MOD_WIN));
        assert_eq!(parse_modifiers("SUPER"), Ok(MOD_WIN));
        assert_eq!(parse_modifiers("ctrl+alt"), Ok(MOD_CONTROL | MOD_ALT));
        assert_eq!(
            parse_modifiers(" Ctrl + Shift + Alt "),
            Ok(MOD_CONTROL | MOD_SHIFT | MOD_ALT)
        );
    }

    #[test]
    fn parse_modifiers_rejects_empty_and_unknown() {
        assert!(parse_modifiers("").is_err());
        assert!(parse_modifiers("win+").is_err());
        assert!(parse_modifiers("win+bogus").is_err());
    }

    #[test]
    fn parse_vk_maps_letters_digits_punctuation_and_named_keys() {
        assert_eq!(parse_vk("d"), Ok(0x44));
        assert_eq!(parse_vk("J"), Ok(0x4a));
        assert_eq!(parse_vk("0"), Ok(0x30));
        assert_eq!(parse_vk("9"), Ok(0x39));
        assert_eq!(parse_vk(","), Ok(u32::from(VK_OEM_COMMA.0)));
        assert_eq!(parse_vk("."), Ok(u32::from(VK_OEM_PERIOD.0)));
        assert_eq!(parse_vk("left"), Ok(u32::from(VK_LEFT.0)));
        assert_eq!(parse_vk("right"), Ok(u32::from(VK_RIGHT.0)));
        assert_eq!(parse_vk("up"), Ok(u32::from(VK_UP.0)));
        assert_eq!(parse_vk("down"), Ok(u32::from(VK_DOWN.0)));
        assert_eq!(parse_vk("f1"), Ok(u32::from(VK_F1.0)));
        assert_eq!(parse_vk("f12"), Ok(u32::from(VK_F1.0) + 11));
        assert!(parse_vk("").is_err());
        assert!(parse_vk("f25").is_err());
        assert!(parse_vk("unknown_key").is_err());
    }

    #[test]
    fn parse_hotkey_combo_splits_modifiers_and_vk() {
        assert_eq!(
            parse_hotkey_combo("ctrl+alt+d"),
            Ok((MOD_CONTROL | MOD_ALT, 0x44))
        );
        assert_eq!(
            parse_hotkey_combo("win+shift+d"),
            Ok((MOD_WIN | MOD_SHIFT, 0x44))
        );
        assert!(parse_hotkey_combo("d").is_err());
        assert!(parse_hotkey_combo("ctrl+").is_err());
    }

    #[test]
    fn build_bindings_default_config_contains_all_expected_actions() {
        let cfg = HotkeyConfig {
            enabled: true,
            ..HotkeyConfig::default()
        };
        let (global, managed) = build_hotkey_bindings(&cfg);

        let global = global.expect("global toggle binding");
        assert_eq!(global.modifiers, MOD_CONTROL | MOD_ALT);
        assert_eq!(global.vk, 0x44);
        assert_eq!(
            global.message,
            SocketMessage::SetWindow {
                mode: WindowMode::Cycle,
            }
        );

        // 4*(j,Left,k,Right) + 2*(Up,Down) + 5*(, . o c q) + 20*(1..=0 + Shift) = 45
        assert_eq!(managed.len(), 45);

        let find = |mods: HOT_KEY_MODIFIERS, vk: u32| {
            managed
                .iter()
                .find(|b| b.modifiers == mods && b.vk == vk)
                .map(|b| &b.message)
        };

        assert_eq!(
            find(MOD_WIN, u32::from(b'J')),
            Some(&SocketMessage::FocusLeft)
        );
        assert_eq!(
            find(MOD_WIN | MOD_SHIFT, u32::from(VK_LEFT.0)),
            Some(&SocketMessage::MoveWindow {
                direction: Direction::Left,
            })
        );
        assert_eq!(
            find(MOD_WIN | MOD_CONTROL, u32::from(b'K')),
            Some(&SocketMessage::MergeColumn {
                direction: Direction::Right,
            })
        );
        assert_eq!(
            find(MOD_WIN | MOD_CONTROL | MOD_SHIFT, u32::from(VK_RIGHT.0)),
            Some(&SocketMessage::Promote {
                direction: Direction::Right,
            })
        );
        assert_eq!(
            find(MOD_WIN, u32::from(VK_OEM_COMMA.0)),
            Some(&SocketMessage::ShrinkColumn)
        );
        assert_eq!(
            find(MOD_WIN, u32::from(VK_OEM_PERIOD.0)),
            Some(&SocketMessage::ExpandColumn)
        );
        assert_eq!(
            find(MOD_WIN, u32::from(b'O')),
            Some(&SocketMessage::ExpandColumn)
        );
        assert_eq!(find(MOD_WIN, u32::from(b'C')), Some(&SocketMessage::Center));
        assert_eq!(
            find(MOD_WIN, u32::from(b'Q')),
            Some(&SocketMessage::CloseWindow)
        );
        assert_eq!(
            find(MOD_WIN, u32::from(b'1')),
            Some(&SocketMessage::SwitchWorkspace { workspace_id: 1 })
        );
        assert_eq!(
            find(MOD_WIN, u32::from(b'0')),
            Some(&SocketMessage::SwitchWorkspace { workspace_id: 10 })
        );
        assert_eq!(
            find(MOD_WIN | MOD_SHIFT, u32::from(b'0')),
            Some(&SocketMessage::MoveWindowToWorkspace { workspace_id: 10 })
        );
    }

    #[test]
    fn build_bindings_deduplicates_when_base_includes_ctrl() {
        let cfg = HotkeyConfig {
            enabled: true,
            modifier: "ctrl+alt".into(),
            ..HotkeyConfig::default()
        };
        let (global, managed) = build_hotkey_bindings(&cfg);
        assert!(global.is_some());

        let mut pairs = HashSet::new();
        if let Some(g) = global {
            assert!(pairs.insert((g.modifiers.0, g.vk)));
        }
        for b in &managed {
            assert!(
                pairs.insert((b.modifiers.0, b.vk)),
                "duplicate chord generated for {}",
                b.label
            );
        }
    }

    #[test]
    fn build_bindings_handles_invalid_config_without_panicking() {
        let cfg = HotkeyConfig {
            enabled: true,
            toggle_key: "invalid".into(),
            modifier: "nope".into(),
            scoped_to_managed: true,
        };
        let (global, managed) = build_hotkey_bindings(&cfg);
        assert!(global.is_none());
        assert!(managed.is_empty());
    }
}
