use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortMode {
    /// Alphabetical by resolved app name (groups same-letter apps side by side)
    App,
    /// Workspace index, then column, then row
    Workspace,
    /// Most recently focused first
    Mru,
}

impl Default for SortMode {
    fn default() -> Self {
        SortMode::App
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKey {
    /// Right-side Super key (matches both `Super_R` and hardware `Super+Shift+F23` keys)
    #[serde(alias = "copilot")]
    RightSuper,
    LeftSuper,
    RightAlt,
    BothSuper,
}

impl Default for TriggerKey {
    fn default() -> Self {
        TriggerKey::RightSuper
    }
}

impl TriggerKey {
    pub fn from_cli(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "right_super" | "right-super" | "super_r" | "rcmd" | "right_cmd" | "right-cmd"
            | "copilot" | "f23" => Some(Self::RightSuper),
            "left_super" | "left-super" | "super_l" | "lcmd" | "cmd" => Some(Self::LeftSuper),
            "right_alt" | "right-alt" | "alt_r" | "ralt" => Some(Self::RightAlt),
            "both_super" | "both-super" | "both" => Some(Self::BothSuper),
            _ => None,
        }
    }

    pub fn release_label(self) -> &'static str {
        match self {
            Self::RightSuper => "Right Super",
            Self::LeftSuper => "Left Super",
            Self::RightAlt => "Right Alt",
            Self::BothSuper => "Super",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Hold duration in milliseconds before showing the switcher HUD.
    pub hold_delay_ms: u64,
    /// Max gap (ms) between a clean solo CMD tap and a second CMD press to open instantly (0ms).
    /// Set to 0 to disable tap-then-hold instant open.
    pub double_tap_window_ms: u64,
    /// When true, pressing an arrow key (or Shift+Arrow) while the HUD is open and no
    /// window has been selected yet cancels the HUD and passes the movement to Umbriel.
    pub arrow_passthrough_when_unselected: bool,
    /// Which modifier key triggers the hold-to-open switcher.
    pub trigger_key: TriggerKey,
    /// Card ordering in the HUD.
    pub sort_mode: SortMode,
    /// Maximum number of cards per row.
    pub max_columns: usize,
    /// Show workspace badge (e.g. W1, W3) on each card.
    pub show_workspace_badge: bool,
    /// Enter an empty Umbriel submap while the HUD is open so Mod+<letter> binds never fire.
    pub suppress_compositor_binds: bool,
    /// Name of the temporary empty submap used while the HUD is visible.
    pub submap_name: String,
    /// Custom app display name overrides keyed by app_id (case-insensitive match).
    pub app_names: HashMap<String, String>,
    /// Custom single-character shortcut overrides keyed by app_id (case-insensitive match).
    pub app_keys: HashMap<String, String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hold_delay_ms: 0,
            double_tap_window_ms: 0,
            arrow_passthrough_when_unselected: true,
            trigger_key: TriggerKey::RightSuper,
            sort_mode: SortMode::App,
            max_columns: 4,
            show_workspace_badge: true,
            suppress_compositor_binds: true,
            submap_name: "umbriel-switcher".to_string(),
            app_names: HashMap::new(),
            app_keys: HashMap::new(),
        }
    }
}

impl Config {
    pub fn default_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(base.join("umbriel-switcher").join("config.toml"))
    }

    pub fn load(path_override: Option<&Path>) -> Self {
        let path = path_override
            .map(PathBuf::from)
            .or_else(Self::default_path);
        let Some(path) = path else {
            return Self::default();
        };
        match fs::read_to_string(&path) {
            Ok(text) => match toml::from_str::<Config>(&text) {
                Ok(cfg) => cfg,
                Err(e) => {
                    eprintln!("umbriel-switcher: failed to parse {}: {e}", path.display());
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    pub fn lookup_app_name(&self, app_id: &str) -> Option<&str> {
        if let Some(v) = self.app_names.get(app_id) {
            return Some(v.as_str());
        }
        let lower = app_id.to_ascii_lowercase();
        self.app_names
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == lower)
            .map(|(_, v)| v.as_str())
    }

    pub fn lookup_app_key(&self, app_id: &str) -> Option<char> {
        let val = self.app_keys.get(app_id).or_else(|| {
            let lower = app_id.to_ascii_lowercase();
            self.app_keys
                .iter()
                .find(|(k, _)| k.to_ascii_lowercase() == lower)
                .map(|(_, v)| v)
        })?;
        val.chars()
            .find(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_uppercase())
    }
}
