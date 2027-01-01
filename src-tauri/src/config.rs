use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// 控制台配置：保持 PascalCase 键名以无缝接管旧版 `%APPDATA%\dsh-control\config.json`。
/// 已彻底移除废弃的 Freebuff 字段，加载时自动忽略，保存时不会再写回。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AppConfig {
    pub liquid_glass: bool,
    pub animate_brand: bool,
    pub session_history_limit: usize,
    pub dsh_app_dir: String,
    pub dsh_desktop_dir: String,
    pub port: u16,
    pub mode: String,        // "local" | "lan"
    pub access_mode: String, // "ip" | "domain" | "tailscale"
    pub display_host: String,
    pub auto_tunnel: bool,
    pub require_pairing: bool,
    pub theme: String, // "dark" | "light"
    pub dsh_home: String,
    pub agents_home: String,
    pub tailscale_path: String,
    pub auto_update_plugins: bool,
    pub check_updates_on_launch: bool,
    pub restart_after_update: bool,
    pub bind_host: String,
    pub startup_timeout_seconds: u64,
    pub update_timeout_minutes: u64,
    pub browser_compatibility_patch: bool,
    pub win_left: Option<f64>,
    pub win_top: Option<f64>,
    pub win_width: Option<f64>,
    pub win_height: Option<f64>,
    pub win_maximized: bool,
    pub last_page: usize,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            liquid_glass: true,
            animate_brand: true,
            session_history_limit: 500,
            dsh_app_dir: r"F:\DeepSeek harness\dsh-app".to_string(),
            dsh_desktop_dir: r"F:\dsh-desktop".to_string(),
            port: 3080,
            mode: "local".to_string(),
            access_mode: "ip".to_string(),
            display_host: String::new(),
            auto_tunnel: false,
            require_pairing: true,
            theme: "dark".to_string(),
            dsh_home: String::new(),
            agents_home: String::new(),
            tailscale_path: r"C:\Program Files\Tailscale\tailscale.exe".to_string(),
            auto_update_plugins: false,
            check_updates_on_launch: true,
            restart_after_update: true,
            bind_host: String::new(),
            startup_timeout_seconds: 60,
            update_timeout_minutes: 15,
            browser_compatibility_patch: true,
            win_left: None,
            win_top: None,
            win_width: None,
            win_height: None,
            win_maximized: false,
            last_page: 0,
        }
    }
}

impl AppConfig {
    pub fn config_dir() -> PathBuf {
        if let Ok(over) = env::var("DSHPP_STATE_DIR") {
            let trimmed = over.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("dsh-control")
    }

    pub fn config_path() -> PathBuf {
        Self::config_dir().join("config.json")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(raw) = fs::read_to_string(&path) {
            // 兼容旧版 .NET 写出的 NaN 字面量，替换成 null 避免 serde_json 报错
            let sanitized = sanitize_json_nan(&raw);
            if let Ok(mut cfg) = serde_json::from_str::<AppConfig>(&sanitized) {
                cfg.normalize();
                return cfg;
            }
        }
        AppConfig::default()
    }

    pub fn normalize(&mut self) {
        if self.access_mode.trim().is_empty() {
            self.access_mode = if self.display_host.trim().is_empty() {
                "ip".to_string()
            } else {
                "domain".to_string()
            };
        }
        if self.mode != "lan" {
            self.mode = "local".to_string();
        }
        if !matches!(self.theme.as_str(), "dark" | "light") {
            self.theme = "dark".to_string();
        }
        self.auto_update_plugins = false;
        self.port = self.port.clamp(1024, 65535);
        self.startup_timeout_seconds = self.startup_timeout_seconds.clamp(10, 300);
        self.update_timeout_minutes = self.update_timeout_minutes.clamp(1, 60);
        self.session_history_limit = self.session_history_limit.clamp(50, 2000);
        self.last_page = self.last_page.min(9);
        if let Some(v) = self.win_left {
            if !v.is_finite() {
                self.win_left = None;
            }
        }
        if let Some(v) = self.win_top {
            if !v.is_finite() {
                self.win_top = None;
            }
        }
    }

    pub fn save(&self) -> Result<(), String> {
        let mut copy = self.clone();
        copy.normalize();
        let dir = Self::config_dir();
        fs::create_dir_all(&dir).map_err(|e| format!("创建配置目录失败：{e}"))?;
        let json =
            serde_json::to_string_pretty(&copy).map_err(|e| format!("序列化配置失败：{e}"))?;
        let path = Self::config_path();
        atomic_write(&path, &json)
    }

    pub fn user_home() -> PathBuf {
        dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn expand_home(input: &str) -> PathBuf {
        let trimmed = input.trim();
        let home = Self::user_home();
        if trimmed == "~" {
            return home;
        }
        if let Some(rest) = trimmed
            .strip_prefix("~/")
            .or_else(|| trimmed.strip_prefix("~\\"))
        {
            return home.join(rest);
        }
        PathBuf::from(trimmed)
    }

    pub fn home_base(&self) -> PathBuf {
        if self.dsh_home.trim().is_empty() {
            Self::user_home().join(".dsh")
        } else {
            Self::expand_home(&self.dsh_home)
        }
    }

    pub fn agents_base(&self) -> PathBuf {
        if self.agents_home.trim().is_empty() {
            Self::user_home().join(".agents")
        } else {
            Self::expand_home(&self.agents_home)
        }
    }

    pub fn dsh_bin_js(&self) -> PathBuf {
        Path::new(&self.dsh_app_dir)
            .join("node_modules")
            .join("@deepseek-ai")
            .join("dsh")
            .join("lib")
            .join("bin.js")
    }

    pub fn profiles_root(&self) -> PathBuf {
        self.home_base().join("profiles")
    }

    pub fn web_profile_dir(&self) -> PathBuf {
        self.profiles_root().join("web")
    }

    pub fn desktop_profile_dir(&self) -> PathBuf {
        self.profiles_root().join("desktop")
    }

    pub fn desktop_exe(&self) -> PathBuf {
        Path::new(&self.dsh_desktop_dir).join("DeepSeek Harness.exe")
    }

    pub fn dsh_log_dir(&self) -> PathBuf {
        Self::config_dir().join("logs")
    }

    pub fn dsh_log_path(&self) -> PathBuf {
        self.dsh_log_dir().join("dsh-web.log")
    }

    pub fn runtime_state_path(&self) -> PathBuf {
        Self::config_dir().join("runtime-state.json")
    }

    pub fn remote_patch_path(&self) -> PathBuf {
        Self::config_dir().join("remote-auto.patch.yml")
    }

    pub fn backup_root(&self) -> PathBuf {
        Self::config_dir().join("backups")
    }

    pub fn history_root(&self) -> PathBuf {
        Self::config_dir().join("history")
    }

    pub fn snapshot_path(&self) -> PathBuf {
        Self::config_dir().join("desktop-sync-snapshot.yml")
    }
}

pub fn atomic_write(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败 {}：{e}", parent.display()))?;
    }
    let tmp = path.with_file_name(format!(
        "{}.{}.tmp",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file"),
        uuid::Uuid::new_v4().simple()
    ));
    fs::write(&tmp, content.as_bytes())
        .map_err(|e| format!("写入临时文件失败 {}：{e}", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("替换目标文件失败 {}：{e}", path.display()));
    }
    Ok(())
}

/// 兼容旧版 .NET `AllowNamedFloatingPointLiterals` 产出的 `NaN` / `Infinity`。
pub fn sanitize_json_nan(raw: &str) -> String {
    let re = regex::Regex::new(r#":\s*(?:NaN|-?Infinity)\s*([,}\]])"#).unwrap();
    re.replace_all(raw, ": null${1}").into_owned()
}
