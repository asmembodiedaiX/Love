//! `love cache`：清理全局缓存。
//!
//! 删除 staging 是安全的：前缀里的文件是硬链接，删掉缓存这一侧不会影响
//! 已建好的环境；同理 `--all` 删掉解释器也不影响已布置到前缀的 CPython
//! （布置时是实体复制），只是下次新建环境需要重新下载。

use anyhow::{Context, Result};
use std::path::Path;

use crate::util;

pub struct ClearReport {
    pub bytes: u64,
    pub files: usize,
    /// 每个被删除的顶层条目（相对 LOVE_HOME 的名字，体积）
    pub entries: Vec<(String, u64)>,
}

/// 清空缓存：默认清 `cache/` 与 `tmp/`，`include_python` 时连解释器一起清
pub fn clear(include_python: bool) -> Result<ClearReport> {
    let home = util::love_home()?;
    let mut roots = vec![home.join("cache"), home.join("tmp")];
    if include_python {
        roots.push(home.join("python"));
    }

    let mut report = ClearReport {
        bytes: 0,
        files: 0,
        entries: Vec::new(),
    };
    for root in roots {
        if !root.exists() {
            continue;
        }
        for entry in
            std::fs::read_dir(&root).with_context(|| format!("读取目录失败: {}", root.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            let (bytes, files) = measure(&path);
            if entry.file_type()?.is_dir() {
                util::remove_dir_all_force(&path)
                    .with_context(|| format!("删除缓存目录失败: {}", path.display()))?;
            } else {
                util::remove_file_force(&path)
                    .with_context(|| format!("删除缓存文件失败: {}", path.display()))?;
            }
            report.bytes += bytes;
            report.files += files;
            let name = format!(
                "{}/{}",
                root.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
                entry.file_name().to_string_lossy()
            );
            report.entries.push((name, bytes));
        }
    }
    Ok(report)
}

/// 统计一个文件/目录占用的体积与文件数（删除前调用）
fn measure(path: &Path) -> (u64, usize) {
    if path.is_file() {
        return (path.metadata().map(|m| m.len()).unwrap_or(0), 1);
    }
    let mut bytes = 0u64;
    let mut files = 0usize;
    for entry in walkdir::WalkDir::new(path).into_iter().flatten() {
        if entry.file_type().is_file() {
            bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
            files += 1;
        }
    }
    (bytes, files)
}
