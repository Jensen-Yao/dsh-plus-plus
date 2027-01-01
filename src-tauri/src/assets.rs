use crate::config::AppConfig;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;

pub const RUNTIME_HOST_MJS: &str = include_str!("../../scripts/runtime-host.mjs");
pub const MCP_SANITIZER_MJS: &str = include_str!("../../scripts/mcp-schema-sanitizer.mjs");
pub const COMPAT_POLYFILL_JS: &str = include_str!("../../compat-polyfill.js");

pub fn content(logical_name: &str) -> Result<&'static str, String> {
    match logical_name {
        "scripts/runtime-host.mjs" => Ok(RUNTIME_HOST_MJS),
        "scripts/mcp-schema-sanitizer.mjs" => Ok(MCP_SANITIZER_MJS),
        "compat-polyfill.js" => Ok(COMPAT_POLYFILL_JS),
        other => Err(format!("未知内嵌资产：{other}")),
    }
}

/// 将内嵌脚本按内容哈希写入持久缓存目录，避免发布目录清理或升级时破坏正在运行的子进程。
pub fn get(logical_name: &str) -> Result<PathBuf, String> {
    let text = content(logical_name)?;
    let bytes = text.as_bytes();
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hex::encode(hasher.finalize());
    let short = &digest[..16];

    let normalized = logical_name.replace('\\', "/");
    let target = AppConfig::config_dir()
        .join("assets")
        .join(short)
        .join(&normalized);

    if let Ok(existing) = fs::read(&target) {
        if existing == bytes {
            return Ok(target);
        }
    }

    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建资产缓存目录失败：{e}"))?;
    }
    let tmp = target.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    fs::write(&tmp, bytes).map_err(|e| format!("写入资产缓存失败：{e}"))?;
    if let Err(e) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        // 并发写入时若目标已就绪则忽略
        if !target.exists() {
            return Err(format!("替换资产缓存失败：{e}"));
        }
    }
    Ok(target)
}
