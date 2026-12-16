//! 可重定位性自检：找出「搬走就会坏」的东西。

use anyhow::Result;
use std::fs;
use std::path::Path;

use crate::util;

#[derive(Debug, Default)]
pub struct Report {
    pub files: usize,
    pub bytes: u64,
    pub violations: Vec<String>,
}

pub fn check_prefix(prefix: &Path) -> Result<Report> {
    let mut report = Report::default();
    let abs = fs::canonicalize(prefix).unwrap_or_else(|_| prefix.to_path_buf());
    let abs_str = abs.to_string_lossy().to_string();
    let abs_alt = abs_str.replace('\\', "/");

    for entry in walkdir::WalkDir::new(prefix).follow_links(false) {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            continue;
        }
        let meta = fs::symlink_metadata(path)?;
        report.files += 1;
        report.bytes += meta.len();

        // 1) 指向前缀外部的符号链接，搬走必断
        if meta.file_type().is_symlink() {
            if let Ok(target) = fs::read_link(path) {
                let t = target.to_string_lossy().to_string();
                let is_abs = t.starts_with('/') || t.chars().nth(1) == Some(':');
                if is_abs && !t.starts_with(&abs_str) {
                    report
                        .violations
                        .push(format!("外部符号链接 {} -> {}", rel(prefix, path), t));
                }
            }
            continue;
        }

        // pyvenv.cfg 是 IDE 识别所需的唯一例外：sync 时总是按当前位置重写，
        // export 时也不会进入迁移包，因此不算可搬迁性违规
        if path.parent() == Some(prefix)
            && path.file_name().map(|n| n == "pyvenv.cfg").unwrap_or(false)
        {
            continue;
        }

        if !util::looks_like_text(path) {
            continue;
        }
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };

        // 2) 文件正文里嵌了当前前缀的绝对路径
        if content.contains(&abs_str) || content.contains(&abs_alt) {
            report
                .violations
                .push(format!("内嵌绝对路径 {}", rel(prefix, path)));
            continue;
        }

        // 3) 绝对 shebang（scripts 目录里最常见）
        if let Some(first) = content.lines().next() {
            if first.starts_with("#!") && (first.contains(":\\") || first.contains(":/usr")) {
                report
                    .violations
                    .push(format!("绝对 shebang {}: {}", rel(prefix, path), first));
            }
        }
    }
    Ok(report)
}

fn rel(base: &Path, path: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}
