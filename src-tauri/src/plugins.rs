use crate::command::{brief, describe_failure, redact, run_command, CommandResult, CommandSpec};
use crate::config::{atomic_write, AppConfig};
use crate::lockfiles::{self, PluginLock};
use crate::semver_dsh;
use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KernelRequirement {
    pub source: String,
    pub range: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginItem {
    pub name: String,
    pub spec: String,
    pub installed: String,
    pub profile: String,
    pub profile_dir: String,
    pub package_directory: String,
    pub owner_name: String,
    pub resolved_source: String,
    pub installed_commit: String,
    pub source_issue: String,
    pub latest: String,
    pub detail: String,
    pub target_version: String,
    pub target_commit: String,
    pub check_error: String,
    pub remote_identity_verified: bool,
    pub kernel_version: String,
    pub target_kernel_range: String,
    pub target_kernel_satisfied: Option<bool>,
    pub latest_kernel_range: String,
    pub latest_kernel_satisfied: Option<bool>,
    pub checked_at: Option<String>,
    // 计算字段（方便前端直接渲染）
    pub is_indirect: bool,
    pub is_local: bool,
    pub is_git: bool,
    pub is_core: bool,
    pub is_pinned: bool,
    pub has_update: bool,
    pub can_update: bool,
    pub can_advance: bool,
    pub can_select: bool,
    pub declaration_restricted: bool,
    pub kernel_blocked: bool,
    pub is_exempt: bool,
    pub source_label: String,
    pub policy: String,
    pub status_label: String,
    pub advance_declaration: String,
    pub description: String,
}

impl PluginItem {
    pub fn recompute(&mut self) {
        self.is_indirect = !self.owner_name.is_empty();
        self.is_local = semver_dsh::is_local_spec(&self.spec);
        self.is_git = semver_dsh::is_git_spec(&self.spec);
        self.is_core = self.name.starts_with("@deepseek-ai/");
        self.is_pinned = !self.is_local
            && !self.is_git
            && !self.is_indirect
            && !semver_dsh::spec_updatable(&self.spec);
        let commit_update = !self.target_commit.is_empty()
            && !lockfiles::same_commit(&self.target_commit, &self.installed_commit);
        self.has_update = semver_dsh::is_newer(&self.latest, &self.installed) || commit_update;
        self.can_update =
            !self.is_indirect && !self.is_local && !self.is_core && semver_dsh::spec_updatable(&self.spec);
        let clean_latest = self.latest.trim_start_matches(['v', 'V']);
        self.can_advance = !self.is_indirect
            && !self.is_core
            && self.has_update
            && (!self.is_local || self.remote_identity_verified)
            && semver_dsh::is_exact_version(clean_latest);
        self.can_select = self.can_update || self.can_advance;
        let remote_checked = !matches!(
            self.latest.as_str(),
            "未检查" | "检查失败" | "npm 未发布" | ""
        );
        self.declaration_restricted = !self.is_local
            && !self.is_git
            && !self.is_indirect
            && !self.is_pinned
            && remote_checked
            && semver_dsh::is_newer(&self.latest, &self.installed)
            && !semver_dsh::is_newer(&self.target_version, &self.installed);
        self.kernel_blocked =
            self.target_kernel_satisfied == Some(false) || self.latest_kernel_satisfied == Some(false);
        self.source_label = if self.is_indirect {
            format!("聚合子包 · {}", self.owner_name)
        } else if self.is_local {
            "本地链接".to_string()
        } else if self.is_git {
            "GitHub / Git".to_string()
        } else {
            "npm".to_string()
        };
        self.policy = if self.is_indirect {
            "随入口维护"
        } else if self.is_local {
            "本地维护"
        } else if self.is_core {
            "跟随内核"
        } else if self.can_update {
            "跟随声明"
        } else {
            "固定版本"
        }
        .to_string();
        self.status_label = if !self.source_issue.is_empty() {
            "来源偏差".to_string()
        } else if !self.check_error.is_empty() {
            "检查失败".to_string()
        } else if !self.detail.is_empty() {
            self.detail.clone()
        } else if self.installed.is_empty() {
            "未安装".to_string()
        } else {
            self.policy.clone()
        };
        self.advance_declaration = advance_spec(self);

        let mut desc = format!(
            "{}\n声明：{}\n实际来源：{}",
            self.name, self.spec, self.resolved_source
        );
        if !self.source_issue.is_empty() {
            desc.push_str(&format!("\n来源问题：{}", self.source_issue));
        }
        if !self.check_error.is_empty() {
            desc.push_str(&format!("\n检查错误：{}", self.check_error));
        }
        if self.is_indirect {
            desc.push_str(&format!("\n更新入口：{}", self.owner_name));
        }
        if let Some(ref ts) = self.checked_at {
            desc.push_str(&format!("\n检查时间：{ts}"));
        }
        if remote_checked && semver_dsh::is_newer(&self.latest, &self.installed) {
            desc.push_str(&format!("\n远端最新：{}", self.latest));
        }
        if !self.is_local && !self.is_git && !self.target_version.is_empty() {
            desc.push_str(&format!("\n声明内最高：{}", self.target_version));
        }
        if self.target_kernel_satisfied == Some(false) {
            desc.push_str(&format!(
                "\n声明内目标 {} 要求内核 {}，当前内核 {}",
                self.target_version, self.target_kernel_range, self.kernel_version
            ));
        }
        if self.latest_kernel_satisfied == Some(false) {
            desc.push_str(&format!(
                "\n远端最新 {} 要求内核 {}，当前内核 {}",
                self.latest, self.latest_kernel_range, self.kernel_version
            ));
        }
        if self.is_exempt {
            desc.push_str("\n当前版本已在 compatibility.json 中豁免");
        }
        self.description = desc;
    }
}

pub fn advance_spec(plugin: &PluginItem) -> String {
    if plugin.is_git {
        let base = plugin.spec.split('#').next().unwrap_or(&plugin.spec);
        format!("{base}#{}", plugin.latest)
    } else {
        semver_dsh::floating_spec(&plugin.spec, &plugin.latest)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileInfo {
    pub name: String,
    pub dir: String,
    pub plugins: Vec<PluginItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginCheckSummary {
    pub count: usize,
    pub failed: usize,
    pub updates: usize,
    pub source_issues: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileComparisonRow {
    pub name: String,
    pub web_version: String,
    pub desktop_version: String,
    pub web_spec: String,
    pub desktop_spec: String,
    pub state: String,
    pub diff: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExemptionEntry {
    pub profile: String,
    pub package_key: String,
    pub runtimes: Vec<String>,
    pub covers_current_kernel: bool,
}

pub fn local_dsh_version(cfg: &AppConfig) -> Result<String, String> {
    let path = Path::new(&cfg.dsh_app_dir)
        .join("node_modules")
        .join("@deepseek-ai")
        .join("dsh")
        .join("package.json");
    let raw = fs::read_to_string(&path).map_err(|e| format!("读取 DSH 内核清单失败：{e}"))?;
    let json: Value = serde_json::from_str(&raw).map_err(|e| format!("解析 DSH 内核清单失败：{e}"))?;
    json.get("version")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "DSH 内核 package.json 缺少 version 字段".to_string())
}

pub fn installed_version(profile_or_app_dir: &Path, package_name: &str) -> String {
    let mut path = profile_or_app_dir.join("node_modules");
    for seg in package_name.split('/') {
        path = path.join(seg);
    }
    path = path.join("package.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("version").and_then(|s| s.as_str()).map(|s| s.to_string()))
        .unwrap_or_default()
}

pub fn list_profiles(cfg: &AppConfig) -> Vec<ProfileInfo> {
    let root = cfg.profiles_root();
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let kernel = local_dsh_version(cfg).unwrap_or_default();
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.join("package.json").is_file())
        .collect();
    dirs.sort_by_key(|p| p.file_name().map(|s| s.to_string_lossy().to_lowercase()));

    let mut profiles = Vec::new();
    for dir in dirs {
        let name = dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let Ok(raw) = fs::read_to_string(dir.join("package.json")) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(deps) = manifest.get("dependencies").and_then(|v| v.as_object()) else {
            continue;
        };
        let lock = PluginLock::read(&dir);
        let mut plugins = Vec::new();
        for (pkg, spec_val) in deps {
            let Some(spec) = spec_val.as_str() else {
                continue;
            };
            let mut pkg_dir = dir.join("node_modules");
            for seg in pkg.split('/') {
                pkg_dir = pkg_dir.join(seg);
            }
            let installed = read_package_version(&pkg_dir);
            let is_local = semver_dsh::is_local_spec(spec);
            let (resolved, commit, issue) = lock.inspect(pkg, spec, is_local);
            let is_exempt = !kernel.is_empty() && is_kernel_exempt(&dir, pkg, &installed, &kernel);
            let mut item = PluginItem {
                name: pkg.clone(),
                spec: spec.to_string(),
                installed,
                profile: name.clone(),
                profile_dir: dir.to_string_lossy().into_owned(),
                package_directory: pkg_dir.to_string_lossy().into_owned(),
                owner_name: String::new(),
                resolved_source: resolved,
                installed_commit: commit,
                source_issue: issue,
                latest: "未检查".to_string(),
                detail: String::new(),
                target_version: String::new(),
                target_commit: String::new(),
                check_error: String::new(),
                remote_identity_verified: false,
                kernel_version: kernel.clone(),
                target_kernel_range: String::new(),
                target_kernel_satisfied: None,
                latest_kernel_range: String::new(),
                latest_kernel_satisfied: None,
                checked_at: None,
                is_indirect: false,
                is_local,
                is_git: false,
                is_core: false,
                is_pinned: false,
                has_update: false,
                can_update: false,
                can_advance: false,
                can_select: false,
                declaration_restricted: false,
                kernel_blocked: false,
                is_exempt,
                source_label: String::new(),
                policy: String::new(),
                status_label: String::new(),
                advance_declaration: String::new(),
                description: String::new(),
            };
            item.recompute();
            plugins.push(item);
        }
        discover_bundle_plugins(&dir, &name, &kernel, &mut plugins);
        if !plugins.is_empty() {
            profiles.push(ProfileInfo {
                name,
                dir: dir.to_string_lossy().into_owned(),
                plugins,
            });
        }
    }
    profiles
}

fn read_package_version(dir: &Path) -> String {
    fs::read_to_string(dir.join("package.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("version").and_then(|s| s.as_str()).map(|s| s.to_string()))
        .unwrap_or_default()
}

fn find_package(from: &Path, name: &str) -> Option<PathBuf> {
    let mut cur = Some(from);
    while let Some(dir) = cur {
        let mut candidate = dir.join("node_modules");
        for seg in name.split('/') {
            candidate = candidate.join(seg);
        }
        if candidate.join("package.json").is_file() {
            return Some(candidate);
        }
        cur = dir.parent();
    }
    None
}

fn discover_bundle_plugins(
    profile_dir: &Path,
    profile_name: &str,
    kernel: &str,
    plugins: &mut Vec<PluginItem>,
) {
    let mut seen: HashSet<String> = plugins
        .iter()
        .map(|p| p.package_directory.to_lowercase())
        .collect();
    let mut queue: VecDeque<(PathBuf, String, String)> = plugins
        .iter()
        .filter(|p| !p.is_local && !p.is_core)
        .map(|p| {
            (
                PathBuf::from(&p.package_directory),
                p.name.clone(),
                p.source_issue.clone(),
            )
        })
        .collect();

    while let Some((dir, owner, owner_issue)) = queue.pop_front() {
        let manifest_path = dir.join("package.json");
        let Ok(raw) = fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(root) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if root.get("dsh").and_then(|d| d.get("bundle")).is_none() {
            continue;
        }
        let Some(deps) = root.get("dependencies").and_then(|d| d.as_object()) else {
            continue;
        };
        for (dep_name, dep_spec_val) in deps {
            if dep_name.starts_with("@deepseek-ai/") {
                continue;
            }
            let Some(dep_spec) = dep_spec_val.as_str() else {
                continue;
            };
            let Some(child_dir) = find_package(&dir, dep_name) else {
                continue;
            };
            let child_key = child_dir.to_string_lossy().to_lowercase();
            if !seen.insert(child_key) {
                continue;
            }
            let Ok(child_raw) = fs::read_to_string(child_dir.join("package.json")) else {
                continue;
            };
            let Ok(child_json) = serde_json::from_str::<Value>(&child_raw) else {
                continue;
            };
            if child_json.get("dsh").and_then(|d| d.as_object()).is_none() {
                continue;
            }
            let installed = child_json
                .get("version")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let mut item = PluginItem {
                name: dep_name.clone(),
                spec: dep_spec.to_string(),
                installed,
                profile: profile_name.to_string(),
                profile_dir: profile_dir.to_string_lossy().into_owned(),
                package_directory: child_dir.to_string_lossy().into_owned(),
                owner_name: owner.clone(),
                resolved_source: format!("由 {owner} 解析"),
                installed_commit: String::new(),
                source_issue: owner_issue.clone(),
                latest: "未检查".to_string(),
                detail: String::new(),
                target_version: String::new(),
                target_commit: String::new(),
                check_error: String::new(),
                remote_identity_verified: false,
                kernel_version: kernel.to_string(),
                target_kernel_range: String::new(),
                target_kernel_satisfied: None,
                latest_kernel_range: String::new(),
                latest_kernel_satisfied: None,
                checked_at: None,
                is_indirect: true,
                is_local: false,
                is_git: false,
                is_core: false,
                is_pinned: false,
                has_update: false,
                can_update: false,
                can_advance: false,
                can_select: false,
                declaration_restricted: false,
                kernel_blocked: false,
                is_exempt: false,
                source_label: String::new(),
                policy: String::new(),
                status_label: String::new(),
                advance_declaration: String::new(),
                description: String::new(),
            };
            item.recompute();
            plugins.push(item);
            queue.push_back((child_dir, owner.clone(), owner_issue.clone()));
        }
    }
}

/// 从 registry 元数据提取 DSH 内核要求（规则同内核：顶层 engines.dsh 优先，否则核对全部 @deepseek-ai/dsh* peer；
/// 并把 dsh.engines.dsh 一并作为作者声明核对）。
pub fn parse_kernel_requirements(root: &Value) -> Vec<KernelRequirement> {
    let mut reqs = Vec::new();
    let Some(obj) = root.as_object() else {
        return reqs;
    };
    let engine = obj
        .get("engines")
        .and_then(|e| e.get("dsh"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if !engine.is_empty() {
        reqs.push(KernelRequirement {
            source: "engines.dsh".to_string(),
            range: engine.to_string(),
        });
    } else if let Some(peers) = obj.get("peerDependencies").and_then(|v| v.as_object()) {
        for (peer, val) in peers {
            if peer.starts_with("@deepseek-ai/dsh") {
                if let Some(s) = val.as_str() {
                    if !s.trim().is_empty() {
                        reqs.push(KernelRequirement {
                            source: peer.clone(),
                            range: s.trim().to_string(),
                        });
                    }
                }
            }
        }
    }
    if let Some(decl) = obj
        .get("dsh")
        .and_then(|d| d.get("engines"))
        .and_then(|e| e.get("dsh"))
        .and_then(|v| v.as_str())
    {
        let trimmed = decl.trim();
        if !trimmed.is_empty() && !reqs.iter().any(|r| r.range == trimmed) {
            reqs.push(KernelRequirement {
                source: "dsh.engines.dsh".to_string(),
                range: trimmed.to_string(),
            });
        }
    }
    reqs
}

pub fn describe_kernel_requirements(reqs: &[KernelRequirement]) -> String {
    if reqs.is_empty() {
        return String::new();
    }
    let unique: HashSet<&str> = reqs.iter().map(|r| r.range.as_str()).collect();
    if unique.len() == 1 && reqs.len() > 1 {
        return format!("{}（{} 项依赖）", reqs[0].range, reqs.len());
    }
    reqs.iter()
        .map(|r| {
            if matches!(r.source.as_str(), "engines.dsh" | "dsh.engines.dsh" | "@deepseek-ai/dsh") {
                r.range.clone()
            } else {
                format!("{} {}", r.source, r.range)
            }
        })
        .collect::<Vec<_>>()
        .join("、")
}

pub fn evaluate_kernel_requirements(kernel: &str, reqs: &[KernelRequirement]) -> Option<bool> {
    if reqs.is_empty() {
        return None;
    }
    let mut unknown = false;
    for r in reqs {
        match semver_dsh::satisfies_range(kernel, &r.range) {
            Some(false) => return Some(false),
            None => unknown = true,
            Some(true) => {}
        }
    }
    if unknown { None } else { Some(true) }
}

pub fn evaluate_kernel_requirement_with_exempt(
    kernel: &str,
    reqs: &[KernelRequirement],
    profile_dir: &Path,
    name: &str,
    version: &str,
) -> Option<bool> {
    let sat = evaluate_kernel_requirements(kernel, reqs);
    if sat == Some(false) && is_kernel_exempt(profile_dir, name, version, kernel) {
        Some(true)
    } else {
        sat
    }
}

pub fn compatibility_path(profile_dir: &Path) -> PathBuf {
    profile_dir.join("compatibility.json")
}

pub fn read_compatibility_map(profile_dir: &Path) -> Map<String, Value> {
    let path = compatibility_path(profile_dir);
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub fn is_kernel_exempt(profile_dir: &Path, name: &str, version: &str, kernel: &str) -> bool {
    let map = read_compatibility_map(profile_dir);
    let key = format!("{name}@{version}");
    map.get(&key)
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().any(|item| item.as_str() == Some(kernel)))
        .unwrap_or(false)
}

pub fn list_exemptions(cfg: &AppConfig) -> Vec<ExemptionEntry> {
    let web_kernel = local_dsh_version(cfg).unwrap_or_default();
    let desk_kernel = crate::desktop::status(cfg).version;
    let mut out = Vec::new();
    for (profile_name, dir, cur_kernel) in [
        ("web", cfg.web_profile_dir(), web_kernel),
        ("desktop", cfg.desktop_profile_dir(), desk_kernel),
    ] {
        let map = read_compatibility_map(&dir);
        for (key, val) in map {
            let runtimes: Vec<String> = val
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let covers = !cur_kernel.is_empty() && runtimes.iter().any(|r| r == &cur_kernel);
            out.push(ExemptionEntry {
                profile: profile_name.to_string(),
                package_key: key,
                runtimes,
                covers_current_kernel: covers,
            });
        }
    }
    out.sort_by(|a, b| a.profile.cmp(&b.profile).then(a.package_key.cmp(&b.package_key)));
    out
}

pub fn add_exemption(profile_dir: &Path, package_key: &str, kernel_version: &str) -> Result<String, String> {
    let mut map = read_compatibility_map(profile_dir);
    let entry = map
        .entry(package_key.to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    let arr = entry
        .as_array_mut()
        .ok_or_else(|| "compatibility.json 条目格式无效".to_string())?;
    if !arr.iter().any(|v| v.as_str() == Some(kernel_version)) {
        arr.push(Value::String(kernel_version.to_string()));
    }
    let json = serde_json::to_string_pretty(&Value::Object(map)).map_err(|e| e.to_string())?;
    atomic_write(&compatibility_path(profile_dir), &format!("{json}\n"))?;
    Ok(format!("已豁免 {package_key} 适配内核 {kernel_version}"))
}

pub fn remove_exemption(profile_dir: &Path, package_key: &str, kernel_version: Option<&str>) -> Result<String, String> {
    let mut map = read_compatibility_map(profile_dir);
    if !map.contains_key(package_key) {
        return Err(format!("未找到豁免项：{package_key}"));
    }
    match kernel_version {
        Some(ver) => {
            if let Some(arr) = map.get_mut(package_key).and_then(|v| v.as_array_mut()) {
                arr.retain(|v| v.as_str() != Some(ver));
                if arr.is_empty() {
                    map.remove(package_key);
                }
            }
        }
        None => {
            map.remove(package_key);
        }
    }
    let json = serde_json::to_string_pretty(&Value::Object(map)).map_err(|e| e.to_string())?;
    atomic_write(&compatibility_path(profile_dir), &format!("{json}\n"))?;
    Ok(format!("已移除豁免：{package_key}"))
}

/// 一键把 profile 中所有已豁免插件续期到指定内核版本（解决每升一个 RC 手动改 compatibility.json 的痛点）。
pub fn renew_all_exemptions(profile_dir: &Path, target_kernel: &str) -> Result<(usize, String), String> {
    if !semver_dsh::is_exact_version(target_kernel) {
        return Err(format!("目标内核版本无效：{target_kernel}"));
    }
    let mut map = read_compatibility_map(profile_dir);
    let mut renewed = 0usize;
    for (_key, val) in map.iter_mut() {
        if let Some(arr) = val.as_array_mut() {
            if !arr.iter().any(|v| v.as_str() == Some(target_kernel)) {
                arr.push(Value::String(target_kernel.to_string()));
                renewed += 1;
            }
        }
    }
    if renewed == 0 {
        return Ok((0, format!("所有豁免项已覆盖 {target_kernel}")));
    }
    let json = serde_json::to_string_pretty(&Value::Object(map)).map_err(|e| e.to_string())?;
    atomic_write(&compatibility_path(profile_dir), &format!("{json}\n"))?;
    Ok((renewed, format!("已将 {renewed} 个豁免项续期至 {target_kernel}")))
}

/// 检测必须与内核同版的官方包（如 `@deepseek-ai/dsh-client-ui-sidechat`）。
pub fn kernel_locked_official_packages(profile_dir: &Path, kernel: &str) -> Vec<(String, String)> {
    let mut pending = Vec::new();
    let Ok(raw) = fs::read_to_string(profile_dir.join("package.json")) else {
        return pending;
    };
    let Ok(manifest) = serde_json::from_str::<Value>(&raw) else {
        return pending;
    };
    let Some(deps) = manifest.get("dependencies").and_then(|v| v.as_object()) else {
        return pending;
    };
    for name in deps.keys() {
        if !name.starts_with("@deepseek-ai/dsh-") {
            continue;
        }
        let mut pkg_json = profile_dir.join("node_modules");
        for seg in name.split('/') {
            pkg_json = pkg_json.join(seg);
        }
        pkg_json = pkg_json.join("package.json");
        let Ok(praw) = fs::read_to_string(pkg_json) else {
            continue;
        };
        let Ok(pdoc) = serde_json::from_str::<Value>(&praw) else {
            continue;
        };
        let reqs = parse_kernel_requirements(&pdoc);
        if evaluate_kernel_requirements(kernel, &reqs) == Some(false) {
            let ver = pdoc
                .get("version")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            pending.push((name.clone(), ver));
        }
    }
    pending
}

pub async fn follow_kernel_locked_official_packages(
    profile_dir: &Path,
    kernel: &str,
    on_progress: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Result<String, String> {
    if kernel.trim().is_empty() {
        return Ok(String::new());
    }
    let mut targets = Vec::new();
    let mut notes = Vec::new();
    for (name, installed) in kernel_locked_official_packages(profile_dir, kernel) {
        let spec = CommandSpec::package_manager(
            "npm",
            vec![
                "view".to_string(),
                format!("{name}@{kernel}"),
                "version".to_string(),
                "--json".to_string(),
            ],
            profile_dir,
        )?;
        let res = run_command(&spec, Duration::from_secs(30), None).await;
        if res.ok() {
            targets.push(format!("{name}@{kernel}"));
        } else {
            notes.push(format!(
                "{name} {installed} 不满足内核 {kernel}，但 npm 上没有 {name}@{kernel}，暂时保留"
            ));
        }
    }
    if targets.is_empty() {
        return Ok(notes.join("；"));
    }
    let mut args = vec!["add".to_string(), "--save-exact".to_string()];
    args.extend(targets.clone());
    let spec = CommandSpec::package_manager("pnpm", args.clone(), profile_dir)?;
    let res = run_command(&spec, Duration::from_secs(600), on_progress).await;
    if !res.ok() {
        return Err(describe_failure(
            &format!("官方包跟随内核升级 {}", targets.join(", ")),
            &format!("pnpm {}", args.join(" ")),
            &res,
        ));
    }
    let mut msg = format!("已跟随内核升级：{}", targets.join("、"));
    if !notes.is_empty() {
        msg.push_str(&format!("；{}", notes.join("；")));
    }
    Ok(msg)
}

pub async fn query_kernel_requirements(
    name: &str,
    version: &str,
    directory: &Path,
) -> Vec<KernelRequirement> {
    let Ok(spec) = CommandSpec::package_manager(
        "npm",
        vec![
            "view".to_string(),
            format!("{name}@{version}"),
            "engines".to_string(),
            "peerDependencies".to_string(),
            "dsh".to_string(),
            "--json".to_string(),
        ],
        directory,
    ) else {
        return Vec::new();
    };
    let res = run_command(&spec, Duration::from_secs(30), None).await;
    if !res.ok() || res.stdout.trim().is_empty() {
        return Vec::new();
    }
    serde_json::from_str::<Value>(&res.stdout)
        .map(|doc| parse_kernel_requirements(&doc))
        .unwrap_or_default()
}

pub async fn query_npm_version(name: &str, spec: &str, directory: &Path) -> Result<String, String> {
    let (pkg, target_spec) = semver_dsh::npm_reference(name, spec)?;
    let cmd = CommandSpec::package_manager(
        "npm",
        vec![
            "view".to_string(),
            format!("{pkg}@{target_spec}"),
            "version".to_string(),
            "--json".to_string(),
        ],
        directory,
    )?;
    let res = run_command(&cmd, Duration::from_secs(35), None).await;
    if !res.ok() {
        return Err(describe_failure(
            &format!("npm 版本查询 {pkg}@{target_spec}"),
            &format!("npm view {pkg}@{target_spec} version --json"),
            &res,
        ));
    }
    let doc: Value = serde_json::from_str(&res.stdout).map_err(|e| {
        format!(
            "registry 返回无效 JSON ({pkg}@{target_spec})：{e}\n{}",
            brief(&res.stdout, 400)
        )
    })?;
    let candidates: Vec<String> = match doc {
        Value::Array(arr) => arr
            .into_iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect(),
        Value::String(s) => vec![s],
        _ => Vec::new(),
    };
    let mut best = String::new();
    for c in candidates {
        if semver_dsh::is_exact_version(&c)
            && (best.is_empty() || semver_dsh::is_newer(&c, &best))
        {
            best = c;
        }
    }
    if best.is_empty() {
        Err(format!("registry 未返回有效版本：{pkg}@{target_spec}"))
    } else {
        Ok(best)
    }
}

pub async fn query_remote_dsh_versions(cfg: &AppConfig) -> Result<(String, String, String), String> {
    let cmd = CommandSpec::package_manager(
        "npm",
        vec![
            "view".to_string(),
            "@deepseek-ai/dsh".to_string(),
            "dist-tags".to_string(),
            "--json".to_string(),
        ],
        &cfg.dsh_app_dir,
    )?;
    let res = run_command(&cmd, Duration::from_secs(40), None).await;
    if !res.ok() {
        return Err(describe_failure(
            "查询 DSH 内核远端通道",
            "npm view @deepseek-ai/dsh dist-tags --json",
            &res,
        ));
    }
    let doc: Value = serde_json::from_str(&res.stdout).map_err(|e| e.to_string())?;
    let tag = |k: &str| {
        doc.get(k)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    Ok((tag("latest"), tag("next"), tag("alpha")))
}

#[derive(Debug, Clone)]
pub struct GitRef {
    pub url: String,
    pub reference: String,
    pub base_spec: String,
}

pub fn parse_git_reference(spec: &str) -> Result<GitRef, String> {
    let (source, reference) = match spec.split_once('#') {
        Some((s, r)) => (s, if r.is_empty() { "HEAD" } else { r }),
        None => (spec, "HEAD"),
    };
    let lower = source.to_ascii_lowercase();
    let url = if lower.starts_with("github:") {
        let repo = &source[7..];
        static REPO_RE: OnceLock<Regex> = OnceLock::new();
        if !REPO_RE
            .get_or_init(|| Regex::new(r"^[\w.-]+/[\w.-]+$").unwrap())
            .is_match(repo)
        {
            return Err("GitHub 仓库格式无效。".to_string());
        }
        format!(
            "https://github.com/{}{}",
            repo.trim_end_matches('/'),
            if repo.ends_with(".git") { "" } else { ".git" }
        )
    } else {
        let cleaned = if lower.starts_with("git+") {
            &source[4..]
        } else {
            source
        };
        if !cleaned.starts_with("https://") && !cleaned.starts_with("ssh://") {
            return Err("暂不支持此 Git 来源，请使用 github:owner/repo 或 git+https / git+ssh。".to_string());
        }
        cleaned.to_string()
    };
    if reference.to_ascii_lowercase().starts_with("semver:") {
        return Err("Git semver ref 需要明确指定 tag 后更新。".to_string());
    }
    Ok(GitRef {
        url,
        reference: reference.to_string(),
        base_spec: source.to_string(),
    })
}

pub fn parse_git_refs(output: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in output.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() == 2 && parts[0].len() == 40 && parts[0].chars().all(|c| c.is_ascii_hexdigit())
        {
            map.insert(parts[1].to_string(), parts[0].to_ascii_lowercase());
        }
    }
    map
}

pub fn resolve_git_commit(src: &GitRef, refs: &HashMap<String, String>) -> Result<String, String> {
    if (7..=40).contains(&src.reference.len()) && src.reference.chars().all(|c| c.is_ascii_hexdigit())
    {
        return Ok(src.reference.to_ascii_lowercase());
    }
    let candidates = if src.reference == "HEAD" {
        vec!["HEAD".to_string()]
    } else {
        vec![
            format!("refs/heads/{}", src.reference),
            format!("refs/tags/{}^{{}}", src.reference),
            format!("refs/tags/{}", src.reference),
        ]
    };
    for name in candidates {
        if let Some(sha) = refs.get(&name) {
            return Ok(sha.clone());
        }
    }
    Err(format!("远端不存在指定分支或 tag：{}", src.reference))
}

pub async fn query_git_refs(
    src: &GitRef,
    directory: &Path,
    tags: bool,
) -> Result<HashMap<String, String>, String> {
    let mut args = vec!["ls-remote".to_string()];
    if tags {
        args.push("--tags".to_string());
    }
    args.push(src.url.clone());
    if !tags {
        if src.reference == "HEAD" {
            args.push("HEAD".to_string());
        } else {
            args.push(format!("refs/heads/{}", src.reference));
            args.push(format!("refs/tags/{}", src.reference));
            args.push(format!("refs/tags/{}^{{}}", src.reference));
        }
    }
    let mut cmd = CommandSpec::new(crate::command::git_executable(), args, directory);
    cmd.env.insert("GIT_TERMINAL_PROMPT".to_string(), "0".to_string());
    let res = run_command(&cmd, Duration::from_secs(30), None).await;
    if !res.ok() {
        return Err(describe_failure(
            &format!("Git 引用查询 {}#{}", src.url, src.reference),
            "git ls-remote",
            &res,
        ));
    }
    Ok(parse_git_refs(&res.stdout))
}

fn normalize_repo(value: &str) -> String {
    let mut u = value.trim().to_ascii_lowercase();
    if let Some(rest) = u.strip_prefix("git+") {
        u = rest.to_string();
    }
    if let Some(rest) = u.strip_prefix("github:") {
        u = format!("https://github.com/{rest}");
    }
    let trimmed = u.trim_end_matches('/');
    trimmed.strip_suffix(".git").unwrap_or(trimmed).to_string()
}

fn repo_url(val: &Value) -> String {
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    val.get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

async fn verify_remote_identity(plugin: &PluginItem) -> (bool, String) {
    let manifest_path = Path::new(&plugin.package_directory).join("package.json");
    let Ok(raw) = fs::read_to_string(&manifest_path) else {
        return (false, format!("本地 package.json 不存在：{}", manifest_path.display()));
    };
    let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
        return (false, "本地 package.json 无法解析".to_string());
    };
    let local_repo = doc.get("repository").map(repo_url).unwrap_or_default();
    if local_repo.trim().is_empty() {
        return (false, "本地包未声明 repository。".to_string());
    }
    let Ok((pkg_name, _)) = semver_dsh::npm_reference(&plugin.name, &plugin.spec) else {
        return (false, "包名解析失败".to_string());
    };
    let Ok(cmd) = CommandSpec::package_manager(
        "npm",
        vec![
            "view".to_string(),
            pkg_name.clone(),
            "repository".to_string(),
            "--json".to_string(),
        ],
        &plugin.profile_dir,
    ) else {
        return (false, "未找到 npm".to_string());
    };
    let res = run_command(&cmd, Duration::from_secs(30), None).await;
    if !res.ok() {
        return (false, brief(&res.output, 300));
    }
    let remote_repo = serde_json::from_str::<Value>(&res.stdout)
        .map(|v| repo_url(&v))
        .unwrap_or_default();
    let matches = !remote_repo.is_empty()
        && normalize_repo(&local_repo) == normalize_repo(&remote_repo);
    (
        matches,
        format!(
            "本地 repository：{local_repo}\nnpm repository：{}",
            if remote_repo.is_empty() {
                "未声明"
            } else {
                &remote_repo
            }
        ),
    )
}

pub async fn check_plugins(
    cfg: &AppConfig,
    plugins: &mut [PluginItem],
) -> PluginCheckSummary {
    check_plugins_with_progress(cfg, plugins, None).await
}

pub async fn check_plugins_with_progress(
    cfg: &AppConfig,
    plugins: &mut [PluginItem],
    on_progress: Option<&(dyn Fn(usize, usize, &str) + Send + Sync)>,
) -> PluginCheckSummary {
    let kernel = local_dsh_version(cfg).unwrap_or_default();
    let total = plugins.len();
    let mut done = 0usize;

    // 分批并发 6 个检查，显著加快刷新速度同时控制 registry 压力
    let mut chunk_start = 0usize;
    while chunk_start < total {
        let chunk_end = (chunk_start + 6).min(total);
        let batch_items: Vec<PluginItem> = plugins[chunk_start..chunk_end].to_vec();
        let futs = batch_items.into_iter().map(|mut p| {
            let k = kernel.clone();
            async move {
                check_single_plugin(&mut p, &k).await;
                p
            }
        });
        let results = futures_util::future::join_all(futs).await;
        for (offset, updated) in results.into_iter().enumerate() {
            let name = updated.name.clone();
            plugins[chunk_start + offset] = updated;
            done += 1;
            if let Some(cb) = on_progress {
                cb(done, total, &name);
            }
        }
        chunk_start = chunk_end;
    }

    PluginCheckSummary {
        count: plugins.len(),
        failed: plugins.iter().filter(|p| !p.check_error.is_empty()).count(),
        updates: plugins
            .iter()
            .filter(|p| p.has_update && (p.can_update || p.can_advance || p.is_indirect))
            .count(),
        source_issues: plugins.iter().filter(|p| !p.source_issue.is_empty()).count(),
    }
}

async fn check_single_plugin(plugin: &mut PluginItem, kernel: &str) {
    plugin.check_error.clear();
    plugin.target_version.clear();
    plugin.target_commit.clear();
    plugin.latest = "未检查".to_string();
    plugin.kernel_version = kernel.to_string();
    plugin.target_kernel_range.clear();
    plugin.latest_kernel_range.clear();
    plugin.target_kernel_satisfied = None;
    plugin.latest_kernel_satisfied = None;

    let profile_dir = PathBuf::from(&plugin.profile_dir);
    let outcome: Result<(), String> = async {
        if plugin.is_core {
            plugin.detail = plugin.policy.clone();
            return Ok(());
        }
        if plugin.is_git {
            let src = parse_git_reference(&plugin.spec)?;
            if semver_dsh::spec_updatable(&plugin.spec) {
                let refs = query_git_refs(&src, &profile_dir, false).await?;
                let commit = resolve_git_commit(&src, &refs)?;
                plugin.latest = format!("{}@{}", src.reference, &commit[..8.min(commit.len())]);
                plugin.detail = if lockfiles::same_commit(&commit, &plugin.installed_commit) {
                    "当前提交已同步".to_string()
                } else {
                    "目标提交待更新".to_string()
                };
                plugin.target_commit = commit;
            } else {
                let refs = query_git_refs(&src, &profile_dir, true).await?;
                let mut best = plugin.installed.clone();
                for k in refs.keys() {
                    if let Some(tag) = k.strip_prefix("refs/tags/") {
                        if tag.ends_with("^{}") {
                            continue;
                        }
                        if semver_dsh::is_exact_version(tag.trim_start_matches(['v', 'V']))
                            && semver_dsh::is_newer(tag, &best)
                        {
                            best = tag.to_string();
                        }
                    }
                }
                plugin.latest = best.clone();
                plugin.detail = if semver_dsh::is_newer(&best, &plugin.installed) {
                    "有新版（固定 ref）".to_string()
                } else {
                    "固定 ref；未发现新版本".to_string()
                };
            }
            return Ok(());
        }

        let (pkg_name, ref_spec) = semver_dsh::npm_reference(&plugin.name, &plugin.spec)?;
        match query_npm_version(&pkg_name, "latest", &profile_dir).await {
            Ok(v) => plugin.latest = v,
            Err(e) if plugin.is_local => {
                plugin.latest = "npm 未发布".to_string();
                plugin.detail = format!("本地链接；继续由源码维护。\n{}", brief(&e, 240));
                return Ok(());
            }
            Err(e) => return Err(e),
        }

        if plugin.is_local {
            let (ok, detail) = verify_remote_identity(plugin).await;
            plugin.remote_identity_verified = ok;
            plugin.detail = if ok {
                if semver_dsh::is_newer(&plugin.latest, &plugin.installed) {
                    "本地链接；远端身份一致，可切换发布版".to_string()
                } else {
                    "本地链接；远端无更新".to_string()
                }
            } else {
                format!("本地链接；npm 同名包身份不一致。\n{detail}")
            };
            return Ok(());
        }

        plugin.target_version = if ref_spec == "latest" {
            plugin.latest.clone()
        } else {
            query_npm_version(&plugin.name, &plugin.spec, &profile_dir).await?
        };

        if !plugin.is_core
            && !plugin.is_indirect
            && semver_dsh::is_exact_version(&plugin.target_version)
            && plugin.target_version != plugin.installed
        {
            let reqs = query_kernel_requirements(&pkg_name, &plugin.target_version, &profile_dir).await;
            plugin.target_kernel_range = describe_kernel_requirements(&reqs);
            plugin.target_kernel_satisfied = evaluate_kernel_requirement_with_exempt(
                kernel,
                &reqs,
                &profile_dir,
                &pkg_name,
                &plugin.target_version,
            );
        }
        if !plugin.is_core
            && !plugin.is_indirect
            && semver_dsh::is_exact_version(&plugin.latest)
            && plugin.latest != plugin.installed
            && plugin.latest != plugin.target_version
        {
            let reqs = query_kernel_requirements(&pkg_name, &plugin.latest, &profile_dir).await;
            plugin.latest_kernel_range = describe_kernel_requirements(&reqs);
            plugin.latest_kernel_satisfied = evaluate_kernel_requirement_with_exempt(
                kernel,
                &reqs,
                &profile_dir,
                &pkg_name,
                &plugin.latest,
            );
        }

        plugin.detail = if semver_dsh::is_newer(&plugin.target_version, &plugin.installed) {
            if plugin.is_indirect {
                "有新版；由入口维护".to_string()
            } else if plugin.target_kernel_satisfied == Some(false) {
                format!("声明内可更新；需内核 {}", plugin.target_kernel_range)
            } else {
                "声明内可更新".to_string()
            }
        } else if semver_dsh::is_newer(&plugin.latest, &plugin.installed) {
            if plugin.is_pinned {
                format!("有新版（固定 {}）", plugin.spec)
            } else {
                format!("有新版（{} 范围外）", plugin.spec)
            }
        } else if plugin.latest == plugin.installed {
            "当前已是最新".to_string()
        } else {
            "当前版本高于 latest".to_string()
        };

        Ok(())
    }
    .await;

    if let Err(e) = outcome {
        plugin.latest = "检查失败".to_string();
        plugin.target_version.clear();
        plugin.target_commit.clear();
        plugin.check_error = redact(&e);
        plugin.detail = "检查失败，可重试".to_string();
    }
    plugin.is_exempt = !kernel.is_empty()
        && is_kernel_exempt(&profile_dir, &plugin.name, &plugin.installed, kernel);
    plugin.checked_at = Some(Utc::now().format("%m-%d %H:%M:%S").to_string());
    plugin.recompute();
}

/// 生成 Web / Desktop 社区插件版本对照表。
pub fn compare_web_and_desktop(cfg: &AppConfig) -> Vec<ProfileComparisonRow> {
    let profiles = list_profiles(cfg);
    let web = profiles.iter().find(|p| p.name == "web");
    let desk = profiles.iter().find(|p| p.name == "desktop");
    let mut names: Vec<String> = Vec::new();
    let mut web_map: HashMap<String, &PluginItem> = HashMap::new();
    let mut desk_map: HashMap<String, &PluginItem> = HashMap::new();

    if let Some(w) = web {
        for p in w.plugins.iter().filter(|p| !p.is_indirect) {
            web_map.insert(p.name.clone(), p);
            if !names.contains(&p.name) {
                names.push(p.name.clone());
            }
        }
    }
    if let Some(d) = desk {
        for p in d.plugins.iter().filter(|p| !p.is_indirect) {
            desk_map.insert(p.name.clone(), p);
            if !names.contains(&p.name) {
                names.push(p.name.clone());
            }
        }
    }
    names.sort();

    names
        .into_iter()
        .map(|name| {
            let w = web_map.get(&name);
            let d = desk_map.get(&name);
            let wv = w.map(|p| p.installed.clone()).unwrap_or_default();
            let dv = d.map(|p| p.installed.clone()).unwrap_or_default();
            let ws = w.map(|p| p.spec.clone()).unwrap_or_default();
            let ds = d.map(|p| p.spec.clone()).unwrap_or_default();
            let (state, diff) = if w.is_some() && d.is_none() {
                ("仅 Web", true)
            } else if w.is_none() && d.is_some() {
                ("仅桌面", true)
            } else if wv == dv && !wv.is_empty() {
                ("一致", false)
            } else if semver_dsh::is_newer(&wv, &dv) {
                ("Web 较新", true)
            } else if semver_dsh::is_newer(&dv, &wv) {
                ("桌面较新", true)
            } else {
                ("不同", true)
            };
            ProfileComparisonRow {
                detail: format!("Web 声明：{ws}\n桌面声明：{ds}"),
                name,
                web_version: if wv.is_empty() { "—".to_string() } else { wv },
                desktop_version: if dv.is_empty() { "—".to_string() } else { dv },
                web_spec: ws,
                desktop_spec: ds,
                state: state.to_string(),
                diff,
            }
        })
        .collect()
}

pub fn desktop_missing_deps(cfg: &AppConfig) -> Vec<String> {
    list_profiles(cfg)
        .into_iter()
        .find(|p| p.name == "desktop")
        .map(|desk| {
            desk.plugins
                .into_iter()
                .filter(|p| !p.is_indirect && p.installed.is_empty())
                .map(|p| p.name)
                .collect()
        })
        .unwrap_or_default()
}

/// 内部助手：运行 pnpm 命令（便于 maintenance 与测试复用）。
pub async fn run_pnpm(dir: &Path, args: Vec<String>, timeout_mins: u64, on_line: Option<&(dyn Fn(&str) + Send + Sync)>) -> Result<CommandResult, String> {
    let spec = CommandSpec::package_manager("pnpm", args, dir)?;
    Ok(run_command(&spec, Duration::from_secs(timeout_mins.max(1) * 60), on_line).await)
}
