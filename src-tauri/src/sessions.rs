use chrono::{DateTime, Local, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHistoryItem {
    pub id: String,
    pub title: String,
    pub workspace: String,
    pub workspace_name: String,
    pub updated_iso: String,
    pub updated_text: String,
    pub updated_ms: i64,
    pub turns: u32,
    pub directory: String,
    pub cached: bool,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHistoryResult {
    pub items: Vec<SessionHistoryItem>,
    pub total: usize,
    pub unreadable: usize,
}

pub fn read_history(home_base: &Path, limit: usize) -> SessionHistoryResult {
    let root = home_base.join("sessions");
    if !root.is_dir() {
        return SessionHistoryResult {
            items: Vec::new(),
            total: 0,
            unreadable: 0,
        };
    }

    let mut unreadable = 0usize;
    let mut rows: HashMap<String, SessionHistoryItem> = HashMap::new();
    let mut total = 0usize;

    if let Ok(projects) = fs::read_dir(&root) {
        for project in projects.flatten() {
            let ppath = project.path();
            let meta = match project.metadata() {
                Ok(m) => m,
                Err(_) => {
                    unreadable += 1;
                    continue;
                }
            };
            if !meta.is_dir() || meta.file_type().is_symlink() {
                continue;
            }
            let entries = match fs::read_dir(&ppath) {
                Ok(e) => e,
                Err(_) => {
                    unreadable += 1;
                    continue;
                }
            };
            for sess in entries.flatten() {
                let smeta = match sess.metadata() {
                    Ok(m) => m,
                    Err(_) => {
                        unreadable += 1;
                        continue;
                    }
                };
                if !smeta.is_dir() || smeta.file_type().is_symlink() {
                    continue;
                }
                let id = sess.file_name().to_string_lossy().into_owned();
                let mtime_ms = smeta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                total += 1;
                rows.insert(
                    id.clone(),
                    make_item(
                        id,
                        "未命名会话".to_string(),
                        String::new(),
                        mtime_ms,
                        0,
                        sess.path().to_string_lossy().into_owned(),
                        false,
                    ),
                );
            }
        }
    }

    let legacy = home_base.join("storages").join("session_projcache.json");
    if legacy.is_file() {
        match read_json_bounded(&legacy) {
            Ok(doc) => {
                if let Some(sessions) = doc
                    .get("tables")
                    .and_then(|t| t.get("sessions"))
                    .and_then(|s| s.as_object())
                {
                    for (key, rec) in sessions {
                        if let Some(item) = rows.get_mut(key) {
                            apply_record(item, rec);
                        }
                    }
                }
            }
            Err(_) => unreadable += 1,
        }
    }

    let cache_dir = home_base
        .join("storages")
        .join("session_projcache")
        .join("sessions");
    if cache_dir.is_dir() {
        let keys: Vec<String> = rows.keys().cloned().collect();
        for id in keys {
            let short = id.strip_prefix("session-").unwrap_or(&id);
            let mut path = cache_dir.join(format!("{short}.json"));
            if !path.is_file() {
                path = cache_dir.join(format!("{id}.json"));
            }
            if !path.is_file() {
                continue;
            }
            match read_json_bounded(&path) {
                Ok(doc) => {
                    if let Some(rec) = doc.get("record") {
                        if let Some(item) = rows.get_mut(&id) {
                            apply_record(item, rec);
                        }
                    }
                }
                Err(_) => unreadable += 1,
            }
        }
    }

    let mut items: Vec<SessionHistoryItem> = rows.into_values().collect();
    items.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms));
    items.truncate(limit.clamp(50, 2000));
    SessionHistoryResult {
        items,
        total,
        unreadable,
    }
}

fn read_json_bounded(path: &Path) -> Result<Value, String> {
    let meta = fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > 128 * 1024 * 1024 {
        return Err("会话缓存超过读取上限".to_string());
    }
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

fn apply_record(item: &mut SessionHistoryItem, record: &Value) {
    let identity = record.get("identity");
    let rows = record.get("rows");
    if let Some(title) = rows
        .and_then(|r| r.get("title"))
        .and_then(|t| t.get("val"))
        .and_then(|v| v.as_str())
    {
        if !title.trim().is_empty() {
            item.title = title.to_string();
        }
    }
    if let Some(cwd) = identity.and_then(|i| i.get("cwd")).and_then(|v| v.as_str()) {
        item.workspace = cwd.to_string();
        item.workspace_name = workspace_name(cwd);
    }
    if let Some(turns) = rows
        .and_then(|r| r.get("sessionStats"))
        .and_then(|s| s.get("val"))
        .and_then(|v| v.get("turns"))
        .and_then(|v| v.as_u64())
    {
        item.turns = turns as u32;
    }
    if let Some(ms) = rows
        .and_then(|r| r.get("sessionListMetadata"))
        .and_then(|s| s.get("val"))
        .and_then(|v| v.get("lastPromptAt"))
        .and_then(|v| v.as_i64())
    {
        if (0..=253_402_300_799_999).contains(&ms) {
            item.updated_ms = ms;
            let (iso, text) = format_ms(ms);
            item.updated_iso = iso;
            item.updated_text = text;
        }
    }
    item.cached = record.is_object() && rows.and_then(|v| v.as_object()).is_some();
    item.status = if item.cached {
        "已保存".to_string()
    } else {
        "无标题缓存".to_string()
    };
}

fn make_item(
    id: String,
    title: String,
    workspace: String,
    updated_ms: i64,
    turns: u32,
    directory: String,
    cached: bool,
) -> SessionHistoryItem {
    let (iso, text) = format_ms(updated_ms);
    let ws_name = workspace_name(&workspace);
    SessionHistoryItem {
        id,
        title,
        workspace,
        workspace_name: ws_name,
        updated_iso: iso,
        updated_text: text,
        updated_ms,
        turns,
        directory,
        cached,
        status: if cached {
            "已保存".to_string()
        } else {
            "无标题缓存".to_string()
        },
    }
}

fn workspace_name(ws: &str) -> String {
    let trimmed = ws.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        return "无工作目录".to_string();
    }
    Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(trimmed)
        .to_string()
}

fn format_ms(ms: i64) -> (String, String) {
    let dt: DateTime<Utc> = Utc
        .timestamp_millis_opt(ms)
        .single()
        .unwrap_or_else(Utc::now);
    let local: DateTime<Local> = dt.into();
    (
        dt.to_rfc3339(),
        local.format("%m-%d %H:%M").to_string(),
    )
}
