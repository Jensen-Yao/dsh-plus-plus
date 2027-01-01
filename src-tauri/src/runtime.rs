use crate::assets;
use crate::command::redact;
use crate::config::{atomic_write, AppConfig};
use crate::lockfiles;
use crate::process_win;
use crate::tailscale;
use crate::yaml_patch;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub running: bool,
    pub phase: String,
    pub pid: u32,
    pub owned: bool,
    pub foreign_is_dsh: bool,
    pub bind: String,
    pub local_url: String,
    pub remote_url: String,
    pub authenticated_url: String,
    pub port: u16,
    pub last_failure: String,
    pub relay_rate_limited: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageRow {
    pub name: String,
    pub desc: String,
    pub path: String,
    pub sub: String,
    pub tag: String,
    pub kind: String,
    pub is_file: bool,
    pub informational: bool,
    pub can_edit: bool,
}

pub fn recorded_pid(cfg: &AppConfig) -> u32 {
    fs::read_to_string(cfg.runtime_state_path())
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("pid").and_then(|p| p.as_u64()))
        .unwrap_or(0) as u32
}

pub fn listener_on_port(cfg: &AppConfig) -> Option<process_win::TcpListener> {
    process_win::select_listener(cfg.port, recorded_pid(cfg))
}

pub fn is_dsh_running(cfg: &AppConfig) -> bool {
    listener_on_port(cfg).is_some()
}

pub fn runtime_host_alive(cfg: &AppConfig) -> bool {
    let host_pid = fs::read_to_string(cfg.runtime_state_path())
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("hostPid").and_then(|p| p.as_u64()))
        .unwrap_or(0) as u32;
    host_pid > 0 && process_win::is_pid_alive(host_pid)
}

pub fn runtime_phase(cfg: &AppConfig) -> String {
    if !runtime_host_alive(cfg) {
        return String::new();
    }
    fs::read_to_string(cfg.runtime_state_path())
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("status").and_then(|s| s.as_str()).map(|s| s.to_string()))
        .unwrap_or_default()
}

pub fn read_runtime_session(cfg: &AppConfig) -> Option<PathBuf> {
    let raw = fs::read_to_string(cfg.runtime_state_path()).ok()?;
    let json: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let bin = json.get("bin").and_then(|v| v.as_str())?;
    if !process_win::paths_equal_ci(bin, &cfg.dsh_bin_js()) {
        return None;
    }
    let session = PathBuf::from(json.get("session").and_then(|v| v.as_str())?);
    let allowed = AppConfig::config_dir().join("runtime-sessions");
    let s_norm = session.to_string_lossy().to_lowercase();
    let a_norm = allowed.to_string_lossy().to_lowercase();
    if s_norm.starts_with(&a_norm) && session.is_dir() {
        Some(session)
    } else {
        None
    }
}

pub fn owns_process(cfg: &AppConfig, pid: u32) -> (bool, bool) {
    if pid == 0 || !process_win::is_pid_alive(pid) {
        return (false, false);
    }
    let exe = process_win::process_exe_path(pid);
    let exe_name = Path::new(&exe)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if exe_name != "node" {
        return (false, false);
    }

    if let Ok(raw) = fs::read_to_string(cfg.runtime_state_path()) {
        if let Ok(state) = serde_json::from_str::<serde_json::Value>(&raw) {
            let rec_pid = state.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let rec_bin = state.get("bin").and_then(|v| v.as_str()).unwrap_or("");
            if rec_pid == pid && process_win::paths_equal_ci(rec_bin, &cfg.dsh_bin_js()) {
                return (true, true);
            }
        }
    }

    let cmdline = process_win::process_command_line(pid);
    let cmd_norm = cmdline.replace('/', "\\").to_ascii_lowercase();
    let bin_norm = cfg.dsh_bin_js().to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    let matches_bin = cmd_norm.contains(&bin_norm);
    let looks_like_dsh = matches_bin
        || (cmd_norm.contains("@deepseek-ai\\dsh") && cmd_norm.contains("bin.js"));
    (matches_bin, looks_like_dsh)
}

pub fn resolve_bind_host(cfg: &AppConfig) -> Result<String, String> {
    if cfg.mode == "local" {
        return Ok("127.0.0.1".to_string());
    }
    let candidate = if !cfg.bind_host.trim().is_empty() {
        cfg.bind_host.trim().to_string()
    } else if cfg.access_mode == "tailscale" {
        tailscale::status(cfg)
            .ips
            .into_iter()
            .next()
            .unwrap_or_default()
    } else {
        process_win::detect_lan_ip().unwrap_or_default()
    };

    let parsed: IpAddr = candidate.parse().map_err(|_| {
        if cfg.access_mode == "tailscale" {
            "Tailscale 没有可用地址。请连接 Tailscale，或切换到本机 / 局域网模式。".to_string()
        } else {
            "没有可用的网卡地址。请连接网络，或切换到仅本机模式。".to_string()
        }
    })?;
    if parsed.is_unspecified() {
        return Err("DSH 拒绝绑定 0.0.0.0 / ::，请选择具体网卡地址。".to_string());
    }
    if let IpAddr::V4(v4) = parsed {
        let local = process_win::available_ipv4_addresses();
        if !v4.is_loopback() && !local.iter().any(|ip| ip == &v4.to_string()) {
            return Err(format!(
                "绑定地址 {candidate} 不在当前网卡上，请重新选择网络地址。"
            ));
        }
    }
    Ok(parsed.to_string())
}

pub fn display_host(cfg: &AppConfig) -> String {
    if cfg.mode == "local" {
        return "127.0.0.1".to_string();
    }
    match cfg.access_mode.as_str() {
        "domain" => {
            let d = cfg.display_host.trim();
            if d.is_empty() {
                process_win::detect_lan_ip().unwrap_or_else(|| "127.0.0.1".to_string())
            } else {
                d.to_string()
            }
        }
        "tailscale" => {
            let st = tailscale::status(cfg);
            if !st.dns_name.is_empty() && st.dns_name.contains('.') {
                st.dns_name
            } else if let Some(ip) = st.ips.into_iter().next() {
                ip
            } else {
                process_win::detect_lan_ip().unwrap_or_else(|| "127.0.0.1".to_string())
            }
        }
        _ => process_win::detect_lan_ip().unwrap_or_else(|| "127.0.0.1".to_string()),
    }
}

pub fn local_url(cfg: &AppConfig) -> String {
    let mut addr = listener_on_port(cfg)
        .map(|l| l.bind)
        .unwrap_or_else(|| "127.0.0.1".to_string());
    if addr == "0.0.0.0" || addr == "::" {
        addr = "127.0.0.1".to_string();
    }
    if addr.contains(':') && !addr.starts_with('[') {
        format!("http://[{addr}]:{}", cfg.port)
    } else {
        format!("http://{addr}:{}", cfg.port)
    }
}

pub fn remote_url(cfg: &AppConfig) -> String {
    format!("http://{}:{}", display_host(cfg), cfg.port)
}

pub fn authenticated_url(cfg: &AppConfig) -> String {
    let base = local_url(cfg);
    let log_path = cfg.dsh_log_path();
    if !log_path.is_file() {
        return base;
    }
    let combined = format!(
        "{}{}",
        read_shared_log(&log_path, true),
        read_shared_log(&log_path, false)
    );
    static TOKEN_RE: OnceLock<Regex> = OnceLock::new();
    let re = TOKEN_RE.get_or_init(|| Regex::new(r"[?&]token=([^\s]+)").unwrap());
    if let Some(cap) = re.captures_iter(&combined).last() {
        let token = urlencoding::encode(&cap[1]);
        format!("{base}/?token={token}")
    } else {
        base
    }
}

pub fn status(cfg: &AppConfig) -> ServiceStatus {
    let listener = listener_on_port(cfg);
    let pid = listener.as_ref().map(|l| l.pid).unwrap_or(0);
    let bind = listener.as_ref().map(|l| l.bind.clone()).unwrap_or_default();
    let (owned, foreign_is_dsh) = if pid > 0 { owns_process(cfg, pid) } else { (false, false) };
    let log_tail = read_shared_log(&cfg.dsh_log_path(), false);
    let relay_rate_limited = detect_relay_rate_limit(&log_tail);
    ServiceStatus {
        running: pid > 0,
        phase: runtime_phase(cfg),
        pid,
        owned,
        foreign_is_dsh,
        bind,
        local_url: local_url(cfg),
        remote_url: remote_url(cfg),
        authenticated_url: if pid > 0 {
            authenticated_url(cfg)
        } else {
            local_url(cfg)
        },
        port: cfg.port,
        last_failure: String::new(),
        relay_rate_limited,
    }
}

pub fn ensure_remote_patch(cfg: &AppConfig) -> Result<(), String> {
    let profile_manifest = cfg.web_profile_dir().join("package.json");
    let mut aggregate = false;
    if let Ok(raw) = fs::read_to_string(&profile_manifest) {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(deps) = json.get("dependencies").and_then(|v| v.as_object()) {
                aggregate = ["dsh-web", "@linxin666/dsh-web-all", "@linxin666/dsh-web-ui-all"]
                    .iter()
                    .any(|pkg| deps.contains_key(*pkg));
            }
        }
    }
    let mut sb = String::new();
    sb.push_str("# dsh++ generated remote-web-ui overlay (applied last via --patch)\n");
    if aggregate {
        sb.push_str("- id: web-ui-remote-web-ui\n");
    } else {
        sb.push_str("- id: remote-web-ui\n");
    }
    sb.push_str("  config:\n");
    if aggregate {
        sb.push_str("    plugin: '@linxin666/dsh-remote-web-ui'\n");
    }
    sb.push_str(&format!(
        "    autoTunnel: {}\n",
        if cfg.auto_tunnel { "true" } else { "false" }
    ));
    sb.push_str(&format!(
        "    requirePairingForLan: {}\n",
        if cfg.require_pairing { "true" } else { "false" }
    ));
    let host = display_host(cfg);
    if !cfg.auto_tunnel && !host.is_empty() && host.parse::<IpAddr>().is_err() && cfg.access_mode != "ip" {
        let url_json = serde_json::to_string(&format!("http://{host}:{}", cfg.port))
            .unwrap_or_else(|_| format!("\"http://{host}:{}\"", cfg.port));
        sb.push_str(&format!("    publicBaseUrl: {url_json}\n"));
    }
    atomic_write(&cfg.remote_patch_path(), &sb)
}

/// 注入浏览器兼容 polyfill 到 DSH web index.html（幂等）。
pub fn ensure_frontend_compat(cfg: &AppConfig) -> Result<bool, String> {
    if !cfg.browser_compatibility_patch {
        return Ok(false);
    }
    let asset_path = assets::get("compat-polyfill.js")?;
    let polyfill_body = fs::read_to_string(&asset_path).map_err(|e| e.to_string())?;
    let web_index = Path::new(&cfg.dsh_app_dir)
        .join("node_modules")
        .join("@deepseek-ai")
        .join("dsh-client-web")
        .join("dist")
        .join("index.html");
    if !web_index.is_file() {
        return Ok(false);
    }
    let html = fs::read_to_string(&web_index).map_err(|e| e.to_string())?;
    if html.contains("dsh-control-compat") {
        return Ok(false);
    }
    let script_tag = format!("<script data-dshpp=\"dsh-control-compat\">\n{polyfill_body}\n</script>\n");
    let patched = if let Some(pos) = html.find("</head>") {
        format!("{}{script_tag}{}", &html[..pos], &html[pos..])
    } else if let Some(pos) = html.find("</body>") {
        format!("{}{script_tag}{}", &html[..pos], &html[pos..])
    } else {
        format!("{script_tag}{html}")
    };
    atomic_write(&web_index, &patched)?;
    Ok(true)
}

pub fn detect_relay_rate_limit(log_text: &str) -> bool {
    let lower = log_text.to_ascii_lowercase();
    lower.contains("relay lease") && lower.contains("rate-limited")
        || lower.contains("relay lease: failed")
}

pub async fn start_service(cfg: &AppConfig) -> Result<String, String> {
    let mut healed = Vec::new();
    // 1. 孤儿凭据锁自愈（解决断电/强杀后 `.credentials.yaml.lock` 卡死双端）
    healed.extend(lockfiles::clean_stale_credential_locks(&cfg.home_base()));
    // 2. 启动前 Overlay Patch 自检自愈（web + 全局）
    if let Some(note) = yaml_patch::preflight_overlay(&cfg.web_profile_dir())? {
        healed.push(note);
    }
    if let Some(note) = yaml_patch::preflight_overlay(&cfg.home_base())? {
        healed.push(format!("全局 {note}"));
    }
    // 3. 清理残留的逃逸 CUA helper 孤儿进程
    let cua_cleaned = process_win::kill_orphans_by_name(&["dsh-cua-windows.exe"]);
    if !cua_cleaned.is_empty() {
        healed.push(format!("已清理残留 helper：{}", cua_cleaned.join(", ")));
    }

    let bin_js = cfg.dsh_bin_js();
    if !bin_js.is_file() {
        return Err(format!("找不到 DSH，请检查安装目录：{}", bin_js.display()));
    }
    if is_dsh_running(cfg) {
        return Err(format!("端口 {} 已被占用，请先检查或停止当前服务。", cfg.port));
    }

    let bind = resolve_bind_host(cfg)?;
    ensure_remote_patch(cfg)?;
    let _ = ensure_frontend_compat(cfg);

    let mut arguments = vec![
        bin_js.to_string_lossy().into_owned(),
        "--profile".to_string(),
        "web".to_string(),
        "--patch".to_string(),
        cfg.remote_patch_path().to_string_lossy().into_owned(),
        "--host".to_string(),
        "127.0.0.1".to_string(),
        "--port".to_string(),
        cfg.port.to_string(),
        "--no-open".to_string(),
    ];
    let public_host = display_host(cfg);
    if public_host.parse::<IpAddr>().is_err() {
        arguments.push("--trusted-host".to_string());
        arguments.push(public_host);
    }
    if bind != "127.0.0.1" && !cfg.require_pairing {
        arguments.push("--trusted-host".to_string());
        arguments.push(bind.clone());
    }

    fs::create_dir_all(cfg.dsh_log_dir()).map_err(|e| format!("创建日志目录失败：{e}"))?;
    let log_path = cfg.dsh_log_path();
    let _ = fs::write(&log_path, "");

    let plan_path = AppConfig::config_dir().join("runtime-plan.json");
    let plan = serde_json::json!({
        "arguments": arguments,
        "directory": cfg.dsh_app_dir,
        "log": log_path.to_string_lossy(),
        "state": cfg.runtime_state_path().to_string_lossy(),
        "bin": bin_js.to_string_lossy(),
        "bind": bind,
        "port": cfg.port,
        "sessionRoot": AppConfig::config_dir().join("runtime-sessions").to_string_lossy(),
        "restartGraceSeconds": cfg.startup_timeout_seconds,
        "environment": {
            "DSH_HOME": cfg.home_base().to_string_lossy(),
            "DSH_AGENTS_HOME": cfg.agents_base().to_string_lossy(),
        }
    });
    atomic_write(&plan_path, &plan.to_string())?;

    let host_script = assets::get("scripts/runtime-host.mjs")?;
    let _ = fs::remove_file(cfg.runtime_state_path());

    // 启动完全脱离控制台生命周期的 runtime-host 进程
    let mut launch = Command::new(crate::command::node_executable());
    launch
        .arg(&host_script)
        .arg(&plan_path)
        .current_dir(&cfg.dsh_app_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    launch.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);

    let host_child = launch
        .spawn()
        .map_err(|e| format!("启动 runtime-host 失败：{e}"))?;
    let host_pid = host_child.id();

    let state_deadline = Instant::now() + Duration::from_secs(12);
    while !cfg.runtime_state_path().is_file() {
        if !process_win::is_pid_alive(host_pid) || Instant::now() > state_deadline {
            return Err(format!("启动器未能创建服务状态。{}", startup_failure(cfg)));
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    let started_pid = recorded_pid(cfg);
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|e| e.to_string())?;

    let deadline = Instant::now() + Duration::from_secs(cfg.startup_timeout_seconds);
    while Instant::now() < deadline {
        if started_pid > 0 && !process_win::is_pid_alive(started_pid) {
            cleanup_failed_start(cfg, host_pid, started_pid);
            return Err(startup_failure(cfg));
        }
        if let Some(listener) = listener_on_port(cfg) {
            if listener.pid == started_pid || owns_process(cfg, listener.pid).0 {
                let auth_url = authenticated_url(cfg);
                if let Ok(resp) = client.get(&auth_url).send().await {
                    let relay_ready = if bind == "127.0.0.1" {
                        true
                    } else {
                        fs::read_to_string(cfg.runtime_state_path())
                            .ok()
                            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                            .and_then(|v| v.get("relayReady").and_then(|r| r.as_bool()))
                            .unwrap_or(false)
                    };
                    if resp.status().is_success() && relay_ready {
                        let suffix = if healed.is_empty() {
                            String::new()
                        } else {
                            format!("（{}）", healed.join("；"))
                        };
                        return Ok(format!("服务已就绪{suffix}"));
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    cleanup_failed_start(cfg, host_pid, started_pid);
    Err(format!("服务未在规定时间内就绪。\n{}", startup_failure(cfg)))
}

fn cleanup_failed_start(cfg: &AppConfig, host_pid: u32, child_pid: u32) {
    if let Some(session) = read_runtime_session(cfg) {
        let _ = fs::write(session.join("stop"), "stop");
    }
    if host_pid > 0 {
        process_win::kill_tree(host_pid);
    }
    if child_pid > 0 {
        process_win::kill_tree(child_pid);
    }
}

pub async fn stop_service(cfg: &AppConfig, force_foreign_dsh: bool) -> Result<String, String> {
    let listener = listener_on_port(cfg);
    let session = read_runtime_session(cfg);
    let Some(listener_info) = listener else {
        if session.is_none() {
            let _ = process_win::kill_orphans_by_name(&["dsh-cua-windows.exe"]);
            return Ok("服务已停止".to_string());
        }
        // 没有监听但有 session，仍执行清理
        if let Some(sess) = session {
            let _ = fs::write(sess.join("stop"), "stop");
        }
        let backend_pid = recorded_pid(cfg);
        if backend_pid > 0 && process_win::is_pid_alive(backend_pid) {
            process_win::kill_tree(backend_pid);
        }
        let host_pid = fs::read_to_string(cfg.runtime_state_path())
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v.get("hostPid").and_then(|p| p.as_u64()))
            .unwrap_or(0) as u32;
        if host_pid > 0 && process_win::is_pid_alive(host_pid) {
            process_win::kill_tree(host_pid);
        }
        let _ = process_win::kill_orphans_by_name(&["dsh-cua-windows.exe"]);
        return Ok("服务已停止".to_string());
    };

    let (owned, is_dsh) = owns_process(cfg, listener_info.pid);
    if !owned && !runtime_host_alive(cfg) && !(force_foreign_dsh && is_dsh) {
        if is_dsh {
            return Err(format!(
                "端口 {} 正由非本控制台启动的 DSH 进程占用（PID {}）。如需接管，请确认「代为停止该 DSH 进程」后重试。",
                cfg.port, listener_info.pid
            ));
        }
        return Err(format!(
            "端口 {} 由其他进程占用（PID {}），无法作为 DSH 停止。",
            cfg.port, listener_info.pid
        ));
    }

    if let Some(sess) = session {
        let _ = fs::write(sess.join("stop"), "stop");
    }

    let backend_pid = recorded_pid(cfg);
    if backend_pid > 0 && (owned || owns_process(cfg, backend_pid).0) {
        process_win::kill_tree(backend_pid);
    }
    if listener_info.pid > 0 && (owned || (force_foreign_dsh && is_dsh)) {
        process_win::kill_tree(listener_info.pid);
    }

    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline
        && (runtime_host_alive(cfg) || is_dsh_running(cfg))
    {
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    // 若 host 仍未退出，强杀整棵 host 树（防止孤儿进程握住 dsh-web.log）
    if runtime_host_alive(cfg) {
        let host_pid = fs::read_to_string(cfg.runtime_state_path())
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v.get("hostPid").and_then(|p| p.as_u64()))
            .unwrap_or(0) as u32;
        if host_pid > 0 {
            process_win::kill_tree(host_pid);
        }
    }

    let cua_cleaned = process_win::kill_orphans_by_name(&["dsh-cua-windows.exe"]);
    if is_dsh_running(cfg) {
        return Err("服务停止超时，端口仍被占用，请检查诊断日志。".to_string());
    }
    let suffix = if cua_cleaned.is_empty() {
        String::new()
    } else {
        format!("（已清理孤儿 helper：{}）", cua_cleaned.join(", "))
    };
    Ok(format!("服务已停止{suffix}"))
}

pub async fn restart_service(cfg: &AppConfig, force_foreign_dsh: bool) -> Result<String, String> {
    stop_service(cfg, force_foreign_dsh).await?;
    start_service(cfg).await
}

pub fn read_shared_log(path: &Path, beginning: bool) -> String {
    let Ok(mut file) = OpenOptions::new().read(true).open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if beginning {
        let to_read = len.min(64_000) as usize;
        let mut buf = vec![0u8; to_read];
        let n = file.read(&mut buf).unwrap_or(0);
        String::from_utf8_lossy(&buf[..n]).into_owned()
    } else {
        if len > 100_000 {
            let _ = file.seek(SeekFrom::End(-100_000));
        }
        let mut buf = Vec::new();
        let _ = file.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    }
}

pub fn startup_failure(cfg: &AppConfig) -> String {
    let log_path = cfg.dsh_log_path();
    if !log_path.is_file() {
        return "服务没有产生日志，请检查 Node 安装。".to_string();
    }
    let text = read_shared_log(&log_path, false);
    if detect_relay_rate_limit(&text) {
        return "官方 relay 限流（relay lease: failed rate-limited），请等待 2–5 分钟后重新启动；这通常不是插件故障。".to_string();
    }
    if text.contains("unspecified (wildcard)") {
        return "DSH 拒绝全网卡绑定，请在远程连接设置中选择具体网卡地址。".to_string();
    }
    if text.contains("EADDRINUSE") {
        return "端口已被其他进程占用。".to_string();
    }
    if text.contains("FileLockError") {
        return "遇到文件写锁冲突（常见于 ~/.dsh/.credentials.yaml.lock 孤儿锁残留），请重新检查健康状态并清理孤儿锁后重试。".to_string();
    }
    let lines: Vec<&str> = text.lines().collect();
    let tail = if lines.len() > 24 {
        lines[lines.len() - 24..].join("\n")
    } else {
        lines.join("\n")
    };
    redact(&tail)
}

pub fn storage_rows(cfg: &AppConfig) -> Vec<StorageRow> {
    let home = cfg.home_base();
    let agents = cfg.agents_base();
    vec![
        StorageRow {
            name: "DSH 主目录（总根）".to_string(),
            desc: "所有用户数据的总根：设置、会话、技能、配置都在它下面；修改前请先停止服务".to_string(),
            path: home.to_string_lossy().into_owned(),
            sub: String::new(),
            tag: String::new(),
            kind: "dsh".to_string(),
            is_file: false,
            informational: false,
            can_edit: true,
        },
        StorageRow {
            name: "DSH Web 安装目录".to_string(),
            desc: "包含 node_modules/@deepseek-ai/dsh 的安装目录".to_string(),
            path: cfg.dsh_app_dir.clone(),
            sub: String::new(),
            tag: String::new(),
            kind: "app".to_string(),
            is_file: false,
            informational: false,
            can_edit: true,
        },
        StorageRow {
            name: "官方桌面版安装目录".to_string(),
            desc: "包含 DeepSeek Harness.exe 的官方安装目录".to_string(),
            path: cfg.dsh_desktop_dir.clone(),
            sub: String::new(),
            tag: String::new(),
            kind: "desktop".to_string(),
            is_file: false,
            informational: false,
            can_edit: true,
        },
        StorageRow {
            name: "设置 settings.yaml".to_string(),
            desc: "界面、模型、权限等个人设置".to_string(),
            path: home.join("settings.yaml").to_string_lossy().into_owned(),
            sub: String::new(),
            tag: String::new(),
            kind: String::new(),
            is_file: true,
            informational: false,
            can_edit: false,
        },
        StorageRow {
            name: "凭据 .credentials.yaml".to_string(),
            desc: "API Key 等敏感信息".to_string(),
            path: home.join(".credentials.yaml").to_string_lossy().into_owned(),
            sub: String::new(),
            tag: String::new(),
            kind: String::new(),
            is_file: true,
            informational: false,
            can_edit: false,
        },
        StorageRow {
            name: "全局 Patch / MCP 配置".to_string(),
            desc: "两端共用的 overlay patch 与 stdio MCP 服务器定义".to_string(),
            path: home.join("cordis.patch.yml").to_string_lossy().into_owned(),
            sub: String::new(),
            tag: "MCP".to_string(),
            kind: String::new(),
            is_file: true,
            informational: false,
            can_edit: false,
        },
        StorageRow {
            name: "会话记录 sessions".to_string(),
            desc: "对话历史（按工作区分目录存放）".to_string(),
            path: home.join("sessions").to_string_lossy().into_owned(),
            sub: String::new(),
            tag: String::new(),
            kind: String::new(),
            is_file: false,
            informational: false,
            can_edit: false,
        },
        StorageRow {
            name: "数据存储 storages".to_string(),
            desc: "工作区注册表等内部数据".to_string(),
            path: home.join("storages").to_string_lossy().into_owned(),
            sub: String::new(),
            tag: String::new(),
            kind: String::new(),
            is_file: false,
            informational: false,
            can_edit: false,
        },
        StorageRow {
            name: "Web Profile 配置".to_string(),
            desc: "web profile 依赖与 overlay patch".to_string(),
            path: cfg.web_profile_dir().to_string_lossy().into_owned(),
            sub: String::new(),
            tag: String::new(),
            kind: String::new(),
            is_file: false,
            informational: false,
            can_edit: false,
        },
        StorageRow {
            name: "技能（DSH）skills".to_string(),
            desc: "你自己的技能包（SKILL.md 目录）".to_string(),
            path: home.join("skills").to_string_lossy().into_owned(),
            sub: String::new(),
            tag: "skill".to_string(),
            kind: String::new(),
            is_file: false,
            informational: false,
            can_edit: false,
        },
        StorageRow {
            name: "技能（Agents）目录".to_string(),
            desc: "通用技能目录（可通过 DSH_AGENTS_HOME 调整）".to_string(),
            path: agents.to_string_lossy().into_owned(),
            sub: "skills".to_string(),
            tag: String::new(),
            kind: "agents".to_string(),
            is_file: false,
            informational: false,
            can_edit: true,
        },
    ]
}
