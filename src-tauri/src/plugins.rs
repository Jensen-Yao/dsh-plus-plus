use crate::command::{brief, describe_failure, redact, run_command, CommandResult, CommandSpec};
use crate::config::{atomic_write, AppConfig};
use crate::lockfiles::{self, PluginLock};
use crate::semver_dsh;
use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// 宿主模板基础 bundle（严禁在插件管理中停用，否则宿主无法正常引导 UI 或服务）。
pub const PROTECTED_PROFILE_BUNDLES: &[&str] = &[
    "@deepseek-ai/dsh-base",
    "@deepseek-ai/dsh-web-app",
    "@deepseek-ai/dsh-desktop-host",
    "@deepseek-ai/dsh-headless",
    "@deepseek-ai/dsh-sdk-app",
    "@deepseek-ai/dsh-sdk-preset",
    "@deepseek-ai/dsh-acp-app",
    "@deepseek-ai/dsh-sdk-minimal",
    "@deepseek-ai/dsh-cua-mcp",
];

/// 官方宿主随附的可选内置 bundle（对齐 `@deepseek-ai/dsh-official-bundles` 的 `OPTIONAL_BUNDLES`）。
/// 第三列为 `desktop_only`（例如 Office 预览转发仅在桌面端渲染器可用）。
pub const OFFICIAL_OPTIONAL_BUNDLES: &[(&str, &str, bool)] = &[
    ("@deepseek-ai/dsh-experimental-cot-translation-bundle", "思维链机器翻译", false),
    ("@deepseek-ai/dsh-experimental-forge-bundle", "代码审查 (Forge)", false),
    ("@deepseek-ai/dsh-client-ui-exec-host", "官方远程执行 / SSH", false),
    ("@deepseek-ai/dsh-experimental-voice-input-bundle", "语音输入", false),
    ("@deepseek-ai/dsh-read-aloud-bundle", "语音朗读", false),
    ("@deepseek-ai/dsh-experimental-auto-review", "自动代码审查", false),
    ("@deepseek-ai/dsh-experimental-plugin-market-bundle", "官方插件市场", false),
    ("@deepseek-ai/dsh-client-ui-connectors", "第三方应用连接器", false),
    ("@deepseek-ai/dsh-timeline", "会话时间线", false),
    ("@deepseek-ai/dsh-session-auto-resume", "会话自动恢复", false),
    ("@deepseek-ai/dsh-experimental-session-titles-bundle", "会话标题自动生成", false),
    ("@deepseek-ai/dsh-experimental-session-search", "会话全文搜索", false),
    ("@deepseek-ai/dsh-experimental-terminal-bundle", "实验性终端增强", false),
    ("@deepseek-ai/dsh-experimental-tool-worktree", "Git Worktree 工具", false),
    ("@deepseek-ai/dsh-experimental-liveshare", "LiveShare 实时协作", false),
    ("@deepseek-ai/dsh-experimental-badge-skill-bundle", "徽章技能", false),
    ("@deepseek-ai/dsh-experimental-inspector-profile", "Inspector 调试面板", false),
    ("@deepseek-ai/dsh-office-frame-forwarding-bundle", "Office 预览转发", true),
];

pub fn official_bundle_title(pkg: &str) -> Option<&'static str> {
    for (name, title, _) in OFFICIAL_OPTIONAL_BUNDLES {
        if *name == pkg {
            return Some(*title);
        }
    }
    match pkg {
        "@deepseek-ai/dsh-client-ui-sidechat" => Some("官方侧边聊天 (Sidechat)"),
        "@deepseek-ai/dsh-subagent-claude-code" => Some("Claude Code 子智能体"),
        "@deepseek-ai/dsh-subagent-codex" => Some("Codex 子智能体"),
        "@deepseek-ai/dsh-feishu" => Some("飞书连接器"),
        "@deepseek-ai/dsh-wecom" => Some("企业微信连接器"),
        "@deepseek-ai/dsh-dingtalk" => Some("钉钉连接器"),
        "@deepseek-ai/dsh-tencent-meeting" => Some("腾讯会议连接器"),
        "@deepseek-ai/dsh-notion" => Some("Notion 连接器"),
        "@deepseek-ai/dsh-tencent-docs" => Some("腾讯文档连接器"),
        "@deepseek-ai/dsh-linear" => Some("Linear 连接器"),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KernelRequirement {
    pub source: String,
    pub range: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginItem {
    pub name: String,
    #[serde(default)]
    pub display_title: String,
    pub spec: String,
    pub installed: String,
    pub profile: String,
    pub profile_dir: String,
    pub package_directory: String,
    pub owner_name: String,
    pub resolved_source: String,
    pub installed_commit: String,
    pub source_issue: String,
    pub latest: String,
    pub detail: String,
    pub target_version: String,
    pub target_commit: String,
    pub check_error: String,
    pub remote_identity_verified: bool,
    pub kernel_version: String,
    pub target_kernel_range: String,
    pub target_kernel_satisfied: Option<bool>,
    pub latest_kernel_range: String,
    pub latest_kernel_satisfied: Option<bool>,
    pub checked_at: Option<String>,
    #[serde(default)]
    pub enabled_in_bundles: bool,
    #[serde(default)]
    pub is_builtin_bundle: bool,
    #[serde(default)]
    pub can_toggle_bundle: bool,
    // 计算字段（方便前端直接渲染）
    pub is_indirect: bool,
    pub is_local: bool,
    pub is_git: bool,
    pub is_core: bool,
    pub is_pinned: bool,
    pub has_update: bool,
    pub can_update: bool,
    pub can_advance: bool,
    pub can_select: bool,
    pub declaration_restricted: bool,
    pub kernel_blocked: bool,
    pub is_exempt: bool,
    pub source_label: String,
    pub policy: String,
    pub status_label: String,
    pub advance_declaration: String,
    pub description: String,
}

impl PluginItem {
    pub fn recompute(&mut self) {
        if self.display_title.is_empty() {
            if let Some(t) = official_bundle_title(&self.name) {
                self.display_title = t.to_string();
            }
        }
        if self.is_builtin_bundle {
            self.is_indirect = false;
            self.is_local = false;
            self.is_git = false;
            self.is_core = true;
            self.is_pinned = false;
            self.has_update = false;
            self.can_update = false;
            self.can_advance = false;
            self.can_select = false;
            self.declaration_restricted = false;
            self.kernel_blocked = false;
            self.source_label = "官方内置插件".to_string();
            self.policy = "宿主内置".to_string();
            self.status_label = if self.enabled_in_bundles {
                "已启用".to_string()
            } else {
                "未启用".to_string()
            };
            self.advance_declaration.clear();
            let title_part = if self.display_title.is_empty() {
                String::new()
            } else {
                format!("（{}）", self.display_title)
            };
            self.description = format!(
                "{}{title_part}\n来源：官方宿主内置可选 Bundle\n当前状态：{}\n说明：开关写入 {}/package.json 的 dsh.profile.bundles，从 Web 同步配置到桌面端时将完整保留。",
                self.name, self.status_label, self.profile
            );
            return;
        }

        self.is_indirect = !self.owner_name.is_empty();
        self.is_local = semver_dsh::is_local_spec(&self.spec);
        self.is_git = semver_dsh::is_git_spec(&self.spec);
        self.is_core = self.name.starts_with("@deepseek-ai/");
        self.is_pinned = !self.is_local
            && !self.is_git
            && !self.is_indirect
            && !semver_dsh::spec_updatable(&self.spec);
        let commit_update = !self.target_commit.is_empty()
            && !lockfiles::same_commit(&self.target_commit, &self.installed_commit);
        self.has_update = semver_dsh::is_newer(&self.latest, &self.installed) || commit_update;
        self.can_update =
            !self.is_indirect && !self.is_local && !self.is_core && semver_dsh::spec_updatable(&self.spec);
        let clean_latest = self.latest.trim_start_matches(['v', 'V']);
        self.can_advance = !self.is_indirect
            && !self.is_core
            && self.has_update
            && (!self.is_local || self.remote_identity_verified)
            && semver_dsh::is_exact_version(clean_latest);
        self.can_select = self.can_update || self.can_advance;
        let remote_checked = !matches!(
            self.latest.as_str(),
            "未检查" | "检查失败" | "npm 未发布" | ""
        );
        self.declaration_restricted = !self.is_local
            && !self.is_git
            && !self.is_indirect
            && !self.is_pinned
            && remote_checked
            && semver_dsh::is_newer(&self.latest, &self.installed)
            && !semver_dsh::is_newer(&self.target_version, &self.installed);
        self.kernel_blocked =
            self.target_kernel_satisfied == Some(false) || self.latest_kernel_satisfied == Some(false);
        self.source_label = if self.is_indirect {
            format!("聚合子包 · {}", self.owner_name)
        } else if self.is_local {
            "本地链接".to_string()
        } else if self.is_git {
            "GitHub / Git".to_string()
        } else {
            "npm".to_string()
        };
        self.policy = if self.is_indirect {
            "随入口维护"
        } else if self.is_local {
            "本地维护"
        } else if self.is_core {
            "跟随内核"
        } else if self.can_update {
            "跟随声明"
        } else {
            "固定版本"
        }
        .to_string();
        self.status_label = if !self.source_issue.is_empty() {
            "来源偏差".to_string()
        } else if !self.check_error.is_empty() {
            "检查失败".to_string()
        } else if !self.detail.is_empty() {
            self.detail.clone()
        } else if self.installed.is_empty() {
            "未安装".to_string()
        } else {
            self.policy.clone()
        };
        self.advance_declaration = advance_spec(self);

        let mut desc = format!(
            "{}\n声明：{}\n实际来源：{}",
            self.name, self.spec, self.resolved_source
        );
        if self.can_toggle_bundle {
            desc.push_str(&format!(
                "\n启用状态：{}",
                if self.enabled_in_bundles {
                    "已在 bundles 启用"
                } else {
                    "已停用（保留依赖但未挂载到 dsh.profile.bundles）"
                }
            ));
        }
        if !self.source_issue.is_empty() {
            desc.push_str(&format!("\n来源问题：{}", self.source_issue));
        }
        if !self.check_error.is_empty() {
            desc.push_str(&format!("\n检查错误：{}", self.check_error));
        }
        if self.is_indirect {
            desc.push_str(&format!("\n更新入口：{}", self.owner_name));
        }
        if let Some(ref ts) = self.checked_at {
            desc.push_str(&format!("\n检查时间：{ts}"));
        }
        if remote_checked && semver_dsh::is_newer(&self.latest, &self.installed) {
            desc.push_str(&format!("\n远端最新：{}", self.latest));
        }
        if !self.is_local && !self.is_git && !self.target_version.is_empty() {
            desc.push_str(&format!("\n声明内最高：{}", self.target_version));
        }
        if self.target_kernel_satisfied == Some(false) {
            desc.push_str(&format!(
                "\n声明内目标 {} 要求内核 {}，当前内核 {}",
                self.target_version, self.target_kernel_range, self.kernel_version
            ));
        }
        if self.latest_kernel_satisfied == Some(false) {
            desc.push_str(&format!(
                "\n远端最新 {} 要求内核 {}，当前内核 {}",
                self.latest, self.latest_kernel_range, self.kernel_version
            ));
        }
        if self.is_exempt {
            desc.push_str("\n当前版本已在 compatibility.json 中豁免");
        }
        self.description = desc;
    }
}

pub fn advance_spec(plugin: &PluginItem) -> String {
    if plugin.is_git {
        let base = plugin.spec.split('#').next().unwrap_or(&plugin.spec);
        format!("{base}#{}", plugin.latest)
    } else {
        semver_dsh::floating_spec(&plugin.spec, &plugin.latest)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileInfo {
    pub name: String,
    pub dir: String,
    pub plugins: Vec<PluginItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginCheckSummary {
    pub count: usize,
    pub failed: usize,
    pub updates: usize,
    pub source_issues: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileComparisonRow {
    pub name: String,
    pub web_version: String,
    pub desktop_version: String,
    pub web_spec: String,
    pub desktop_spec: String,
    pub state: String,
    pub diff: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExemptionEntry {
    pub profile: String,
    pub package_key: String,
    pub runtimes: Vec<String>,
    pub covers_current_kernel: bool,
}

/* ==================== 持久化远端版本检查缓存 ==================== */

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CachedPluginCheck {
    installed: String,
    spec: String,
    latest: String,
    detail: String,
    target_version: String,
    target_commit: String,
    remote_identity_verified: bool,
    target_kernel_range: String,
    latest_kernel_range: String,
    #[serde(default)]
    target_reqs: Vec<KernelRequirement>,
    #[serde(default)]
    latest_reqs: Vec<KernelRequirement>,
    checked_at: String,
}

fn check_cache_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn check_cache_path() -> PathBuf {
    AppConfig::config_dir().join("plugin-check-cache.json")
}

fn check_cache_key(profile: &str, name: &str) -> String {
    format!("{profile}::{name}")
}

fn load_check_cache() -> HashMap<String, CachedPluginCheck> {
    let _guard = check_cache_lock().lock().unwrap_or_else(|e| e.into_inner());
    fs::read_to_string(check_cache_path())
        .ok()
        .and_then(|s| serde_json::from_str::<HashMap<String, CachedPluginCheck>>(&s).ok())
        .unwrap_or_default()
}

fn save_check_cache_entries(entries: &[(String, CachedPluginCheck)]) {
    if entries.is_empty() {
        return;
    }
    let _guard = check_cache_lock().lock().unwrap_or_else(|e| e.into_inner());
    let path = check_cache_path();
    let mut map: HashMap<String, CachedPluginCheck> = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    for (k, v) in entries {
        map.insert(k.clone(), v.clone());
    }
    if let Ok(json) = serde_json::to_string_pretty(&map) {
        let _ = atomic_write(&path, &format!("{json}\n"));
    }
}

pub fn invalidate_check_cache_entry(profile: &str, name: &str) {
    let _guard = check_cache_lock().lock().unwrap_or_else(|e| e.into_inner());
    let path = check_cache_path();
    let Ok(raw) = fs::read_to_string(&path) else {
        return;
    };
    let Ok(mut map) = serde_json::from_str::<HashMap<String, CachedPluginCheck>>(&raw) else {
        return;
    };
    if map.remove(&check_cache_key(profile, name)).is_some() {
        if let Ok(json) = serde_json::to_string_pretty(&map) {
            let _ = atomic_write(&path, &format!("{json}\n"));
        }
    }
}

fn hydrate_from_cache(
    item: &mut PluginItem,
    cache: &HashMap<String, CachedPluginCheck>,
    profile_dir: &Path,
    kernel: &str,
) {
    if item.is_builtin_bundle || item.is_core {
        return;
    }
    let Some(c) = cache.get(&check_cache_key(&item.profile, &item.name)) else {
        return;
    };
    if c.installed != item.installed || c.spec != item.spec {
        return;
    }
    if matches!(c.latest.as_str(), "" | "未检查" | "检查失败") {
        return;
    }
    item.latest = c.latest.clone();
    item.detail = c.detail.clone();
    item.target_version = c.target_version.clone();
    item.target_commit = c.target_commit.clone();
    item.remote_identity_verified = c.remote_identity_verified;
    item.target_kernel_range = c.target_kernel_range.clone();
    item.latest_kernel_range = c.latest_kernel_range.clone();
    item.checked_at = Some(c.checked_at.clone());

    let pkg_name = semver_dsh::npm_reference(&item.name, &item.spec)
        .map(|(p, _)| p)
        .unwrap_or_else(|_| item.name.clone());

    if !c.target_reqs.is_empty() && !item.target_version.is_empty() {
        item.target_kernel_satisfied = evaluate_kernel_requirement_with_exempt(
            kernel,
            &c.target_reqs,
            profile_dir,
            &pkg_name,
            &item.target_version,
        );
    }
    if !c.latest_reqs.is_empty() && !item.latest.is_empty() {
        item.latest_kernel_satisfied = evaluate_kernel_requirement_with_exempt(
            kernel,
            &c.latest_reqs,
            profile_dir,
            &pkg_name,
            &item.latest,
        );
    }
    if item.target_kernel_satisfied == Some(true) && item.detail.contains("需内核") {
        item.detail = "声明内可更新".to_string();
    } else if item.target_kernel_satisfied == Some(false) && item.detail == "声明内可更新" {
        item.detail = format!("声明内可更新；需内核 {}", item.target_kernel_range);
    }
    item.recompute();
}

/* ==================== 内核版本与 Bundle 开关 ==================== */

pub fn local_dsh_version(cfg: &AppConfig) -> Result<String, String> {
    let path = Path::new(&cfg.dsh_app_dir)
        .join("node_modules")
        .join("@deepseek-ai")
        .join("dsh")
        .join("package.json");
    let raw = fs::read_to_string(&path).map_err(|e| format!("读取 DSH 内核清单失败：{e}"))?;
    let json: Value = serde_json::from_str(&raw).map_err(|e| format!("解析 DSH 内核清单失败：{e}"))?;
    json.get("version")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "DSH 内核 package.json 缺少 version 字段".to_string())
}

/// 获取指定 profile 对应的宿主内核版本（desktop 优先读取官方桌面版 runtime 版本）。
pub fn profile_kernel_version(cfg: &AppConfig, profile_name: &str) -> String {
    if profile_name == "desktop" {
        let dv = crate::desktop::status(cfg).version;
        if !dv.is_empty() {
            return dv;
        }
    }
    local_dsh_version(cfg).unwrap_or_default()
}

pub fn installed_version(profile_or_app_dir: &Path, package_name: &str) -> String {
    let mut path = profile_or_app_dir.join("node_modules");
    for seg in package_name.split('/') {
        path = path.join(seg);
    }
    path = path.join("package.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("version").and_then(|s| s.as_str()).map(|s| s.to_string()))
        .unwrap_or_default()
}

pub fn package_is_dsh_bundle(profile_dir: &Path, package_name: &str) -> bool {
    if matches!(package_name, "electron" | "playwright-core") {
        return false;
    }
    let mut pkg_json = profile_dir.join("node_modules");
    for seg in package_name.split('/') {
        pkg_json = pkg_json.join(seg);
    }
    pkg_json = pkg_json.join("package.json");
    fs::read_to_string(pkg_json)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .map(|doc| doc.get("dsh").and_then(|d| d.as_object()).is_some())
        .unwrap_or(false)
}

pub fn ensure_bundle_in_manifest(manifest: &mut Value, package_name: &str, enabled: bool) -> bool {
    if manifest.get("dsh").and_then(|d| d.as_object()).is_none() {
        manifest["dsh"] = serde_json::json!({ "profile": { "bundles": [] } });
    } else if manifest
        .get("dsh")
        .and_then(|d| d.get("profile"))
        .and_then(|p| p.as_object())
        .is_none()
    {
        manifest["dsh"]["profile"] = serde_json::json!({ "bundles": [] });
    } else if manifest
        .get("dsh")
        .and_then(|d| d.get("profile"))
        .and_then(|p| p.get("bundles"))
        .and_then(|b| b.as_array())
        .is_none()
    {
        manifest["dsh"]["profile"]["bundles"] = Value::Array(Vec::new());
    }

    let Some(bundles) = manifest
        .get_mut("dsh")
        .and_then(|d| d.get_mut("profile"))
        .and_then(|p| p.get_mut("bundles"))
        .and_then(|b| b.as_array_mut())
    else {
        return false;
    };

    if enabled {
        if bundles.iter().any(|v| v.as_str() == Some(package_name)) {
            false
        } else {
            bundles.push(Value::String(package_name.to_string()));
            true
        }
    } else {
        let before = bundles.len();
        bundles.retain(|v| v.as_str() != Some(package_name));
        bundles.len() != before
    }
}

/// 单独启用或停用指定 profile 中的某个插件/官方内置 bundle（原子修改 `dsh.profile.bundles`）。
pub fn toggle_plugin_bundle(
    cfg: &AppConfig,
    profile_name: &str,
    package_name: &str,
    enabled: bool,
) -> Result<String, String> {
    if !enabled && PROTECTED_PROFILE_BUNDLES.contains(&package_name) {
        return Err(format!("{package_name} 是宿主核心基础 bundle，不能停用。"));
    }
    let profile_dir = cfg.profiles_root().join(profile_name);
    let manifest_path = profile_dir.join("package.json");
    if !manifest_path.is_file() {
        return Err(format!("profile 不存在：{profile_name}"));
    }
    let raw = fs::read_to_string(&manifest_path).map_err(|e| format!("读取清单失败：{e}"))?;
    let mut manifest: Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析清单失败：{e}"))?;
    let changed = ensure_bundle_in_manifest(&mut manifest, package_name, enabled);
    if changed {
        let out = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
        atomic_write(&manifest_path, &format!("{out}\n"))?;
    }
    let label = match official_bundle_title(package_name) {
        Some(title) => format!("{title} ({package_name})"),
        None => package_name.to_string(),
    };
    let host_running = if profile_name == "desktop" {
        crate::desktop::status(cfg).running
    } else if profile_name == "web" {
        crate::runtime::is_dsh_running(cfg)
    } else {
        false
    };
    let action_str = if enabled { "启用" } else { "停用" };
    let hint = if host_running {
        if profile_name == "desktop" {
            "（重启官方桌面版后生效）"
        } else {
            "（重启 Web 服务后生效）"
        }
    } else {
        ""
    };
    Ok(format!("已在 {profile_name} {action_str} {label}{hint}。"))
}

pub fn list_profiles(cfg: &AppConfig) -> Vec<ProfileInfo> {
    let root = cfg.profiles_root();
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let web_kernel = local_dsh_version(cfg).unwrap_or_default();
    let desk_kernel = crate::desktop::status(cfg).version;
    let cache = load_check_cache();

    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.join("package.json").is_file())
        .collect();
    dirs.sort_by_key(|p| p.file_name().map(|s| s.to_string_lossy().to_lowercase()));

    let mut profiles = Vec::new();
    for dir in dirs {
        let name = dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let kernel = if name == "desktop" && !desk_kernel.is_empty() {
            desk_kernel.clone()
        } else {
            web_kernel.clone()
        };
        let Ok(raw) = fs::read_to_string(dir.join("package.json")) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let empty_deps = Map::new();
        let deps = manifest
            .get("dependencies")
            .and_then(|v| v.as_object())
            .unwrap_or(&empty_deps);
        let bundles_vec: Vec<String> = manifest
            .get("dsh")
            .and_then(|d| d.get("profile"))
            .and_then(|p| p.get("bundles"))
            .and_then(|b| b.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let bundles_set: HashSet<String> = bundles_vec.iter().cloned().collect();

        let lock = PluginLock::read(&dir);
        let mut plugins = Vec::new();
        for (pkg, spec_val) in deps {
            let Some(spec) = spec_val.as_str() else {
                continue;
            };
            let mut pkg_dir = dir.join("node_modules");
            for seg in pkg.split('/') {
                pkg_dir = pkg_dir.join(seg);
            }
            let installed = read_package_version(&pkg_dir);
            let is_local = semver_dsh::is_local_spec(spec);
            let (resolved, commit, issue) = lock.inspect(pkg, spec, is_local);
            let is_exempt = !kernel.is_empty() && is_kernel_exempt(&dir, pkg, &installed, &kernel);
            let enabled_in_bundles = bundles_set.contains(pkg);
            let can_toggle_bundle = !PROTECTED_PROFILE_BUNDLES.contains(&pkg.as_str())
                && (enabled_in_bundles || package_is_dsh_bundle(&dir, pkg));

            let mut item = PluginItem {
                name: pkg.clone(),
                display_title: official_bundle_title(pkg).unwrap_or("").to_string(),
                spec: spec.to_string(),
                installed,
                profile: name.clone(),
                profile_dir: dir.to_string_lossy().into_owned(),
                package_directory: pkg_dir.to_string_lossy().into_owned(),
                owner_name: String::new(),
                resolved_source: resolved,
                installed_commit: commit,
                source_issue: issue,
                latest: "未检查".to_string(),
                detail: String::new(),
                target_version: String::new(),
                target_commit: String::new(),
                check_error: String::new(),
                remote_identity_verified: false,
                kernel_version: kernel.clone(),
                target_kernel_range: String::new(),
                target_kernel_satisfied: None,
                latest_kernel_range: String::new(),
                latest_kernel_satisfied: None,
                checked_at: None,
                enabled_in_bundles,
                is_builtin_bundle: false,
                can_toggle_bundle,
                is_indirect: false,
                is_local,
                is_git: false,
                is_core: false,
                is_pinned: false,
                has_update: false,
                can_update: false,
                can_advance: false,
                can_select: false,
                declaration_restricted: false,
                kernel_blocked: false,
                is_exempt,
                source_label: String::new(),
                policy: String::new(),
                status_label: String::new(),
                advance_declaration: String::new(),
                description: String::new(),
            };
            item.recompute();
            hydrate_from_cache(&mut item, &cache, &dir, &kernel);
            plugins.push(item);
        }

        // 发现聚合 bundle 子包
        discover_bundle_plugins(&dir, &name, &kernel, &cache, &mut plugins);

        // 发现当前已在 dsh.profile.bundles 中启用、但不属于 dependencies 的官方内置 bundle
        let mut seen_names: HashSet<String> = plugins.iter().map(|p| p.name.clone()).collect();
        for b in &bundles_vec {
            if b.starts_with("@deepseek-ai/")
                && !PROTECTED_PROFILE_BUNDLES.contains(&b.as_str())
                && seen_names.insert(b.clone())
            {
                let mut item = make_builtin_bundle_item(&name, &dir, b, "", &kernel, true);
                item.recompute();
                plugins.push(item);
            }
        }

        // 对 web / desktop 标准 profile 补齐官方可选内置插件目录（未启用项也可一键开启）
        if matches!(name.as_str(), "web" | "desktop") {
            for (pkg, title, desktop_only) in OFFICIAL_OPTIONAL_BUNDLES {
                if *desktop_only && name != "desktop" {
                    continue;
                }
                if seen_names.insert((*pkg).to_string()) {
                    let enabled = bundles_set.contains(*pkg);
                    let mut item =
                        make_builtin_bundle_item(&name, &dir, pkg, title, &kernel, enabled);
                    item.recompute();
                    plugins.push(item);
                }
            }
        }

        if !plugins.is_empty() {
            profiles.push(ProfileInfo {
                name,
                dir: dir.to_string_lossy().into_owned(),
                plugins,
            });
        }
    }
    profiles
}

fn make_builtin_bundle_item(
    profile_name: &str,
    profile_dir: &Path,
    pkg_name: &str,
    title: &str,
    kernel: &str,
    enabled: bool,
) -> PluginItem {
    let resolved_title = if !title.is_empty() {
        title.to_string()
    } else {
        official_bundle_title(pkg_name).unwrap_or("").to_string()
    };
    PluginItem {
        name: pkg_name.to_string(),
        display_title: resolved_title,
        spec: "内置".to_string(),
        installed: if kernel.is_empty() {
            "内置".to_string()
        } else {
            kernel.to_string()
        },
        profile: profile_name.to_string(),
        profile_dir: profile_dir.to_string_lossy().into_owned(),
        package_directory: String::new(),
        owner_name: String::new(),
        resolved_source: "宿主随附内置 Bundle".to_string(),
        installed_commit: String::new(),
        source_issue: String::new(),
        latest: "跟随宿主".to_string(),
        detail: String::new(),
        target_version: String::new(),
        target_commit: String::new(),
        check_error: String::new(),
        remote_identity_verified: false,
        kernel_version: kernel.to_string(),
        target_kernel_range: String::new(),
        target_kernel_satisfied: None,
        latest_kernel_range: String::new(),
        latest_kernel_satisfied: None,
        checked_at: None,
        enabled_in_bundles: enabled,
        is_builtin_bundle: true,
        can_toggle_bundle: true,
        is_indirect: false,
        is_local: false,
        is_git: false,
        is_core: true,
        is_pinned: false,
        has_update: false,
        can_update: false,
        can_advance: false,
        can_select: false,
        declaration_restricted: false,
        kernel_blocked: false,
        is_exempt: false,
        source_label: String::new(),
        policy: String::new(),
        status_label: String::new(),
        advance_declaration: String::new(),
        description: String::new(),
    }
}

fn read_package_version(dir: &Path) -> String {
    fs::read_to_string(dir.join("package.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("version").and_then(|s| s.as_str()).map(|s| s.to_string()))
        .unwrap_or_default()
}

fn find_package(from: &Path, name: &str) -> Option<PathBuf> {
    let mut cur = Some(from);
    while let Some(dir) = cur {
        let mut candidate = dir.join("node_modules");
        for seg in name.split('/') {
            candidate = candidate.join(seg);
        }
        if candidate.join("package.json").is_file() {
            return Some(candidate);
        }
        cur = dir.parent();
    }
    None
}

fn discover_bundle_plugins(
    profile_dir: &Path,
    profile_name: &str,
    kernel: &str,
    cache: &HashMap<String, CachedPluginCheck>,
    plugins: &mut Vec<PluginItem>,
) {
    let mut seen: HashSet<String> = plugins
        .iter()
        .filter(|p| !p.package_directory.is_empty())
        .map(|p| p.package_directory.to_lowercase())
        .collect();
    let mut queue: VecDeque<(PathBuf, String, String)> = plugins
        .iter()
        .filter(|p| !p.is_local && !p.is_core && !p.is_builtin_bundle)
        .map(|p| {
            (
                PathBuf::from(&p.package_directory),
                p.name.clone(),
                p.source_issue.clone(),
            )
        })
        .collect();

    while let Some((dir, owner, owner_issue)) = queue.pop_front() {
        let manifest_path = dir.join("package.json");
        let Ok(raw) = fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(root) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if root.get("dsh").and_then(|d| d.get("bundle")).is_none() {
            continue;
        }
        let Some(deps) = root.get("dependencies").and_then(|d| d.as_object()) else {
            continue;
        };
        for (dep_name, dep_spec_val) in deps {
            if dep_name.starts_with("@deepseek-ai/") {
                continue;
            }
            let Some(dep_spec) = dep_spec_val.as_str() else {
                continue;
            };
            let Some(child_dir) = find_package(&dir, dep_name) else {
                continue;
            };
            let child_key = child_dir.to_string_lossy().to_lowercase();
            if !seen.insert(child_key) {
                continue;
            }
            let Ok(child_raw) = fs::read_to_string(child_dir.join("package.json")) else {
                continue;
            };
            let Ok(child_json) = serde_json::from_str::<Value>(&child_raw) else {
                continue;
            };
            if child_json.get("dsh").and_then(|d| d.as_object()).is_none() {
                continue;
            }
            let installed = child_json
                .get("version")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let mut item = PluginItem {
                name: dep_name.clone(),
                display_title: String::new(),
                spec: dep_spec.to_string(),
                installed,
                profile: profile_name.to_string(),
                profile_dir: profile_dir.to_string_lossy().into_owned(),
                package_directory: child_dir.to_string_lossy().into_owned(),
                owner_name: owner.clone(),
                resolved_source: format!("由 {owner} 解析"),
                installed_commit: String::new(),
                source_issue: owner_issue.clone(),
                latest: "未检查".to_string(),
                detail: String::new(),
                target_version: String::new(),
                target_commit: String::new(),
                check_error: String::new(),
                remote_identity_verified: false,
                kernel_version: kernel.to_string(),
                target_kernel_range: String::new(),
                target_kernel_satisfied: None,
                latest_kernel_range: String::new(),
                latest_kernel_satisfied: None,
                checked_at: None,
                enabled_in_bundles: true,
                is_builtin_bundle: false,
                can_toggle_bundle: false,
                is_indirect: true,
                is_local: false,
                is_git: false,
                is_core: false,
                is_pinned: false,
                has_update: false,
                can_update: false,
                can_advance: false,
                can_select: false,
                declaration_restricted: false,
                kernel_blocked: false,
                is_exempt: false,
                source_label: String::new(),
                policy: String::new(),
                status_label: String::new(),
                advance_declaration: String::new(),
                description: String::new(),
            };
            item.recompute();
            hydrate_from_cache(&mut item, cache, profile_dir, kernel);
            plugins.push(item);
            queue.push_back((child_dir, owner.clone(), owner_issue.clone()));
        }
    }
}

/// 从 registry 元数据提取 DSH 内核要求（规则同内核：顶层 engines.dsh 优先，否则核对全部 @deepseek-ai/dsh* peer；
/// 并把 dsh.engines.dsh 一并作为作者声明核对）。
pub fn parse_kernel_requirements(root: &Value) -> Vec<KernelRequirement> {
    let mut reqs = Vec::new();
    let Some(obj) = root.as_object() else {
        return reqs;
    };
    let engine = obj
        .get("engines")
        .and_then(|e| e.get("dsh"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if !engine.is_empty() {
        reqs.push(KernelRequirement {
            source: "engines.dsh".to_string(),
            range: engine.to_string(),
        });
    } else if let Some(peers) = obj.get("peerDependencies").and_then(|v| v.as_object()) {
        for (peer, val) in peers {
            if peer.starts_with("@deepseek-ai/dsh") {
                if let Some(s) = val.as_str() {
                    if !s.trim().is_empty() {
                        reqs.push(KernelRequirement {
                            source: peer.clone(),
                            range: s.trim().to_string(),
                        });
                    }
                }
            }
        }
    }
    if let Some(decl) = obj
        .get("dsh")
        .and_then(|d| d.get("engines"))
        .and_then(|e| e.get("dsh"))
        .and_then(|v| v.as_str())
    {
        let trimmed = decl.trim();
        if !trimmed.is_empty() && !reqs.iter().any(|r| r.range == trimmed) {
            reqs.push(KernelRequirement {
                source: "dsh.engines.dsh".to_string(),
                range: trimmed.to_string(),
            });
        }
    }
    reqs
}

pub fn describe_kernel_requirements(reqs: &[KernelRequirement]) -> String {
    if reqs.is_empty() {
        return String::new();
    }
    let unique: HashSet<&str> = reqs.iter().map(|r| r.range.as_str()).collect();
    if unique.len() == 1 && reqs.len() > 1 {
        return format!("{}（{} 项依赖）", reqs[0].range, reqs.len());
    }
    reqs.iter()
        .map(|r| {
            if matches!(r.source.as_str(), "engines.dsh" | "dsh.engines.dsh" | "@deepseek-ai/dsh") {
                r.range.clone()
            } else {
                format!("{} {}", r.source, r.range)
            }
        })
        .collect::<Vec<_>>()
        .join("、")
}

pub fn evaluate_kernel_requirements(kernel: &str, reqs: &[KernelRequirement]) -> Option<bool> {
    if reqs.is_empty() {
        return None;
    }
    let mut unknown = false;
    for r in reqs {
        match semver_dsh::satisfies_range(kernel, &r.range) {
            Some(false) => return Some(false),
            None => unknown = true,
            Some(true) => {}
        }
    }
    if unknown { None } else { Some(true) }
}

pub fn evaluate_kernel_requirement_with_exempt(
    kernel: &str,
    reqs: &[KernelRequirement],
    profile_dir: &Path,
    name: &str,
    version: &str,
) -> Option<bool> {
    let sat = evaluate_kernel_requirements(kernel, reqs);
    if sat == Some(false) && is_kernel_exempt(profile_dir, name, version, kernel) {
        Some(true)
    } else {
        sat
    }
}

pub fn compatibility_path(profile_dir: &Path) -> PathBuf {
    profile_dir.join("compatibility.json")
}

pub fn read_compatibility_map(profile_dir: &Path) -> Map<String, Value> {
    let path = compatibility_path(profile_dir);
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub fn is_kernel_exempt(profile_dir: &Path, name: &str, version: &str, kernel: &str) -> bool {
    let map = read_compatibility_map(profile_dir);
    let key = format!("{name}@{version}");
    map.get(&key)
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().any(|item| item.as_str() == Some(kernel)))
        .unwrap_or(false)
}

pub fn list_exemptions(cfg: &AppConfig) -> Vec<ExemptionEntry> {
    let web_kernel = local_dsh_version(cfg).unwrap_or_default();
    let desk_kernel = crate::desktop::status(cfg).version;
    let mut out = Vec::new();
    for (profile_name, dir, cur_kernel) in [
        ("web", cfg.web_profile_dir(), web_kernel),
        ("desktop", cfg.desktop_profile_dir(), desk_kernel),
    ] {
        let map = read_compatibility_map(&dir);
        for (key, val) in map {
            let runtimes: Vec<String> = val
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let covers = !cur_kernel.is_empty() && runtimes.iter().any(|r| r == &cur_kernel);
            out.push(ExemptionEntry {
                profile: profile_name.to_string(),
                package_key: key,
                runtimes,
                covers_current_kernel: covers,
            });
        }
    }
    out.sort_by(|a, b| a.profile.cmp(&b.profile).then(a.package_key.cmp(&b.package_key)));
    out
}

pub fn add_exemption(profile_dir: &Path, package_key: &str, kernel_version: &str) -> Result<String, String> {
    let mut map = read_compatibility_map(profile_dir);
    let entry = map
        .entry(package_key.to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    let arr = entry
        .as_array_mut()
        .ok_or_else(|| "compatibility.json 条目格式无效".to_string())?;
    if !arr.iter().any(|v| v.as_str() == Some(kernel_version)) {
        arr.push(Value::String(kernel_version.to_string()));
    }
    let json = serde_json::to_string_pretty(&Value::Object(map)).map_err(|e| e.to_string())?;
    atomic_write(&compatibility_path(profile_dir), &format!("{json}\n"))?;
    Ok(format!("已豁免 {package_key} 适配内核 {kernel_version}"))
}

pub fn remove_exemption(profile_dir: &Path, package_key: &str, kernel_version: Option<&str>) -> Result<String, String> {
    let mut map = read_compatibility_map(profile_dir);
    if !map.contains_key(package_key) {
        return Err(format!("未找到豁免项：{package_key}"));
    }
    match kernel_version {
        Some(ver) => {
            if let Some(arr) = map.get_mut(package_key).and_then(|v| v.as_array_mut()) {
                arr.retain(|v| v.as_str() != Some(ver));
                if arr.is_empty() {
                    map.remove(package_key);
                }
            }
        }
        None => {
            map.remove(package_key);
        }
    }
    let json = serde_json::to_string_pretty(&Value::Object(map)).map_err(|e| e.to_string())?;
    atomic_write(&compatibility_path(profile_dir), &format!("{json}\n"))?;
    Ok(format!("已移除豁免：{package_key}"))
}

/// 一键把 profile 中所有已豁免插件续期到指定内核版本（解决每升一个 RC 手动改 compatibility.json 的痛点）。
pub fn renew_all_exemptions(profile_dir: &Path, target_kernel: &str) -> Result<(usize, String), String> {
    if !semver_dsh::is_exact_version(target_kernel) {
        return Err(format!("目标内核版本无效：{target_kernel}"));
    }
    let mut map = read_compatibility_map(profile_dir);
    let mut renewed = 0usize;
    for (_key, val) in map.iter_mut() {
        if let Some(arr) = val.as_array_mut() {
            if !arr.iter().any(|v| v.as_str() == Some(target_kernel)) {
                arr.push(Value::String(target_kernel.to_string()));
                renewed += 1;
            }
        }
    }
    if renewed == 0 {
        return Ok((0, format!("所有豁免项已覆盖 {target_kernel}")));
    }
    let json = serde_json::to_string_pretty(&Value::Object(map)).map_err(|e| e.to_string())?;
    atomic_write(&compatibility_path(profile_dir), &format!("{json}\n"))?;
    Ok((renewed, format!("已将 {renewed} 个豁免项续期至 {target_kernel}")))
}

/* ==================== 极速 HTTP npm Registry 查询客户端 ==================== */

fn npm_http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .tcp_keepalive(Duration::from_secs(30))
            .user_agent(concat!("dsh-plus-plus/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("初始化 reqwest 客户端失败")
    })
}

fn resolve_npm_registry_for_pkg(pkg_name: &str, directory: &Path) -> String {
    let scope = if pkg_name.starts_with('@') {
        pkg_name.split('/').next()
    } else {
        None
    };
    let scope_key = scope.map(|s| format!("{s}:registry"));
    let mut candidates = vec![directory.join(".npmrc")];
    if let Some(dsh_home) = directory.parent().and_then(|p| p.parent()) {
        candidates.push(dsh_home.join(".npmrc"));
    }
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".npmrc"));
    }

    let mut fallback_reg: Option<String> = None;
    for rc_path in candidates {
        let Ok(raw) = fs::read_to_string(&rc_path) else {
            continue;
        };
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                let key = k.trim();
                let val = v.trim().trim_matches(['"', '\'']).trim_end_matches('/').to_string();
                if !val.starts_with("http://") && !val.starts_with("https://") {
                    continue;
                }
                if let Some(ref sk) = scope_key {
                    if key.eq_ignore_ascii_case(sk) {
                        return val;
                    }
                }
                if key.eq_ignore_ascii_case("registry") && fallback_reg.is_none() {
                    fallback_reg = Some(val);
                }
            }
        }
    }
    fallback_reg.unwrap_or_else(|| "https://registry.npmjs.org".to_string())
}

async fn fetch_npm_version_doc(
    pkg_name: &str,
    version_or_tag: &str,
    directory: &Path,
) -> Result<Value, String> {
    let reg = resolve_npm_registry_for_pkg(pkg_name, directory);
    let client = npm_http_client();
    let url_direct = format!("{reg}/{pkg_name}/{}", urlencoding::encode(version_or_tag));
    let mut resp = client
        .get(&url_direct)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| format!("HTTP 请求失败：{e}"))?;

    if resp.status().as_u16() == 404 && pkg_name.contains('/') {
        let url_encoded = format!(
            "{reg}/{}/{}",
            urlencoding::encode(pkg_name),
            urlencoding::encode(version_or_tag)
        );
        if let Ok(r2) = client
            .get(&url_encoded)
            .header("Accept", "application/json")
            .send()
            .await
        {
            resp = r2;
        }
    }
    if !resp.status().is_success() {
        return Err(format!(
            "HTTP {} ({pkg_name}@{version_or_tag})",
            resp.status().as_u16()
        ));
    }
    resp.json::<Value>()
        .await
        .map_err(|e| format!("解析 registry JSON 失败：{e}"))
}

async fn fetch_npm_packument(
    pkg_name: &str,
    directory: &Path,
    abbreviated: bool,
) -> Result<Value, String> {
    let reg = resolve_npm_registry_for_pkg(pkg_name, directory);
    let client = npm_http_client();
    let accept = if abbreviated {
        "application/vnd.npm.install-v1+json, application/json;q=0.9"
    } else {
        "application/json"
    };
    let url_direct = format!("{reg}/{pkg_name}");
    let mut resp = client
        .get(&url_direct)
        .header("Accept", accept)
        .send()
        .await
        .map_err(|e| format!("HTTP 请求失败：{e}"))?;

    if resp.status().as_u16() == 404 && pkg_name.contains('/') {
        let url_encoded = format!("{reg}/{}", urlencoding::encode(pkg_name));
        if let Ok(r2) = client
            .get(&url_encoded)
            .header("Accept", accept)
            .send()
            .await
        {
            resp = r2;
        }
    }
    if !resp.status().is_success() {
        return Err(format!("HTTP {} ({pkg_name})", resp.status().as_u16()));
    }
    resp.json::<Value>()
        .await
        .map_err(|e| format!("解析 packument JSON 失败：{e}"))
}

/// 检测必须与内核同版的官方包（如 `@deepseek-ai/dsh-client-ui-sidechat`）。
pub fn kernel_locked_official_packages(profile_dir: &Path, kernel: &str) -> Vec<(String, String)> {
    let mut pending = Vec::new();
    let Ok(raw) = fs::read_to_string(profile_dir.join("package.json")) else {
        return pending;
    };
    let Ok(manifest) = serde_json::from_str::<Value>(&raw) else {
        return pending;
    };
    let Some(deps) = manifest.get("dependencies").and_then(|v| v.as_object()) else {
        return pending;
    };
    for name in deps.keys() {
        if !name.starts_with("@deepseek-ai/dsh-") {
            continue;
        }
        let mut pkg_json = profile_dir.join("node_modules");
        for seg in name.split('/') {
            pkg_json = pkg_json.join(seg);
        }
        pkg_json = pkg_json.join("package.json");
        let Ok(praw) = fs::read_to_string(pkg_json) else {
            continue;
        };
        let Ok(pdoc) = serde_json::from_str::<Value>(&praw) else {
            continue;
        };
        let reqs = parse_kernel_requirements(&pdoc);
        if evaluate_kernel_requirements(kernel, &reqs) == Some(false) {
            let ver = pdoc
                .get("version")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            pending.push((name.clone(), ver));
        }
    }
    pending
}

pub async fn follow_kernel_locked_official_packages(
    profile_dir: &Path,
    kernel: &str,
    on_progress: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Result<String, String> {
    if kernel.trim().is_empty() {
        return Ok(String::new());
    }
    let mut targets = Vec::new();
    let mut notes = Vec::new();
    for (name, installed) in kernel_locked_official_packages(profile_dir, kernel) {
        if query_npm_version(&name, kernel, profile_dir).await.is_ok() {
            targets.push(format!("{name}@{kernel}"));
        } else {
            notes.push(format!(
                "{name} {installed} 不满足内核 {kernel}，但 npm 上没有 {name}@{kernel}，暂时保留"
            ));
        }
    }
    if targets.is_empty() {
        return Ok(notes.join("；"));
    }
    let mut args = vec!["add".to_string(), "--save-exact".to_string()];
    args.extend(targets.clone());
    let spec = CommandSpec::package_manager("pnpm", args.clone(), profile_dir)?;
    let res = run_command(&spec, Duration::from_secs(600), on_progress).await;
    if !res.ok() {
        return Err(describe_failure(
            &format!("官方包跟随内核升级 {}", targets.join(", ")),
            &format!("pnpm {}", args.join(" ")),
            &res,
        ));
    }
    let mut msg = format!("已跟随内核升级：{}", targets.join("、"));
    if !notes.is_empty() {
        msg.push_str(&format!("；{}", notes.join("；")));
    }
    Ok(msg)
}

pub async fn query_kernel_requirements(
    name: &str,
    version: &str,
    directory: &Path,
) -> Vec<KernelRequirement> {
    if let Ok(doc) = fetch_npm_version_doc(name, version, directory).await {
        return parse_kernel_requirements(&doc);
    }
    let Ok(spec) = CommandSpec::package_manager(
        "npm",
        vec![
            "view".to_string(),
            format!("{name}@{version}"),
            "engines".to_string(),
            "peerDependencies".to_string(),
            "dsh".to_string(),
            "--json".to_string(),
        ],
        directory,
    ) else {
        return Vec::new();
    };
    let res = run_command(&spec, Duration::from_secs(30), None).await;
    if !res.ok() || res.stdout.trim().is_empty() {
        return Vec::new();
    }
    serde_json::from_str::<Value>(&res.stdout)
        .map(|doc| parse_kernel_requirements(&doc))
        .unwrap_or_default()
}

pub async fn query_npm_version(name: &str, spec: &str, directory: &Path) -> Result<String, String> {
    let (pkg, target_spec) = semver_dsh::npm_reference(name, spec)?;

    // 1. 优先走极速直连 HTTPS，避免冷启动 node npm-cli.js 子进程
    if target_spec == "latest" || semver_dsh::is_exact_version(&target_spec) {
        if let Ok(doc) = fetch_npm_version_doc(&pkg, &target_spec, directory).await {
            if let Some(ver) = doc.get("version").and_then(|v| v.as_str()) {
                if semver_dsh::is_exact_version(ver) {
                    return Ok(ver.to_string());
                }
            }
        }
    } else if let Ok(pack) = fetch_npm_packument(&pkg, directory, true).await {
        if let Some(tag_ver) = pack
            .get("dist-tags")
            .and_then(|d| d.get(&target_spec))
            .and_then(|v| v.as_str())
        {
            if semver_dsh::is_exact_version(tag_ver) {
                return Ok(tag_ver.to_string());
            }
        }
        if let Some(versions) = pack.get("versions").and_then(|v| v.as_object()) {
            let mut best = String::new();
            let mut saw_unknown = false;
            for ver in versions.keys() {
                if !semver_dsh::is_exact_version(ver) {
                    continue;
                }
                match semver_dsh::satisfies_range(ver, &target_spec) {
                    Some(true) => {
                        if best.is_empty() || semver_dsh::is_newer(ver, &best) {
                            best = ver.clone();
                        }
                    }
                    None => {
                        saw_unknown = true;
                        break;
                    }
                    Some(false) => {}
                }
            }
            if !saw_unknown && !best.is_empty() {
                return Ok(best);
            }
        }
    }

    // 2. 回退到 npm CLI（兼容私有源 token 或极端复杂 semver 语法）
    let cmd = CommandSpec::package_manager(
        "npm",
        vec![
            "view".to_string(),
            format!("{pkg}@{target_spec}"),
            "version".to_string(),
            "--json".to_string(),
        ],
        directory,
    )?;
    let res = run_command(&cmd, Duration::from_secs(35), None).await;
    if !res.ok() {
        return Err(describe_failure(
            &format!("npm 版本查询 {pkg}@{target_spec}"),
            &format!("npm view {pkg}@{target_spec} version --json"),
            &res,
        ));
    }
    let doc: Value = serde_json::from_str(&res.stdout).map_err(|e| {
        format!(
            "registry 返回无效 JSON ({pkg}@{target_spec})：{e}\n{}",
            brief(&res.stdout, 400)
        )
    })?;
    let candidates: Vec<String> = match doc {
        Value::Array(arr) => arr
            .into_iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect(),
        Value::String(s) => vec![s],
        _ => Vec::new(),
    };
    let mut best = String::new();
    for c in candidates {
        if semver_dsh::is_exact_version(&c)
            && (best.is_empty() || semver_dsh::is_newer(&c, &best))
        {
            best = c;
        }
    }
    if best.is_empty() {
        Err(format!("registry 未返回有效版本：{pkg}@{target_spec}"))
    } else {
        Ok(best)
    }
}

pub async fn query_remote_dsh_versions(cfg: &AppConfig) -> Result<(String, String, String), String> {
    let app_dir = Path::new(&cfg.dsh_app_dir);
    if let Ok(pack) = fetch_npm_packument("@deepseek-ai/dsh", app_dir, true).await {
        if let Some(tags) = pack.get("dist-tags").and_then(|d| d.as_object()) {
            let get_tag = |k: &str| {
                tags.get(k)
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string()
            };
            return Ok((get_tag("latest"), get_tag("next"), get_tag("alpha")));
        }
    }

    let cmd = CommandSpec::package_manager(
        "npm",
        vec![
            "view".to_string(),
            "@deepseek-ai/dsh".to_string(),
            "dist-tags".to_string(),
            "--json".to_string(),
        ],
        &cfg.dsh_app_dir,
    )?;
    let res = run_command(&cmd, Duration::from_secs(40), None).await;
    if !res.ok() {
        return Err(describe_failure(
            "查询 DSH 内核远端通道",
            "npm view @deepseek-ai/dsh dist-tags --json",
            &res,
        ));
    }
    let doc: Value = serde_json::from_str(&res.stdout).map_err(|e| e.to_string())?;
    let tag = |k: &str| {
        doc.get(k)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    Ok((tag("latest"), tag("next"), tag("alpha")))
}

#[derive(Debug, Clone)]
pub struct GitRef {
    pub url: String,
    pub reference: String,
    pub base_spec: String,
}

pub fn parse_git_reference(spec: &str) -> Result<GitRef, String> {
    let (source, reference) = match spec.split_once('#') {
        Some((s, r)) => (s, if r.is_empty() { "HEAD" } else { r }),
        None => (spec, "HEAD"),
    };
    let lower = source.to_ascii_lowercase();
    let url = if lower.starts_with("github:") {
        let repo = &source[7..];
        static REPO_RE: OnceLock<Regex> = OnceLock::new();
        if !REPO_RE
            .get_or_init(|| Regex::new(r"^[\w.-]+/[\w.-]+$").unwrap())
            .is_match(repo)
        {
            return Err("GitHub 仓库格式无效。".to_string());
        }
        format!(
            "https://github.com/{}{}",
            repo.trim_end_matches('/'),
            if repo.ends_with(".git") { "" } else { ".git" }
        )
    } else {
        let cleaned = if lower.starts_with("git+") {
            &source[4..]
        } else {
            source
        };
        if !cleaned.starts_with("https://") && !cleaned.starts_with("ssh://") {
            return Err("暂不支持此 Git 来源，请使用 github:owner/repo 或 git+https / git+ssh。".to_string());
        }
        cleaned.to_string()
    };
    if reference.to_ascii_lowercase().starts_with("semver:") {
        return Err("Git semver ref 需要明确指定 tag 后更新。".to_string());
    }
    Ok(GitRef {
        url,
        reference: reference.to_string(),
        base_spec: source.to_string(),
    })
}

pub fn parse_git_refs(output: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in output.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() == 2 && parts[0].len() == 40 && parts[0].chars().all(|c| c.is_ascii_hexdigit())
        {
            map.insert(parts[1].to_string(), parts[0].to_ascii_lowercase());
        }
    }
    map
}

pub fn resolve_git_commit(src: &GitRef, refs: &HashMap<String, String>) -> Result<String, String> {
    if (7..=40).contains(&src.reference.len()) && src.reference.chars().all(|c| c.is_ascii_hexdigit())
    {
        return Ok(src.reference.to_ascii_lowercase());
    }
    let candidates = if src.reference == "HEAD" {
        vec!["HEAD".to_string()]
    } else {
        vec![
            format!("refs/heads/{}", src.reference),
            format!("refs/tags/{}^{{}}", src.reference),
            format!("refs/tags/{}", src.reference),
        ]
    };
    for name in candidates {
        if let Some(sha) = refs.get(&name) {
            return Ok(sha.clone());
        }
    }
    Err(format!("远端不存在指定分支或 tag：{}", src.reference))
}

pub async fn query_git_refs(
    src: &GitRef,
    directory: &Path,
    tags: bool,
) -> Result<HashMap<String, String>, String> {
    let mut args = vec!["ls-remote".to_string()];
    if tags {
        args.push("--tags".to_string());
    }
    args.push(src.url.clone());
    if !tags {
        if src.reference == "HEAD" {
            args.push("HEAD".to_string());
        } else {
            args.push(format!("refs/heads/{}", src.reference));
            args.push(format!("refs/tags/{}", src.reference));
            args.push(format!("refs/tags/{}^{{}}", src.reference));
        }
    }
    let mut cmd = CommandSpec::new(crate::command::git_executable(), args, directory);
    cmd.env.insert("GIT_TERMINAL_PROMPT".to_string(), "0".to_string());
    let res = run_command(&cmd, Duration::from_secs(30), None).await;
    if !res.ok() {
        return Err(describe_failure(
            &format!("Git 引用查询 {}#{}", src.url, src.reference),
            "git ls-remote",
            &res,
        ));
    }
    Ok(parse_git_refs(&res.stdout))
}

fn normalize_repo(value: &str) -> String {
    let mut u = value.trim().to_ascii_lowercase();
    if let Some(rest) = u.strip_prefix("git+") {
        u = rest.to_string();
    }
    if let Some(rest) = u.strip_prefix("github:") {
        u = format!("https://github.com/{rest}");
    }
    let trimmed = u.trim_end_matches('/');
    trimmed.strip_suffix(".git").unwrap_or(trimmed).to_string()
}

fn repo_url(val: &Value) -> String {
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    val.get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

async fn verify_remote_identity_with_hint(
    plugin: &PluginItem,
    remote_repo_hint: Option<String>,
) -> (bool, String) {
    let manifest_path = Path::new(&plugin.package_directory).join("package.json");
    let Ok(raw) = fs::read_to_string(&manifest_path) else {
        return (false, format!("本地 package.json 不存在：{}", manifest_path.display()));
    };
    let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
        return (false, "本地 package.json 无法解析".to_string());
    };
    let local_repo = doc.get("repository").map(repo_url).unwrap_or_default();
    if local_repo.trim().is_empty() {
        return (false, "本地包未声明 repository。".to_string());
    }
    let remote_repo = match remote_repo_hint {
        Some(r) => r,
        None => {
            let Ok((pkg_name, _)) = semver_dsh::npm_reference(&plugin.name, &plugin.spec) else {
                return (false, "包名解析失败".to_string());
            };
            if let Ok(rdoc) =
                fetch_npm_version_doc(&pkg_name, "latest", Path::new(&plugin.profile_dir)).await
            {
                rdoc.get("repository").map(repo_url).unwrap_or_default()
            } else {
                return (false, "无法查询远端 repository".to_string());
            }
        }
    };
    let matches = !remote_repo.is_empty()
        && normalize_repo(&local_repo) == normalize_repo(&remote_repo);
    (
        matches,
        format!(
            "本地 repository：{local_repo}\nnpm repository：{}",
            if remote_repo.is_empty() {
                "未声明"
            } else {
                &remote_repo
            }
        ),
    )
}

/// 单独极速检查一个插件，并自动持久化到磁盘缓存。
pub async fn check_one_plugin(cfg: &AppConfig, plugin: &mut PluginItem) {
    let kernel = profile_kernel_version(cfg, &plugin.profile);
    if let Some(entry) = check_single_plugin(plugin, &kernel).await {
        save_check_cache_entries(&[(check_cache_key(&plugin.profile, &plugin.name), entry)]);
    }
}

pub async fn check_plugins(
    cfg: &AppConfig,
    plugins: &mut [PluginItem],
) -> PluginCheckSummary {
    check_plugins_with_progress(cfg, plugins, None).await
}

pub async fn check_plugins_with_progress(
    cfg: &AppConfig,
    plugins: &mut [PluginItem],
    on_progress: Option<&(dyn Fn(usize, usize, &str) + Send + Sync)>,
) -> PluginCheckSummary {
    let web_kernel = local_dsh_version(cfg).unwrap_or_default();
    let desk_kernel = crate::desktop::status(cfg).version;
    let total = plugins.len();
    let mut done = 0usize;
    let mut cache_updates: Vec<(String, CachedPluginCheck)> = Vec::new();

    // 直连 HTTPS 复用连接池，8 并发可在 ~1 秒内完成整套直装插件检查
    let mut chunk_start = 0usize;
    while chunk_start < total {
        let chunk_end = (chunk_start + 8).min(total);
        let batch_items: Vec<PluginItem> = plugins[chunk_start..chunk_end].to_vec();
        let futs = batch_items.into_iter().map(|mut p| {
            let k = if p.profile == "desktop" && !desk_kernel.is_empty() {
                desk_kernel.clone()
            } else {
                web_kernel.clone()
            };
            async move {
                let cached = check_single_plugin(&mut p, &k).await;
                (p, cached)
            }
        });
        let results = futures_util::future::join_all(futs).await;
        for (offset, (updated, cached)) in results.into_iter().enumerate() {
            let name = updated.name.clone();
            if let Some(entry) = cached {
                cache_updates.push((check_cache_key(&updated.profile, &updated.name), entry));
            }
            plugins[chunk_start + offset] = updated;
            done += 1;
            if let Some(cb) = on_progress {
                cb(done, total, &name);
            }
        }
        chunk_start = chunk_end;
    }

    save_check_cache_entries(&cache_updates);

    PluginCheckSummary {
        count: plugins.len(),
        failed: plugins.iter().filter(|p| !p.check_error.is_empty()).count(),
        updates: plugins
            .iter()
            .filter(|p| p.has_update && (p.can_update || p.can_advance || p.is_indirect))
            .count(),
        source_issues: plugins.iter().filter(|p| !p.source_issue.is_empty()).count(),
    }
}

async fn check_single_plugin(plugin: &mut PluginItem, kernel: &str) -> Option<CachedPluginCheck> {
    if plugin.is_builtin_bundle {
        plugin.recompute();
        return None;
    }

    plugin.check_error.clear();
    plugin.target_version.clear();
    plugin.target_commit.clear();
    plugin.latest = "未检查".to_string();
    plugin.kernel_version = kernel.to_string();
    plugin.target_kernel_range.clear();
    plugin.latest_kernel_range.clear();
    plugin.target_kernel_satisfied = None;
    plugin.latest_kernel_satisfied = None;

    let mut cached_target_reqs: Vec<KernelRequirement> = Vec::new();
    let mut cached_latest_reqs: Vec<KernelRequirement> = Vec::new();

    let profile_dir = PathBuf::from(&plugin.profile_dir);
    let outcome: Result<(), String> = async {
        if plugin.is_core {
            plugin.latest = plugin.installed.clone();
            plugin.detail = plugin.policy.clone();
            return Ok(());
        }
        if plugin.is_git {
            let src = parse_git_reference(&plugin.spec)?;
            if semver_dsh::spec_updatable(&plugin.spec) {
                let refs = query_git_refs(&src, &profile_dir, false).await?;
                let commit = resolve_git_commit(&src, &refs)?;
                plugin.latest = format!("{}@{}", src.reference, &commit[..8.min(commit.len())]);
                plugin.detail = if lockfiles::same_commit(&commit, &plugin.installed_commit) {
                    "当前提交已同步".to_string()
                } else {
                    "目标提交待更新".to_string()
                };
                plugin.target_commit = commit;
            } else {
                let refs = query_git_refs(&src, &profile_dir, true).await?;
                let mut best = plugin.installed.clone();
                for k in refs.keys() {
                    if let Some(tag) = k.strip_prefix("refs/tags/") {
                        if tag.ends_with("^{}") {
                            continue;
                        }
                        if semver_dsh::is_exact_version(tag.trim_start_matches(['v', 'V']))
                            && semver_dsh::is_newer(tag, &best)
                        {
                            best = tag.to_string();
                        }
                    }
                }
                plugin.latest = best.clone();
                plugin.detail = if semver_dsh::is_newer(&best, &plugin.installed) {
                    "有新版（固定 ref）".to_string()
                } else {
                    "固定 ref；未发现新版本".to_string()
                };
            }
            return Ok(());
        }

        let (pkg_name, ref_spec) = semver_dsh::npm_reference(&plugin.name, &plugin.spec)?;

        // 单次 GET /{pkg}/latest 同时获取 version、engines/peerDependencies/dsh 与 repository
        let mut latest_doc_opt: Option<Value> = None;
        match fetch_npm_version_doc(&pkg_name, "latest", &profile_dir).await {
            Ok(doc) => {
                if let Some(v) = doc.get("version").and_then(|v| v.as_str()) {
                    if semver_dsh::is_exact_version(v) {
                        plugin.latest = v.to_string();
                        latest_doc_opt = Some(doc);
                    }
                }
            }
            Err(e) if plugin.is_local && e.starts_with("HTTP 404") => {
                plugin.latest = "npm 未发布".to_string();
                plugin.detail = "本地链接；继续由源码维护".to_string();
                return Ok(());
            }
            Err(_) => {}
        }
        if plugin.latest == "未检查" {
            match query_npm_version(&pkg_name, "latest", &profile_dir).await {
                Ok(v) => plugin.latest = v,
                Err(e) if plugin.is_local => {
                    plugin.latest = "npm 未发布".to_string();
                    plugin.detail = format!("本地链接；继续由源码维护。\n{}", brief(&e, 240));
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }

        if plugin.is_local {
            let repo_hint = latest_doc_opt
                .as_ref()
                .map(|doc| doc.get("repository").map(repo_url).unwrap_or_default());
            let (ok, detail) = verify_remote_identity_with_hint(plugin, repo_hint).await;
            plugin.remote_identity_verified = ok;
            plugin.detail = if ok {
                if semver_dsh::is_newer(&plugin.latest, &plugin.installed) {
                    "本地链接；远端身份一致，可切换发布版".to_string()
                } else {
                    "本地链接；远端无更新".to_string()
                }
            } else {
                format!("本地链接；npm 同名包身份不一致。\n{detail}")
            };
            return Ok(());
        }

        let latest_reqs = match latest_doc_opt.as_ref() {
            Some(doc) => parse_kernel_requirements(doc),
            None if plugin.latest != plugin.installed => {
                query_kernel_requirements(&pkg_name, &plugin.latest, &profile_dir).await
            }
            None => Vec::new(),
        };

        // 若 latest 已满足当前声明范围（95%+ 的 ^x.y.z 场景），直接零额外请求得出 target_version！
        if ref_spec == "latest" || semver_dsh::satisfies_range(&plugin.latest, &ref_spec) == Some(true)
        {
            plugin.target_version = plugin.latest.clone();
        } else if semver_dsh::is_exact_version(&ref_spec) {
            plugin.target_version = ref_spec.clone();
        } else {
            plugin.target_version =
                query_npm_version(&plugin.name, &plugin.spec, &profile_dir).await?;
        }

        if !plugin.is_core
            && !plugin.is_indirect
            && semver_dsh::is_exact_version(&plugin.target_version)
            && plugin.target_version != plugin.installed
        {
            let reqs = if plugin.target_version == plugin.latest {
                latest_reqs.clone()
            } else {
                query_kernel_requirements(&pkg_name, &plugin.target_version, &profile_dir).await
            };
            plugin.target_kernel_range = describe_kernel_requirements(&reqs);
            plugin.target_kernel_satisfied = evaluate_kernel_requirement_with_exempt(
                kernel,
                &reqs,
                &profile_dir,
                &pkg_name,
                &plugin.target_version,
            );
            cached_target_reqs = reqs;
        }
        if !plugin.is_core
            && !plugin.is_indirect
            && semver_dsh::is_exact_version(&plugin.latest)
            && plugin.latest != plugin.installed
            && plugin.latest != plugin.target_version
        {
            plugin.latest_kernel_range = describe_kernel_requirements(&latest_reqs);
            plugin.latest_kernel_satisfied = evaluate_kernel_requirement_with_exempt(
                kernel,
                &latest_reqs,
                &profile_dir,
                &pkg_name,
                &plugin.latest,
            );
            cached_latest_reqs = latest_reqs;
        }

        plugin.detail = if semver_dsh::is_newer(&plugin.target_version, &plugin.installed) {
            if plugin.is_indirect {
                "有新版；由入口维护".to_string()
            } else if plugin.target_kernel_satisfied == Some(false) {
                format!("声明内可更新；需内核 {}", plugin.target_kernel_range)
            } else {
                "声明内可更新".to_string()
            }
        } else if semver_dsh::is_newer(&plugin.latest, &plugin.installed) {
            if plugin.is_pinned {
                format!("有新版（固定 {}）", plugin.spec)
            } else {
                format!("有新版（{} 范围外）", plugin.spec)
            }
        } else if plugin.latest == plugin.installed {
            "当前已是最新".to_string()
        } else {
            "当前版本高于 latest".to_string()
        };

        Ok(())
    }
    .await;

    if let Err(e) = outcome {
        plugin.latest = "检查失败".to_string();
        plugin.target_version.clear();
        plugin.target_commit.clear();
        plugin.check_error = redact(&e);
        plugin.detail = "检查失败，可重试".to_string();
    }
    plugin.is_exempt = !kernel.is_empty()
        && is_kernel_exempt(&profile_dir, &plugin.name, &plugin.installed, kernel);
    let ts = Utc::now().format("%m-%d %H:%M:%S").to_string();
    plugin.checked_at = Some(ts.clone());
    plugin.recompute();

    if plugin.check_error.is_empty() && !plugin.is_core && !matches!(plugin.latest.as_str(), "" | "未检查" | "检查失败") {
        Some(CachedPluginCheck {
            installed: plugin.installed.clone(),
            spec: plugin.spec.clone(),
            latest: plugin.latest.clone(),
            detail: plugin.detail.clone(),
            target_version: plugin.target_version.clone(),
            target_commit: plugin.target_commit.clone(),
            remote_identity_verified: plugin.remote_identity_verified,
            target_kernel_range: plugin.target_kernel_range.clone(),
            latest_kernel_range: plugin.latest_kernel_range.clone(),
            target_reqs: cached_target_reqs,
            latest_reqs: cached_latest_reqs,
            checked_at: ts,
        })
    } else {
        None
    }
}

/// 生成 Web / Desktop 直装依赖插件版本对照表（不含聚合子包与宿主内置开关）。
pub fn compare_web_and_desktop(cfg: &AppConfig) -> Vec<ProfileComparisonRow> {
    let profiles = list_profiles(cfg);
    let web = profiles.iter().find(|p| p.name == "web");
    let desk = profiles.iter().find(|p| p.name == "desktop");
    let mut names: Vec<String> = Vec::new();
    let mut web_map: HashMap<String, &PluginItem> = HashMap::new();
    let mut desk_map: HashMap<String, &PluginItem> = HashMap::new();

    if let Some(w) = web {
        for p in w.plugins.iter().filter(|p| !p.is_indirect && !p.is_builtin_bundle) {
            web_map.insert(p.name.clone(), p);
            if !names.contains(&p.name) {
                names.push(p.name.clone());
            }
        }
    }
    if let Some(d) = desk {
        for p in d.plugins.iter().filter(|p| !p.is_indirect && !p.is_builtin_bundle) {
            desk_map.insert(p.name.clone(), p);
            if !names.contains(&p.name) {
                names.push(p.name.clone());
            }
        }
    }
    names.sort();

    names
        .into_iter()
        .map(|name| {
            let w = web_map.get(&name);
            let d = desk_map.get(&name);
            let wv = w.map(|p| p.installed.clone()).unwrap_or_default();
            let dv = d.map(|p| p.installed.clone()).unwrap_or_default();
            let ws = w.map(|p| p.spec.clone()).unwrap_or_default();
            let ds = d.map(|p| p.spec.clone()).unwrap_or_default();
            let (state, diff) = if w.is_some() && d.is_none() {
                ("仅 Web", true)
            } else if w.is_none() && d.is_some() {
                ("仅桌面", true)
            } else if wv == dv && !wv.is_empty() {
                ("一致", false)
            } else if semver_dsh::is_newer(&wv, &dv) {
                ("Web 较新", true)
            } else if semver_dsh::is_newer(&dv, &wv) {
                ("桌面较新", true)
            } else {
                ("不同", true)
            };
            ProfileComparisonRow {
                detail: format!("Web 声明：{ws}\n桌面声明：{ds}"),
                name,
                web_version: if wv.is_empty() { "—".to_string() } else { wv },
                desktop_version: if dv.is_empty() { "—".to_string() } else { dv },
                web_spec: ws,
                desktop_spec: ds,
                state: state.to_string(),
                diff,
            }
        })
        .collect()
}

pub fn desktop_missing_deps(cfg: &AppConfig) -> Vec<String> {
    list_profiles(cfg)
        .into_iter()
        .find(|p| p.name == "desktop")
        .map(|desk| {
            desk.plugins
                .into_iter()
                .filter(|p| !p.is_indirect && !p.is_builtin_bundle && p.installed.is_empty())
                .map(|p| p.name)
                .collect()
        })
        .unwrap_or_default()
}

/// 内部助手：运行 pnpm 命令（便于 maintenance 与测试复用）。
pub async fn run_pnpm(
    dir: &Path,
    args: Vec<String>,
    timeout_mins: u64,
    on_line: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Result<CommandResult, String> {
    let spec = CommandSpec::package_manager("pnpm", args, dir)?;
    Ok(run_command(&spec, Duration::from_secs(timeout_mins.max(1) * 60), on_line).await)
}
