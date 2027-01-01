pub mod assets;
pub mod cli;
pub mod command;
pub mod commands;
pub mod config;
pub mod desktop;
pub mod health;
pub mod lockfiles;
pub mod maintenance;
pub mod mcp;
pub mod plugins;
pub mod process_win;
pub mod runtime;
pub mod semver_dsh;
pub mod sessions;
pub mod tailscale;
pub mod yaml_patch;

use tauri::Manager;

pub fn run_gui() {
    tauri::Builder::default()
        .setup(|app| {
            let cfg = config::AppConfig::load();
            #[cfg(windows)]
            if let Some(win) = app.get_webview_window("main") {
                if let Ok(hwnd) = win.hwnd() {
                    let _ = process_win::apply_window_material(
                        hwnd.0 as isize,
                        cfg.theme == "dark",
                        cfg.liquid_glass,
                    );
                }
                let _ = win.set_title("dsh++ · Harness 控制台");
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_config,
            commands::save_config,
            commands::apply_material,
            commands::get_overview,
            commands::service_action,
            commands::get_desktop_status,
            commands::desktop_action,
            commands::check_desktop_update,
            commands::install_desktop_update,
            commands::get_profiles,
            commands::get_profile_comparison,
            commands::check_plugins_remote,
            commands::update_plugins_cmd,
            commands::update_plugins_and_sync_cmd,
            commands::install_plugin_cmd,
            commands::uninstall_plugin_cmd,
            commands::list_exemptions_cmd,
            commands::add_exemption_cmd,
            commands::remove_exemption_cmd,
            commands::renew_exemptions_cmd,
            commands::get_remote_dsh_versions,
            commands::update_runtime_cmd,
            commands::sync_companions_cmd,
            commands::list_backups_cmd,
            commands::create_backup_cmd,
            commands::restore_backup_cmd,
            commands::list_history_cmd,
            commands::recover_maintenance_cmd,
            commands::dismiss_recovery_cmd,
            commands::get_patch_overview,
            commands::repair_patch_cmd,
            commands::toggle_patch_disabled,
            commands::toggle_patch_auto_tunnel,
            commands::remove_patch_entry,
            commands::probe_mcp_cmd,
            commands::attach_mcp_sanitizer_cmd,
            commands::clean_orphan_locks_cmd,
            commands::run_health_cmd,
            commands::read_log_tail_cmd,
            commands::get_storage_rows,
            commands::get_session_history,
            commands::get_tailscale_status,
            commands::tailscale_action_cmd,
            commands::open_target,
            commands::pick_directory,
            commands::export_text_file,
            commands::add_firewall_rule_cmd,
        ])
        .run(tauri::generate_context!())
        .expect("启动 dsh++ 窗口失败");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn builtin_self_tests_all_pass() {
        let (passed, total, details) = cli::run_self_tests();
        assert_eq!(passed, total, "self-test failures:\n{}", details.join("\n"));
    }

    #[test]
    fn mcp_attach_sanitizer_supports_insert_block_without_trailing_dots() {
        let dir = std::env::temp_dir().join(format!("dshpp-mcp-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let patch = dir.join("cordis.patch.yml");
        fs::write(
            &patch,
            r#"- insert:
    - id: rea-mcp
      name: "@deepseek-ai/dsh-mcp-client"
      config:
        serverName: rea
        transport: stdio
        command: node
        args:
          - F:\tools\rea.mjs
          - mcp
- insert:
    - id: idea-a
      name: "@deepseek-ai/dsh-mcp-client"
      config:
        serverName: idea
        transport: stdio
        command: npx.cmd
        args: ["-y", "@jetbrains/mcp-proxy"]
- insert:
    - id: idea-b
      name: "@deepseek-ai/dsh-mcp-client"
      config:
        serverName: idea
        transport: stdio
        command: java.exe
        args: ["-jar", "mcp.jar"]
"#,
        )
        .unwrap();

        let servers = mcp::read_servers(&patch);
        assert_eq!(servers.len(), 3);
        let idea_a = servers.iter().find(|s| s.id == "idea-a").unwrap();
        assert!(idea_a.npx_risk, "npx.cmd 必须识别为 npx 孤儿风险");
        assert!(idea_a.duplicate_name, "重复 serverName 必须标注");

        let msg = mcp::attach_sanitizer(&patch, "rea-mcp").unwrap();
        assert!(msg.contains("已为 rea-mcp 插入"));
        let updated = fs::read_to_string(&patch).unwrap();
        assert!(!updated.trim_end().ends_with("..."), "写盘严禁出现尾部 ...");
        let after = mcp::read_servers(&patch);
        assert!(after.iter().find(|s| s.id == "rea-mcp").unwrap().protected);

        // 结构化开关测试
        yaml_patch::set_entry_disabled(&dir, "idea-a", true).unwrap();
        let after2 = mcp::read_servers(&patch);
        assert!(after2.iter().find(|s| s.id == "idea-a").unwrap().disabled);
        assert!(!after2.iter().find(|s| s.id == "idea-b").unwrap().duplicate_name);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compat_exemptions_renew_and_remove() {
        let dir = std::env::temp_dir().join(format!("dshpp-compat-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        plugins::add_exemption(&dir, "dsh-builtin-browser@1.3.1", "0.4.0-rc.1").unwrap();
        assert!(plugins::is_kernel_exempt(&dir, "dsh-builtin-browser", "1.3.1", "0.4.0-rc.1"));
        assert!(!plugins::is_kernel_exempt(&dir, "dsh-builtin-browser", "1.3.1", "0.4.0-rc.2"));
        let (n, _) = plugins::renew_all_exemptions(&dir, "0.4.0-rc.2").unwrap();
        assert_eq!(n, 1);
        assert!(plugins::is_kernel_exempt(&dir, "dsh-builtin-browser", "1.3.1", "0.4.0-rc.2"));
        plugins::remove_exemption(&dir, "dsh-builtin-browser@1.3.1", None).unwrap();
        assert!(!plugins::is_kernel_exempt(&dir, "dsh-builtin-browser", "1.3.1", "0.4.0-rc.2"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_sync_preserves_official_packages() {
        let dir = std::env::temp_dir().join(format!("dshpp-sync-{}", uuid::Uuid::new_v4().simple()));
        let web = dir.join("web");
        let desk = dir.join("desk");
        fs::create_dir_all(&web).unwrap();
        fs::create_dir_all(&desk).unwrap();
        fs::write(
            web.join("package.json"),
            r#"{"dependencies":{"dsh-foo":"^1.2.0","@deepseek-ai/dsh-client-ui-sidechat":"0.4.0-rc.2"},"dsh":{"profile":{"bundles":["dsh-foo"]}}}"#,
        )
        .unwrap();
        fs::write(
            desk.join("package.json"),
            r#"{"dependencies":{"@deepseek-ai/dsh-client-ui-sidechat":"0.4.0-rc.1","electron":"45.0.0"},"dsh":{"profile":{"bundles":[]}}}"#,
        )
        .unwrap();
        fs::write(web.join("cordis.patch.yml"), "- id: web-ui-remote-web-ui\n  disabled: false\n- id: ui-foo\n  disabled: false\n").unwrap();

        let plan = maintenance::build_desktop_sync_plan(&web, &desk, &std::collections::HashMap::new()).unwrap();
        let deps = plan.manifest["dependencies"].as_object().unwrap();
        assert_eq!(
            deps.get("@deepseek-ai/dsh-client-ui-sidechat").and_then(|v| v.as_str()),
            Some("0.4.0-rc.1"),
            "同步必须保留桌面端自身的 @deepseek-ai/* 声明"
        );
        assert!(deps.contains_key("dsh-foo"));
        assert!(!plan.patch.contains("web-ui-remote-web-ui"));
        assert!(!plan.patch.trim_end().ends_with("..."));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tauri_config_enables_global_tauri_ipc() {
        let raw = include_str!("../tauri.conf.json");
        let cfg: serde_json::Value = serde_json::from_str(raw).unwrap();
        assert_eq!(
            cfg.get("app")
                .and_then(|a| a.get("withGlobalTauri"))
                .and_then(|v| v.as_bool()),
            Some(true),
            "app.withGlobalTauri 必须为 true，否则前端 window.__TAURI__ 为 undefined 导致所有按钮无法点击"
        );
    }
}
