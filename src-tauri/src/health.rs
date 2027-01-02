use crate::assets;
use crate::command::{redact, run_command, CommandSpec};
use crate::config::AppConfig;
use crate::desktop;
use crate::lockfiles::{self, PluginLock};
use crate::maintenance;
use crate::mcp;
use crate::plugins::{self, PluginItem};
use crate::runtime;
use crate::yaml_patch;
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthFinding {
    pub level: String, // "错误" | "注意" | "通过" | "信息"
    pub area: String,
    pub title: String,
    pub detail: String,
    pub needs_attention: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthReport {
    pub checked_at: String,
    pub summary: String,
    pub error_count: usize,
    pub warn_count: usize,
    pub ok_count: usize,
    pub findings: Vec<HealthFinding>,
}

impl HealthReport {
    pub fn export_text(&self) -> String {
        let mut out = format!(
            "dsh++ v{} · {}\n{}\n\n",
            env!("CARGO_PKG_VERSION"),
            self.checked_at,
            self.summary
        );
        for f in &self.findings {
            out.push_str(&format!("[{}] {} / {}\n{}\n\n", f.level, f.area, f.title, f.detail));
        }
        redact(&out)
    }
}

pub async fn run_health_checks(cfg: &AppConfig) -> HealthReport {
    let mut findings = Vec::new();
    let mut add = |level: &str, area: &str, title: &str, detail: &str| {
        findings.push(HealthFinding {
            level: level.to_string(),
            area: area.to_string(),
            title: title.to_string(),
            detail: redact(detail),
            needs_attention: matches!(level, "错误" | "注意"),
        });
    };

    // 1. 内核版本
    match plugins::local_dsh_version(cfg) {
        Ok(ver) => add("通过", "Web", "DSH 内核", &ver),
        Err(e) => add("错误", "Web", "DSH 内核", &e),
    }

    // 2. 内嵌持久资产
    match assets::get("scripts/runtime-host.mjs") {
        Ok(path) => add("通过", "启动", "持久启动资产", &path.to_string_lossy()),
        Err(e) => add("错误", "启动", "持久启动资产", &e),
    }

    // 3. 运行宿主脚本
    if let Ok(raw) = fs::read_to_string(cfg.runtime_state_path()) {
        if let Ok(state) = serde_json::from_str::<Value>(&raw) {
            if let Some(script) = state.get("hostScript").and_then(|v| v.as_str()) {
                if Path::new(script).is_file() {
                    add("通过", "启动", "运行宿主脚本", script);
                } else {
                    add(
                        "错误",
                        "启动",
                        "运行宿主脚本",
                        &format!("运行时引用的脚本已丢失，请从控制台重启 Web 服务。\n{script}"),
                    );
                }
            }
        }
    }

    // 4. 孤儿锁文件检测
    let orphan_locks = lockfiles::detect_orphan_locks(&cfg.home_base());
    if orphan_locks.is_empty() {
        add("通过", "共享数据", "孤儿锁文件", "未发现死锁的 .lock 文件。");
    } else {
        for lock in orphan_locks {
            add(
                "错误",
                "共享数据",
                &format!("孤儿锁 {}", lock.name),
                &format!(
                    "锁文件记录的 PID {} 已退出，会导致 DSH 启动卡死或报 FileLockError。\n路径：{}",
                    lock.pid, lock.path
                ),
            );
        }
    }

    // 5. 监听端口与归属
    match runtime::listener_on_port(cfg) {
        None => add("信息", "Web", "监听端口", &format!("端口 {} 未监听。", cfg.port)),
        Some(l) => {
            let (owned, is_dsh) = runtime::owns_process(cfg, l.pid);
            if owned {
                add("通过", "Web", "监听端口", &format!("端口 {} · PID {}（控制台托管）", cfg.port, l.pid));
            } else if is_dsh {
                add("注意", "Web", "监听端口", &format!("端口 {} · PID {}（外部启动的 DSH 宿主）", cfg.port, l.pid));
            } else {
                add("错误", "Web", "监听端口", &format!("端口 {} 被其他进程占用 · PID {}", cfg.port, l.pid));
            }
        }
    }

    // 6. 计划绑定地址
    match runtime::resolve_bind_host(cfg) {
        Ok(host) => add("通过", "网络", "计划绑定", &host),
        Err(e) => add("注意", "网络", "绑定地址不可用", &e),
    }

    // 7. 包管理器检查
    for mgr in ["npm", "pnpm"] {
        match CommandSpec::package_manager(mgr, vec!["--version".to_string()], AppConfig::config_dir()) {
            Ok(spec) => {
                let res = run_command(&spec, Duration::from_secs(10), None).await;
                if res.ok() {
                    add("通过", "环境", mgr, res.stdout.trim());
                } else {
                    add("错误", "环境", mgr, &res.output);
                }
            }
            Err(e) => add("错误", "环境", mgr, &e),
        }
    }

    // 8. 官方桌面版状态与看板锁
    let desk = desktop::status(cfg);
    let web_running = runtime::is_dsh_running(cfg);
    add(
        "信息",
        "桌面版",
        &desk.state,
        &if desk.installed {
            format!("{} · {} 进程", desk.version, desk.process_count)
        } else {
            desk.executable.clone()
        },
    );
    if desk.running && web_running && matches!(desk.task_ledger_owner.as_str(), "桌面版" | "Web 端") {
        add(
            "注意",
            "共享数据",
            "任务看板单写锁",
            &format!("{}持有任务看板锁，另一端的任务看板可能降级。不要手动删除活动锁文件。", desk.task_ledger_owner),
        );
    }

    // 9. 全局 overlay patch
    let global_ov = yaml_patch::read_overlay_status(&cfg.home_base());
    add(&global_ov.level, "全局", &global_ov.title, &global_ov.detail);

    // 10. 各 profile 校验
    for profile in plugins::list_profiles(cfg) {
        let pdir = Path::new(&profile.dir);
        let lock = PluginLock::read(pdir);
        if !lock.error.is_empty() {
            add("错误", &profile.name, "锁文件无法解析", &lock.error);
        }
        let ov = yaml_patch::read_overlay_status(pdir);
        add(&ov.level, &profile.name, &ov.title, &ov.detail);

        let mut artifact_issues = 0usize;
        let mut checked_pkg_count = 0usize;
        for plugin in &profile.plugins {
            if plugin.is_builtin_bundle {
                continue;
            }
            checked_pkg_count += 1;
            if !plugin.source_issue.is_empty() {
                add("注意", &profile.name, &plugin.name, &plugin.source_issue);
            }
            for issue in inspect_plugin(plugin) {
                artifact_issues += 1;
                add(&issue.level, &issue.area, &issue.title, &issue.detail);
            }
            if plugin.is_core && profile.name == "web" {
                let provided = plugins::installed_version(Path::new(&cfg.dsh_app_dir), &plugin.name);
                if !provided.is_empty() && !plugin.installed.is_empty() && provided != plugin.installed {
                    add(
                        "注意",
                        &profile.name,
                        "伴随包版本不同",
                        &format!(
                            "{} · profile {} / 内核提供 {provided}。可在「版本与备份」同步官方依赖。",
                            plugin.name, plugin.installed
                        ),
                    );
                }
            }
        }
        if artifact_issues == 0 {
            add(
                "通过",
                &profile.name,
                "插件安装与客户端产物",
                &format!("检查 {checked_pkg_count} 个已发现包，未发现缺失文件。"),
            );
        }
    }

    // 11. 中断维护任务
    for rec in maintenance::list_history(cfg).into_iter().filter(|r| r.needs_recovery) {
        add(
            "注意",
            "维护",
            &rec.label,
            "存在中断或恢复未完成的维护任务，可在「版本与备份」恢复或标记已失效解锁。",
        );
    }

    // 12. MCP 检查（重名、npx 孤儿风险、surrogate schema）
    let global_patch = cfg.home_base().join("cordis.patch.yml");
    let servers = mcp::read_servers(&global_patch);
    let mut probe_futs = Vec::new();
    for s in servers {
        if s.disabled {
            add("信息", "MCP", &s.server_name, "已禁用，跳过探测。");
            continue;
        }
        if s.duplicate_name {
            add(
                "注意",
                "MCP",
                &s.server_name,
                &format!(
                    "存在重名 serverName（条目 {}），会导致启动报错 serverName already in use。可在「补丁与 MCP」禁用多余条目。",
                    s.id
                ),
            );
        }
        if s.npx_risk {
            add(
                "注意",
                "MCP",
                &s.server_name,
                "使用 npx 启动（三层进程链），桌面端自带更新时容易残留孤儿进程导致 did not exit after SIGKILL。",
            );
        }
        if s.protected {
            add("通过", "MCP", &s.server_name, "已挂 schema 清洗代理，工具 schema 经代理过滤。");
            continue;
        }
        probe_futs.push(async move {
            let res = mcp::probe_server(&s, Duration::from_secs(20)).await;
            (s, res)
        });
    }
    for (s, (tools, bad, err)) in futures_util::future::join_all(probe_futs).await {
        if !err.is_empty() {
            add(
                "注意",
                "MCP",
                &s.server_name,
                &format!("工具 schema 探测未完成（不影响启动）：{err}"),
            );
        } else if bad > 0 {
            add(
                "错误",
                "MCP",
                &s.server_name,
                &format!(
                    "{bad}/{tools} 个工具的 schema 含 DeepSeek API 不接受的 surrogate 转义 pattern，会导致带工具聊天整轮失败。可在「补丁与 MCP」或诊断页一键插入清洗代理。"
                ),
            );
        } else {
            add("通过", "MCP", &s.server_name, &format!("{tools} 个工具 schema 检查通过。"));
        }
    }

    findings.sort_by_key(|f| match f.level.as_str() {
        "错误" => 0,
        "注意" => 1,
        "通过" => 2,
        _ => 3,
    });

    let error_count = findings.iter().filter(|f| f.level == "错误").count();
    let warn_count = findings.iter().filter(|f| f.level == "注意").count();
    let ok_count = findings.iter().filter(|f| f.level == "通过").count();

    HealthReport {
        checked_at: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        summary: format!("{error_count} 错误 · {warn_count} 提醒 · {ok_count} 通过"),
        error_count,
        warn_count,
        ok_count,
        findings,
    }
}

fn inspect_plugin(plugin: &PluginItem) -> Vec<HealthFinding> {
    let mut out = Vec::new();
    if plugin.installed.is_empty() {
        out.push(HealthFinding {
            level: "错误".to_string(),
            area: plugin.profile.clone(),
            title: plugin.name.clone(),
            detail: format!("未找到安装清单；请检查依赖安装或本地链接目标。\n{}", plugin.package_directory),
            needs_attention: true,
        });
        return out;
    }
    let manifest_path = Path::new(&plugin.package_directory).join("package.json");
    if let Ok(raw) = fs::read_to_string(&manifest_path) {
        if let Ok(root) = serde_json::from_str::<Value>(&raw) {
            let has_client = root.get("dsh").and_then(|d| d.get("client")).is_some();
            if has_client {
                if let Some(client_export) = root.get("exports").and_then(|e| e.get("./client")) {
                    let entry = extract_client_entry(client_export);
                    if !entry.is_empty() {
                        let target = Path::new(&plugin.package_directory).join(&entry);
                        if !target.is_file() {
                            out.push(HealthFinding {
                                level: "错误".to_string(),
                                area: plugin.profile.clone(),
                                title: plugin.name.clone(),
                                detail: format!(
                                    "缺少客户端构建产物：{entry}\n{}",
                                    if plugin.is_local {
                                        "此插件为本地链接，请在源码目录执行 build 脚本。"
                                    } else {
                                        "请重新安装此插件或检查发布包内容。"
                                    }
                                ),
                                needs_attention: true,
                            });
                        }
                    }
                }
            }
        }
    }
    out
}

fn extract_client_entry(val: &Value) -> String {
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    if let Some(obj) = val.as_object() {
        for key in ["browser", "import", "default"] {
            if let Some(nested) = obj.get(key) {
                let p = extract_client_entry(nested);
                if !p.is_empty() {
                    return p;
                }
            }
        }
    }
    String::new()
}
