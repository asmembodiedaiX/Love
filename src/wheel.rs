//! wheel 安装：先解到内容寻址的 staging 目录，再链接进前缀。
//!
//! 两阶段的意义：
//! 1) 同一个 wheel 只解压一次，多个环境共享；
//! 2) 链接而不是直接解压，导出时可以显式「物化」，避免环境偷偷依赖全局缓存。

use anyhow::{anyhow, Context, Result};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::tags;
use crate::util;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StagedWheel {
    pub name: String,
    pub version: String,
    pub dist_info: String,
    #[serde(default)]
    pub console_scripts: Vec<(String, String)>,
}

pub fn stage_dir(sha: &str) -> Result<PathBuf> {
    // v2：修复早期版本漏写 METADATA/entry_points.txt 的问题
    Ok(util::love_home()?
        .join("cache")
        .join("stage")
        .join("v2")
        .join(sha))
}

/// 把 wheel 解压到 staging 目录（已存在则直接复用）
pub fn stage(wheel_path: &Path, sha: &str) -> Result<StagedWheel> {
    let dir = stage_dir(sha)?;
    let meta_path = dir.join("love-stage.json");
    if meta_path.exists() {
        let text = fs::read_to_string(&meta_path)?;
        return Ok(serde_json::from_str(&text)?);
    }
    if dir.exists() {
        util::remove_dir_all_force(&dir)?;
    }
    util::ensure_dir(&dir)?;

    let file = fs::File::open(wheel_path)
        .with_context(|| format!("打开 wheel 失败: {}", wheel_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)?;

    // 先找出 dist-info 目录名
    let mut dist_info: Option<String> = None;
    for i in 0..archive.len() {
        let name = archive.by_index(i)?.name().to_string();
        if let Some(idx) = name.find(".dist-info/") {
            dist_info = Some(name[..idx + ".dist-info".len()].to_string());
            break;
        }
    }
    let dist_info =
        dist_info.ok_or_else(|| anyhow!("wheel 内没有 dist-info: {}", wheel_path.display()))?;

    let mut console_scripts = Vec::new();
    let mut entry_points_raw = String::new();
    let mut metadata_name = String::new();
    let mut metadata_version = String::new();

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().to_string();
        let rel = map_relative(&name, &dist_info);
        let (root, rel_path) = match rel {
            Some(r) => r,
            None => continue,
        };

        let target = dir.join(&root).join(&rel_path);
        if let Some(parent) = target.parent() {
            util::ensure_dir(parent)?;
        }

        // METADATA 与 entry_points.txt 既要解析，也必须落盘：
        // 缺 METADATA 会让 importlib.metadata 读不到包信息，
        // 缺 entry_points.txt 会让命令行入口全部消失。
        if name.ends_with(&format!("{}/entry_points.txt", dist_info)) {
            entry.read_to_string(&mut entry_points_raw)?;
            fs::write(&target, &entry_points_raw)?;
            continue;
        }
        if name.ends_with(&format!("{}/METADATA", dist_info)) {
            let mut buf = String::new();
            entry.read_to_string(&mut buf)?;
            for line in buf.lines() {
                if let Some(v) = line.strip_prefix("Name:") {
                    metadata_name = v.trim().to_string();
                } else if let Some(v) = line.strip_prefix("Version:") {
                    metadata_version = v.trim().to_string();
                }
                if line.trim().is_empty() {
                    break;
                }
            }
            fs::write(&target, &buf)?;
            continue;
        }

        let mut out = fs::File::create(&target)
            .with_context(|| format!("写入 staging 文件失败: {}", target.display()))?;
        std::io::copy(&mut entry, &mut out)?;
    }

    if !entry_points_raw.is_empty() {
        console_scripts = parse_entry_points(&entry_points_raw);
    }

    let staged = StagedWheel {
        name: metadata_name.to_ascii_lowercase(),
        version: metadata_version,
        dist_info,
        console_scripts,
    };
    fs::write(meta_path, serde_json::to_string_pretty(&staged)?)?;
    Ok(staged)
}

/// 把 wheel 内部路径映射成 staging 下的分类目录
fn map_relative(name: &str, dist_info: &str) -> Option<(String, String)> {
    let data_marker = format!("{}.data/", dist_info.trim_end_matches(".dist-info"));
    if let Some(pos) = name.find(&data_marker) {
        let after = &name[pos + data_marker.len()..];
        let (scheme, rest) = match after.split_once('/') {
            Some(x) => x,
            None => return None,
        };
        let root = match scheme {
            "purelib" | "platlib" => "site-packages",
            "scripts" => "scripts",
            "headers" => "include",
            _ => "root",
        };
        return Some((root.to_string(), rest.to_string()));
    }
    Some(("site-packages".to_string(), name.to_string()))
}

fn parse_entry_points(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut section = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].to_string();
            continue;
        }
        if section != "console_scripts" && section != "gui_scripts" {
            continue;
        }
        if let Some((name, target)) = line.split_once('=') {
            let name = name.trim();
            let target = target.trim();
            if !name.is_empty() && !target.is_empty() {
                out.push((name.to_string(), target.to_string()));
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct LinkReport {
    pub linked: usize,
    pub copied: usize,
}

/// 把 staging 内容链接进前缀（同盘硬链接，跨盘退化为复制）
pub fn link_into_prefix(
    prefix: &Path,
    stage: &Path,
    console_scripts: &[(String, String)],
) -> Result<LinkReport> {
    let site = tags::site_packages(prefix, 0, 0);
    let site =
        if site.ends_with("site-packages") && site.parent().map(|p| p.exists()).unwrap_or(false) {
            site
        } else {
            detect_site_packages(prefix)
        };
    let scripts = if cfg!(target_os = "windows") {
        prefix.join("Scripts")
    } else {
        prefix.join("bin")
    };
    util::ensure_dir(&site)?;
    util::ensure_dir(&scripts)?;

    let mut report = LinkReport {
        linked: 0,
        copied: 0,
    };

    link_tree(&stage.join("site-packages"), &site, &mut report)?;
    link_tree(&stage.join("root"), prefix, &mut report)?;
    link_tree(&stage.join("include"), &prefix.join("include"), &mut report)?;
    link_tree(&stage.join("scripts"), &scripts, &mut report)?;

    for (name, target) in console_scripts {
        write_shim(prefix, name, target)?;
    }

    Ok(report)
}

fn detect_site_packages(prefix: &Path) -> PathBuf {
    let win = prefix.join("Lib").join("site-packages");
    if prefix.join("Lib").is_dir() {
        return win;
    }
    if let Ok(entries) = fs::read_dir(prefix.join("lib")) {
        for e in entries.flatten() {
            let p = e.path();
            if p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("python3."))
                .unwrap_or(false)
            {
                return p.join("site-packages");
            }
        }
    }
    win
}

fn link_tree(src: &Path, dst: &Path, report: &mut LinkReport) -> Result<()> {
    if !src.exists() {
        return Ok(());
    }
    for entry in walkdir::WalkDir::new(src).min_depth(1) {
        let entry = entry?;
        let from = entry.path();
        let rel = from.strip_prefix(src)?;
        let to = dst.join(rel);
        if entry.file_type().is_dir() {
            util::ensure_dir(&to)?;
            continue;
        }
        if let Some(parent) = to.parent() {
            util::ensure_dir(parent)?;
        }
        if to.exists() {
            fs::remove_file(&to).ok();
        }
        match fs::hard_link(from, &to) {
            Ok(_) => report.linked += 1,
            Err(_) => {
                fs::copy(from, &to)
                    .with_context(|| format!("复制失败: {} -> {}", from.display(), to.display()))?;
                report.copied += 1;
            }
        }
    }
    Ok(())
}

/// 与 love 主程序放在一起的启动器二进制
fn native_shim() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let file = if cfg!(target_os = "windows") {
        "love-shim.exe"
    } else {
        "love-shim"
    };
    let candidate = exe.parent()?.join(file);
    if candidate.exists() {
        Some(candidate)
    } else {
        None
    }
}

/// 把 venv 启动器复制到 `Scripts/python.exe`（标准 venv 布局）。
///
/// PyCharm 等 IDE 按此位置检测环境。必须用 CPython 的 **venvlauncher**
/// （`Lib/venv/scripts/nt/venvlauncher.exe`，与标准 `-m venv` 产物一致），
/// 它按 `pyvenv.cfg` 的 `home`（指向前缀自身）加载 dll 与 stdlib；
/// 直接复制根目录的 `python.exe` 不行——PBS 的自包含 launcher 会回退到系统 Python。
pub fn write_venv_python(prefix: &Path) -> Result<()> {
    if !cfg!(target_os = "windows") {
        // POSIX 下 PBS 自带的 bin/python3 已经是标准位置
        return Ok(());
    }
    let src = prefix
        .join("Lib")
        .join("venv")
        .join("scripts")
        .join("nt")
        .join("venvlauncher.exe");
    if !src.exists() {
        return Ok(());
    }
    let scripts = prefix.join("Scripts");
    util::ensure_dir(&scripts)?;
    let dest = scripts.join("python.exe");
    fs::copy(&src, &dest).with_context(|| {
        format!(
            "复制 venv 解释器失败: {} -> {}",
            src.display(),
            dest.display()
        )
    })?;
    Ok(())
}

/// 生成一个不包含任何绝对路径的入口脚本
pub fn write_shim(prefix: &Path, name: &str, target: &str) -> Result<()> {
    let scripts = if cfg!(target_os = "windows") {
        prefix.join("Scripts")
    } else {
        prefix.join("bin")
    };
    util::ensure_dir(&scripts)?;
    if cfg!(target_os = "windows") {
        // 优先用原生 .exe 启动器：兼容只认可执行文件的工具链
        if let Some(shim) = native_shim() {
            let dest = scripts.join(format!("{}.exe", name));
            fs::copy(&shim, &dest).with_context(|| {
                format!("复制启动器失败: {} -> {}", shim.display(), dest.display())
            })?;
            return Ok(());
        }
        let cmd = format!(
            "@echo off\r\n\"%~dp0..\\python.exe\" \"%~dp0..\\love\\_run.py\" \"{}\" %*\r\n",
            name
        );
        fs::write(scripts.join(format!("{}.cmd", name)), cmd)?;
        // 同时写一个 .ps1，方便在 PowerShell 里直接调用
        let ps1 = format!(
            "& \"$PSScriptRoot\\..\\python.exe\" \"$PSScriptRoot\\..\\love\\_run.py\" \"{}\" @args\r\nexit $LASTEXITCODE\r\n",
            name
        );
        fs::write(scripts.join(format!("{}.ps1", name)), ps1)?;
    } else {
        let sh = format!(
            "#!/bin/sh\nexec \"$(dirname \"$0\")/../bin/python3\" \"$(dirname \"$0\")/../love/_run.py\" \"{}\" \"$@\"\n",
            name
        );
        let path = scripts.join(name);
        fs::write(&path, sh)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&path)?.permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&path, perms)?;
        }
    }
    let _ = target;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_console_scripts() {
        let text = "[console_scripts]\nrich = rich.__main__:main\n\n[gui_scripts]\nfoo = pkg:bar\n";
        let eps = parse_entry_points(text);
        assert_eq!(eps.len(), 2);
        assert_eq!(eps[0].0, "rich");
    }

    #[test]
    fn maps_data_schemes() {
        let (root, rel) =
            map_relative("pkg-1.0.data/purelib/pkg/x.py", "pkg-1.0.dist-info").unwrap();
        assert_eq!(root, "site-packages");
        assert_eq!(rel, "pkg/x.py");

        let (root, rel) = map_relative("pkg-1.0.data/scripts/tool", "pkg-1.0.dist-info").unwrap();
        assert_eq!(root, "scripts");
        assert_eq!(rel, "tool");
    }
}
