use crate::command::redact;
use crate::config::{atomic_write, AppConfig};
use crate::desktop;
use crate::health;
use crate::lockfiles;
use crate::maintenance;
use crate::mcp;
use crate::plugins;
use crate::runtime;
use crate::semver_dsh;
use crate::sessions;
use crate::yaml_patch;
use std::time::Duration;

fn write_result(filename: &str, text: &str) {
    let path = AppConfig::config_dir().join(filename);
    let _ = atomic_write(&path, text);
}

/// 若命令行包含任意 headless 标志，执行并返回 `Some(exit_code)`；否则返回 `None` 启动 GUI。
pub fn try_run(args: &[String]) -> Option<i32> {
    if args.len() < 2 {
        return None;
    }
    let cmd = args[1].as_str();
    let known = matches!(
        cmd,
        "--smoke"
            | "--self-test"
            | "--service"
            | "--desktop"
            | "--session-history"
            | "--health"
            | "--mcp-check"
            | "--check-plugins"
            | "--plugin-latest"
            | "--plugin-update"
            | "--plugin-uninstall"
            | "--runtime-update"
            | "--recover"
            | "--dismiss-recovery"
            | "--compat"
            | "--version"
    );
    if !known {
        return None;
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("创建 Tokio 运行时失败");

    let code = rt.block_on(dispatch(args));
    Some(code)
}

async fn dispatch(args: &[String]) -> i32 {
    let cfg = AppConfig::load();
    match args[1].as_str() {
        "--version" => {
            println!("dsh++ {}", env!("CARGO_PKG_VERSION"));
            0
        }
        "--smoke" => {
            let ver = plugins::local_dsh_version(&cfg).unwrap_or_else(|_| "unknown".to_string());
            let desk = desktop::status(&cfg);
            let msg = format!(
                "dsh++ {} · DSH={ver} · Desktop={} ({})",
                env!("CARGO_PKG_VERSION"),
                desk.version,
                desk.state
            );
            write_result("smoke-result.txt", &msg);
            println!("{msg}");
            0
        }
        "--self-test" => {
            let (passed, total, details) = run_self_tests();
            let report = format!(
                "dsh++ v{} self-test: {passed}/{total}\n{}",
                env!("CARGO_PKG_VERSION"),
                details.join("\n")
            );
            write_result("self-test-result.txt", &report);
            println!("{report}");
            if passed == total { 0 } else { 1 }
        }
        "--service" => {
            let action = args.get(2).map(|s| s.as_str()).unwrap_or("");
            let force = args.iter().any(|a| a == "--force-foreign");
            let res = match action {
                "start" => runtime::start_service(&cfg).await,
                "stop" => runtime::stop_service(&cfg, force).await,
                "restart" => runtime::restart_service(&cfg, force).await,
                "status" => {
                    let st = runtime::status(&cfg);
                    Ok(if st.running { "running".to_string() } else { "stopped".to_string() })
                }
                _ => Err("Usage: --service start|stop|restart|status [--force-foreign]".to_string()),
            };
            match res {
                Ok(msg) => {
                    write_result("service-result.txt", &msg);
                    println!("{msg}");
                    0
                }
                Err(e) => {
                    write_result("service-result.txt", &e);
                    eprintln!("{e}");
                    1
                }
            }
        }
        "--desktop" => {
            let action = args.get(2).map(|s| s.as_str()).unwrap_or("");
            let res = match action {
                "start" => match maintenance::repair_desktop_deps_if_missing(&cfg).await {
                    Ok(repair_note) => match desktop::start_desktop(&cfg).await {
                        Ok(msg) if !repair_note.is_empty() => Ok(format!("{msg}（{repair_note}）")),
                        other => other,
                    },
                    Err(e) => Err(e),
                },
                "stop" => desktop::stop_desktop(&cfg).await,
                "restart" => desktop::restart_desktop(&cfg).await,
                "sync-web" => maintenance::sync_desktop_from_web(&cfg).await,
                "check-update" => {
                    let st = desktop::check_update(&cfg).await;
                    if !st.error.is_empty() {
                        Err(st.error)
                    } else if let Some(latest) = st.latest {
                        if st.update_available {
                            Ok(format!("{} -> {}", st.current_version, latest.version))
                        } else {
                            Ok(st.current_version)
                        }
                    } else {
                        Ok(st.current_version)
                    }
                }
                "update" => {
                    let st = desktop::check_update(&cfg).await;
                    match st.latest {
                        Some(info) => desktop::update_desktop(&cfg, &info, None).await,
                        None => Err(if st.error.is_empty() {
                            "未获取到官方桌面版更新信息。".to_string()
                        } else {
                            st.error
                        }),
                    }
                }
                "status" => {
                    let st = desktop::status(&cfg);
                    Ok(format!("{} · {}", st.version, st.state))
                }
                _ => Err("Usage: --desktop start|stop|restart|sync-web|check-update|update|status".to_string()),
            };
            match res {
                Ok(msg) => {
                    write_result("desktop-result.txt", &msg);
                    println!("{msg}");
                    0
                }
                Err(e) => {
                    write_result("desktop-result.txt", &e);
                    eprintln!("{e}");
                    1
                }
            }
        }
        "--session-history" => {
            let res = sessions::read_history(&cfg.home_base(), cfg.session_history_limit);
            let summary = serde_json::json!({
                "Total": res.total,
                "Displayed": res.items.len(),
                "Cached": res.items.iter().filter(|i| i.cached).count(),
                "Unreadable": res.unreadable,
            });
            let text = summary.to_string();
            write_result("session-history-summary.json", &text);
            println!("{text}");
            0
        }
        "--health" => {
            let report = health::run_health_checks(&cfg).await;
            let text = report.export_text();
            write_result("health-report.txt", &text);
            println!("{text}");
            if report.error_count > 0 { 1 } else { 0 }
        }
        "--mcp-check" => {
            let patch = cfg.home_base().join("cordis.patch.yml");
            let mut lines = Vec::new();
            for s in mcp::read_servers(&patch) {
                if s.disabled {
                    lines.push(format!("{} · 已禁用", s.server_name));
                } else if s.protected {
                    lines.push(format!("{} · tools=0 · bad=0 · 已防护", s.server_name));
                } else {
                    let (tools, bad, err) = mcp::probe_server(&s, Duration::from_secs(25)).await;
                    let status = if !err.is_empty() {
                        format!("探测失败：{err}")
                    } else if bad > 0 {
                        "需要修复".to_string()
                    } else {
                        "通过".to_string()
                    };
                    lines.push(format!("{} · tools={tools} · bad={bad} · {status}", s.server_name));
                }
            }
            let text = lines.join("\n");
            write_result("mcp-check-result.txt", &text);
            println!("{text}");
            0
        }
        "--check-plugins" => {
            let profile_name = args.get(2).map(|s| s.as_str()).unwrap_or("web");
            let include_indirect = args.iter().any(|a| a == "--all");
            let mut list: Vec<plugins::PluginItem> = plugins::list_profiles(&cfg)
                .into_iter()
                .filter(|p| p.name == profile_name)
                .flat_map(|p| p.plugins)
                .filter(|p| !p.is_builtin_bundle && !p.is_core && (include_indirect || !p.is_indirect))
                .collect();
            let summary = plugins::check_plugins(&cfg, &mut list).await;
            let report = serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "profile": profile_name,
                "summary": summary,
                "plugins": list,
            });
            let text = redact(&serde_json::to_string_pretty(&report).unwrap_or_default());
            write_result("plugin-update-check.json", &text);
            println!("{text}");
            if !list.is_empty() && summary.failed == 0 { 0 } else { 1 }
        }
        "--plugin-latest" => {
            let Some(pkg) = args.get(2) else {
                eprintln!("Usage: --plugin-latest <plugin> [profile] [pin]");
                return 1;
            };
            let profile_name = args.get(3).map(|s| s.as_str()).unwrap_or("web");
            let pin = args.get(4).map(|s| s.as_str()) == Some("pin");
            let res = cli_plugin_latest(&cfg, pkg, profile_name, pin).await;
            match res {
                Ok(msg) => {
                    write_result("plugin-update-result.txt", &format!("完成：{msg}"));
                    println!("完成：{msg}");
                    0
                }
                Err(e) => {
                    write_result("plugin-update-result.txt", &format!("失败：{e}"));
                    eprintln!("失败：{e}");
                    1
                }
            }
        }
        "--plugin-update" => {
            let Some(pkg) = args.get(2) else {
                eprintln!("Usage: --plugin-update <plugin> [profile]");
                return 1;
            };
            let profile_name = args.get(3).map(|s| s.as_str()).unwrap_or("web");
            let res = cli_plugin_update(&cfg, pkg, profile_name).await;
            match res {
                Ok(msg) => {
                    write_result("plugin-update-result.txt", &format!("完成：{msg}"));
                    println!("完成：{msg}");
                    0
                }
                Err(e) => {
                    write_result("plugin-update-result.txt", &format!("失败：{e}"));
                    eprintln!("失败：{e}");
                    1
                }
            }
        }
        "--plugin-uninstall" => {
            let Some(pkg) = args.get(2) else {
                eprintln!("Usage: --plugin-uninstall <plugin> [profile]");
                return 1;
            };
            let profile_name = args.get(3).map(|s| s.as_str()).unwrap_or("web");
            match maintenance::uninstall_plugin(&cfg, profile_name, pkg).await {
                Ok(msg) => {
                    write_result("plugin-uninstall-result.txt", &msg);
                    println!("{msg}");
                    0
                }
                Err(e) => {
                    write_result("plugin-uninstall-result.txt", &e);
                    eprintln!("{e}");
                    1
                }
            }
        }
        "--runtime-update" => {
            let Some(channel) = args.get(2) else {
                eprintln!("Usage: --runtime-update <latest|next|alpha|version>");
                return 1;
            };
            match maintenance::update_runtime(&cfg, channel).await {
                Ok(msg) => {
                    write_result("runtime-update-result.txt", &format!("完成：{msg}"));
                    println!("完成：{msg}");
                    0
                }
                Err(e) => {
                    write_result("runtime-update-result.txt", &format!("失败：{e}"));
                    eprintln!("失败：{e}");
                    1
                }
            }
        }
        "--recover" => {
            let pending: Vec<_> = maintenance::list_history(&cfg)
                .into_iter()
                .filter(|r| r.needs_recovery)
                .collect();
            if pending.is_empty() {
                let msg = "没有待恢复的维护任务。";
                write_result("recover-result.txt", msg);
                println!("{msg}");
                return 0;
            }
            let mut lines = Vec::new();
            let mut all_ok = true;
            for rec in pending {
                match maintenance::recover_maintenance(&cfg, &rec.id).await {
                    Ok(m) => lines.push(format!("已恢复 {}：{m}", rec.label)),
                    Err(e) => {
                        all_ok = false;
                        lines.push(format!("恢复失败 {}：{e}", rec.label));
                    }
                }
            }
            let text = lines.join("\n");
            write_result("recover-result.txt", &text);
            println!("{text}");
            if all_ok { 0 } else { 1 }
        }
        "--dismiss-recovery" => {
            let target = args.get(2).map(|s| s.as_str()).unwrap_or("all");
            let pending: Vec<_> = maintenance::list_history(&cfg)
                .into_iter()
                .filter(|r| r.needs_recovery && (target == "all" || r.id == target))
                .collect();
            let mut lines = Vec::new();
            for rec in pending {
                match maintenance::dismiss_recovery(&cfg, &rec.id) {
                    Ok(m) => lines.push(m),
                    Err(e) => lines.push(e),
                }
            }
            let msg = if lines.is_empty() {
                "没有需要解锁的维护任务。".to_string()
            } else {
                lines.join("\n")
            };
            println!("{msg}");
            0
        }
        "--compat" => {
            let action = args.get(2).map(|s| s.as_str()).unwrap_or("list");
            match action {
                "list" => {
                    let list = plugins::list_exemptions(&cfg);
                    println!("{}", serde_json::to_string_pretty(&list).unwrap_or_default());
                    0
                }
                "renew" => {
                    let profile_name = args.get(3).map(|s| s.as_str()).unwrap_or("web");
                    let target_kernel = if let Some(k) = args.get(4) {
                        k.clone()
                    } else if profile_name == "desktop" {
                        desktop::status(&cfg).version
                    } else {
                        plugins::local_dsh_version(&cfg).unwrap_or_default()
                    };
                    let dir = cfg.profiles_root().join(profile_name);
                    match plugins::renew_all_exemptions(&dir, &target_kernel) {
                        Ok((_, msg)) => {
                            println!("{msg}");
                            0
                        }
                        Err(e) => {
                            eprintln!("{e}");
                            1
                        }
                    }
                }
                _ => {
                    eprintln!("Usage: --compat list | --compat renew <profile> [kernel]");
                    1
                }
            }
        }
        _ => 1,
    }
}

async fn cli_plugin_latest(
    cfg: &AppConfig,
    pkg: &str,
    profile_name: &str,
    pin: bool,
) -> Result<String, String> {
    let profile = plugins::list_profiles(cfg)
        .into_iter()
        .find(|p| p.name == profile_name)
        .ok_or_else(|| format!("profile 不存在：{profile_name}"))?;
    let mut plugin = profile
        .plugins
        .into_iter()
        .find(|p| p.name == pkg && !p.is_indirect && !p.is_builtin_bundle)
        .ok_or_else(|| format!("插件不存在：{pkg}"))?;
    let mut single = vec![plugin.clone()];
    plugins::check_plugins(cfg, &mut single).await;
    plugin = single.into_iter().next().unwrap();
    if !plugin.check_error.is_empty() {
        return Err(format!("远端检查失败：{}", plugin.check_error));
    }
    let clean = plugin.latest.trim_start_matches(['v', 'V']).to_string();
    if !semver_dsh::is_exact_version(&clean) {
        return Err(format!("远端未返回有效最新版本：{}", plugin.latest));
    }
    let explicit = if pin { Some(clean.as_str()) } else { None };
    maintenance::update_plugins(cfg, &[plugin], explicit, !pin).await
}

async fn cli_plugin_update(
    cfg: &AppConfig,
    pkg: &str,
    profile_name: &str,
) -> Result<String, String> {
    let profile = plugins::list_profiles(cfg)
        .into_iter()
        .find(|p| p.name == profile_name)
        .ok_or_else(|| format!("profile 不存在：{profile_name}"))?;
    let plugin = profile
        .plugins
        .into_iter()
        .find(|p| p.name == pkg && !p.is_indirect && !p.is_builtin_bundle)
        .ok_or_else(|| format!("插件不存在：{pkg}"))?;
    maintenance::update_plugins(cfg, &[plugin], None, false).await
}

/// 内置自检套件（不修改任何用户 profile，不依赖外网）。
pub fn run_self_tests() -> (usize, usize, Vec<String>) {
    let mut passed = 0usize;
    let mut total = 0usize;
    let mut details = Vec::new();
    let mut check = |name: &str, ok: bool| {
        total += 1;
        if ok {
            passed += 1;
        } else {
            details.push(format!("[FAIL] {name}"));
        }
    };

    // 1. Semver 与 DSH 预发布规则
    check(
        "semver: 0.4.0-rc.2 satisfies >=0.4.0-rc.2",
        semver_dsh::satisfies_range("0.4.0-rc.2", ">=0.4.0-rc.2") == Some(true),
    );
    check(
        "semver: 0.4.0-rc.2 satisfies >=0.3.0-rc.4",
        semver_dsh::satisfies_range("0.4.0-rc.2", ">=0.3.0-rc.4") == Some(true),
    );
    check(
        "semver: 0.4.0-rc.1 does NOT satisfy ^0.4.0",
        semver_dsh::satisfies_range("0.4.0-rc.1", "^0.4.0") == Some(false),
    );
    check(
        "semver: 0.4.0-rc.1 satisfies ^0.4",
        semver_dsh::satisfies_range("0.4.0-rc.1", "^0.4") == Some(true),
    );
    check(
        "semver: 0.4.0-rc.2 does NOT satisfy <0.4.0-rc.2",
        semver_dsh::satisfies_range("0.4.0-rc.2", "<0.4.0-rc.2") == Some(false),
    );
    check(
        "semver: 0.4.0-rc.2 satisfies || union",
        semver_dsh::satisfies_range("0.4.0-rc.2", "^0.3.0-rc.1 || ^0.4.0-alpha.0") == Some(true),
    );
    check(
        "semver: floating spec preserves npm alias",
        semver_dsh::floating_spec("npm:foo@1.0.0", "2.3.4") == "npm:foo@^2.3.4",
    );
    check(
        "semver: pinned exact version is not updatable",
        !semver_dsh::spec_updatable("1.2.3") && semver_dsh::spec_updatable("^1.2.3"),
    );

    // 2. 配置解析兼容旧版且无 Freebuff
    let old_json = r#"{
        "Port": 3080,
        "Mode": "lan",
        "WinLeft": NaN,
        "FreebuffDir": "F:\\freebuffapi",
        "FreebuffDocker": "E:\\DockerDesktop\\Docker Desktop.exe"
    }"#;
    let sanitized = crate::config::sanitize_json_nan(old_json);
    let cfg: AppConfig = serde_json::from_str(&sanitized).unwrap();
    let reserialized = serde_json::to_string(&cfg).unwrap();
    check(
        "config: drops legacy Freebuff fields & parses NaN",
        cfg.port == 3080
            && cfg.mode == "lan"
            && cfg.win_left.is_none()
            && !reserialized.contains("Freebuff"),
    );

    // 3. YAML 清洗、绝不输出尾部 `...`、去重与三方合并
    let broken_yaml = "- id: alpha\n  disabled: false\n...\n- id: beta\n  disabled: true\n- id: alpha\n  disabled: true\n";
    let normalized = yaml_patch::normalize_patch_entries(broken_yaml);
    check(
        "yaml: strips orphan doc end and deduplicates id",
        !normalized.trim_end().ends_with("...")
            && yaml_patch::parse_single_sequence(&normalized).map(|v| v.len()).unwrap_or(0) == 2,
    );

    let sanitized_desk = yaml_patch::sanitize_desktop_patch(
        "- id: web-ui-remote-web-ui\n  disabled: false\n- id: ui-skin\n  disabled: false\n",
    );
    check(
        "yaml: removes web-only entries for desktop",
        !sanitized_desk.contains("web-ui-remote-web-ui") && sanitized_desk.contains("ui-skin"),
    );

    let base_y = "- id: a\n  disabled: false\n- id: b\n  disabled: false\n";
    let web_y = "- id: a\n  disabled: true\n- id: b\n  disabled: false\n";
    let desk_y = "- id: a\n  disabled: false\n- id: b\n  disabled: true\n- id: c\n  disabled: false\n";
    let (merged, notes) = yaml_patch::merge_patch_entries(Some(base_y), web_y, desk_y).unwrap();
    check(
        "yaml: 3-way merge projects web & flows back desktop changes",
        merged.contains("c") && notes.len() >= 2,
    );

    // 4. 内核要求解析（顶层 engines.dsh 优先 + dsh.engines.dsh 并行核对）
    let manifest_with_engines = serde_json::json!({
        "engines": { "dsh": ">=0.4.0-rc.1" },
        "peerDependencies": { "@deepseek-ai/dsh": "0.1.0" },
        "dsh": { "engines": { "dsh": "<0.5.0" } }
    });
    let reqs = plugins::parse_kernel_requirements(&manifest_with_engines);
    check(
        "kernel reqs: engines.dsh overrides peerDependencies",
        reqs.len() == 2 && reqs[0].source == "engines.dsh" && reqs[1].source == "dsh.engines.dsh",
    );

    // 5. 凭据脱敏与日志识别
    let redacted = redact("token=secret12345 authorization: Bearer abcdef");
    check(
        "redact: masks token and bearer auth",
        !redacted.contains("secret12345") && !redacted.contains("abcdef"),
    );
    check(
        "relay: detects rate-limited message",
        runtime::detect_relay_rate_limit("INFO relay lease: failed rate-limited"),
    );

    // 6. 孤儿锁文件探测
    let tmp_dir = std::env::temp_dir().join(format!("dshpp-selftest-{}", uuid::Uuid::new_v4().simple()));
    let _ = std::fs::create_dir_all(&tmp_dir);
    let _ = std::fs::write(tmp_dir.join(".credentials.yaml.lock"), "999999");
    let orphans = lockfiles::detect_orphan_locks(&tmp_dir);
    let _ = std::fs::remove_dir_all(&tmp_dir);
    check(
        "lockfiles: detects stale credential lock with dead PID",
        orphans.len() == 1 && orphans[0].name == ".credentials.yaml.lock",
    );

    // 7. ASAR 双基准布局解析
    let payload = br#"{"version":"0.4.0-rc2"}"#;
    let header_json_str = format!(
        r#"{{"files":{{"dsh":{{"files":{{"package.json":{{"offset":"0","size":{}}}}}}}}}}}"#,
        payload.len()
    );
    let header_json = header_json_str.as_bytes();
    let asar_tmp = std::env::temp_dir().join(format!("dshpp-asar-{}.asar", uuid::Uuid::new_v4().simple()));
    let json_len = header_json.len() as u32;
    let aligned_len = (json_len + 3) / 4 * 4;
    let mut asar_bytes = Vec::new();
    asar_bytes.extend_from_slice(&4u32.to_le_bytes());
    asar_bytes.extend_from_slice(&(aligned_len + 8).to_le_bytes());
    asar_bytes.extend_from_slice(&(aligned_len + 4).to_le_bytes());
    asar_bytes.extend_from_slice(&json_len.to_le_bytes());
    asar_bytes.extend_from_slice(header_json);
    while asar_bytes.len() < 16 + aligned_len as usize {
        asar_bytes.push(0);
    }
    asar_bytes.extend_from_slice(payload);
    let _ = std::fs::write(&asar_tmp, &asar_bytes);
    let parsed_ver = desktop::read_asar_package_version(&asar_tmp);
    let _ = std::fs::remove_file(&asar_tmp);
    check(
        "asar: parses aligned layout version",
        parsed_ver.as_deref() == Ok("0.4.0-rc2"),
    );

    // 8. 资产完整性
    check(
        "assets: embedded runtime-host and sanitizer non-empty",
        !crate::assets::RUNTIME_HOST_MJS.is_empty() && !crate::assets::MCP_SANITIZER_MJS.is_empty(),
    );

    details.push(format!("passed={passed}, total={total}"));
    (passed, total, details)
}
