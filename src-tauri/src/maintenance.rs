use crate::command::{describe_failure, redact, run_command, CommandSpec};
use crate::config::{atomic_write, AppConfig};
use crate::desktop;
use crate::lockfiles::{self, PluginLock};
use crate::plugins::{self, PluginItem};
use crate::process_win;
use crate::runtime;
use crate::semver_dsh;
use crate::yaml_patch;
use chrono::Utc;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::Duration;

const TRACKED_FILES: &[&str] = &[
    "package.json",
    "pnpm-lock.yaml",
    "package-lock.json",
    "cordis.patch.yml",
    "pnpm-workspace.yaml",
    ".npmrc",
];

const DESKTOP_IGNORED_DEPS: &[&str] = &["electron", "playwright-core"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceBackup {
    pub path: String,
    pub directory: String,
    pub label: String,
    pub created: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceRecord {
    pub id: String,
    pub label: String,
    pub created: String,
    pub completed: Option<String>,
    pub owner_pid: u32,
    pub stage: String,
    pub outcome: String,
    pub message: String,
    pub worker_pid: u32,
    pub backups: Vec<MaintenanceBackup>,
    #[serde(default)]
    pub needs_recovery: bool,
}

impl MaintenanceRecord {
    pub fn refresh_recovery_flag(&mut self) {
        let alive = self.owner_pid > 0 && process_win::is_pid_alive(self.owner_pid);
        self.needs_recovery = !self.backups.is_empty()
            && (self.outcome == "恢复未完成"
                || (self.completed.is_none() && !alive && self.outcome != "已失效"));
    }
}

pub fn create_backup(cfg: &AppConfig, dir: &Path, label: &str) -> Result<MaintenanceBackup, String> {
    let stamp = Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let dest = cfg.backup_root().join(format!("{stamp}-{short_id}"));
    fs::create_dir_all(&dest).map_err(|e| format!("创建备份目录失败：{e}"))?;
    let mut files = Vec::new();
    for file_name in TRACKED_FILES {
        let src = dir.join(file_name);
        if src.is_file() {
            fs::copy(&src, dest.join(file_name))
                .map_err(|e| format!("备份 {file_name} 失败：{e}"))?;
            files.push((*file_name).to_string());
        }
    }
    let backup = MaintenanceBackup {
        path: dest.to_string_lossy().into_owned(),
        directory: dir.to_string_lossy().into_owned(),
        label: label.to_string(),
        created: Utc::now().to_rfc3339(),
        files,
    };
    let json = serde_json::to_string_pretty(&backup).map_err(|e| e.to_string())?;
    atomic_write(&dest.join("backup.json"), &json)?;
    Ok(backup)
}

pub fn list_backups(cfg: &AppConfig) -> Vec<MaintenanceBackup> {
    let root = cfg.backup_root();
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut list = Vec::new();
    for entry in entries.flatten() {
        let folder = entry.path();
        if !folder.is_dir() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(folder.join("backup.json")) else {
            continue;
        };
        if let Ok(mut b) = serde_json::from_str::<MaintenanceBackup>(&raw) {
            b.path = folder.to_string_lossy().into_owned();
            list.push(b);
        }
    }
    list.sort_by(|a, b| b.created.cmp(&a.created));
    list
}

fn save_record(cfg: &AppConfig, record: &MaintenanceRecord) -> Result<(), String> {
    let root = cfg.history_root();
    fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let mut sanitized = record.clone();
    sanitized.message = redact(&sanitized.message);
    let json = serde_json::to_string_pretty(&sanitized).map_err(|e| e.to_string())?;
    atomic_write(&root.join(format!("{}.json", sanitized.id)), &json)
}

pub fn list_history(cfg: &AppConfig) -> Vec<MaintenanceRecord> {
    let root = cfg.history_root();
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut list = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&path) {
            // 兼容旧版 C# PascalCase 字段名与新版 snake_case
            if let Ok(mut rec) = parse_history_record(&raw) {
                rec.refresh_recovery_flag();
                list.push(rec);
            }
        }
    }
    list.sort_by(|a, b| b.created.cmp(&a.created));
    list
}

fn parse_history_record(raw: &str) -> Result<MaintenanceRecord, String> {
    if let Ok(r) = serde_json::from_str::<MaintenanceRecord>(raw) {
        return Ok(r);
    }
    // 兼容旧版 C# 维护记录格式
    let v: Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    let gs = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let backups = v
        .get("Backups")
        .and_then(|b| b.as_array())
        .map(|arr| {
            arr.iter()
                .map(|item| MaintenanceBackup {
                    path: item.get("Path").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    directory: item.get("Directory").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    label: item.get("Label").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    created: item.get("Created").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    files: item
                        .get("Files")
                        .and_then(|x| x.as_array())
                        .map(|fs| {
                            fs.iter()
                                .filter_map(|f| f.as_str().map(|s| s.to_string()))
                                .collect()
                        })
                        .unwrap_or_default(),
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(MaintenanceRecord {
        id: gs("Id"),
        label: gs("Label"),
        created: gs("Created"),
        completed: v.get("Completed").and_then(|x| x.as_str()).map(|s| s.to_string()),
        owner_pid: v.get("OwnerPid").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
        stage: gs("Stage"),
        outcome: gs("Outcome"),
        message: gs("Message"),
        worker_pid: v.get("WorkerPid").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
        backups,
        needs_recovery: false,
    })
}

/// 解锁卡死维护记录：将其标记为“已失效”，不回滚当前依赖，备份目录完好保留。
pub fn dismiss_recovery(cfg: &AppConfig, record_id: &str) -> Result<String, String> {
    let mut records = list_history(cfg);
    let rec = records
        .iter_mut()
        .find(|r| r.id == record_id)
        .ok_or_else(|| format!("未找到维护记录：{record_id}"))?;
    if !rec.needs_recovery {
        return Err("该维护记录当前不处于待恢复状态。".to_string());
    }
    rec.outcome = "已失效".to_string();
    rec.stage = "用户已放弃恢复".to_string();
    rec.completed = Some(Utc::now().to_rfc3339());
    rec.message = format!(
        "{}\n[已由用户标记为已失效，原备份目录已保留]",
        rec.message
    );
    rec.needs_recovery = false;
    save_record(cfg, rec)?;
    Ok(format!("已解锁维护记录：{}（备份目录已保留）", rec.label))
}

fn acquire_lock() -> Result<File, String> {
    let dir = AppConfig::config_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("maintenance.lock");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| format!("打开维护锁失败：{e}"))?;
    file.try_lock_exclusive()
        .map_err(|_| "另一个 dsh++ 进程正在执行维护任务，请稍候。".to_string())?;
    Ok(file)
}

fn affected_profiles(cfg: &AppConfig, directories: &[PathBuf]) -> Vec<String> {
    let profiles_root = cfg.profiles_root();
    let app_norm = cfg.dsh_app_dir.trim_end_matches(['\\', '/']).to_lowercase();
    let mut affected = Vec::new();
    for dir in directories {
        let full = dir.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
        if full == app_norm {
            if !affected.contains(&"web".to_string()) {
                affected.push("web".to_string());
            }
        } else if let Some(parent) = dir.parent() {
            if parent.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase()
                == profiles_root.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase()
            {
                if let Some(name) = dir.file_name().and_then(|s| s.to_str()) {
                    if !affected.contains(&name.to_string()) {
                        affected.push(name.to_string());
                    }
                }
            }
        }
    }
    affected
}

async fn restore_files(cfg: &AppConfig, backup: &MaintenanceBackup) -> Result<(), String> {
    let bdir = PathBuf::from(&backup.path);
    let target_dir = PathBuf::from(&backup.directory);
    for file_name in TRACKED_FILES {
        let dst = target_dir.join(file_name);
        if backup.files.iter().any(|f| f == file_name) {
            fs::copy(bdir.join(file_name), &dst)
                .map_err(|e| format!("还原 {file_name} 失败：{e}"))?;
        } else if dst.exists() {
            let _ = fs::remove_file(&dst);
        }
    }
    let has_pnpm_lock = target_dir.join("pnpm-lock.yaml").is_file();
    let has_npm_lock = target_dir.join("package-lock.json").is_file();
    if has_pnpm_lock {
        let args = vec![
            "install".to_string(),
            "--frozen-lockfile".to_string(),
            "--offline".to_string(),
        ];
        let mut res = plugins::run_pnpm(&target_dir, args, cfg.update_timeout_minutes, None).await?;
        if !res.ok() {
            res = plugins::run_pnpm(
                &target_dir,
                vec!["install".to_string(), "--frozen-lockfile".to_string()],
                cfg.update_timeout_minutes,
                None,
            )
            .await?;
        }
        if !res.ok() {
            return Err(format!("pnpm 依赖恢复失败：{}", redact(&res.output)));
        }
    } else {
        let args = if has_npm_lock {
            vec!["ci".to_string(), "--prefer-offline".to_string()]
        } else {
            vec!["install".to_string(), "--prefer-offline".to_string()]
        };
        let cmd = CommandSpec::package_manager("npm", args, &target_dir)?;
        let res = run_command(&cmd, Duration::from_secs(cfg.update_timeout_minutes * 60), None).await;
        if !res.ok() {
            return Err(format!("npm 依赖恢复失败：{}", redact(&res.output)));
        }
    }
    Ok(())
}

async fn validate_profile(cfg: &AppConfig, profile_name: &str) -> Result<(), String> {
    if profile_name == "desktop" {
        return Ok(());
    }
    let bin = cfg.dsh_bin_js();
    let mut cmd = CommandSpec::new(
        crate::command::node_executable(),
        vec![
            bin.to_string_lossy().into_owned(),
            "--profile".to_string(),
            profile_name.to_string(),
            "--dump-config".to_string(),
        ],
        &cfg.dsh_app_dir,
    );
    cmd.env
        .insert("DSH_HOME".to_string(), cfg.home_base().to_string_lossy().into_owned());
    let res = run_command(&cmd, Duration::from_secs(45), None).await;
    if !res.ok() {
        return Err(format!(
            "组合检查失败：{}",
            redact(&crate::command::brief(&res.output, 1600))
        ));
    }
    Ok(())
}

/// 统一维护事务封装：互斥锁 -> 备份 -> 停受影响宿主 -> 执行变更 -> 校验组合 -> 恢复原运行端（失败则回滚）。
async fn run_maintenance<F, Fut>(
    cfg: &AppConfig,
    directories: Vec<PathBuf>,
    label: &str,
    recovery: bool,
    change: F,
) -> Result<String, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    let lock = acquire_lock()?;
    if !recovery && list_history(cfg).iter().any(|r| r.needs_recovery) {
        return Err(
            "存在未完成的维护任务，请先在「版本与备份」中恢复或「标记已失效」解锁。".to_string(),
        );
    }

    let affected = affected_profiles(cfg, &directories);
    let touches_web = affected.iter().any(|p| p == "web");
    let touches_desktop = affected.iter().any(|p| p == "desktop");

    let mut backups = Vec::new();
    let mut seen_dirs = HashSet::new();
    for d in &directories {
        let key = d.to_string_lossy().to_lowercase();
        if seen_dirs.insert(key) {
            backups.push(create_backup(cfg, d, label)?);
        }
    }

    let mut record = MaintenanceRecord {
        id: uuid::Uuid::new_v4().simple().to_string(),
        label: label.to_string(),
        created: Utc::now().to_rfc3339(),
        completed: None,
        owner_pid: std::process::id(),
        stage: "备份已保存".to_string(),
        outcome: "进行中".to_string(),
        message: String::new(),
        worker_pid: 0,
        backups: backups.clone(),
        needs_recovery: false,
    };
    let _ = save_record(cfg, &record);

    let was_web_running = touches_web && runtime::is_dsh_running(cfg);
    let was_desk_running = touches_desktop && desktop::status(cfg).running;

    if was_web_running {
        record.stage = "正在停止 Web 服务".to_string();
        let _ = save_record(cfg, &record);
        if let Err(e) = runtime::stop_service(cfg, false).await {
            record.outcome = "未修改".to_string();
            record.completed = Some(Utc::now().to_rfc3339());
            record.message = e.clone();
            let _ = save_record(cfg, &record);
            drop(lock);
            return Err(e);
        }
    }
    if was_desk_running {
        record.stage = "正在停止官方桌面版".to_string();
        let _ = save_record(cfg, &record);
        if let Err(e) = desktop::stop_desktop(cfg).await {
            record.outcome = "未修改".to_string();
            record.completed = Some(Utc::now().to_rfc3339());
            record.message = e.clone();
            let _ = save_record(cfg, &record);
            drop(lock);
            return Err(e);
        }
    }

    record.stage = "正在修改依赖".to_string();
    let _ = save_record(cfg, &record);

    let change_res = change().await;
    let final_res = match change_res {
        Ok(note) => {
            record.stage = "正在检查配置组合".to_string();
            let _ = save_record(cfg, &record);
            let mut val_err = None;
            for p in &affected {
                if let Err(e) = validate_profile(cfg, p).await {
                    val_err = Some(e);
                    break;
                }
            }
            if let Some(e) = val_err {
                Err(e)
            } else {
                Ok(note)
            }
        }
        Err(e) => Err(e),
    };

    match final_res {
        Ok(note) => {
            if was_desk_running && cfg.restart_after_update {
                let _ = desktop::start_desktop(cfg).await;
            }
            if was_web_running && cfg.restart_after_update {
                let _ = runtime::start_service(cfg).await;
            }
            let summary = if note.is_empty() {
                format!(
                    "{label}{}",
                    if (was_web_running || was_desk_running) && cfg.restart_after_update {
                        "完成，原运行端已恢复。"
                    } else {
                        "完成，备份已保留。"
                    }
                )
            } else {
                format!("{label}完成。\n{note}")
            };
            record.outcome = "完成".to_string();
            record.stage = "完成".to_string();
            record.completed = Some(Utc::now().to_rfc3339());
            record.message = summary.clone();
            let _ = save_record(cfg, &record);
            drop(lock);
            Ok(summary)
        }
        Err(err) => {
            record.stage = "正在回滚依赖".to_string();
            let _ = save_record(cfg, &record);
            let mut msg = redact(&err);
            let mut restore_failed = false;
            for b in backups.iter().rev() {
                if let Err(re) = restore_files(cfg, b).await {
                    restore_failed = true;
                    msg.push_str(&format!("\n恢复未完成：{re}"));
                    break;
                }
            }
            if !restore_failed {
                msg.push_str("\n已恢复更新前依赖。");
            }
            if was_web_running {
                if runtime::start_service(cfg).await.is_ok() {
                    msg.push_str("\n原 Web 服务已恢复。");
                }
            }
            if was_desk_running {
                if desktop::start_desktop(cfg).await.is_ok() {
                    msg.push_str("\n原桌面版已恢复。");
                }
            }
            record.outcome = if restore_failed {
                "恢复未完成".to_string()
            } else {
                "已回滚".to_string()
            };
            record.stage = record.outcome.clone();
            if !restore_failed {
                record.completed = Some(Utc::now().to_rfc3339());
            }
            record.message = msg.clone();
            let _ = save_record(cfg, &record);
            drop(lock);
            Err(msg)
        }
    }
}

pub async fn recover_maintenance(cfg: &AppConfig, record_id: &str) -> Result<String, String> {
    let rec = list_history(cfg)
        .into_iter()
        .find(|r| r.id == record_id)
        .ok_or_else(|| format!("未找到维护记录：{record_id}"))?;
    if !rec.needs_recovery {
        return Err("该维护记录不需要恢复。".to_string());
    }
    let dirs: Vec<PathBuf> = rec
        .backups
        .iter()
        .map(|b| PathBuf::from(&b.directory))
        .collect();
    let backups = rec.backups.clone();
    let res = run_maintenance(cfg, dirs, &format!("恢复中断任务 · {}", rec.label), true, || async {
        for b in backups.iter().rev() {
            restore_files(cfg, b).await?;
        }
        Ok("已从备份恢复依赖。".to_string())
    })
    .await?;

    let mut updated = rec;
    updated.outcome = "已恢复".to_string();
    updated.stage = "依赖已恢复".to_string();
    updated.completed = Some(Utc::now().to_rfc3339());
    updated.message = res.clone();
    updated.needs_recovery = false;
    let _ = save_record(cfg, &updated);
    Ok(res)
}

pub async fn restore_backup(cfg: &AppConfig, backup_path: &str) -> Result<String, String> {
    let backup = list_backups(cfg)
        .into_iter()
        .find(|b| b.path.eq_ignore_ascii_case(backup_path))
        .ok_or_else(|| format!("未找到恢复点：{backup_path}"))?;
    let dir = PathBuf::from(&backup.directory);
    let b_clone = backup.clone();
    run_maintenance(cfg, vec![dir], "恢复备份", false, || async {
        restore_files(cfg, &b_clone).await?;
        Ok(format!("已恢复到备份：{}", b_clone.label))
    })
    .await
}

struct UpdatePlan {
    plugin: PluginItem,
    intent_spec: String,
    install_spec: String,
    version: String,
    commit: String,
    needs_change: bool,
}

async fn resolve_plan(
    cfg: &AppConfig,
    plugin: &PluginItem,
    intent: &str,
) -> Result<UpdatePlan, String> {
    let profile_dir = PathBuf::from(&plugin.profile_dir);
    let lock = PluginLock::read(&profile_dir);
    if !lock.error.is_empty() {
        return Err(format!("{}；请先修复锁文件格式。", lock.error));
    }
    if semver_dsh::is_git_spec(intent) {
        let src = plugins::parse_git_reference(intent)?;
        let commit = if (7..=40).contains(&src.reference.len())
            && src.reference.chars().all(|c| c.is_ascii_hexdigit())
        {
            src.reference.to_ascii_lowercase()
        } else {
            let refs = plugins::query_git_refs(&src, &profile_dir, false).await?;
            plugins::resolve_git_commit(&src, &refs)?
        };
        let needs = intent != plugin.spec || !plugin.source_issue.is_empty()
            || !lockfiles::same_commit(&commit, &plugin.installed_commit);
        return Ok(UpdatePlan {
            plugin: plugin.clone(),
            intent_spec: intent.to_string(),
            install_spec: format!("{}#{commit}", src.base_spec),
            version: String::new(),
            commit,
            needs_change: needs,
        });
    }

    let version = plugins::query_npm_version(&plugin.name, intent, &profile_dir).await?;
    let (pkg_name, _) = semver_dsh::npm_reference(&plugin.name, intent)?;
    let reqs = plugins::query_kernel_requirements(&pkg_name, &version, &profile_dir).await;
    let kernel = plugins::profile_kernel_version(cfg, &plugin.profile);
    if !kernel.is_empty()
        && plugins::evaluate_kernel_requirement_with_exempt(&kernel, &reqs, &profile_dir, &pkg_name, &version)
            == Some(false)
    {
        return Err(format!(
            "{} {version} 要求 DSH 内核 {}，当前内核 {kernel}；DSH 启动时会跳过它，所以未安装。请先升级内核，或到「兼容豁免」添加豁免。",
            plugin.name,
            plugins::describe_kernel_requirements(&reqs)
        ));
    }
    let install_spec = if intent.to_ascii_lowercase().starts_with("npm:") {
        format!("npm:{pkg_name}@{version}")
    } else {
        version.clone()
    };
    let needs = intent != plugin.spec
        || !plugin.source_issue.is_empty()
        || version != plugin.installed;
    Ok(UpdatePlan {
        plugin: plugin.clone(),
        intent_spec: intent.to_string(),
        install_spec,
        version,
        commit: String::new(),
        needs_change: needs,
    })
}

pub async fn update_plugins(
    cfg: &AppConfig,
    targets: &[PluginItem],
    explicit_spec: Option<&str>,
    advance: bool,
) -> Result<String, String> {
    update_plugins_smart(cfg, targets, explicit_spec, Some(advance), None).await
}

/// 智能单事务批量更新插件：
/// - `advance_mode = Some(true)`：全部升级到远端最新并写浮动 `^` 声明
/// - `advance_mode = Some(false)`：仅按原声明范围内更新
/// - `advance_mode = None`：逐项自动决定（固定/声明外有新版则升最新并转浮动声明，否则跟随声明），
///   一次备份、一次停服、批量安装、一次校验、一次重启。
/// - 批量更新时若个别插件被内核版本拦截，自动跳过并在结果中说明，不拖垮其余插件。
pub async fn update_plugins_smart(
    cfg: &AppConfig,
    targets: &[PluginItem],
    explicit_spec: Option<&str>,
    advance_mode: Option<bool>,
    on_progress: Option<&(dyn Fn(usize, usize, &str) + Send + Sync)>,
) -> Result<String, String> {
    if targets.is_empty() {
        return Err("请先选择要更新的插件。".to_string());
    }
    if let Some(spec) = explicit_spec {
        if targets.len() != 1 || !semver_dsh::valid_spec(spec) {
            return Err("目标版本无效，请填写版本、范围或 github:owner/repo#ref。".to_string());
        }
    }

    let total_targets = targets.len();
    let is_batch = total_targets > 1;
    let mut plans = Vec::new();
    let mut skipped_notes = Vec::new();

    for (idx, p) in targets.iter().enumerate() {
        if p.is_indirect || p.is_core || p.is_builtin_bundle {
            if is_batch {
                skipped_notes.push(format!("{}（由入口或内核维护，已跳过）", p.name));
                continue;
            }
            return Err(format!("{} 不能通过常规插件更新操作。", p.name));
        }
        if let Some(cb) = on_progress {
            cb(idx, total_targets, &format!("解析目标：{}", p.name));
        }
        let intent = match (explicit_spec, advance_mode) {
            (Some(s), _) => s.to_string(),
            (None, Some(true)) => plugins::advance_spec(p),
            (None, Some(false)) => p.spec.clone(),
            (None, None) => {
                if p.can_advance {
                    plugins::advance_spec(p)
                } else {
                    p.spec.clone()
                }
            }
        };
        match resolve_plan(cfg, p, &intent).await {
            Ok(plan) => plans.push(plan),
            Err(e) if is_batch => {
                skipped_notes.push(format!("{}：{}", p.name, e));
            }
            Err(e) => return Err(e),
        }
    }

    if plans.is_empty() {
        return Err(if skipped_notes.is_empty() {
            "没有可执行的插件更新。".to_string()
        } else {
            format!("全部插件均被跳过：\n{}", skipped_notes.join("\n"))
        });
    }

    let actionable: Vec<UpdatePlan> = plans.into_iter().filter(|pl| pl.needs_change).collect();
    if actionable.is_empty() {
        let mut msg = "已是目标版本，未修改依赖或停止服务。".to_string();
        if !skipped_notes.is_empty() {
            msg.push_str(&format!("\n已跳过 {} 项：\n{}", skipped_notes.len(), skipped_notes.join("\n")));
        }
        return Ok(msg);
    }

    let dirs: Vec<PathBuf> = actionable
        .iter()
        .map(|pl| PathBuf::from(&pl.plugin.profile_dir))
        .collect();
    let label = if actionable.len() == 1 {
        format!("更新插件 {}", actionable[0].plugin.name)
    } else {
        format!("更新 {} 个插件", actionable.len())
    };
    let timeout_mins = cfg.update_timeout_minutes;
    let total_act = actionable.len();

    let mut result_msg = run_maintenance(cfg, dirs, &label, false, || async {
        let mut details = Vec::new();
        for (idx, pl) in actionable.iter().enumerate() {
            if let Some(cb) = on_progress {
                cb(idx, total_act, &format!("正在安装 {} → {}", pl.plugin.name, pl.install_spec));
            }
            let pdir = PathBuf::from(&pl.plugin.profile_dir);
            let before = plugins::installed_version(&pdir, &pl.plugin.name);
            let args = vec![
                "add".to_string(),
                format!("{}@{}", pl.plugin.name, pl.install_spec),
                "--reporter=append-only".to_string(),
            ];
            let res = plugins::run_pnpm(&pdir, args.clone(), timeout_mins, None).await?;
            if !res.ok() {
                return Err(describe_failure(
                    &format!("{} 安装 {}", pl.plugin.name, pl.install_spec),
                    &format!("pnpm {}", args.join(" ")),
                    &res,
                ));
            }
            let after = plugins::installed_version(&pdir, &pl.plugin.name);
            if after.is_empty() {
                return Err(format!("{} 更新后缺少安装产物。", pl.plugin.name));
            }
            if !pl.version.is_empty() && after != pl.version {
                return Err(format!(
                    "{} 目标 {}，实际 {after}；命令完成但目标未安装。",
                    pl.plugin.name, pl.version
                ));
            }
            if !pl.commit.is_empty() {
                let lock = PluginLock::read(&pdir);
                let (resolved, actual_commit, _) = lock.inspect(&pl.plugin.name, &pl.install_spec, false);
                if !lockfiles::same_commit(&pl.commit, &actual_commit) {
                    return Err(format!(
                        "{} 目标提交 {} 未安装，实际来源：{resolved}",
                        pl.plugin.name, pl.commit
                    ));
                }
            }
            lockfiles::restore_tracking_spec(&pdir, &pl.plugin.name, &pl.intent_spec)?;
            plugins::invalidate_check_cache_entry(&pl.plugin.profile, &pl.plugin.name);
            if let Some(cb) = on_progress {
                cb(idx + 1, total_act, &format!("已更新 {}：{before} → {after}", pl.plugin.name));
            }
            details.push(format!("{}：{before} → {after}（声明 {}）", pl.plugin.name, pl.intent_spec));
        }
        Ok(details.join("\n"))
    })
    .await?;

    if !skipped_notes.is_empty() {
        result_msg.push_str(&format!(
            "\n\n已跳过 {} 项：\n{}",
            skipped_notes.len(),
            skipped_notes.join("\n")
        ));
    }
    Ok(result_msg)
}

/// 安装新插件到指定 profile（支持 npm 包名/范围或 github:owner/repo）。
/// Web 优先使用官方 CLI `dsh plugin add`；Desktop 或回退走 `pnpm add`。
pub async fn install_plugin(
    cfg: &AppConfig,
    profile_name: &str,
    spec_input: &str,
    on_progress: Option<&(dyn Fn(usize, usize, &str) + Send + Sync)>,
) -> Result<String, String> {
    let trimmed = spec_input.trim();
    if trimmed.is_empty() || !semver_dsh::valid_spec(trimmed) {
        return Err("插件名称或声明无效（例如 dsh-context、@scope/pkg 或 github:owner/repo）。".to_string());
    }
    let profile_dir = cfg.profiles_root().join(profile_name);
    if !profile_dir.join("package.json").is_file() {
        return Err(format!("profile 不存在：{profile_name}"));
    }
    let timeout_mins = cfg.update_timeout_minutes;
    let bin_js = cfg.dsh_bin_js();
    let home = cfg.home_base();
    let app_dir = PathBuf::from(&cfg.dsh_app_dir);

    if let Some(cb) = on_progress {
        cb(0, 1, &format!("正在安装 {trimmed} 到 {profile_name}…"));
    }

    let msg = run_maintenance(
        cfg,
        vec![profile_dir.clone()],
        &format!("安装 {trimmed} ({profile_name})"),
        false,
        || async {
            let mut used_cli = false;
            let mut cli_err = String::new();
            if profile_name == "web" && bin_js.is_file() {
                let mut cli = CommandSpec::new(
                    crate::command::node_executable(),
                    vec![
                        bin_js.to_string_lossy().into_owned(),
                        "plugin".to_string(),
                        "--profile".to_string(),
                        profile_name.to_string(),
                        "add".to_string(),
                        trimmed.to_string(),
                    ],
                    &app_dir,
                );
                cli.env
                    .insert("DSH_HOME".to_string(), home.to_string_lossy().into_owned());
                let res = run_command(&cli, Duration::from_secs(timeout_mins * 60), None).await;
                if res.ok() {
                    used_cli = true;
                } else {
                    cli_err = describe_failure("官方 CLI 安装", &format!("dsh plugin add {trimmed}"), &res);
                }
            }
            if !used_cli {
                let before_deps: HashSet<String> = fs::read_to_string(profile_dir.join("package.json"))
                    .ok()
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .and_then(|v| v.get("dependencies").and_then(|d| d.as_object()).cloned())
                    .map(|m| m.keys().cloned().collect())
                    .unwrap_or_default();
                let args = vec![
                    "add".to_string(),
                    trimmed.to_string(),
                    "--reporter=append-only".to_string(),
                ];
                let res = plugins::run_pnpm(&profile_dir, args.clone(), timeout_mins, None).await?;
                if !res.ok() {
                    let pnpm_err = describe_failure(
                        &format!("安装 {trimmed}"),
                        &format!("pnpm {}", args.join(" ")),
                        &res,
                    );
                    return Err(if cli_err.is_empty() {
                        pnpm_err
                    } else {
                        format!("{cli_err}\n{pnpm_err}")
                    });
                }
                // pnpm add 不会自动把新装的 DSH 插件写进 dsh.profile.bundles，在此自动补齐登记
                let manifest_path = profile_dir.join("package.json");
                if let Ok(raw) = fs::read_to_string(&manifest_path) {
                    if let Ok(mut manifest) = serde_json::from_str::<Value>(&raw) {
                        let added_deps: Vec<String> = manifest
                            .get("dependencies")
                            .and_then(|d| d.as_object())
                            .map(|m| {
                                m.keys()
                                    .filter(|k| !before_deps.contains(*k))
                                    .cloned()
                                    .collect()
                            })
                            .unwrap_or_default();
                        let mut changed = false;
                        for dep in added_deps {
                            if plugins::package_is_dsh_bundle(&profile_dir, &dep) {
                                if plugins::ensure_bundle_in_manifest(&mut manifest, &dep, true) {
                                    changed = true;
                                }
                            }
                        }
                        if changed {
                            let out = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
                            atomic_write(&manifest_path, &format!("{out}\n"))?;
                        }
                    }
                }
            }
            if let Some(cb) = on_progress {
                cb(1, 1, &format!("已完成安装 {trimmed}"));
            }
            Ok(format!(
                "已将 {trimmed} 安装到 {profile_name}{}。",
                if used_cli { "（已通过官方 CLI 自动登记 bundle）" } else { "（via pnpm）" }
            ))
        },
    )
    .await?;
    Ok(msg)
}

/// 彻底卸载插件：Web 优先走官方 `dsh plugin --profile web remove`，Desktop 或回落场景走 `pnpm remove` 并清理 bundles。
pub async fn uninstall_plugin(
    cfg: &AppConfig,
    profile_name: &str,
    package_name: &str,
) -> Result<String, String> {
    let profile_dir = cfg.profiles_root().join(profile_name);
    if !profile_dir.join("package.json").is_file() {
        return Err(format!("profile 不存在：{profile_name}"));
    }
    let timeout_mins = cfg.update_timeout_minutes;
    let bin_js = cfg.dsh_bin_js();
    let home = cfg.home_base();
    let app_dir = PathBuf::from(&cfg.dsh_app_dir);

    run_maintenance(
        cfg,
        vec![profile_dir.clone()],
        &format!("卸载 {package_name} ({profile_name})"),
        false,
        || async {
            let mut used_cli = false;
            if profile_name == "web" && bin_js.is_file() {
                let mut cli = CommandSpec::new(
                    crate::command::node_executable(),
                    vec![
                        bin_js.to_string_lossy().into_owned(),
                        "plugin".to_string(),
                        "--profile".to_string(),
                        profile_name.to_string(),
                        "remove".to_string(),
                        package_name.to_string(),
                    ],
                    &app_dir,
                );
                cli.env
                    .insert("DSH_HOME".to_string(), home.to_string_lossy().into_owned());
                let res = run_command(&cli, Duration::from_secs(timeout_mins * 60), None).await;
                if res.ok() {
                    used_cli = true;
                }
            }
            if !used_cli {
                let args = vec!["remove".to_string(), package_name.to_string()];
                let res = plugins::run_pnpm(&profile_dir, args.clone(), timeout_mins, None).await?;
                if !res.ok() {
                    return Err(describe_failure(
                        &format!("卸载 {package_name}"),
                        &format!("pnpm {}", args.join(" ")),
                        &res,
                    ));
                }
            }
            // 确保 package.json 的 dsh.profile.bundles 中没有残留
            let manifest_path = profile_dir.join("package.json");
            if let Ok(raw) = fs::read_to_string(&manifest_path) {
                if let Ok(mut manifest) = serde_json::from_str::<Value>(&raw) {
                    if let Some(bundles) = manifest
                        .get_mut("dsh")
                        .and_then(|d| d.get_mut("profile"))
                        .and_then(|p| p.get_mut("bundles"))
                        .and_then(|b| b.as_array_mut())
                    {
                        let before = bundles.len();
                        bundles.retain(|v| v.as_str() != Some(package_name));
                        if bundles.len() != before {
                            let out = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
                            atomic_write(&manifest_path, &format!("{out}\n"))?;
                        }
                    }
                }
            }
            Ok(format!("已从 {profile_name} 卸载 {package_name}。"))
        },
    )
    .await
}

pub async fn update_runtime(cfg: &AppConfig, channel: &str) -> Result<String, String> {
    if !matches!(channel, "latest" | "alpha" | "next") && !semver_dsh::is_exact_version(channel) {
        return Err("无效更新通道；使用 latest、alpha、next 或精确版本号。".to_string());
    }
    let query = CommandSpec::package_manager(
        "npm",
        vec![
            "view".to_string(),
            format!("@deepseek-ai/dsh@{channel}"),
            "version".to_string(),
            "--json".to_string(),
        ],
        &cfg.dsh_app_dir,
    )?;
    let res = run_command(&query, Duration::from_secs(45), None).await;
    if !res.ok() {
        return Err(describe_failure(
            &format!("DSH {channel} 通道版本查询"),
            &format!("npm view @deepseek-ai/dsh@{channel} version --json"),
            &res,
        ));
    }
    let version: String = serde_json::from_str(&res.stdout)
        .map_err(|_| format!("DSH {channel} 通道返回无效版本：{}", res.stdout))?;
    if !semver_dsh::is_exact_version(&version) {
        return Err(format!("DSH {channel} 通道返回无效版本：{version}"));
    }

    let app_dir = PathBuf::from(&cfg.dsh_app_dir);
    let web_dir = cfg.web_profile_dir();
    let mut dirs = vec![app_dir.clone()];
    if web_dir.join("package.json").is_file() {
        dirs.push(web_dir.clone());
    }

    run_maintenance(cfg, dirs, &format!("DSH 内核 · {channel}"), false, || async {
        let cmd = CommandSpec::package_manager(
            "npm",
            vec![
                "install".to_string(),
                "--save-exact".to_string(),
                format!("@deepseek-ai/dsh@{version}"),
            ],
            &app_dir,
        )?;
        let res = run_command(&cmd, Duration::from_secs(cfg.update_timeout_minutes * 60), None).await;
        if !res.ok() {
            return Err(describe_failure(
                &format!("DSH 内核安装 {version}"),
                &format!("npm install --save-exact @deepseek-ai/dsh@{version}"),
                &res,
            ));
        }
        let installed = plugins::local_dsh_version(cfg)?;
        if installed != version {
            return Err(format!("DSH 内核目标核对失败：目标 {version}，实际 {installed}"));
        }
        let sync_note = sync_companions_inner(cfg).await?;
        Ok(format!("内核已更新至 {version}。\n{sync_note}"))
    })
    .await
}

async fn sync_companions_inner(cfg: &AppConfig) -> Result<String, String> {
    let web_dir = cfg.web_profile_dir();
    let Some(web) = plugins::list_profiles(cfg).into_iter().find(|p| p.name == "web") else {
        return Ok("未找到 web profile。".to_string());
    };
    let mut targets = Vec::new();
    for p in web
        .plugins
        .iter()
        .filter(|p| !p.is_local && !p.is_builtin_bundle && p.name.starts_with("@deepseek-ai/dsh-"))
    {
        let provided = plugins::installed_version(Path::new(&cfg.dsh_app_dir), &p.name);
        if !provided.is_empty() && provided != p.installed {
            targets.push(format!("{}@{provided}", p.name));
        }
    }
    let mut notes = Vec::new();
    if !targets.is_empty() {
        let mut args = vec!["add".to_string(), "--save-exact".to_string()];
        args.extend(targets.clone());
        let res = plugins::run_pnpm(&web_dir, args.clone(), cfg.update_timeout_minutes, None).await?;
        if !res.ok() {
            return Err(describe_failure(
                &format!("官方伴随包同步 {}", targets.join(", ")),
                &format!("pnpm {}", args.join(" ")),
                &res,
            ));
        }
        notes.push(format!("已同步内核提供包：{}", targets.join("、")));
    }
    let kernel = plugins::local_dsh_version(cfg).unwrap_or_default();
    let follow = plugins::follow_kernel_locked_official_packages(&web_dir, &kernel, None).await?;
    if !follow.is_empty() {
        notes.push(follow);
    }
    Ok(if notes.is_empty() {
        "官方伴随包已与当前内核一致。".to_string()
    } else {
        notes.join("\n")
    })
}

pub async fn sync_companions(cfg: &AppConfig) -> Result<String, String> {
    let web_dir = cfg.web_profile_dir();
    run_maintenance(cfg, vec![web_dir], "同步官方伴随包", false, || async {
        sync_companions_inner(cfg).await
    })
    .await
}

pub struct DesktopSyncPlan {
    pub manifest: Value,
    pub patch: String,
    pub dep_changes: Vec<(String, String, String)>,
    pub bundle_changed: bool,
}

pub fn build_desktop_sync_plan(
    web_dir: &Path,
    desktop_dir: &Path,
    targets: &HashMap<String, (String, String, bool, String)>,
) -> Result<DesktopSyncPlan, String> {
    let web: Value = serde_json::from_str(
        &fs::read_to_string(web_dir.join("package.json")).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let mut desktop: Value = serde_json::from_str(
        &fs::read_to_string(desktop_dir.join("package.json")).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;

    let mut new_deps = Map::new();
    // 保留桌面端自己的 @deepseek-ai/* 官方依赖，不被 web 覆盖或冲掉
    if let Some(d_deps) = desktop.get("dependencies").and_then(|v| v.as_object()) {
        for (k, v) in d_deps {
            if k.starts_with("@deepseek-ai/") {
                new_deps.insert(k.clone(), v.clone());
            }
        }
    }

    let mut dep_changes = Vec::new();
    let web_deps = web.get("dependencies").and_then(|v| v.as_object()).cloned().unwrap_or_default();
    let old_desk_deps = desktop.get("dependencies").and_then(|v| v.as_object()).cloned().unwrap_or_default();

    for (name, spec_val) in &web_deps {
        if name.starts_with("@deepseek-ai/")
            || DESKTOP_IGNORED_DEPS.iter().any(|i| i.eq_ignore_ascii_case(name))
        {
            continue;
        }
        let mut target = spec_val.as_str().unwrap_or("").to_string();
        let web_inst = plugins::installed_version(web_dir, name);
        if !web_inst.is_empty()
            && (target == "latest"
                || target.starts_with(['~', '^', '>', '=', '<', '*'])
                || target.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false))
        {
            target = web_inst;
        }
        let desk_inst = plugins::installed_version(desktop_dir, name);
        if !desk_inst.is_empty()
            && desk_inst.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false)
            && semver_dsh::is_newer(&desk_inst, &target)
        {
            target = desk_inst;
        }
        let mut note = String::new();
        if let Some((t_ver, t_note, _, _)) = targets.get(name) {
            if t_ver.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
                target = t_ver.clone();
                note = t_note.clone();
            }
        }
        new_deps.insert(name.clone(), Value::String(target.clone()));
        let current = old_desk_deps
            .get(name)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if current != target {
            dep_changes.push((name.clone(), format!("{target}{note}"), current));
        }
    }

    for obs in old_desk_deps.keys() {
        if !web_deps.contains_key(obs)
            && !obs.starts_with("@deepseek-ai/")
            && !DESKTOP_IGNORED_DEPS.iter().any(|i| i.eq_ignore_ascii_case(obs))
        {
            let cur = old_desk_deps.get(obs).and_then(|v| v.as_str()).unwrap_or("").to_string();
            dep_changes.push((obs.clone(), "<移除>".to_string(), cur));
        }
    }

    let web_bundles: Vec<String> = web
        .get("dsh")
        .and_then(|d| d.get("profile"))
        .and_then(|p| p.get("bundles"))
        .and_then(|b| b.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let old_bundles: Vec<String> = desktop
        .get("dsh")
        .and_then(|d| d.get("profile"))
        .and_then(|p| p.get("bundles"))
        .and_then(|b| b.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    // Web 端启用的第三方社区插件（仅同步已在 new_deps 中的社区包，绝不覆盖桌面端自己的 @deepseek-ai/* 官方插件开关）
    let web_community_bundles: Vec<String> = web_bundles
        .iter()
        .filter(|b| !b.starts_with("@deepseek-ai/") && new_deps.contains_key(*b))
        .cloned()
        .collect();

    const DESKTOP_REQUIRED_BASE: &[&str] = &[
        "@deepseek-ai/dsh-base",
        "@deepseek-ai/dsh-web-app",
        "@deepseek-ai/dsh-desktop-host",
    ];

    let had_desktop_official_selection = old_bundles
        .iter()
        .any(|b| b.starts_with("@deepseek-ai/") && !DESKTOP_REQUIRED_BASE.contains(&b.as_str()));

    let mut new_bundles: Vec<String> = Vec::new();
    let push_unique = |list: &mut Vec<String>, item: String| {
        if !list.contains(&item) {
            list.push(item);
        }
    };

    // 若桌面端缺少基础宿主 bundle，先在头部补齐；若原本已在 old_bundles 中则保持原有相对顺序避免无意义重启
    for req in DESKTOP_REQUIRED_BASE {
        if !old_bundles.iter().any(|b| b == req) {
            push_unique(&mut new_bundles, (*req).to_string());
        }
    }

    for b in &old_bundles {
        if b.starts_with("@deepseek-ai/") {
            // 完整保留桌面端已开启的官方内置/实验插件（如机器翻译、代码审查 Forge、官方 SSH、时间线等）
            push_unique(&mut new_bundles, b.clone());
        } else if web_community_bundles.contains(b) {
            push_unique(&mut new_bundles, b.clone());
        }
    }

    // 仅当桌面端是全新空 bundles（尚未建立任何官方可选插件配置）时，承接 web 端可用的官方可选 bundle
    if !had_desktop_official_selection && old_bundles.is_empty() {
        for b in &web_bundles {
            if b.starts_with("@deepseek-ai/") && (!web_deps.contains_key(b) || new_deps.contains_key(b)) {
                push_unique(&mut new_bundles, b.clone());
            }
        }
    }

    // 追加 web 新增的第三方社区 bundle
    for b in web_community_bundles {
        push_unique(&mut new_bundles, b);
    }

    let bundle_changed = old_bundles != new_bundles;

    desktop["dependencies"] = Value::Object(new_deps);
    if desktop.get("dsh").and_then(|d| d.as_object()).is_none() {
        desktop["dsh"] = serde_json::json!({ "profile": { "bundles": [] } });
    } else if desktop
        .get("dsh")
        .and_then(|d| d.get("profile"))
        .and_then(|p| p.as_object())
        .is_none()
    {
        desktop["dsh"]["profile"] = serde_json::json!({ "bundles": [] });
    }
    if let Some(profile) = desktop.get_mut("dsh").and_then(|d| d.get_mut("profile")) {
        profile["bundles"] = Value::Array(new_bundles.into_iter().map(Value::String).collect());
    }

    let web_patch = fs::read_to_string(web_dir.join("cordis.patch.yml")).unwrap_or_default();
    Ok(DesktopSyncPlan {
        manifest: desktop,
        patch: yaml_patch::sanitize_desktop_patch(&web_patch),
        dep_changes,
        bundle_changed,
    })
}

async fn latest_kernel_compatible_version(
    name: &str,
    preferred: &str,
    runtime_ver: &str,
    dir: &Path,
) -> String {
    let Ok(cmd) = CommandSpec::package_manager(
        "npm",
        vec![
            "view".to_string(),
            name.to_string(),
            "versions".to_string(),
            "--json".to_string(),
        ],
        dir,
    ) else {
        return String::new();
    };
    let res = run_command(&cmd, Duration::from_secs(30), None).await;
    if !res.ok() {
        return String::new();
    }
    let Ok(doc) = serde_json::from_str::<Value>(&res.stdout) else {
        return String::new();
    };
    let Some(arr) = doc.as_array() else {
        return String::new();
    };
    let mut candidates: Vec<String> = arr
        .iter()
        .filter_map(|v| v.as_str().map(|s| s.to_string()))
        .filter(|v| {
            semver_dsh::is_exact_version(v)
                && !v.contains('-')
                && !semver_dsh::is_newer(v, preferred)
        })
        .collect();
    candidates.sort_by(|a, b| semver_dsh::compare_versions(b, a));
    for cand in candidates.into_iter().take(6) {
        let reqs = plugins::query_kernel_requirements(name, &cand, dir).await;
        if reqs.is_empty() || plugins::evaluate_kernel_requirements(runtime_ver, &reqs) == Some(true)
        {
            return cand;
        }
    }
    String::new()
}

pub async fn sync_desktop_from_web(cfg: &AppConfig) -> Result<String, String> {
    let profiles = plugins::list_profiles(cfg);
    let web = profiles
        .iter()
        .find(|p| p.name == "web")
        .ok_or("需要同时存在 web 与 desktop profile。")?;
    let desk = profiles
        .iter()
        .find(|p| p.name == "desktop")
        .ok_or("需要同时存在 web 与 desktop profile。")?;
    let desk_st = desktop::status(cfg);
    if !desk_st.installed {
        return Err("未找到官方桌面版程序。".to_string());
    }
    let runtime_ver = desk_st.version.clone();
    let web_dir = PathBuf::from(&web.dir);
    let desk_dir = PathBuf::from(&desk.dir);

    let mut targets: HashMap<String, (String, String, bool, String)> = HashMap::new();
    for p in &web.plugins {
        if p.is_core
            || p.is_builtin_bundle
            || p.is_local
            || p.is_git
            || p.is_indirect
            || DESKTOP_IGNORED_DEPS.iter().any(|i| i.eq_ignore_ascii_case(&p.name))
        {
            continue;
        }
        let web_inst = plugins::installed_version(&web_dir, &p.name);
        if web_inst.is_empty() {
            continue;
        }
        let desk_inst = plugins::installed_version(&desk_dir, &p.name);
        let desired = if !desk_inst.is_empty() && semver_dsh::is_newer(&desk_inst, &web_inst) {
            desk_inst.clone()
        } else {
            web_inst.clone()
        };
        if !runtime_ver.is_empty() && semver_dsh::is_exact_version(&runtime_ver) {
            let (pkg_name, _) = semver_dsh::npm_reference(&p.name, &p.spec)?;
            let reqs = plugins::query_kernel_requirements(&pkg_name, &desired, &web_dir).await;
            if plugins::evaluate_kernel_requirement_with_exempt(
                &runtime_ver,
                &reqs,
                &desk_dir,
                &pkg_name,
                &desired,
            ) == Some(false)
            {
                let fallback =
                    latest_kernel_compatible_version(&pkg_name, &desired, &runtime_ver, &web_dir)
                        .await;
                if !fallback.is_empty() {
                    targets.insert(
                        p.name.clone(),
                        (
                            fallback,
                            "（桌面内核兼容上限）".to_string(),
                            semver_dsh::is_newer(&desk_inst, &web_inst),
                            web_inst,
                        ),
                    );
                    continue;
                }
            }
        }
        targets.insert(
            p.name.clone(),
            (
                desired.clone(),
                String::new(),
                semver_dsh::is_newer(&desired, &web_inst),
                web_inst,
            ),
        );
    }

    let web_patch_path = web_dir.join("cordis.patch.yml");
    let desk_patch_path = desk_dir.join("cordis.patch.yml");
    let mut web_patch_text = fs::read_to_string(&web_patch_path).unwrap_or_default();
    let normalized_web = yaml_patch::normalize_patch_entries(&web_patch_text);
    if normalized_web != web_patch_text && !web_patch_text.is_empty() {
        let _ = yaml_patch::backup_file(&web_patch_path);
        atomic_write(&web_patch_path, &normalized_web)?;
        web_patch_text = normalized_web;
    }

    let snapshot = fs::read_to_string(cfg.snapshot_path()).ok();
    let desk_patch_text = fs::read_to_string(&desk_patch_path).unwrap_or_default();
    let (merged, merge_notes) =
        yaml_patch::merge_patch_entries(snapshot.as_deref(), &web_patch_text, &desk_patch_text)?;
    let desktop_patch = yaml_patch::sanitize_desktop_patch(&merged);
    let preview = build_desktop_sync_plan(&web_dir, &desk_dir, &targets)?;

    let deps_all_match = preview
        .manifest
        .get("dependencies")
        .and_then(|d| d.as_object())
        .map(|obj| {
            obj.keys().all(|k| {
                let expected = targets
                    .get(k)
                    .map(|t| t.0.clone())
                    .unwrap_or_else(|| plugins::installed_version(&web_dir, k));
                let actual = plugins::installed_version(&desk_dir, k);
                !actual.is_empty() && (expected.is_empty() || actual == expected)
            })
        })
        .unwrap_or(true);

    if preview.dep_changes.is_empty()
        && !preview.bundle_changed
        && desk_patch_text == desktop_patch
        && deps_all_match
    {
        return Ok("桌面版已与 web 配置一致（含桌面端本地改动与内核兼容上限），未停止服务。".to_string());
    }

    run_maintenance(cfg, vec![desk_dir.clone()], "同步 web 配置到桌面版", false, || async {
        let plan = build_desktop_sync_plan(&web_dir, &desk_dir, &targets)?;
        let current_web_patch = fs::read_to_string(&web_patch_path).unwrap_or_default();
        if merged != current_web_patch {
            let _ = yaml_patch::backup_file(&web_patch_path);
            atomic_write(&web_patch_path, &yaml_patch::normalize_patch_entries(&merged))?;
        }
        let manifest_str =
            serde_json::to_string_pretty(&plan.manifest).map_err(|e| e.to_string())?;
        atomic_write(&desk_dir.join("package.json"), &format!("{manifest_str}\n"))?;
        atomic_write(&desk_patch_path, &desktop_patch)?;

        let install = plugins::run_pnpm(
            &desk_dir,
            vec![
                "install".to_string(),
                "--reporter=append-only".to_string(),
                "--config.minimumReleaseAge=0".to_string(),
            ],
            cfg.update_timeout_minutes,
            None,
        )
        .await?;
        if !install.ok() {
            return Err(format!("桌面版依赖安装失败：{}", redact(&install.output)));
        }

        atomic_write(&cfg.snapshot_path(), &desktop_patch)?;

        let mut notes = Vec::new();
        if !merge_notes.is_empty() {
            notes.push(format!("patch：{}", merge_notes.join("；")));
        }
        let drift: Vec<String> = targets
            .iter()
            .filter(|(_, v)| v.2)
            .map(|(k, v)| format!("{k}（web {}）", v.3))
            .collect();
        if !drift.is_empty() {
            notes.push(format!(
                "版本：web 落后于桌面端 → {}；可在插件页「升级到最新」后再次同步锁齐",
                drift.join("、")
            ));
        }
        Ok(notes.join("\n"))
    })
    .await
}

pub async fn repair_desktop_deps_if_missing(cfg: &AppConfig) -> Result<String, String> {
    let missing = plugins::desktop_missing_deps(cfg);
    if missing.is_empty() {
        return Ok(String::new());
    }
    sync_desktop_from_web(cfg)
        .await
        .map(|_| format!("已自动重建缺失的桌面端依赖（{}）", missing.join("、")))
        .map_err(|e| format!("桌面端依赖缺失（{}）且自动重建失败：{e}", missing.join("、")))
}
