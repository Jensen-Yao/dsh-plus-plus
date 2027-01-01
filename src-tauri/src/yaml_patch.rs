use crate::config::atomic_write;
use chrono::Local;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_yaml::{Mapping, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

/// 仅限 web 的 overlay patch 条目 id：同步到桌面版时剔除。
/// cua 隔离已于桌面 0.3.0-rc.1（asar 携带 dsh-cua-windows）后移除。
pub const WEB_ONLY_PATCH_IDS: &[&str] = &["web-ui-remote-web-ui"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayStatus {
    pub level: String, // "通过" | "注意" | "错误" | "信息"
    pub title: String,
    pub detail: String,
    pub path: String,
    pub entry_count: usize,
    pub duplicates: Vec<String>,
    pub can_auto_repair: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatchEntryView {
    pub scope: String,     // "global" | "web" | "desktop"
    pub index: usize,
    pub id: String,
    pub name: String,
    pub is_insert: bool,
    pub disabled: bool,
    pub auto_tunnel: Option<bool>,
    pub raw_summary: String,
}

pub fn patch_path(dir: &Path) -> std::path::PathBuf {
    dir.join("cordis.patch.yml")
}

/// 剥离 YAML 序列末尾可能由序列化器或外部工具生成的 `...` 文档结束标记。
pub fn strip_trailing_doc_end(text: &str) -> String {
    let trimmed = text.trim_end();
    if let Some(rest) = trimmed.strip_suffix("...") {
        // 仅当 `...` 是单独的最后一行时才剥离
        if rest.is_empty() || rest.ends_with('\n') || rest.ends_with('\r') {
            return format!("{}\n", rest.trim_end());
        }
    }
    if trimmed.is_empty() {
        "[]\n".to_string()
    } else {
        format!("{trimmed}\n")
    }
}

pub fn has_orphan_doc_markers(source: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^(?:---|\.\.\.)[ \t]*\r?$").unwrap())
        .is_match(source)
}

pub fn strip_orphan_doc_markers(source: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^(?:---|\.\.\.)[ \t]*\r?$").unwrap());
    source
        .lines()
        .filter(|line| !re.is_match(line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 严格按单文档 YAML 序列解析（拒绝多文档 `---`/`...`）。
pub fn parse_single_sequence(source: &str) -> Result<Vec<Value>, String> {
    let mut docs = Vec::new();
    for doc in serde_yaml::Deserializer::from_str(source) {
        let value = Value::deserialize(doc).map_err(|e| format!("YAML 解析失败：{e}"))?;
        docs.push(value);
    }
    if docs.len() != 1 {
        return Err(format!(
            "发现 {} 个 YAML 文档（应为单个列表）",
            docs.len()
        ));
    }
    match docs.into_iter().next().unwrap() {
        Value::Sequence(seq) => Ok(seq),
        Value::Null => Ok(Vec::new()),
        _ => Err("YAML 根节点不是列表（sequence）".to_string()),
    }
}

pub fn render_sequence(entries: &[Value]) -> Result<String, String> {
    let seq = Value::Sequence(entries.to_vec());
    let yaml = serde_yaml::to_string(&seq).map_err(|e| format!("YAML 序列化失败：{e}"))?;
    Ok(strip_trailing_doc_end(&yaml))
}

pub fn entry_id(value: &Value) -> String {
    value
        .as_mapping()
        .and_then(|m| m.get(Value::String("id".to_string())))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

pub fn map_str(map: &Mapping, key: &str) -> Option<String> {
    map.get(Value::String(key.to_string()))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

pub fn map_bool(map: &Mapping, key: &str) -> Option<bool> {
    map.get(Value::String(key.to_string()))
        .and_then(|v| v.as_bool())
}

pub fn remove_duplicate_ids(entries: &mut Vec<Value>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut removed = Vec::new();
    let mut kept = Vec::with_capacity(entries.len());
    for entry in entries.drain(..) {
        let id = entry_id(&entry);
        if !id.is_empty() && !seen.insert(id.clone()) {
            removed.push(id);
            continue;
        }
        kept.push(entry);
    }
    *entries = kept;
    removed
}

pub fn remove_web_only_entries(entries: &mut Vec<Value>) {
    entries.retain(|entry| {
        let id = entry_id(entry);
        !WEB_ONLY_PATCH_IDS.iter().any(|w| *w == id)
    });
}

/// 清洗并渲染桌面端 patch（剔除 web-only 条目 + 按 id 去重 + 绝不写出尾部 `...`）。
pub fn sanitize_desktop_patch(source: &str) -> String {
    let cleaned = strip_orphan_doc_markers(source);
    match parse_single_sequence(&cleaned) {
        Ok(mut entries) => {
            remove_web_only_entries(&mut entries);
            remove_duplicate_ids(&mut entries);
            render_sequence(&entries).unwrap_or_else(|_| "[]\n".to_string())
        }
        Err(_) => "[]\n".to_string(),
    }
}

/// 清洗 overlay patch 文本：去掉孤立文档分隔符并按 id 去重（保留先出现的）。无法解析时原样返回。
pub fn normalize_patch_entries(source: &str) -> String {
    let stripped = strip_orphan_doc_markers(source);
    match parse_single_sequence(&stripped) {
        Ok(mut entries) => {
            remove_duplicate_ids(&mut entries);
            render_sequence(&entries).unwrap_or_else(|_| source.to_string())
        }
        Err(_) => source.to_string(),
    }
}

pub fn read_overlay_status(dir: &Path) -> OverlayStatus {
    let path = patch_path(dir);
    let path_str = path.to_string_lossy().into_owned();
    if !path.exists() {
        return OverlayStatus {
            level: "信息".to_string(),
            title: "overlay patch".to_string(),
            detail: format!("未配置 cordis.patch.yml：{path_str}"),
            path: path_str,
            entry_count: 0,
            duplicates: Vec::new(),
            can_auto_repair: false,
        };
    }
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            return OverlayStatus {
                level: "错误".to_string(),
                title: "overlay patch 无法读取".to_string(),
                detail: format!("{e}\n{path_str}"),
                path: path_str,
                entry_count: 0,
                duplicates: Vec::new(),
                can_auto_repair: false,
            };
        }
    };
    match parse_single_sequence(&raw) {
        Ok(entries) => {
            let mut counts: HashMap<String, usize> = HashMap::new();
            let mut total_ids = 0usize;
            for entry in &entries {
                let id = entry_id(entry);
                if !id.is_empty() {
                    total_ids += 1;
                    *counts.entry(id).or_insert(0) += 1;
                } else if let Some(map) = entry.as_mapping() {
                    if map.contains_key(Value::String("insert".to_string())) {
                        total_ids += 1;
                    }
                }
            }
            let mut duplicates: Vec<String> = counts
                .into_iter()
                .filter(|(_, c)| *c > 1)
                .map(|(id, _)| id)
                .collect();
            duplicates.sort();
            if !duplicates.is_empty() {
                OverlayStatus {
                    level: "注意".to_string(),
                    title: "overlay patch 条目重复".to_string(),
                    detail: format!(
                        "重复 id：{}；后写条目可能覆盖先写条目的配置。建议在「补丁与 MCP」或诊断页清理/对齐。\n{path_str}",
                        duplicates.join(", ")
                    ),
                    path: path_str,
                    entry_count: total_ids,
                    duplicates,
                    can_auto_repair: true,
                }
            } else {
                OverlayStatus {
                    level: "通过".to_string(),
                    title: "overlay patch".to_string(),
                    detail: format!("{total_ids} 个条目，单文档解析正常。"),
                    path: path_str,
                    entry_count: total_ids,
                    duplicates: Vec::new(),
                    can_auto_repair: false,
                }
            }
        }
        Err(e) => {
            let can_repair = has_orphan_doc_markers(&raw)
                && parse_single_sequence(&strip_orphan_doc_markers(&raw)).is_ok();
            OverlayStatus {
                level: "错误".to_string(),
                title: "overlay patch 无法解析".to_string(),
                detail: format!(
                    "{e}\nWeb 或桌面版启动时会因 overlay 解析失败退出。{} \n{path_str}",
                    if can_repair {
                        "检测到孤立文档分隔符，可使用「修复 overlay patch」自动恢复（先备份）。"
                    } else {
                        "非纯分隔符损坏，请手动检查该文件。"
                    }
                ),
                path: path_str,
                entry_count: 0,
                duplicates: Vec::new(),
                can_auto_repair: can_repair,
            }
        }
    }
}

pub fn repair_overlay(dir: &Path) -> Result<String, String> {
    let path = patch_path(dir);
    if !path.exists() {
        return Err(format!("文件不存在：{}", path.display()));
    }
    let original = fs::read_to_string(&path).map_err(|e| format!("读取失败：{e}"))?;
    let has_markers = has_orphan_doc_markers(&original);
    let stripped = strip_orphan_doc_markers(&original);
    let mut entries = parse_single_sequence(&stripped)
        .map_err(|e| format!("移除分隔符后仍无法解析为单文档列表，已保持原文件不动：{e}"))?;
    let dup_removed = remove_duplicate_ids(&mut entries);
    if !has_markers && dup_removed.is_empty() {
        return Err(format!(
            "没有孤立文档分隔符或重复条目，无需修复：{}",
            path.display()
        ));
    }
    let repaired = render_sequence(&entries)?;
    // 二次校验
    parse_single_sequence(&repaired)
        .map_err(|e| format!("修复结果二次校验失败，原文件未修改：{e}"))?;

    let backup = backup_file(&path)?;
    atomic_write(&path, &repaired)?;
    let mut notes = Vec::new();
    if has_markers {
        notes.push("已移除孤立文档分隔符".to_string());
    }
    if !dup_removed.is_empty() {
        notes.push(format!("已去重 id：{}", dup_removed.join(", ")));
    }
    Ok(format!(
        "已修复 {}（{}）\n备份：{}",
        path.display(),
        notes.join("；"),
        backup
    ))
}

/// 启动前预检：若为孤立分隔符导致的多文档损坏则自动备份修复；无法修复时返回 Err。
pub fn preflight_overlay(dir: &Path) -> Result<Option<String>, String> {
    let status = read_overlay_status(dir);
    if status.level != "错误" {
        return Ok(None);
    }
    match repair_overlay(dir) {
        Ok(_) => Ok(Some(
            "已自动修复损坏的 overlay patch（孤立文档分隔符，原文件已备份）".to_string(),
        )),
        Err(_) => Err(format!(
            "overlay patch 损坏且无法自动修复（{}）。请到「诊断与日志」→ 重新检查并处理后再启动。",
            status.title
        )),
    }
}

pub fn backup_file(path: &Path) -> Result<String, String> {
    let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
    let backup_path = path.with_file_name(format!(
        "{}.bak-{stamp}",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("patch")
    ));
    fs::copy(path, &backup_path).map_err(|e| format!("备份文件失败：{e}"))?;
    Ok(backup_path.to_string_lossy().into_owned())
}

fn canonical_yaml(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// 按条目 id 进行三方合并：
/// - desktop 未改动（与 snapshot 相同）→ 采用 web（投影改动）
/// - desktop 有本地改动（与 snapshot 不同）→ 保留 desktop 并回流 web
/// - 双方都改且不同 → 以 desktop 为准并记录说明
/// - desktop 独有条目 → 追加回流 web
/// - 无 snapshot → 退化为以 web 为准（首次建立快照）
pub fn merge_patch_entries(
    base_text: Option<&str>,
    web_text: &str,
    desktop_text: &str,
) -> Result<(String, Vec<String>), String> {
    let mut notes = Vec::new();
    let web_entries = parse_single_sequence(&strip_orphan_doc_markers(web_text))?;
    let Some(base_raw) = base_text else {
        return Ok((render_sequence(&web_entries)?, notes));
    };

    let base_entries = parse_single_sequence(&strip_orphan_doc_markers(base_raw))
        .unwrap_or_default();
    let desktop_entries = parse_single_sequence(&strip_orphan_doc_markers(desktop_text))
        .unwrap_or_default();

    let index_by_id = |list: &[Value]| -> HashMap<String, Value> {
        let mut map = HashMap::new();
        for e in list {
            let id = entry_id(e);
            if !id.is_empty() {
                map.entry(id).or_insert_with(|| e.clone());
            }
        }
        map
    };

    let base_map = index_by_id(&base_entries);
    let desktop_map = index_by_id(&desktop_entries);

    let mut merged = Vec::new();
    let mut consumed = HashSet::new();
    for web_entry in &web_entries {
        let id = entry_id(web_entry);
        if id.is_empty() {
            merged.push(web_entry.clone());
            continue;
        }
        consumed.insert(id.clone());
        let base_entry = base_map.get(&id);
        let desktop_entry = desktop_map.get(&id);
        match desktop_entry {
            None => {
                merged.push(web_entry.clone());
                if base_entry.is_some() {
                    notes.push(format!("{id}：桌面端已删除，按 web 恢复"));
                }
            }
            Some(desk) => {
                let desk_same_as_base = base_entry
                    .map(|b| canonical_yaml(desk) == canonical_yaml(b))
                    .unwrap_or(false);
                let web_same_as_base = base_entry
                    .map(|b| canonical_yaml(web_entry) == canonical_yaml(b))
                    .unwrap_or(false);
                let web_same_as_desk = canonical_yaml(web_entry) == canonical_yaml(desk);

                if desk_same_as_base {
                    merged.push(web_entry.clone());
                } else if web_same_as_base || web_same_as_desk {
                    merged.push(desk.clone());
                    if !web_same_as_desk {
                        notes.push(format!("{id}：桌面端改动已回流 web"));
                    }
                } else {
                    merged.push(desk.clone());
                    notes.push(format!("{id}：两端都改过，以桌面为准"));
                }
            }
        }
    }
    for desk_entry in &desktop_entries {
        let id = entry_id(desk_entry);
        if !id.is_empty() && !consumed.contains(&id) {
            merged.push(desk_entry.clone());
            notes.push(format!("{id}：桌面端新增条目已回流 web"));
        }
    }
    Ok((render_sequence(&merged)?, notes))
}

/// 列出指定作用域 patch 中可可视化浏览与开关的条目。
pub fn list_patch_entries(scope: &str, dir: &Path) -> Result<Vec<PatchEntryView>, String> {
    let path = patch_path(dir);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&path).map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
    let seq = parse_single_sequence(&strip_orphan_doc_markers(&raw))?;
    let mut views = Vec::new();
    for (idx, item) in seq.iter().enumerate() {
        let Some(map) = item.as_mapping() else { continue };
        if let Some(Value::Sequence(inserted)) = map.get(Value::String("insert".to_string())) {
            for (sub_idx, sub) in inserted.iter().enumerate() {
                if let Some(sub_map) = sub.as_mapping() {
                    let id = map_str(sub_map, "id").unwrap_or_default();
                    let name = map_str(sub_map, "name").unwrap_or_default();
                    let disabled = map_bool(sub_map, "disabled").unwrap_or(false);
                    let cfg = sub_map
                        .get(Value::String("config".to_string()))
                        .and_then(|v| v.as_mapping());
                    let auto_tunnel = cfg.and_then(|c| map_bool(c, "autoTunnel"));
                    let summary = cfg
                        .and_then(|c| map_str(c, "serverName"))
                        .map(|s| format!("MCP serverName: {s}"))
                        .unwrap_or_else(|| name.clone());
                    views.push(PatchEntryView {
                        scope: scope.to_string(),
                        index: idx * 1000 + sub_idx,
                        id,
                        name,
                        is_insert: true,
                        disabled,
                        auto_tunnel,
                        raw_summary: summary,
                    });
                }
            }
        } else {
            let id = map_str(map, "id").unwrap_or_default();
            let name = map_str(map, "name").unwrap_or_default();
            let disabled = map_bool(map, "disabled").unwrap_or(false);
            let cfg = map
                .get(Value::String("config".to_string()))
                .and_then(|v| v.as_mapping());
            let auto_tunnel = cfg.and_then(|c| map_bool(c, "autoTunnel"));
            let mut hints = Vec::new();
            if let Some(t) = auto_tunnel {
                hints.push(format!("autoTunnel: {t}"));
            }
            if let Some(p) = cfg.and_then(|c| c.get(Value::String("pollIntervalSec".to_string()))) {
                hints.push(format!("pollIntervalSec: {}", yaml_scalar_brief(p)));
            }
            if hints.is_empty() && !name.is_empty() {
                hints.push(name.clone());
            }
            views.push(PatchEntryView {
                scope: scope.to_string(),
                index: idx,
                id,
                name,
                is_insert: false,
                disabled,
                auto_tunnel,
                raw_summary: hints.join(" · "),
            });
        }
    }
    Ok(views)
}

fn yaml_scalar_brief(v: &Value) -> String {
    match v {
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => "…".to_string(),
    }
}

/// 切换指定 id 条目的 `disabled` 标志（同时兼容顶层 `- id:` 与 `- insert:` 嵌套），先备份后原子写回。
pub fn set_entry_disabled(dir: &Path, target_id: &str, disabled: bool) -> Result<String, String> {
    let path = patch_path(dir);
    let raw = fs::read_to_string(&path).map_err(|e| format!("读取失败：{e}"))?;
    let mut seq = parse_single_sequence(&strip_orphan_doc_markers(&raw))?;
    let mut updated = false;
    for item in seq.iter_mut() {
        if let Some(map) = item.as_mapping_mut() {
            if let Some(Value::Sequence(inserted)) = map.get_mut(Value::String("insert".to_string()))
            {
                for sub in inserted.iter_mut() {
                    if let Some(sub_map) = sub.as_mapping_mut() {
                        if map_str(sub_map, "id").as_deref() == Some(target_id) {
                            sub_map.insert(Value::String("disabled".to_string()), Value::Bool(disabled));
                            updated = true;
                        }
                    }
                }
            } else if map_str(map, "id").as_deref() == Some(target_id) {
                map.insert(Value::String("disabled".to_string()), Value::Bool(disabled));
                updated = true;
            }
        }
    }
    if !updated {
        return Err(format!("未找到条目 id：{target_id}"));
    }
    let backup = backup_file(&path)?;
    let out = render_sequence(&seq)?;
    atomic_write(&path, &out)?;
    Ok(format!(
        "已将 {target_id} 设为 {}（备份：{backup}）",
        if disabled { "禁用" } else { "启用" }
    ))
}

/// 切换指定 id 条目下 `config.autoTunnel`（如 `web-ui-remote-bridge` 避免弹 cloudflared 终端）。
pub fn set_entry_auto_tunnel(dir: &Path, target_id: &str, enabled: bool) -> Result<String, String> {
    let path = patch_path(dir);
    let raw = fs::read_to_string(&path).map_err(|e| format!("读取失败：{e}"))?;
    let mut seq = parse_single_sequence(&strip_orphan_doc_markers(&raw))?;
    let mut updated = false;
    for item in seq.iter_mut() {
        if let Some(map) = item.as_mapping_mut() {
            if map_str(map, "id").as_deref() == Some(target_id) {
                let cfg_val = map
                    .entry(Value::String("config".to_string()))
                    .or_insert_with(|| Value::Mapping(Mapping::new()));
                if let Some(cfg_map) = cfg_val.as_mapping_mut() {
                    cfg_map.insert(Value::String("autoTunnel".to_string()), Value::Bool(enabled));
                    updated = true;
                }
            }
        }
    }
    if !updated {
        return Err(format!("未找到条目 id：{target_id}"));
    }
    let backup = backup_file(&path)?;
    let out = render_sequence(&seq)?;
    atomic_write(&path, &out)?;
    Ok(format!(
        "已将 {target_id}.autoTunnel 设为 {enabled}（备份：{backup}）"
    ))
}

/// 从 patch 移除指定 id 条目（同时支持顶层与 `- insert:` 块），空 insert 块同步移除。
pub fn remove_entry_by_id(dir: &Path, target_id: &str) -> Result<String, String> {
    let path = patch_path(dir);
    let raw = fs::read_to_string(&path).map_err(|e| format!("读取失败：{e}"))?;
    let mut seq = parse_single_sequence(&strip_orphan_doc_markers(&raw))?;
    let mut removed = false;
    let mut out_seq = Vec::new();
    for mut item in seq.drain(..) {
        let mut keep = true;
        if let Some(map) = item.as_mapping_mut() {
            if let Some(Value::Sequence(inserted)) = map.get_mut(Value::String("insert".to_string()))
            {
                let before = inserted.len();
                inserted.retain(|sub| entry_id(sub) != target_id);
                if inserted.len() != before {
                    removed = true;
                }
                if inserted.is_empty() {
                    keep = false;
                }
            } else if map_str(map, "id").as_deref() == Some(target_id) {
                removed = true;
                keep = false;
            }
        }
        if keep {
            out_seq.push(item);
        }
    }
    if !removed {
        return Err(format!("未找到条目 id：{target_id}"));
    }
    let backup = backup_file(&path)?;
    let out = render_sequence(&out_seq)?;
    atomic_write(&path, &out)?;
    Ok(format!("已移除条目 {target_id}（备份：{backup}）"))
}
