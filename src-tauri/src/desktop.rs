use crate::command::{
    brief, describe_failure, describe_hash_failure, describe_http_status, describe_size_failure,
    redact, run_command, CommandSpec,
};
use crate::config::AppConfig;
use crate::lockfiles;
use crate::process_win;
use crate::runtime;
use crate::semver_dsh;
use crate::yaml_patch;
use base64::Engine;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_yaml::Value;
use sha2::{Digest, Sha512};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopUpdateInfo {
    pub version: String,
    pub url: String,
    pub size: u64,
    pub sha512: String,
    pub release_date: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopUpdateStatus {
    pub installed: bool,
    pub current_version: String,
    pub latest: Option<DesktopUpdateInfo>,
    pub update_available: bool,
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopStatus {
    pub installed: bool,
    pub running: bool,
    pub version: String,
    pub state: String,
    pub executable: String,
    pub profile_directory: String,
    pub data_directory: String,
    pub process_count: usize,
    pub latest_crash_log: String,
    pub task_ledger_owner: String,
}

pub fn data_directory() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("@deepseek-ai")
        .join("dsh-desktop")
}

pub fn log_directory() -> PathBuf {
    data_directory().join("logs")
}

pub fn latest_crash_log() -> String {
    let dir = log_directory();
    let Ok(entries) = fs::read_dir(&dir) else {
        return String::new();
    };
    entries
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with("crash-") && n.ends_with("-host.log")
        })
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH))
        .map(|e| e.path().to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn status(cfg: &AppConfig) -> DesktopStatus {
    let exe = cfg.desktop_exe();
    let installed = exe.is_file();
    let procs = if installed {
        process_win::find_processes_by_exe(&exe)
    } else {
        Vec::new()
    };
    let count = procs.len();
    let mut version = String::new();
    if installed {
        let asar = Path::new(&cfg.dsh_desktop_dir).join("resources").join("app.asar");
        if let Ok(v) = read_asar_package_version(&asar) {
            version = v;
        }
    }
    if version.is_empty() && count > 0 {
        version = "运行中（版本未知）".to_string();
    }
    let state = if !installed {
        "未安装".to_string()
    } else if count > 0 {
        "运行中".to_string()
    } else {
        "已停止".to_string()
    };
    DesktopStatus {
        installed,
        running: count > 0,
        version,
        state,
        executable: exe.to_string_lossy().into_owned(),
        profile_directory: cfg.desktop_profile_dir().to_string_lossy().into_owned(),
        data_directory: data_directory().to_string_lossy().into_owned(),
        process_count: count,
        latest_crash_log: latest_crash_log(),
        task_ledger_owner: task_ledger_owner(cfg, &procs),
    }
}

pub fn task_ledger_owner(cfg: &AppConfig, desktop_procs: &[process_win::ProcEntry]) -> String {
    let lock_path = cfg.home_base().join("task-board").join("ledger-v2.lock");
    if !lock_path.is_file() {
        return "空闲".to_string();
    }
    let Ok(raw) = fs::read_to_string(&lock_path) else {
        return "未知".to_string();
    };
    let pid = serde_json::from_str::<serde_json::Value>(&raw)
        .ok()
        .and_then(|v| v.get("pid").and_then(|p| p.as_u64()))
        .unwrap_or(0) as u32;
    if pid == 0 {
        return "未知".to_string();
    }
    if desktop_procs.iter().any(|p| p.pid == pid) {
        return "桌面版".to_string();
    }
    if runtime::listener_on_port(cfg).map(|l| l.pid) == Some(pid) {
        return "Web 端".to_string();
    }
    if !process_win::is_pid_alive(pid) {
        return format!("已失效 (PID {pid})");
    }
    let exe = process_win::process_exe_path(pid).to_ascii_lowercase();
    if exe.ends_with("node.exe") || exe.contains("deepseek harness.exe") {
        "其他 DSH 宿主".to_string()
    } else {
        format!("PID {pid}")
    }
}

/// 读取 Electron `app.asar` 中 `dsh/package.json` 的 version 字段。
/// 同时兼容旧布局（`16 + jsonLength`）与较新 Electron 4 字节对齐布局（`16 + align4(jsonLength)`）。
pub fn read_asar_package_version(asar_path: &Path) -> Result<String, String> {
    let mut file = File::open(asar_path).map_err(|e| format!("打开 app.asar 失败：{e}"))?;
    let file_len = file.metadata().map_err(|e| e.to_string())?.len();
    let mut prefix = [0u8; 16];
    file.read_exact(&mut prefix)
        .map_err(|_| "桌面版程序包格式无效。".to_string())?;
    let magic = u32::from_le_bytes([prefix[0], prefix[1], prefix[2], prefix[3]]);
    if magic != 4 {
        return Err("桌面版程序包格式无效。".to_string());
    }
    let json_len = u32::from_le_bytes([prefix[12], prefix[13], prefix[14], prefix[15]]) as u64;
    if json_len == 0 || json_len > 16 * 1024 * 1024 {
        return Err("桌面版程序包头部无效。".to_string());
    }
    let mut header = vec![0u8; json_len as usize];
    file.read_exact(&mut header)
        .map_err(|_| "桌面版程序包头部不完整。".to_string())?;
    let header_str = String::from_utf8_lossy(&header);
    let header_json: serde_json::Value = serde_json::from_str(header_str.trim_end_matches('\0'))
        .map_err(|e| format!("解析 app.asar 头部失败：{e}"))?;
    let entry = header_json
        .get("files")
        .and_then(|f| f.get("dsh"))
        .and_then(|d| d.get("files"))
        .and_then(|f| f.get("package.json"))
        .ok_or_else(|| "app.asar 缺少 dsh/package.json".to_string())?;
    let offset: u64 = entry
        .get("offset")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "桌面版程序包条目 offset 无效。".to_string())?;
    let size = entry
        .get("size")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "桌面版程序包条目 size 无效。".to_string())?;
    if size == 0 || size > file_len {
        return Err("桌面版程序包条目无效。".to_string());
    }
    let aligned = (json_len + 3) / 4 * 4;
    for content_start in [16 + json_len + offset, 16 + aligned + offset] {
        if content_start + size > file_len {
            continue;
        }
        if file.seek(SeekFrom::Start(content_start)).is_err() {
            continue;
        }
        let mut content = vec![0u8; size as usize];
        if file.read_exact(&mut content).is_err() {
            continue;
        }
        let text = String::from_utf8_lossy(&content);
        let cleaned = text.trim_start_matches(['\0', '\n', '\r', ' ']);
        if let Ok(manifest) = serde_json::from_str::<serde_json::Value>(cleaned) {
            if let Some(ver) = manifest.get("version").and_then(|v| v.as_str()) {
                return Ok(ver.to_string());
            }
        }
    }
    Err("桌面版程序包条目无法解析为有效清单。".to_string())
}

pub fn read_update_config(source: &str) -> Result<(String, String), String> {
    let val: Value = serde_yaml::from_str(source).map_err(|e| format!("桌面版更新配置无效：{e}"))?;
    let map = val.as_mapping().ok_or("桌面版更新配置无效。")?;
    let url = yaml_patch::map_str(map, "url").unwrap_or_default();
    let channel = yaml_patch::map_str(map, "channel").unwrap_or_default();
    if !url.starts_with("https://") || channel.trim().is_empty() {
        return Err("桌面版更新源无效。".to_string());
    }
    Ok((url, channel))
}

pub fn read_update_feed(source: &str) -> Result<DesktopUpdateInfo, String> {
    let val: Value = serde_yaml::from_str(source).map_err(|e| format!("桌面版更新信息无效：{e}"))?;
    let map = val.as_mapping().ok_or("桌面版更新信息无效。")?;
    let version = yaml_patch::map_str(map, "version").unwrap_or_default();
    let file = map
        .get(Value::String("files".to_string()))
        .and_then(|v| v.as_sequence())
        .and_then(|s| s.first())
        .and_then(|v| v.as_mapping())
        .ok_or("桌面版更新条目缺少 files。")?;
    let url = yaml_patch::map_str(file, "url").unwrap_or_default();
    let size = file
        .get(Value::String("size".to_string()))
        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .ok_or("桌面版更新条目 size 无效。")?;
    let sha512 = yaml_patch::map_str(file, "sha512").unwrap_or_default();
    let release_date = yaml_patch::map_str(map, "releaseDate").unwrap_or_default();
    if !url.starts_with("https://") || version.is_empty() {
        return Err("桌面版更新条目无效。".to_string());
    }
    Ok(DesktopUpdateInfo {
        version,
        url,
        size,
        sha512,
        release_date,
    })
}

pub async fn check_update(cfg: &AppConfig) -> DesktopUpdateStatus {
    let exe = cfg.desktop_exe();
    if !exe.is_file() {
        return DesktopUpdateStatus {
            installed: false,
            current_version: String::new(),
            latest: None,
            update_available: false,
            error: format!("未找到桌面版安装：{}", exe.display()),
        };
    }
    let asar = Path::new(&cfg.dsh_desktop_dir).join("resources").join("app.asar");
    let current = match read_asar_package_version(&asar) {
        Ok(v) => v,
        Err(e) => {
            return DesktopUpdateStatus {
                installed: true,
                current_version: String::new(),
                latest: None,
                update_available: false,
                error: format!("读取桌面版 runtime 版本失败：{}\n{e}", asar.display()),
            };
        }
    };
    let update_cfg_path = Path::new(&cfg.dsh_desktop_dir)
        .join("resources")
        .join("app-update.yml");
    let Ok(cfg_text) = fs::read_to_string(&update_cfg_path) else {
        return DesktopUpdateStatus {
            installed: true,
            current_version: current,
            latest: None,
            update_available: false,
            error: format!("未找到桌面版更新配置：{}", update_cfg_path.display()),
        };
    };
    let (url, channel) = match read_update_config(&cfg_text) {
        Ok(pair) => pair,
        Err(e) => {
            return DesktopUpdateStatus {
                installed: true,
                current_version: current,
                latest: None,
                update_available: false,
                error: e,
            };
        }
    };
    let feed_url = format!("{}/{}.yml", url.trim_end_matches('/'), urlencoding::encode(&channel));
    let client = match reqwest::Client::builder().timeout(Duration::from_secs(30)).build() {
        Ok(c) => c,
        Err(e) => {
            return DesktopUpdateStatus {
                installed: true,
                current_version: current,
                latest: None,
                update_available: false,
                error: e.to_string(),
            };
        }
    };
    let resp = match client.get(&feed_url).send().await {
        Ok(r) => r,
        Err(e) => {
            return DesktopUpdateStatus {
                installed: true,
                current_version: current,
                latest: None,
                update_available: false,
                error: format!("官方桌面版更新检查失败：{}", redact(&e.to_string())),
            };
        }
    };
    if !resp.status().is_success() {
        return DesktopUpdateStatus {
            installed: true,
            current_version: current,
            latest: None,
            update_available: false,
            error: format!(
                "{}\n地址：{feed_url}",
                describe_http_status(
                    "读取官方桌面版更新信息",
                    resp.status().as_u16(),
                    resp.status().canonical_reason().unwrap_or(""),
                    resp.content_length()
                )
            ),
        };
    }
    let body = resp.text().await.unwrap_or_default();
    let latest = match read_update_feed(&body) {
        Ok(info) => info,
        Err(e) => {
            return DesktopUpdateStatus {
                installed: true,
                current_version: current,
                latest: None,
                update_available: false,
                error: format!(
                    "解析官方桌面版更新信息失败：{e}\n地址：{feed_url}\n返回内容：{}",
                    brief(&body, 600)
                ),
            };
        }
    };
    let available = semver_dsh::is_newer(&latest.version, &current);
    DesktopUpdateStatus {
        installed: true,
        current_version: current,
        latest: Some(latest),
        update_available: available,
        error: String::new(),
    }
}

pub async fn start_desktop(cfg: &AppConfig) -> Result<String, String> {
    let exe = cfg.desktop_exe();
    if !exe.is_file() {
        return Err("找不到桌面版程序，请先安装或检查路径。".to_string());
    }
    if !process_win::find_processes_by_exe(&exe).is_empty() {
        return Ok("桌面版已在运行。".to_string());
    }
    let mut notes = Vec::new();
    notes.extend(lockfiles::clean_stale_credential_locks(&cfg.home_base()));
    if let Some(n) = yaml_patch::preflight_overlay(&cfg.desktop_profile_dir())? {
        notes.push(n);
    }
    if let Some(n) = yaml_patch::preflight_overlay(&cfg.home_base())? {
        notes.push(format!("全局 {n}"));
    }

    let started = SystemTime::now();
    Command::new(&exe)
        .current_dir(&cfg.dsh_desktop_dir)
        .spawn()
        .map_err(|e| format!("桌面版启动失败：{e}"))?;

    let wait_secs = cfg.startup_timeout_seconds.max(15);
    let deadline = Instant::now() + Duration::from_secs(wait_secs);
    while Instant::now() < deadline {
        let count = process_win::find_processes_by_exe(&exe).len();
        if count >= 2 {
            // 等待 2 秒检查是否立刻写出 Host 崩溃日志
            tokio::time::sleep(Duration::from_secs(2)).await;
            let crash = latest_crash_log();
            if !crash.is_empty() {
                if let Ok(meta) = fs::metadata(&crash) {
                    if meta.modified().unwrap_or(SystemTime::UNIX_EPOCH) >= started {
                        return Err(format!(
                            "桌面版 Host 启动失败，最新崩溃日志：{}",
                            Path::new(&crash)
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or(&crash)
                        ));
                    }
                }
            }
            let suffix = if notes.is_empty() {
                String::new()
            } else {
                format!("（{}）", notes.join("；"))
            };
            return Ok(format!("桌面版已启动。{suffix}"));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    let st = status(cfg);
    Err(format!(
        "桌面版启动超时（等待 {wait_secs} 秒，进程数 {}）。{}",
        st.process_count,
        if st.latest_crash_log.is_empty() {
            "未产生新的 Host 崩溃日志。"
        } else {
            "请检查最新 Host 崩溃日志。"
        }
    ))
}

pub async fn stop_desktop(cfg: &AppConfig) -> Result<String, String> {
    let exe = cfg.desktop_exe();
    let procs = process_win::find_processes_by_exe(&exe);
    if procs.is_empty() {
        return Ok("桌面版已停止。".to_string());
    }
    for p in &procs {
        process_win::kill_tree(p.pid);
    }
    // 15 秒内循环补杀晚退子进程（防止更新器/崩溃处理器拉起残余导致 restart 竞态）
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        let stragglers = process_win::find_processes_by_exe(&exe);
        if stragglers.is_empty() {
            break;
        }
        for s in &stragglers {
            process_win::kill_tree(s.pid);
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let _ = process_win::kill_orphans_by_name(&["dsh-cua-windows.exe"]);
    let remaining = process_win::find_processes_by_exe(&exe).len();
    if remaining > 0 {
        return Err(format!("桌面版停止后仍有 {remaining} 个进程残留。"));
    }
    Ok(format!("桌面版已停止（结束 {} 个进程）。", procs.len()))
}

pub async fn restart_desktop(cfg: &AppConfig) -> Result<String, String> {
    stop_desktop(cfg).await?;
    start_desktop(cfg).await
}

pub async fn update_desktop(
    cfg: &AppConfig,
    update: &DesktopUpdateInfo,
    on_progress: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Result<String, String> {
    let parsed_url = url::Url::parse(&update.url)
        .map_err(|_| format!("官方桌面版更新地址无效：{}", update.url))?;
    if parsed_url.scheme() != "https"
        || parsed_url.host_str() != Some("download.deepseek.com")
        || !parsed_url
            .path()
            .to_ascii_lowercase()
            .starts_with("/dsh-desk/")
    {
        return Err(format!("官方桌面版更新地址无效：{}", update.url));
    }
    if !cfg.desktop_exe().is_file() {
        return Err(format!("未找到当前桌面版安装：{}", cfg.desktop_exe().display()));
    }

    let was_running = !process_win::find_processes_by_exe(&cfg.desktop_exe()).is_empty();
    stop_desktop(cfg)
        .await
        .map_err(|e| format!("更新前停止桌面版失败：{e}"))?;

    let dir = AppConfig::config_dir().join("desktop-updates");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let installer = dir.join(format!("deepseek-harness-{}-win-x64.exe", update.version));

    let result = async {
        // 若安装包已完整存在则直接复用
        let need_download = fs::metadata(&installer)
            .map(|m| m.len() != update.size)
            .unwrap_or(true);
        if need_download {
            if let Some(cb) = on_progress {
                cb(&format!(
                    "正在下载官方桌面版 {}（{} MB）…",
                    update.version,
                    update.size / 1024 / 1024
                ));
            }
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(1800))
                .build()
                .map_err(|e| e.to_string())?;
            let resp = client.get(parsed_url.clone()).send().await.map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                return Err(describe_http_status(
                    "下载官方安装包",
                    resp.status().as_u16(),
                    resp.status().canonical_reason().unwrap_or(""),
                    resp.content_length(),
                ));
            }
            let mut file = File::create(&installer).map_err(|e| e.to_string())?;
            let mut stream = resp.bytes_stream();
            let mut copied: u64 = 0;
            while let Some(chunk) = stream.next().await {
                let bytes = chunk.map_err(|e| e.to_string())?;
                file.write_all(&bytes).map_err(|e| e.to_string())?;
                copied += bytes.len() as u64;
                if let Some(cb) = on_progress {
                    if copied % (16 * 1024 * 1024) < bytes.len() as u64 {
                        cb(&format!(
                            "下载中 {} MB / {} MB",
                            copied / 1024 / 1024,
                            update.size / 1024 / 1024
                        ));
                    }
                }
            }
            file.flush().map_err(|e| e.to_string())?;
            if copied != update.size {
                return Err(describe_size_failure("下载官方安装包", update.size, copied));
            }
        }

        // SHA-512 校验
        if let Some(cb) = on_progress {
            cb("下载完成，正在核对 SHA-512…");
        }
        let expected_bytes = base64::engine::general_purpose::STANDARD
            .decode(&update.sha512)
            .map_err(|e| format!("解析官方 SHA-512 失败：{e}"))?;
        let expected_hex = hex::encode_upper(expected_bytes);
        let mut hasher = Sha512::new();
        let mut f = File::open(&installer).map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = f.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let actual_hex = hex::encode_upper(hasher.finalize());
        if actual_hex != expected_hex {
            return Err(describe_hash_failure(
                "校验官方安装包",
                "SHA-512",
                &expected_hex,
                &actual_hex,
            ));
        }

        // 静默运行官方 NSIS 安装器
        if let Some(cb) = on_progress {
            cb("校验通过，正在安装官方桌面版…");
        }
        let args = vec![
            "/currentuser".to_string(),
            "/S".to_string(),
            format!("/D={}", cfg.dsh_desktop_dir),
        ];
        let spec = CommandSpec::new(&installer, args.clone(), std::env::temp_dir());
        let res = run_command(&spec, Duration::from_secs(1200), on_progress).await;
        if !res.ok() {
            return Err(describe_failure(
                "运行官方安装器",
                &format!("{} {}", installer.display(), args.join(" ")),
                &res,
            ));
        }

        // 复核 app.asar runtime 版本
        let asar = Path::new(&cfg.dsh_desktop_dir).join("resources").join("app.asar");
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut installed_ver = String::new();
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if let Ok(v) = read_asar_package_version(&asar) {
                installed_ver = v;
                if installed_ver.eq_ignore_ascii_case(&update.version) {
                    break;
                }
            }
        }
        if !installed_ver.eq_ignore_ascii_case(&update.version) {
            return Err(format!(
                "官方桌面版安装后版本核对失败：目标 {}，实际 {installed_ver}。",
                update.version
            ));
        }

        // 跟随升级桌面端必须与内核同版的官方伴随包（如 sidechat）
        let follow_note = crate::plugins::follow_kernel_locked_official_packages(
            &cfg.desktop_profile_dir(),
            &update.version,
            on_progress,
        )
        .await
        .unwrap_or_else(|e| format!("官方伴随包未能跟进：{}", redact(&e)));

        Ok(follow_note)
    }
    .await;

    match result {
        Ok(follow_note) => {
            if was_running && cfg.restart_after_update {
                if let Err(e) = start_desktop(cfg).await {
                    return Err(format!(
                        "桌面版已更新到 {}，但自动启动失败：{e}",
                        update.version
                    ));
                }
            }
            let suffix = if follow_note.is_empty() {
                String::new()
            } else {
                format!("\n{follow_note}")
            };
            Ok(format!("官方桌面版已更新到 {}。{suffix}", update.version))
        }
        Err(err) => {
            let mut msg = err;
            if was_running {
                match start_desktop(cfg).await {
                    Ok(_) => msg.push_str("\n已尝试恢复原桌面版运行。"),
                    Err(re) => msg.push_str(&format!("\n原桌面版未能恢复：{re}")),
                }
            }
            Err(msg)
        }
    }
}
