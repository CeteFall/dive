use gpui::{App, KeyBinding, KeyDownEvent};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// User-customizable workspace keyboard actions persisted to `<data_dir>/keybindings.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum KeybindingAction {
    NewThread,
    SearchSessions,
    ToggleSidebar,
    ToggleTerminal,
    ToggleSidePanel,
    ToggleSettings,
    FocusComposer,
    ToggleMessageStyle,
    PrevThread,
    NextThread,
    RefreshDaemon,
}

impl KeybindingAction {
    pub const ALL: [KeybindingAction; 11] = [
        KeybindingAction::NewThread,
        KeybindingAction::SearchSessions,
        KeybindingAction::ToggleSidebar,
        KeybindingAction::ToggleTerminal,
        KeybindingAction::ToggleSidePanel,
        KeybindingAction::ToggleSettings,
        KeybindingAction::FocusComposer,
        KeybindingAction::ToggleMessageStyle,
        KeybindingAction::PrevThread,
        KeybindingAction::NextThread,
        KeybindingAction::RefreshDaemon,
    ];

    pub fn id(self) -> &'static str {
        match self {
            KeybindingAction::NewThread => "new_thread",
            KeybindingAction::SearchSessions => "search_sessions",
            KeybindingAction::ToggleSidebar => "toggle_sidebar",
            KeybindingAction::ToggleTerminal => "toggle_terminal",
            KeybindingAction::ToggleSidePanel => "toggle_side_panel",
            KeybindingAction::ToggleSettings => "toggle_settings",
            KeybindingAction::FocusComposer => "focus_composer",
            KeybindingAction::ToggleMessageStyle => "toggle_message_style",
            KeybindingAction::PrevThread => "prev_thread",
            KeybindingAction::NextThread => "next_thread",
            KeybindingAction::RefreshDaemon => "refresh_daemon",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            KeybindingAction::NewThread => "New session",
            KeybindingAction::SearchSessions => "Search sessions",
            KeybindingAction::ToggleSidebar => "Toggle left sidebar",
            KeybindingAction::ToggleTerminal => "Toggle bottom terminal",
            KeybindingAction::ToggleSidePanel => "Toggle right side panel",
            KeybindingAction::ToggleSettings => "Open / close settings",
            KeybindingAction::FocusComposer => "Focus composer",
            KeybindingAction::ToggleMessageStyle => "Toggle Subtle / Standard messages",
            KeybindingAction::PrevThread => "Previous session",
            KeybindingAction::NextThread => "Next session",
            KeybindingAction::RefreshDaemon => "Sync daemon state",
        }
    }

    pub fn default_binding(self) -> &'static str {
        match self {
            KeybindingAction::NewThread => "cmd-n",
            KeybindingAction::SearchSessions => "cmd-f",
            KeybindingAction::ToggleSidebar => "cmd-b",
            KeybindingAction::ToggleTerminal => "cmd-j",
            KeybindingAction::ToggleSidePanel => "cmd-shift-b",
            KeybindingAction::ToggleSettings => "cmd-,",
            KeybindingAction::FocusComposer => "cmd-l",
            KeybindingAction::ToggleMessageStyle => "cmd-shift-m",
            KeybindingAction::PrevThread => "cmd-[",
            KeybindingAction::NextThread => "cmd-]",
            KeybindingAction::RefreshDaemon => "cmd-r",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedKeybindings {
    #[serde(default)]
    overrides: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct KeybindingStore {
    path: PathBuf,
    overrides: BTreeMap<String, String>,
}

impl KeybindingStore {
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("keybindings.json");
        let overrides = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<PersistedKeybindings>(&raw).ok())
            .map(|p| p.overrides)
            .unwrap_or_default();
        Self { path, overrides }
    }

    pub fn save(&self) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let payload = PersistedKeybindings {
            overrides: self.overrides.clone(),
        };
        if let Ok(json) = serde_json::to_string_pretty(&payload) {
            let _ = std::fs::write(&self.path, format!("{json}\n"));
        }
    }

    pub fn binding(&self, action: KeybindingAction) -> &str {
        self.overrides
            .get(action.id())
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| action.default_binding())
    }

    pub fn is_customized(&self, action: KeybindingAction) -> bool {
        self.overrides
            .get(action.id())
            .is_some_and(|v| v != action.default_binding())
    }

    pub fn has_any_custom(&self) -> bool {
        KeybindingAction::ALL
            .into_iter()
            .any(|a| self.is_customized(a))
    }

    pub fn set_binding(&mut self, action: KeybindingAction, keystroke: String) {
        // Remove conflicting overrides from other actions so shortcuts stay unambiguous.
        let normalized = keystroke.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return;
        }
        let target_id = action.id().to_string();
        self.overrides
            .retain(|k, v| k == &target_id || v.to_ascii_lowercase() != normalized);
        if normalized == action.default_binding() {
            self.overrides.remove(&target_id);
        } else {
            self.overrides.insert(target_id, normalized);
        }
        self.save();
    }

    pub fn reset_binding(&mut self, action: KeybindingAction) {
        self.overrides.remove(action.id());
        self.save();
    }

    pub fn reset_all(&mut self) {
        self.overrides.clear();
        self.save();
    }

    /// Re-bind all GPUI application, text-input, and customizable workspace keybindings live.
    pub fn apply_all(&self, cx: &mut App) {
        cx.clear_key_bindings();
        crate::text_input::bind_input_keys(cx);
        cx.bind_keys([
            KeyBinding::new("cmd-q", crate::Quit, None),
            KeyBinding::new("cmd-h", crate::HideApp, None),
        ]);
        crate::app::bind_workspace_keys(cx, self);
        crate::terminal::bind_terminal_keys(cx);
    }
}

/// Convert a live GPUI `KeyDownEvent` into a canonical GPUI keybinding specification string
/// (e.g. `"cmd-j"`, `"cmd-shift-b"`), returning `None` for bare modifier keys or unsupported inputs.
pub fn keystroke_from_key_down(ev: &KeyDownEvent) -> Option<String> {
    let ks = &ev.keystroke;
    let key = ks.key.trim().to_ascii_lowercase();
    if key.is_empty()
        || matches!(
            key.as_str(),
            "shift" | "control" | "alt" | "platform" | "cmd" | "super" | "meta" | "capslock"
        )
    {
        return None;
    }

    let mods = ks.modifiers;
    let is_function_key =
        key.starts_with('f') && key.len() >= 2 && key[1..].chars().all(|c| c.is_ascii_digit());
    // Require at least one non-shift modifier (unless function key) so normal typing isn't stolen.
    if !mods.platform && !mods.control && !mods.alt && !is_function_key {
        return None;
    }

    let mut parts: Vec<&str> = Vec::new();
    if mods.control {
        parts.push("ctrl");
    }
    if mods.alt {
        parts.push("alt");
    }
    if mods.shift {
        parts.push("shift");
    }
    if mods.platform {
        parts.push("cmd");
    }
    parts.push(&key);
    Some(parts.join("-"))
}

/// Render a canonical GPUI keybinding string (`"cmd-shift-b"`) into macOS keycap glyphs (`"⌘ ⇧ B"`).
pub fn format_keystroke_display(spec: &str) -> String {
    let mut tokens: Vec<String> = Vec::new();
    for part in spec.split('-').filter(|p| !p.is_empty()) {
        let formatted = match part.to_ascii_lowercase().as_str() {
            "cmd" | "super" | "platform" => "⌘".into(),
            "ctrl" | "control" => "⌃".into(),
            "alt" | "opt" | "option" => "⌥".into(),
            "shift" => "⇧".into(),
            "enter" => "↩".into(),
            "escape" => "Esc".into(),
            "backspace" => "⌫".into(),
            "delete" => "⌦".into(),
            "tab" => "⇥".into(),
            "space" => "Space".into(),
            "left" => "←".into(),
            "right" => "→".into(),
            "up" => "↑".into(),
            "down" => "↓".into(),
            other => other.to_ascii_uppercase(),
        };
        tokens.push(formatted);
    }
    tokens.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keybinding_store_persists_overrides_dedups_conflicts_and_resets() {
        let dir = std::env::temp_dir().join(format!("dive-kb-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let mut store = KeybindingStore::load(&dir);
        assert_eq!(store.binding(KeybindingAction::ToggleTerminal), "cmd-j");
        assert!(!store.has_any_custom());

        store.set_binding(KeybindingAction::ToggleTerminal, "cmd-shift-t".into());
        assert_eq!(
            store.binding(KeybindingAction::ToggleTerminal),
            "cmd-shift-t"
        );
        assert!(store.is_customized(KeybindingAction::ToggleTerminal));

        // Assigning the same key to another action clears the old conflicting override.
        store.set_binding(KeybindingAction::ToggleSidePanel, "cmd-shift-t".into());
        assert_eq!(
            store.binding(KeybindingAction::ToggleSidePanel),
            "cmd-shift-t"
        );
        assert_eq!(store.binding(KeybindingAction::ToggleTerminal), "cmd-j");

        // Reload from disk.
        let reloaded = KeybindingStore::load(&dir);
        assert_eq!(
            reloaded.binding(KeybindingAction::ToggleSidePanel),
            "cmd-shift-t"
        );
        assert_eq!(format_keystroke_display("cmd-shift-b"), "⌘ ⇧ B");
        assert_eq!(format_keystroke_display("cmd-j"), "⌘ J");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
