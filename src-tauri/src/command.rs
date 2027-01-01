use crate::process_win;
use regex::Regex;
use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
pub struct CommandResult {
    pub exit_code: i32,
    pub output: String,
    pub stdout: String,
    pub timed_out: bool,
    pub cancelled: bool,
}

impl CommandResult {
    pub fn ok(&self) -> bool {
        self.exit_code == 0 && !self.timed_out && !self.cancelled
    }
}

pub fn redact(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r#"(?i)((?:[\w.-]*token|[\w.-]*api[_-]?key|authorization|password|secret)["']?\s*[:=]\s*)(?:"[^"\r\n]*"|'[^'\r\n]*'|(?:Bearer|Basic)\s+[^\s,}]+|[^\s"',&}]+)"#,
        )
        .unwrap()
    });
    re.replace_all(text, "${1}[hidden]").into_owned()
}

/// 截断过长输出时同时保留首部与尾部关键信息。
pub fn brief(text: &str, limit: usize) -> String {
    let normalized = text.replace("\r\n", "\n");
    let trimmed = normalized.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= limit {
        return trimmed.to_string();
    }
    let tail = (limit / 5).clamp(20, (limit / 2).max(20));
    let head = limit.saturating_sub(tail);
    let head_s: String = chars[..head].iter().collect();
    let tail_s: String = chars[chars.len() - tail..].iter().collect();
    format!("{head_s}\n…输出已截断…\n{tail_s}")
}

pub fn describe_failure(stage: &str, command: &str, result: &CommandResult) -> String {
    let state = if result.timed_out {
        "命令超时".to_string()
    } else if result.cancelled {
        "命令已取消".to_string()
    } else {
        format!("命令退出码 {}", result.exit_code)
    };
    format!(
        "{stage}失败：{state}。\n命令：{command}\n{}",
        redact(&brief(&result.output, 1600))
    )
}

pub fn describe_http_status(
    stage: &str,
    status: u16,
    reason: &str,
    content_length: Option<u64>,
) -> String {
    let len = match content_length {
        Some(n) => format!("，Content-Length {n}"),
        None => "，响应未声明 Content-Length".to_string(),
    };
    format!("{stage}失败：HTTP {status} {reason}{len}。")
}

pub fn describe_hash_failure(stage: &str, algo: &str, expected: &str, actual: &str) -> String {
    format!("{stage}失败：{algo} 校验不一致。\n期望：{expected}\n实际：{actual}")
}

pub fn describe_size_failure(stage: &str, expected: u64, actual: u64) -> String {
    format!(
        "{stage}失败：下载大小不一致。期望 {expected} 字节（{:.2} MB），实际 {actual} 字节（{:.2} MB）。",
        expected as f64 / 1024.0 / 1024.0,
        actual as f64 / 1024.0 / 1024.0
    )
}

/// 查找 npm / pnpm 的 JS 入口（通过 `node <entry>` 调用，避免 cmd.exe 吞掉 `^` 字符！）。
pub fn package_manager_entry(manager: &str) -> Result<PathBuf, String> {
    let relative = match manager {
        "npm" => Path::new("npm").join("bin").join("npm-cli.js"),
        "pnpm" => Path::new("pnpm").join("bin").join("pnpm.cjs"),
        other => return Err(format!("不支持的包管理器：{other}")),
    };
    let path_env = env::var_os("PATH").unwrap_or_default();
    for entry in env::split_paths(&path_env) {
        let candidate = entry.join("node_modules").join(&relative);
        if candidate.is_file() {
            return Ok(candidate);
        }
        // 兼容某些 pnpm 全局目录结构
        if manager == "pnpm" {
            let alt = entry.join("pnpm.cjs");
            if alt.is_file() {
                return Ok(alt);
            }
        }
    }
    Err(format!(
        "未找到 {manager} 的 Node 入口，请检查 Node 与 {manager} 的安装位置。"
    ))
}

pub fn node_executable() -> PathBuf {
    let path_env = env::var_os("PATH").unwrap_or_default();
    for entry in env::split_paths(&path_env) {
        let candidate = entry.join("node.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("node")
}

pub fn git_executable() -> PathBuf {
    let path_env = env::var_os("PATH").unwrap_or_default();
    for entry in env::split_paths(&path_env) {
        let candidate = entry.join("git.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("git")
}

#[derive(Clone)]
pub struct CommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: HashMap<String, String>,
}

impl CommandSpec {
    pub fn new(program: impl Into<PathBuf>, args: Vec<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args,
            cwd: cwd.into(),
            env: HashMap::new(),
        }
    }

    pub fn package_manager(
        manager: &str,
        args: Vec<String>,
        cwd: impl Into<PathBuf>,
    ) -> Result<Self, String> {
        let entry = package_manager_entry(manager)?;
        let mut full_args = vec![entry.to_string_lossy().into_owned()];
        full_args.extend(args);
        let mut spec = Self::new(node_executable(), full_args, cwd);
        spec.env
            .insert("npm_config_fetch_timeout".to_string(), "120000".to_string());
        spec.env
            .insert("npm_config_fetch_retries".to_string(), "2".to_string());
        Ok(spec)
    }

    pub fn display_line(&self) -> String {
        let name = self
            .program
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("cmd");
        format!("{name} {}", self.args.join(" "))
    }
}

pub async fn run_command(
    spec: &CommandSpec,
    timeout: Duration,
    on_line: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> CommandResult {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .current_dir(&spec.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return CommandResult {
                exit_code: -1,
                output: e.to_string(),
                stdout: String::new(),
                timed_out: false,
                cancelled: false,
            };
        }
    };

    let child_pid = child.id().unwrap_or(0);
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(bool, String)>();
    let tx_out = tx.clone();
    let out_task = tokio::spawn(async move {
        if let Some(out) = stdout {
            let mut lines = BufReader::new(out).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx_out.send((true, line)).is_err() {
                    break;
                }
            }
        }
    });
    let tx_err = tx.clone();
    let err_task = tokio::spawn(async move {
        if let Some(err) = stderr {
            let mut lines = BufReader::new(err).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx_err.send((false, line)).is_err() {
                    break;
                }
            }
        }
    });
    drop(tx);

    let mut all_buf = String::new();
    let mut std_buf = String::new();

    let wait_future = async {
        while let Some((is_stdout, line)) = rx.recv().await {
            if let Some(cb) = on_line {
                cb(&redact(&line));
            }
            if is_stdout {
                std_buf.push_str(&line);
                std_buf.push('\n');
            }
            all_buf.push_str(&line);
            all_buf.push('\n');
            if all_buf.len() > 120_000 {
                let drop_at = all_buf.len() - 80_000;
                // 保持 UTF-8 字符边界
                let mut safe = drop_at;
                while safe < all_buf.len() && !all_buf.is_char_boundary(safe) {
                    safe += 1;
                }
                all_buf.drain(..safe);
            }
        }
        let status = child.wait().await;
        let _ = out_task.await;
        let _ = err_task.await;
        status.map(|s| s.code().unwrap_or(-1)).unwrap_or(-1)
    };

    match tokio::time::timeout(timeout, wait_future).await {
        Ok(code) => CommandResult {
            exit_code: code,
            output: all_buf.trim().to_string(),
            stdout: std_buf.trim().to_string(),
            timed_out: false,
            cancelled: false,
        },
        Err(_) => {
            if child_pid > 0 {
                process_win::kill_tree(child_pid);
            }
            let _ = child.kill().await;
            CommandResult {
                exit_code: -1,
                output: all_buf.trim().to_string(),
                stdout: std_buf.trim().to_string(),
                timed_out: true,
                cancelled: false,
            }
        }
    }
}
