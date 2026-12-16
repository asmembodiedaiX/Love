//! 锁文件 `love.lock`：唯一的解析结果真相来源。

use anyhow::{Context, Result};
use std::path::Path;

use crate::resolver::LockedPackage;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LockFile {
    pub version: u32,
    #[serde(rename = "requires-python", default)]
    pub requires_python: String,
    #[serde(default)]
    pub python: String,
    #[serde(default)]
    pub platform: String,
    #[serde(rename = "package", default)]
    pub packages: Vec<LockedPackage>,
}

impl Default for LockFile {
    fn default() -> Self {
        LockFile {
            version: 1,
            requires_python: String::new(),
            python: String::new(),
            platform: String::new(),
            packages: Vec::new(),
        }
    }
}

impl LockFile {
    pub fn load(path: &Path) -> Result<LockFile> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("读取锁文件失败: {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("解析锁文件失败: {}", path.display()))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self)?;
        std::fs::write(path, text).with_context(|| format!("写入锁文件失败: {}", path.display()))
    }
}
