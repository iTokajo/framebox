//! Persistent settings: OAuth client, signed-in accounts, volume, quality and
//! the tabs that were open when the app was closed.

use crate::auth::{Account, ClientCredentials};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub client: ClientCredentials,
    pub accounts: Vec<Account>,
    pub active_account: usize,
    pub volume: f32,
    /// Highest video height to ask for (0 = best available).
    pub max_height: u32,
    pub ytdlp_path: Option<String>,
    /// Watch tabs to reopen on the next start.
    pub open_tabs: Vec<SavedTab>,
    /// AI-generated content: 0 do nothing, 1 show a badge, 2 hide it.
    pub ai_mode: u8,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SavedTab {
    pub video_id: String,
    pub title: String,
    #[serde(default)]
    pub position: f64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            client: ClientCredentials::default(),
            accounts: Vec::new(),
            active_account: 0,
            volume: 0.8,
            max_height: 1080,
            ytdlp_path: None,
            open_tabs: Vec::new(),
            ai_mode: 1,
        }
    }
}

pub const APP_DIR_NAME: &str = "framebox";

pub fn app_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(APP_DIR_NAME)
}

pub fn cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(APP_DIR_NAME)
}

fn path() -> PathBuf {
    app_dir().join("config.json")
}

impl Config {
    pub fn load() -> Self {
        std::fs::read_to_string(path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let p = path();
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let Ok(json) = serde_json::to_string_pretty(self) else {
            return;
        };
        // Write atomically and keep tokens readable only by the user.
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
            }
            let _ = std::fs::rename(&tmp, &p);
        }
    }

    pub fn active(&self) -> Option<&Account> {
        self.accounts.get(self.active_account)
    }
}

/// Quality choices offered in the player (0 = best available).
pub const HEIGHTS: [u32; 6] = [0, 2160, 1440, 1080, 720, 480];
