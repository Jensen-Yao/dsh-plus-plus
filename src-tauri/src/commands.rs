use crate::config::AppConfig;
use crate::desktop::{self, DesktopStatus, DesktopUpdateInfo, DesktopUpdateStatus};
use crate::health::{self, HealthReport};
use crate::lockfiles;
use crate::maintenance::{self, MaintenanceBackup, MaintenanceRecord};
use crate::mcp::{self, McpProbeResult, McpServerEntry};
use crate::plugins::{
    self, ExemptionEntry, PluginCheckSummary, PluginItem, ProfileComparisonRow, ProfileInfo,
};
use crate::process_win;
use crate::runtime::{self, ServiceStatus, StorageRow};
use crate::sessions::{self, SessionHistoryResult};
use crate::tailscale::{self, TailscaleStatus};
use crate::yaml_patch::{self, OverlayStatus, PatchEntryView};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

#[derive(Debug, Clone, Serialize)]
struct PluginProgressEvent {
    kind: String, // "check" | "update" | "sync" | "install"
    done: usize,
    total: usize,
    message: String,
    percent: u8,
}

fn emit_plugin_progress(app: &AppHandle, kind: &str, done: usize, total: usize, message: &str) {
    let percent = if total == 0 {
        0
    } else {
        ((done as f64 / total as f64) * 100.0).round().clamp(0.0, 100.0) as u8
    };
    let _ = app.emit(
        "plugin-progress",
        PluginProgressEvent {
            kind: kind.to_string(),
            done,
            total,
            message: message.to_string(),
            percent,
        },
    );
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppOverview {
    pub app_version: String,
    pub service: ServiceStatus,
    pub desktop: DesktopStatus,
    pub kernel_version: String,
    pub kernel_error: String,
    pub profile_summary: String,
    pub available_ips: Vec<String>,
    pub orphan_locks: Vec<lockfiles::OrphanLockFile>,
    pub pending_recoveries: usize,
    pub log_tail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckPluginsResponse {
    pub plugins: Vec<PluginItem>,
    pub summary: PluginCheckSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatchOverview {
    pub global_status: OverlayStatus,
    pub web_status: OverlayStatus,
    pub desktop_status: OverlayStatus,
    pub entries: Vec<PatchEntryView>,
    pub mcp_servers: Vec<McpServerEntry>,
}

#[tauri::command]
pub fn get_config() -> AppConfig {
    AppConfig::load()
}

#[tauri::command]
pub fn save_config(app: AppHandle, mut cfg: AppConfig) -> Result<AppConfig, String> {
    cfg.normalize();
    cfg.save()?;
    #[cfg(windows)]
    if let Some(win) = app.get_webview_window("main") {
        if let Ok(hwnd) = win.hwnd() {
            let _ = process_win::apply_window_material(
                hwnd.0 as isize,
                cfg.theme == "dark",
                cfg.liquid_glass,
            );
        }
    }
    Ok(cfg)
}

#[tauri::command]
pub fn apply_material(app: AppHandle) -> String {
    let cfg = AppConfig::load();
    #[cfg(windows)]
    if let Some(win) = app.get_webview_window("main") {
        if let Ok(hwnd) = win.hwnd() {
            return process_win::apply_window_material(
                hwnd.0 as isize,
                cfg.theme == "dark",
                cfg.liquid_glass,
            );
        }
    }
    "半透明材质".to_string()
}

#[tauri::command]
pub async fn get_overview() -> AppOverview {
    tauri::async_runtime::spawn_blocking(|| {
        let cfg = AppConfig::load();
        let (kernel_version, kernel_error) = match plugins::local_dsh_version(&cfg) {
            Ok(v) => (v, String::new()),
            Err(e) => (String::new(), e),
        };
        let profiles = plugins::list_profiles(&cfg);
        let active_plugins: usize = profiles
            .iter()
            .flat_map(|p| &p.plugins)
            .filter(|p| !p.is_indirect && (!p.is_builtin_bundle || p.enabled_in_bundles))
            .count();
        let pending_recoveries = maintenance::list_history(&cfg)
            .iter()
            .filter(|r| r.needs_recovery)
            .count();
        let log_tail = runtime::read_shared_log(&cfg.dsh_log_path(), false);
        AppOverview {
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            service: runtime::status(&cfg),
            desktop: desktop::status(&cfg),
            kernel_version,
            kernel_error,
            profile_summary: format!("{} 个 profile · {} 项直装/已启用插件", profiles.len(), active_plugins),
            available_ips: process_win::available_ipv4_addresses(),
            orphan_locks: lockfiles::detect_orphan_locks(&cfg.home_base()),
            pending_recoveries,
            log_tail: crate::command::redact(&crate::command::brief(&log_tail, 6000)),
        }
    })
    .await
    .unwrap()
}

#[tauri::command]
pub async fn service_action(action: String, force_foreign: Option<bool>) -> Result<String, String> {
    let cfg = AppConfig::load();
    let force = force_foreign.unwrap_or(false);
    match action.as_str() {
        "start" => runtime::start_service(&cfg).await,
        "stop" => runtime::stop_service(&cfg, force).await,
        "restart" => runtime::restart_service(&cfg, force).await,
        _ => Err(format!("未知服务操作：{action}")),
    }
}

#[tauri::command]
pub async fn get_desktop_status() -> DesktopStatus {
    tauri::async_runtime::spawn_blocking(|| desktop::status(&AppConfig::load()))
        .await
        .unwrap()
}

#[tauri::command]
pub async fn desktop_action(action: String) -> Result<String, String> {
    let cfg = AppConfig::load();
    match action.as_str() {
        "start" => {
            let note = maintenance::repair_desktop_deps_if_missing(&cfg).await?;
            let msg = desktop::start_desktop(&cfg).await?;
            Ok(if note.is_empty() { msg } else { format!("{msg}（{note}）") })
        }
        "stop" => desktop::stop_desktop(&cfg).await,
        "restart" => desktop::restart_desktop(&cfg).await,
        "sync-web" => maintenance::sync_desktop_from_web(&cfg).await,
        _ => Err(format!("未知桌面操作：{action}")),
    }
}

#[tauri::command]
pub async fn check_desktop_update() -> DesktopUpdateStatus {
    desktop::check_update(&AppConfig::load()).await
}

#[tauri::command]
pub async fn install_desktop_update(update: DesktopUpdateInfo) -> Result<String, String> {
    desktop::update_desktop(&AppConfig::load(), &update, None).await
}

#[tauri::command]
pub async fn get_profiles() -> Vec<ProfileInfo> {
    tauri::async_runtime::spawn_blocking(|| plugins::list_profiles(&AppConfig::load()))
        .await
        .unwrap()
}

#[tauri::command]
pub async fn get_profile_comparison() -> Vec<ProfileComparisonRow> {
    tauri::async_runtime::spawn_blocking(|| plugins::compare_web_and_desktop(&AppConfig::load()))
        .await
        .unwrap()
}

#[tauri::command]
pub async fn check_plugins_remote(
    app: AppHandle,
    profile_name: String,
    include_indirect: Option<bool>,
) -> Result<CheckPluginsResponse, String> {
    let cfg = AppConfig::load();
    let want_indirect = include_indirect.unwrap_or(false);
    let mut target_plugins: Vec<PluginItem> = plugins::list_profiles(&cfg)
        .into_iter()
        .filter(|p| profile_name == "all" || p.name == profile_name)
        .flat_map(|p| p.plugins)
        .filter(|p| !p.is_builtin_bundle && !p.is_core && (want_indirect || !p.is_indirect))
        .collect();
    if target_plugins.is_empty() {
        return Err("没有找到可检查的插件。".to_string());
    }
    let total = target_plugins.len();
    emit_plugin_progress(&app, "check", 0, total, &format!("极速检查 {total} 个直装插件…"));
    let app_cb = app.clone();
    let summary = plugins::check_plugins_with_progress(
        &cfg,
        &mut target_plugins,
        Some(&move |done, tot, name| {
            emit_plugin_progress(&app_cb, "check", done, tot, &format!("检查 {done}/{tot}：{name}"));
        }),
    )
    .await;
    Ok(CheckPluginsResponse {
        plugins: target_plugins,
        summary,
    })
}

#[tauri::command]
pub async fn check_single_plugin_cmd(
    profile_name: String,
    package_name: String,
) -> Result<PluginItem, String> {
    let cfg = AppConfig::load();
    let mut plugin = plugins::list_profiles(&cfg)
        .into_iter()
        .find(|p| p.name == profile_name)
        .and_then(|pr| {
            pr.plugins
                .into_iter()
                .find(|p| p.name == package_name && !p.is_indirect)
        })
        .ok_or_else(|| format!("未在 {profile_name} 中找到插件：{package_name}"))?;
    plugins::check_one_plugin(&cfg, &mut plugin).await;
    Ok(plugin)
}

#[tauri::command]
pub async fn update_single_plugin_cmd(
    app: AppHandle,
    profile_name: String,
    package_name: String,
    explicit_spec: Option<String>,
) -> Result<String, String> {
    let cfg = AppConfig::load();
    let mut plugin = plugins::list_profiles(&cfg)
        .into_iter()
        .find(|p| p.name == profile_name)
        .and_then(|pr| {
            pr.plugins
                .into_iter()
                .find(|p| p.name == package_name && !p.is_indirect && !p.is_builtin_bundle)
        })
        .ok_or_else(|| format!("未在 {profile_name} 中找到可更新插件：{package_name}"))?;

    let app_cb = app.clone();
    if let Some(ref spec) = explicit_spec {
        let msg = maintenance::update_plugins_smart(
            &cfg,
            &[plugin],
            Some(spec.as_str()),
            Some(false),
            Some(&move |done, tot, m| {
                emit_plugin_progress(&app_cb, "update", done, tot, m);
            }),
        )
        .await?;
        if let Some(mut refreshed) = plugins::list_profiles(&cfg)
            .into_iter()
            .find(|p| p.name == profile_name)
            .and_then(|pr| pr.plugins.into_iter().find(|p| p.name == package_name && !p.is_indirect))
        {
            plugins::check_one_plugin(&cfg, &mut refreshed).await;
        }
        return Ok(msg);
    }

    emit_plugin_progress(&app, "update", 0, 1, &format!("正在检查 {package_name} 远端最新版本…"));
    plugins::check_one_plugin(&cfg, &mut plugin).await;
    if !plugin.check_error.is_empty() {
        return Err(plugin.check_error);
    }
    if !plugin.has_update && plugin.source_issue.is_empty() {
        return Ok(format!(
            "{} 当前 {} 已是最新版本，无需停止服务或重新安装。",
            plugin.name, plugin.installed
        ));
    }

    let msg = maintenance::update_plugins_smart(
        &cfg,
        &[plugin],
        None,
        None,
        Some(&move |done, tot, m| {
            emit_plugin_progress(&app_cb, "update", done, tot, m);
        }),
    )
    .await?;

    if let Some(mut refreshed) = plugins::list_profiles(&cfg)
        .into_iter()
        .find(|p| p.name == profile_name)
        .and_then(|pr| pr.plugins.into_iter().find(|p| p.name == package_name && !p.is_indirect))
    {
        plugins::check_one_plugin(&cfg, &mut refreshed).await;
    }
    Ok(msg)
}

#[tauri::command]
pub fn toggle_plugin_bundle_cmd(
    profile_name: String,
    package_name: String,
    enabled: bool,
) -> Result<String, String> {
    plugins::toggle_plugin_bundle(&AppConfig::load(), &profile_name, &package_name, enabled)
}

#[tauri::command]
pub async fn update_plugins_cmd(
    app: AppHandle,
    targets: Vec<PluginItem>,
    explicit_spec: Option<String>,
    advance: Option<bool>,
) -> Result<String, String> {
    let cfg = AppConfig::load();
    let app_cb = app.clone();
    maintenance::update_plugins_smart(
        &cfg,
        &targets,
        explicit_spec.as_deref(),
        advance,
        Some(&move |done, tot, msg| {
            emit_plugin_progress(&app_cb, "update", done, tot, msg);
        }),
    )
    .await
}

#[tauri::command]
pub async fn update_plugins_and_sync_cmd(
    app: AppHandle,
    targets: Vec<PluginItem>,
) -> Result<String, String> {
    let cfg = AppConfig::load();
    let app_cb = app.clone();
    let upd_msg = maintenance::update_plugins_smart(
        &cfg,
        &targets,
        None,
        None,
        Some(&move |done, tot, msg| {
            emit_plugin_progress(&app_cb, "update", done, tot, msg);
        }),
    )
    .await?;
    emit_plugin_progress(&app, "sync", 0, 1, "Web 更新完成，正在同步配置到桌面版…");
    let sync_msg = maintenance::sync_desktop_from_web(&cfg).await?;
    emit_plugin_progress(&app, "sync", 1, 1, "双端更新与同步完成");
    Ok(format!("{upd_msg}\n\n[同步桌面版]\n{sync_msg}"))
}

#[tauri::command]
pub async fn install_plugin_cmd(
    app: AppHandle,
    profile_name: String,
    spec_input: String,
) -> Result<String, String> {
    let cfg = AppConfig::load();
    let app_cb = app.clone();
    maintenance::install_plugin(
        &cfg,
        &profile_name,
        &spec_input,
        Some(&move |done, tot, msg| {
            emit_plugin_progress(&app_cb, "install", done, tot, msg);
        }),
    )
    .await
}

#[tauri::command]
pub async fn uninstall_plugin_cmd(profile_name: String, package_name: String) -> Result<String, String> {
    maintenance::uninstall_plugin(&AppConfig::load(), &profile_name, &package_name).await
}

#[tauri::command]
pub fn list_exemptions_cmd() -> Vec<ExemptionEntry> {
    plugins::list_exemptions(&AppConfig::load())
}

#[tauri::command]
pub fn add_exemption_cmd(
    profile_name: String,
    package_key: String,
    kernel_version: String,
) -> Result<String, String> {
    let cfg = AppConfig::load();
    plugins::add_exemption(&cfg.profiles_root().join(profile_name), &package_key, &kernel_version)
}

#[tauri::command]
pub fn remove_exemption_cmd(
    profile_name: String,
    package_key: String,
    kernel_version: Option<String>,
) -> Result<String, String> {
    let cfg = AppConfig::load();
    plugins::remove_exemption(
        &cfg.profiles_root().join(profile_name),
        &package_key,
        kernel_version.as_deref(),
    )
}

#[tauri::command]
pub fn renew_exemptions_cmd(profile_name: String, target_kernel: Option<String>) -> Result<String, String> {
    let cfg = AppConfig::load();
    let kernel = match target_kernel {
        Some(k) if !k.trim().is_empty() => k,
        _ if profile_name == "desktop" => desktop::status(&cfg).version,
        _ => plugins::local_dsh_version(&cfg)?,
    };
    let (_, msg) = plugins::renew_all_exemptions(&cfg.profiles_root().join(profile_name), &kernel)?;
    Ok(msg)
}

#[tauri::command]
pub async fn get_remote_dsh_versions() -> Result<(String, String, String), String> {
    plugins::query_remote_dsh_versions(&AppConfig::load()).await
}

#[tauri::command]
pub async fn update_runtime_cmd(channel: String) -> Result<String, String> {
    maintenance::update_runtime(&AppConfig::load(), &channel).await
}

#[tauri::command]
pub async fn sync_companions_cmd() -> Result<String, String> {
    maintenance::sync_companions(&AppConfig::load()).await
}

#[tauri::command]
pub fn list_backups_cmd() -> Vec<MaintenanceBackup> {
    maintenance::list_backups(&AppConfig::load())
}

#[tauri::command]
pub fn create_backup_cmd(label: String) -> Result<MaintenanceBackup, String> {
    let cfg = AppConfig::load();
    maintenance::create_backup(&cfg, &cfg.web_profile_dir(), &label)
}

#[tauri::command]
pub async fn restore_backup_cmd(backup_path: String) -> Result<String, String> {
    maintenance::restore_backup(&AppConfig::load(), &backup_path).await
}

#[tauri::command]
pub fn list_history_cmd() -> Vec<MaintenanceRecord> {
    maintenance::list_history(&AppConfig::load())
}

#[tauri::command]
pub async fn recover_maintenance_cmd(record_id: String) -> Result<String, String> {
    maintenance::recover_maintenance(&AppConfig::load(), &record_id).await
}

#[tauri::command]
pub fn dismiss_recovery_cmd(record_id: String) -> Result<String, String> {
    maintenance::dismiss_recovery(&AppConfig::load(), &record_id)
}

#[tauri::command]
pub async fn get_patch_overview() -> PatchOverview {
    tauri::async_runtime::spawn_blocking(|| {
        let cfg = AppConfig::load();
        let mut entries = Vec::new();
        for (scope, dir) in [
            ("global", cfg.home_base()),
            ("web", cfg.web_profile_dir()),
            ("desktop", cfg.desktop_profile_dir()),
        ] {
            if let Ok(mut list) = yaml_patch::list_patch_entries(scope, &dir) {
                entries.append(&mut list);
            }
        }
        PatchOverview {
            global_status: yaml_patch::read_overlay_status(&cfg.home_base()),
            web_status: yaml_patch::read_overlay_status(&cfg.web_profile_dir()),
            desktop_status: yaml_patch::read_overlay_status(&cfg.desktop_profile_dir()),
            entries,
            mcp_servers: mcp::read_servers(&cfg.home_base().join("cordis.patch.yml")),
        }
    })
    .await
    .unwrap()
}

fn scope_dir(cfg: &AppConfig, scope: &str) -> Result<PathBuf, String> {
    match scope {
        "global" => Ok(cfg.home_base()),
        "web" => Ok(cfg.web_profile_dir()),
        "desktop" => Ok(cfg.desktop_profile_dir()),
        other => Err(format!("未知 patch 作用域：{other}")),
    }
}

#[tauri::command]
pub fn repair_patch_cmd(scope: String) -> Result<String, String> {
    let cfg = AppConfig::load();
    if scope == "all" {
        let mut msgs = Vec::new();
        for (name, dir) in [
            ("全局", cfg.home_base()),
            ("web", cfg.web_profile_dir()),
            ("desktop", cfg.desktop_profile_dir()),
        ] {
            let st = yaml_patch::read_overlay_status(&dir);
            if st.level == "错误" || !st.duplicates.is_empty() {
                match yaml_patch::repair_overlay(&dir) {
                    Ok(m) => msgs.push(format!("[{name}] {m}")),
                    Err(e) => msgs.push(format!("[{name}] {e}")),
                }
            }
        }
        if msgs.is_empty() {
            Ok("所有 overlay patch 均解析正常，无需修复。".to_string())
        } else {
            Ok(msgs.join("\n"))
        }
    } else {
        yaml_patch::repair_overlay(&scope_dir(&cfg, &scope)?)
    }
}

#[tauri::command]
pub fn toggle_patch_disabled(scope: String, entry_id: String, disabled: bool) -> Result<String, String> {
    let cfg = AppConfig::load();
    yaml_patch::set_entry_disabled(&scope_dir(&cfg, &scope)?, &entry_id, disabled)
}

#[tauri::command]
pub fn toggle_patch_auto_tunnel(scope: String, entry_id: String, enabled: bool) -> Result<String, String> {
    let cfg = AppConfig::load();
    yaml_patch::set_entry_auto_tunnel(&scope_dir(&cfg, &scope)?, &entry_id, enabled)
}

#[tauri::command]
pub fn remove_patch_entry(scope: String, entry_id: String) -> Result<String, String> {
    let cfg = AppConfig::load();
    yaml_patch::remove_entry_by_id(&scope_dir(&cfg, &scope)?, &entry_id)
}

#[tauri::command]
pub async fn probe_mcp_cmd() -> Vec<McpProbeResult> {
    let cfg = AppConfig::load();
    let patch_path = cfg.home_base().join("cordis.patch.yml");
    let servers = mcp::read_servers(&patch_path);
    let mut results = Vec::new();
    for s in servers {
        if s.disabled {
            results.push(McpProbeResult {
                server: s,
                tools: 0,
                bad_tools: 0,
                error: String::new(),
                status: "已禁用".to_string(),
            });
        } else if s.protected {
            results.push(McpProbeResult {
                server: s,
                tools: 0,
                bad_tools: 0,
                error: String::new(),
                status: "已防护".to_string(),
            });
        } else {
            let (tools, bad, err) = mcp::probe_server(&s, Duration::from_secs(20)).await;
            let status = if !err.is_empty() {
                format!("探测失败：{err}")
            } else if bad > 0 {
                "需要修复".to_string()
            } else {
                "通过".to_string()
            };
            results.push(McpProbeResult {
                server: s,
                tools,
                bad_tools: bad,
                error: err,
                status,
            });
        }
    }
    results
}

#[tauri::command]
pub fn attach_mcp_sanitizer_cmd(server_id: String) -> Result<String, String> {
    let cfg = AppConfig::load();
    mcp::attach_sanitizer(&cfg.home_base().join("cordis.patch.yml"), &server_id)
}

#[tauri::command]
pub fn clean_orphan_locks_cmd() -> Result<String, String> {
    let cfg = AppConfig::load();
    let cleaned = lockfiles::clean_stale_credential_locks(&cfg.home_base());
    if cleaned.is_empty() {
        Ok("没有发现需要清理的孤儿锁文件。".to_string())
    } else {
        Ok(cleaned.join("\n"))
    }
}

#[tauri::command]
pub async fn run_health_cmd() -> HealthReport {
    health::run_health_checks(&AppConfig::load()).await
}

#[tauri::command]
pub fn read_log_tail_cmd() -> String {
    let cfg = AppConfig::load();
    crate::command::redact(&runtime::read_shared_log(&cfg.dsh_log_path(), false))
}

#[tauri::command]
pub fn get_storage_rows() -> Vec<StorageRow> {
    runtime::storage_rows(&AppConfig::load())
}

#[tauri::command]
pub async fn get_session_history() -> SessionHistoryResult {
    tauri::async_runtime::spawn_blocking(|| {
        let cfg = AppConfig::load();
        sessions::read_history(&cfg.home_base(), cfg.session_history_limit)
    })
    .await
    .unwrap()
}

#[tauri::command]
pub async fn get_tailscale_status() -> TailscaleStatus {
    tauri::async_runtime::spawn_blocking(|| tailscale::status(&AppConfig::load()))
        .await
        .unwrap()
}

#[tauri::command]
pub fn tailscale_action_cmd(action: String) -> Result<String, String> {
    tailscale::run_action(&AppConfig::load(), &action)
}

#[tauri::command]
pub fn open_target(target: String) -> Result<(), String> {
    if target == "dsh" {
        let cfg = AppConfig::load();
        let url = runtime::authenticated_url(&cfg);
        return open::that(url).map_err(|e| e.to_string());
    }
    if target == "desktop-logs" {
        let dir = desktop::log_directory();
        let _ = std::fs::create_dir_all(&dir);
        return open::that(dir).map_err(|e| e.to_string());
    }
    if target == "desktop-crash" {
        let path = desktop::latest_crash_log();
        if path.is_empty() {
            return Err("没有桌面版崩溃日志。".to_string());
        }
        return open::that(path).map_err(|e| e.to_string());
    }
    if target == "state-dir" {
        let dir = AppConfig::config_dir();
        let _ = std::fs::create_dir_all(&dir);
        return open::that(dir).map_err(|e| e.to_string());
    }
    if target == "releases" {
        return open::that("https://github.com/Jensen-Yao/dsh-plus-plus/releases")
            .map_err(|e| e.to_string());
    }
    let p = PathBuf::from(&target);
    if !p.exists() && !target.starts_with("http://") && !target.starts_with("https://") {
        let _ = std::fs::create_dir_all(&p);
    }
    open::that(&target).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn pick_directory(initial: Option<String>) -> Option<String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut dialog = rfd::FileDialog::new();
        if let Some(dir) = initial {
            let p = PathBuf::from(dir);
            if p.exists() {
                dialog = dialog.set_directory(p);
            }
        }
        dialog.pick_folder().map(|p| p.to_string_lossy().into_owned())
    })
    .await
    .unwrap_or(None)
}

#[tauri::command]
pub async fn export_text_file(default_name: String, content: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = rfd::FileDialog::new()
            .set_file_name(&default_name)
            .save_file()
            .ok_or_else(|| "已取消导出".to_string())?;
        std::fs::write(&path, content.as_bytes()).map_err(|e| format!("保存失败：{e}"))?;
        Ok(path.to_string_lossy().into_owned())
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()))
}

#[tauri::command]
pub fn add_firewall_rule_cmd() -> Result<String, String> {
    let cfg = AppConfig::load();
    let cmd = format!(
        "netsh advfirewall firewall add rule name=\"dsh web {}\" dir=in action=allow protocol=TCP localport={}",
        cfg.port, cfg.port
    );
    let mut ps = std::process::Command::new("powershell.exe");
    ps.args([
        "-NoProfile",
        "-Command",
        &format!("Start-Process cmd.exe -Verb RunAs -ArgumentList '/c {cmd}'"),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        ps.creation_flags(0x0800_0000);
    }
    ps.spawn().map_err(|e| format!("请求管理员权限失败：{e}"))?;
    Ok("已请求管理员执行防火墙放行（请在 UAC 窗口确认）。".to_string())
}
