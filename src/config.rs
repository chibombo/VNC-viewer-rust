//! Saved settings. Passwords are deliberately not part of this.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Config {
    pub host: String,
    pub username: String,
    pub use_ssh: bool,
    pub ssh_port: u16,
    pub vnc_port: u16,
    pub ctrl_is_command: bool,
    pub share_clipboard: bool,
    pub scroll_speed: u8,
    /// Use Apple's own version of the protocol when the Mac offers it.
    pub fast_mode: bool,
    /// Convert the Mac's wide-gamut colours for a standard monitor.
    pub mac_colors: bool,
    pub show_stats: bool,
    /// Identity of each Mac the user has approved, by "host:port".
    pub known_hosts: BTreeMap<String, String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            host: String::new(),
            username: String::new(),
            use_ssh: true,
            ssh_port: 22,
            vnc_port: 5900,
            ctrl_is_command: true,
            share_clipboard: true,
            scroll_speed: 3,
            fast_mode: true,
            mac_colors: true,
            show_stats: false,
            known_hosts: BTreeMap::new(),
        }
    }
}

fn path() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        PathBuf::from(std::env::var_os("APPDATA")?)
    } else {
        PathBuf::from(std::env::var_os("HOME")?).join(".config")
    };
    Some(base.join("mac-viewer").join("config.json"))
}

impl Config {
    pub fn load() -> Self {
        path()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let Some(path) = path() else { return Ok(()) };
        std::fs::create_dir_all(path.parent().unwrap())?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, path)
    }
}

/// Accept what people paste: "vnc://192.168.1.20/", "my-mac.local", " 10.0.0.5 ".
pub fn clean_host(text: &str) -> String {
    let t = text.trim();
    let t = t.strip_prefix("vnc://").or_else(|| t.strip_prefix("ssh://")).unwrap_or(t);
    t.trim_end_matches('/').trim_matches(['[', ']']).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_pasted_addresses() {
        assert_eq!(clean_host(" vnc://192.168.1.20/ "), "192.168.1.20");
        assert_eq!(clean_host("my-mac.local"), "my-mac.local");
        assert_eq!(clean_host("[fe80::1]"), "fe80::1");
    }

    #[test]
    fn older_config_files_still_load() {
        let c: Config = serde_json::from_str(r#"{"host":"mac"}"#).unwrap();
        assert_eq!(c.host, "mac");
        assert!(c.use_ssh);
    }
}
