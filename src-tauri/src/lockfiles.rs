use crate::config::atomic_write;
use crate::process_win;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_yaml::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct PluginLock {
    dependencies: Option<serde_yaml::Mapping>,
    pub error: String,
}

impl PluginLock {
    pub fn read(dir: &Path) -> Self {
        let path = dir.join("pnpm-lock.yaml");
        if !path.exists() {
            return Self {
                dependencies: None,
                error: String::new(),
            };
        }
        let raw = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => {
                return Self {
                    dependencies: None,
                    error: format!("锁文件无法读取：{e}"),
                };
            }
        };
        let mut docs = Vec::new();
        for doc in serde_yaml::Deserializer::from_str(&raw) {
            match Value::deserialize(doc) {
                Ok(v) => docs.push(v),
                Err(e) => {
                    return Self {
                        dependencies: None,
                        error: format!("锁文件无法解析：{e}"),
                    };
                }
            }
        }
        if docs.len() != 1 {
            return Self {
                dependencies: None,
                error: "锁文件格式无效（多文档）".to_string(),
            };
        }
        let deps = docs[0]
            .as_mapping()
            .and_then(|root| root.get(Value::String("importers".to_string())))
            .and_then(|v| v.as_mapping())
            .and_then(|imp| imp.get(Value::String(".".to_string())))
            .and_then(|v| v.as_mapping())
            .and_then(|dot| dot.get(Value::String("dependencies".to_string())))
            .and_then(|v| v.as_mapping())
            .cloned();
        if deps.is_none() {
            // 空 dependencies 时允许缺少 dependencies 键，只要存在 importers["."]
            let has_dot = docs[0]
                .as_mapping()
                .and_then(|root| root.get(Value::String("importers".to_string())))
                .and_then(|v| v.as_mapping())
                .and_then(|imp| imp.get(Value::String(".".to_string())))
                .is_some();
            if !has_dot {
                return Self {
                    dependencies: None,
                    error: "锁文件缺少当前 profile 的 importer".to_string(),
                };
            }
        }
        Self {
            dependencies: deps,
            error: String::new(),
        }
    }

    pub fn inspect(&self, name: &str, spec: &str, is_local: bool) -> (String, String, String) {
        let mut issue = self.error.clone();
        let entry = self
            .dependencies
            .as_ref()
            .and_then(|d| d.get(Value::String(name.to_string())))
            .and_then(|v| v.as_mapping());
        let resolved_source = entry
            .and_then(|e| e.get(Value::String("version".to_string())))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let declaration = entry
            .and_then(|e| e.get(Value::String("specifier".to_string())))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let commit = extract_commit(&resolved_source);

        if !declaration.is_empty() && declaration != spec {
            issue = "锁文件声明与 package.json 不一致".to_string();
        }
        let lower = resolved_source.to_ascii_lowercase();
        if !is_local && (lower.starts_with("file:") || lower.starts_with("link:")) {
            issue = "远端声明解析到了本地归档或链接，更新时必须重新核对来源".to_string();
        }
        (resolved_source, commit, issue)
    }
}

pub fn extract_commit(source: &str) -> String {
    let lower = source.to_ascii_lowercase();
    if lower.starts_with("file:") || lower.starts_with("link:") {
        return String::new();
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?:^|[/#])(?<sha>[0-9a-fA-F]{40})(?:$|[.(/?])").unwrap());
    re.captures(source)
        .map(|cap| cap["sha"].to_ascii_lowercase())
        .unwrap_or_default()
}

pub fn same_commit(expected: &str, actual: &str) -> bool {
    expected.len() >= 7
        && actual.len() >= 7
        && (actual.to_ascii_lowercase().starts_with(&expected.to_ascii_lowercase())
            || expected.to_ascii_lowercase().starts_with(&actual.to_ascii_lowercase()))
}

/// 保持用户的追踪声明（如 `^1.2.3` 或 `github:owner/repo#main`），同时保留 pnpm 产生的完整依赖图与哈希。
pub fn restore_tracking_spec(dir: &Path, name: &str, spec: &str) -> Result<(), String> {
    let manifest_path = dir.join("package.json");
    let raw_manifest =
        fs::read_to_string(&manifest_path).map_err(|e| format!("读取 package.json 失败：{e}"))?;
    let mut manifest: serde_json::Value =
        serde_json::from_str(&raw_manifest).map_err(|e| format!("解析 package.json 失败：{e}"))?;
    if let Some(deps) = manifest.get_mut("dependencies").and_then(|v| v.as_object_mut()) {
        deps.insert(name.to_string(), serde_json::Value::String(spec.to_string()));
    } else {
        return Err("package.json 缺少 dependencies 字段".to_string());
    }

    let lock_path = dir.join("pnpm-lock.yaml");
    let raw_lock =
        fs::read_to_string(&lock_path).map_err(|e| format!("读取 pnpm-lock.yaml 失败：{e}"))?;
    let mut lock_val: Value =
        serde_yaml::from_str(&raw_lock).map_err(|e| format!("解析 pnpm-lock.yaml 失败：{e}"))?;
    let entry = lock_val
        .as_mapping_mut()
        .and_then(|r| r.get_mut(Value::String("importers".to_string())))
        .and_then(|v| v.as_mapping_mut())
        .and_then(|imp| imp.get_mut(Value::String(".".to_string())))
        .and_then(|v| v.as_mapping_mut())
        .and_then(|dot| dot.get_mut(Value::String("dependencies".to_string())))
        .and_then(|v| v.as_mapping_mut())
        .and_then(|deps| deps.get_mut(Value::String(name.to_string())))
        .and_then(|v| v.as_mapping_mut())
        .ok_or_else(|| format!("安装后的锁文件缺少目标依赖：{name}"))?;
    entry.insert(
        Value::String("specifier".to_string()),
        Value::String(spec.to_string()),
    );

    let out_manifest =
        serde_json::to_string_pretty(&manifest).map_err(|e| format!("序列化清单失败：{e}"))?;
    let out_lock =
        serde_yaml::to_string(&lock_val).map_err(|e| format!("序列化锁文件失败：{e}"))?;
    atomic_write(&manifest_path, &format!("{out_manifest}\n"))?;
    atomic_write(
        &lock_path,
        &crate::yaml_patch::strip_trailing_doc_end(&out_lock),
    )?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrphanLockFile {
    pub path: String,
    pub pid: u32,
    pub name: String,
}

/// 扫描 DSH 主目录中已知可能残留的带 PID 锁文件（例如 `.credentials.yaml.lock`）。
/// 只有当锁文件内容能明确解析出 PID 且对应进程确认已死时，才判定为孤儿锁。
pub fn detect_orphan_locks(home_base: &Path) -> Vec<OrphanLockFile> {
    let candidates = [
        home_base.join(".credentials.yaml.lock"),
        home_base.join("settings.yaml.lock"),
        home_base.join("task-board").join("ledger-v2.lock"),
    ];
    let mut orphans = Vec::new();
    for path in candidates {
        if !path.is_file() {
            continue;
        }
        if let Some(pid) = parse_lock_pid(&path) {
            if !process_win::is_pid_alive(pid) {
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("lock")
                    .to_string();
                orphans.push(OrphanLockFile {
                    path: path.to_string_lossy().into_owned(),
                    pid,
                    name,
                });
            }
        }
    }
    orphans
}

fn parse_lock_pid(path: &Path) -> Option<u32> {
    let text = fs::read_to_string(path).ok()?;
    let trimmed = text.trim();
    if let Ok(pid) = trimmed.parse::<u32>() {
        return (pid > 0).then_some(pid);
    }
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Some(pid) = json.get("pid").and_then(|v| v.as_u64()) {
            return u32::try_from(pid).ok().filter(|&p| p > 0);
        }
    }
    None
}

/// 自动清理已确认持有进程死亡的孤儿 `.credentials.yaml.lock` / `settings.yaml.lock`。
/// 注意：不主动删除 `task-board/ledger-v2.lock`（官方看板有内置探活）。
pub fn clean_stale_credential_locks(home_base: &Path) -> Vec<String> {
    let mut cleaned = Vec::new();
    for orphan in detect_orphan_locks(home_base) {
        if orphan.name == "ledger-v2.lock" {
            continue;
        }
        let p = PathBuf::from(&orphan.path);
        if fs::remove_file(&p).is_ok() {
            cleaned.push(format!("已清除孤儿锁 {}（原 PID {} 已退出）", orphan.name, orphan.pid));
        }
    }
    cleaned
}
