use crate::config::AppConfig;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TailscaleStatus {
    pub installed: bool,
    pub backend_state: String,
    pub dns_name: String,
    pub ips: Vec<String>,
    pub error: String,
    pub tone: String, // "green" | "orange" | "gray"
    pub title: String,
    pub detail: String,
    pub fix_label: String,
    pub fix_action: String, // "install" | "login" | "up" | "down" | ""
}

pub fn exists(cfg: &AppConfig) -> bool {
    !cfg.tailscale_path.trim().is_empty() && Path::new(&cfg.tailscale_path).is_file()
}

pub fn status(cfg: &AppConfig) -> TailscaleStatus {
    if !exists(cfg) {
        return TailscaleStatus {
            installed: false,
            backend_state: String::new(),
            dns_name: String::new(),
            ips: Vec::new(),
            error: "未安装".to_string(),
            tone: "orange".to_string(),
            title: "Tailscale 未安装".to_string(),
            detail: "电脑和手机都装 Tailscale 才能在任何网络互连".to_string(),
            fix_label: "打开下载页".to_string(),
            fix_action: "install".to_string(),
        };
    }

    let mut cmd = Command::new(&cfg.tailscale_path);
    cmd.args(["status", "--json"]);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let output = match cmd.output() {
        Ok(o) => o,
        Err(e) => {
            return TailscaleStatus {
                installed: true,
                backend_state: String::new(),
                dns_name: String::new(),
                ips: Vec::new(),
                error: e.to_string(),
                tone: "orange".to_string(),
                title: "Tailscale 状态查询失败".to_string(),
                detail: e.to_string(),
                fix_label: "重试".to_string(),
                fix_action: "up".to_string(),
            };
        }
    };

    let text = String::from_utf8_lossy(&output.stdout).to_string();
    let json: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => {
            return TailscaleStatus {
                installed: true,
                backend_state: String::new(),
                dns_name: String::new(),
                ips: Vec::new(),
                error: text.clone(),
                tone: "orange".to_string(),
                title: "Tailscale 未连接".to_string(),
                detail: "点「连接」上线".to_string(),
                fix_label: "连接".to_string(),
                fix_action: "up".to_string(),
            };
        }
    };

    let backend_state = json
        .get("BackendState")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let dns_name = json
        .get("Self")
        .and_then(|s| s.get("DNSName"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim_end_matches('.')
        .to_string();
    let ips: Vec<String> = json
        .get("TailscaleIPs")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    if backend_state == "NeedsLogin" {
        TailscaleStatus {
            installed: true,
            backend_state,
            dns_name,
            ips,
            error: String::new(),
            tone: "orange".to_string(),
            title: "Tailscale 需要登录".to_string(),
            detail: "点「登录」在浏览器里授权（同一账号登录手机和电脑）".to_string(),
            fix_label: "登录".to_string(),
            fix_action: "login".to_string(),
        }
    } else if backend_state == "Running" && !ips.is_empty() {
        TailscaleStatus {
            installed: true,
            backend_state,
            dns_name: dns_name.clone(),
            ips: ips.clone(),
            error: String::new(),
            tone: "green".to_string(),
            title: "Tailscale 已连接".to_string(),
            detail: format!("IP：{}　域名：{dns_name}", ips.join(", ")),
            fix_label: "断开".to_string(),
            fix_action: "down".to_string(),
        }
    } else {
        TailscaleStatus {
            installed: true,
            backend_state,
            dns_name,
            ips,
            error: String::new(),
            tone: "orange".to_string(),
            title: "Tailscale 未连接".to_string(),
            detail: "点「连接」上线".to_string(),
            fix_label: "连接".to_string(),
            fix_action: "up".to_string(),
        }
    }
}

pub fn run_action(cfg: &AppConfig, action: &str) -> Result<String, String> {
    if action == "install" {
        open::that("https://tailscale.com/download/windows")
            .map_err(|e| format!("无法打开浏览器：{e}"))?;
        return Ok("已打开 Tailscale 官方下载页".to_string());
    }
    if !exists(cfg) {
        return Err("Tailscale 未安装".to_string());
    }
    let args: &[&str] = match action {
        "up" => &["up"],
        "down" => &["down"],
        "login" => &["login"],
        other => return Err(format!("未知 Tailscale 操作：{other}")),
    };
    let mut cmd = Command::new(&cfg.tailscale_path);
    cmd.args(args);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let output = cmd.output().map_err(|e| format!("执行 tailscale 失败：{e}"))?;
    let msg = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
    .trim()
    .to_string();
    if output.status.success() {
        Ok(if msg.is_empty() {
            format!("Tailscale {action} 已执行")
        } else {
            msg
        })
    } else {
        Err(if msg.is_empty() {
            format!("Tailscale {action} 退出码 {:?}", output.status.code())
        } else {
            msg
        })
    }
}
