//! 方向键菜单的选择提示音。
//!
//! 这是全局 UI 偏好，放在 `~/.love/config.toml`（可用 LOVE_HOME 改变根目录），
//! 不写入具体项目的 love.toml。默认开启，可用 `love audio config off` 关闭。

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::util;

fn config_path() -> Result<PathBuf> {
    util::global_config_path()
}

fn enabled_at(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return true;
    };
    toml::from_str::<toml::Value>(&text)
        .ok()
        .and_then(|doc| doc.get("audio").and_then(|v| v.as_bool()))
        .unwrap_or(true)
}

pub fn enabled() -> bool {
    config_path().map(|p| enabled_at(&p)).unwrap_or(true)
}

fn set_enabled_at(path: &Path, enabled: bool) -> Result<()> {
    let mut doc = if path.exists() {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("读取 {} 失败", path.display()))?;
        toml::from_str::<toml::Value>(&text)
            .with_context(|| format!("解析 {} 失败", path.display()))?
    } else {
        toml::Value::Table(Default::default())
    };
    let root = doc.as_table_mut().context("config.toml 顶层不是表")?;
    root.insert("audio".to_string(), toml::Value::Boolean(enabled));
    if let Some(parent) = path.parent() {
        util::ensure_dir(parent)?;
    }
    let mut out = toml::to_string_pretty(&doc)?;
    if !out.ends_with('\n') {
        out.push('\n');
    }
    std::fs::write(path, out).with_context(|| format!("写入 {} 失败", path.display()))?;
    Ok(())
}

/// 保存全局开关并返回配置文件路径
pub fn set_enabled(enabled: bool) -> Result<PathBuf> {
    let path = config_path()?;
    set_enabled_at(&path, enabled)?;
    Ok(path)
}

/// 方向键实际改变选中项时调用；终端铃铛是否可听由终端自身设置决定
pub fn navigation_tick() {
    if !enabled() {
        return;
    }
    print!("\x07");
    let _ = std::io::stdout().flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_roundtrip_preserves_other_config() {
        let path = std::env::temp_dir().join(format!(
            "love-audio-test-{}/config.toml",
            std::process::id()
        ));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "other = 1\n").unwrap();
        assert!(enabled_at(&path), "未设置 audio 时默认开启");
        set_enabled_at(&path, false).unwrap();
        assert!(!enabled_at(&path));
        set_enabled_at(&path, true).unwrap();
        assert!(enabled_at(&path));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("other = 1"));
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }
}
