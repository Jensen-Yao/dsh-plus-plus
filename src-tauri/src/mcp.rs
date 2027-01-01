use crate::assets;
use crate::command::node_executable;
use crate::config::atomic_write;
use crate::process_win;
use crate::yaml_patch::{
    backup_file, map_bool, map_str, parse_single_sequence, render_sequence,
    strip_orphan_doc_markers,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_yaml::{Mapping, Value};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const SANITIZER_ASSET: &str = "scripts/mcp-schema-sanitizer.mjs";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerEntry {
    pub id: String,
    pub server_name: String,
    pub command: String,
    pub args: Vec<String>,
    pub disabled: bool,
    pub protected: bool,
    pub npx_risk: bool,
    pub duplicate_name: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpProbeResult {
    pub server: McpServerEntry,
    pub tools: usize,
    pub bad_tools: usize,
    pub error: String,
    pub status: String,
}

fn surrogate_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\u[dD][89abAB][0-9a-fA-F]{2}").unwrap())
}

fn is_npx_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    lower.ends_with("npx") || lower.ends_with("npx.cmd") || lower.ends_with("npx.exe")
}

/// 读取 patch 中所有 `@deepseek-ai/dsh-mcp-client` stdio server 条目（同时支持 `- insert:` 嵌套和顶层 `- id:`）。
pub fn read_servers(patch_path: &Path) -> Vec<McpServerEntry> {
    let mut result = Vec::new();
    if !patch_path.exists() {
        return result;
    }
    let Ok(raw) = fs::read_to_string(patch_path) else {
        return result;
    };
    let Ok(seq) = parse_single_sequence(&strip_orphan_doc_markers(&raw)) else {
        return result;
    };

    let mut visit_map = |entry: &Mapping| {
        if map_str(entry, "name").as_deref() != Some("@deepseek-ai/dsh-mcp-client") {
            return;
        }
        let Some(id) = map_str(entry, "id") else {
            return;
        };
        let Some(cfg) = entry
            .get(Value::String("config".to_string()))
            .and_then(|v| v.as_mapping())
        else {
            return;
        };
        if let Some(transport) = map_str(cfg, "transport") {
            if transport != "stdio" {
                return;
            }
        }
        let Some(command) = map_str(cfg, "command") else {
            return;
        };
        let args: Vec<String> = cfg
            .get(Value::String("args".to_string()))
            .and_then(|v| v.as_sequence())
            .map(|seq| {
                seq.iter()
                    .filter_map(|item| item.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let server_name = map_str(cfg, "serverName").unwrap_or_else(|| id.clone());
        let disabled = map_bool(entry, "disabled").unwrap_or(false);
        let protected = args
            .first()
            .map(|a| a.to_ascii_lowercase().ends_with("schema-sanitizer.mjs"))
            .unwrap_or(false);
        let npx_risk = is_npx_command(&command)
            || args.iter().any(|a| is_npx_command(a));
        result.push(McpServerEntry {
            id,
            server_name,
            command,
            args,
            disabled,
            protected,
            npx_risk,
            duplicate_name: false,
        });
    };

    for node in &seq {
        if let Some(map) = node.as_mapping() {
            if let Some(Value::Sequence(inserted)) = map.get(Value::String("insert".to_string())) {
                for sub in inserted {
                    if let Some(sub_map) = sub.as_mapping() {
                        visit_map(sub_map);
                    }
                }
            } else {
                visit_map(map);
            }
        }
    }

    // 标注启用状态下的重名 serverName（如曾经重复注册两个 "idea"）
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for s in &result {
        if !s.disabled {
            *name_counts.entry(s.server_name.clone()).or_insert(0) += 1;
        }
    }
    for s in &mut result {
        if !s.disabled && name_counts.get(&s.server_name).copied().unwrap_or(0) > 1 {
            s.duplicate_name = true;
        }
    }

    result
}

/// 启动 MCP server 并发送 initialize + tools/list，检测 DeepSeek API 不接受的 surrogate regex pattern。
pub async fn probe_server(server: &McpServerEntry, timeout: Duration) -> (usize, usize, String) {
    let mut cmd = Command::new(&server.command);
    cmd.args(&server.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (0, 0, format!("无法启动 {}：{e}", server.command)),
    };
    let pid = child.id().unwrap_or(0);
    let Some(mut stdin) = child.stdin.take() else {
        if pid > 0 {
            process_win::kill_tree(pid);
        }
        return (0, 0, "无法写入标准输入".to_string());
    };
    let Some(stdout) = child.stdout.take() else {
        if pid > 0 {
            process_win::kill_tree(pid);
        }
        return (0, 0, "无法读取标准输出".to_string());
    };

    let init_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "dshpp-schema-check", "version": "4.0.0" }
        }
    });
    let init_note = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    let list_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    });

    let exchange = async {
        for msg in [init_req, init_note, list_req] {
            let line = format!("{msg}\n");
            stdin
                .write_all(line.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
        }
        stdin.flush().await.map_err(|e| e.to_string())?;

        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if !line.contains("\"id\"") {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) {
                if val.get("id").and_then(|v| v.as_i64()) == Some(2) && val.get("result").is_some()
                {
                    return Ok(val);
                }
            }
        }
        Err("探测未返回工具列表".to_string())
    };

    let res = tokio::time::timeout(timeout, exchange).await;
    if pid > 0 {
        process_win::kill_tree(pid);
    }
    let _ = child.kill().await;

    let doc = match res {
        Ok(Ok(d)) => d,
        Ok(Err(e)) => return (0, 0, e),
        Err(_) => return (0, 0, "探测超时".to_string()),
    };

    let tools = doc
        .get("result")
        .and_then(|r| r.get("tools"))
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default();
    let bad = tools
        .iter()
        .filter(|tool| {
            tool.get("inputSchema")
                .map(|s| surrogate_re().is_match(&s.to_string()))
                .unwrap_or(false)
        })
        .count();
    (tools.len(), bad, String::new())
}

/// 使用结构化 YAML 为指定 MCP server 插入内嵌 schema 清洗代理（彻底替代旧版行拼接）。
pub fn attach_sanitizer(patch_path: &Path, server_id: &str) -> Result<String, String> {
    let sanitizer = assets::get(SANITIZER_ASSET)?;
    let sanitizer_str = sanitizer.to_string_lossy().into_owned();
    let raw = fs::read_to_string(patch_path).map_err(|e| format!("读取失败：{e}"))?;
    let mut seq = parse_single_sequence(&strip_orphan_doc_markers(&raw))?;

    let mut applied = false;
    let mut patch_node = |entry: &mut Mapping| {
        if map_str(entry, "id").as_deref() != Some(server_id) {
            return;
        }
        let Some(cfg) = entry
            .get_mut(Value::String("config".to_string()))
            .and_then(|v| v.as_mapping_mut())
        else {
            return;
        };
        let Some(orig_cmd) = map_str(cfg, "command") else {
            return;
        };
        let mut orig_args: Vec<Value> = cfg
            .get(Value::String("args".to_string()))
            .and_then(|v| v.as_sequence())
            .cloned()
            .unwrap_or_default();

        if orig_args
            .first()
            .and_then(|v| v.as_str())
            .map(|s| s.to_ascii_lowercase().ends_with("schema-sanitizer.mjs"))
            .unwrap_or(false)
        {
            applied = true;
            return;
        }

        let is_node = Path::new(&orig_cmd)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase().starts_with("node"))
            .unwrap_or(false);

        let mut new_args = Vec::new();
        if is_node {
            new_args.push(Value::String(sanitizer_str.clone()));
            new_args.append(&mut orig_args);
        } else {
            let node_path = node_executable().to_string_lossy().into_owned();
            cfg.insert(Value::String("command".to_string()), Value::String(node_path));
            new_args.push(Value::String(sanitizer_str.clone()));
            new_args.push(Value::String("--exec".to_string()));
            new_args.push(Value::String(orig_cmd));
            new_args.append(&mut orig_args);
        }
        cfg.insert(Value::String("args".to_string()), Value::Sequence(new_args));
        applied = true;
    };

    for item in seq.iter_mut() {
        if let Some(map) = item.as_mapping_mut() {
            if let Some(Value::Sequence(inserted)) = map.get_mut(Value::String("insert".to_string()))
            {
                for sub in inserted.iter_mut() {
                    if let Some(sub_map) = sub.as_mapping_mut() {
                        patch_node(sub_map);
                    }
                }
            } else {
                patch_node(map);
            }
        }
    }

    if !applied {
        return Err(format!("未找到 MCP 条目：{server_id}"));
    }

    let rendered = render_sequence(&seq)?;
    // 二次校验
    parse_single_sequence(&rendered)?;
    let backup = backup_file(patch_path)?;
    atomic_write(patch_path, &rendered)?;
    Ok(format!(
        "已为 {server_id} 插入 MCP schema 清洗代理，重启 DSH Web / 桌面版后生效。\n备份：{backup}"
    ))
}
