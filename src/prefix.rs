//! 可重定位前缀：布局、元数据、入口分发器、激活脚本。
//!
//! 不变量：前缀内**不允许出现任何指向绝对路径的生成物**。
//! 所有生成文件都用相对定位，所以整个目录可以被 `mv` / `robocopy` 搬走。

use anyhow::{Context, Result};
use std::fs;
use std::path::Path;

use crate::tags;
use crate::util;

pub const FORMAT: u32 = 1;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PackageRef {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PrefixMeta {
    pub format: u32,
    pub python: String,
    pub platform: String,
    pub created: String,
    #[serde(default)]
    pub packages: Vec<PackageRef>,
}

pub fn meta_path(prefix: &Path) -> std::path::PathBuf {
    prefix.join("love").join("prefix.json")
}

pub fn read_meta(prefix: &Path) -> Result<PrefixMeta> {
    let p = meta_path(prefix);
    let text =
        fs::read_to_string(&p).with_context(|| format!("读取前缀元数据失败: {}", p.display()))?;
    serde_json::from_str(&text).with_context(|| "解析前缀元数据失败")
}

pub fn write_meta(prefix: &Path, meta: &PrefixMeta) -> Result<()> {
    util::ensure_dir(&prefix.join("love"))?;
    fs::write(meta_path(prefix), serde_json::to_string_pretty(meta)?)?;
    Ok(())
}

pub fn create(prefix: &Path, python_dir: &Path, version: &str) -> Result<()> {
    if prefix.exists() {
        util::remove_dir_all_force(prefix)
            .with_context(|| format!("清理旧环境失败: {}", prefix.display()))?;
    }
    util::ensure_dir(prefix)?;
    crate::python::install_into_prefix(python_dir, prefix, version)?;
    write_runner(prefix)?;
    write_activate_scripts(prefix)?;
    write_meta(
        prefix,
        &PrefixMeta {
            format: FORMAT,
            python: version.to_string(),
            platform: crate::tags::Platform::current().triple(),
            created: now_string(),
            packages: Vec::new(),
        },
    )?;
    Ok(())
}

/// 生成 `pyvenv.cfg`，供 PyCharm 等 IDE 按标准 venv 布局识别环境。
///
/// love 前缀自包含，base 就是自身（python.exe 与 Lib/ 都在前缀内），
/// 因此 `home` 指向前缀自身即可，不需要依赖任何外部解释器。
///
/// 这是**唯一**含绝对路径的生成物：`sync` 时按当前位置重写，`export` 排除、
/// `import` 时重建，`verify` 单独豁免。手动整目录拷贝后需重跑 `love sync` 刷新。
pub fn write_pyvenv_cfg(prefix: &Path, version: &str) -> Result<()> {
    let abs = std::path::absolute(prefix)
        .with_context(|| format!("解析前缀绝对路径失败: {}", prefix.display()))?;
    let text = format!(
        "home = {}\nimplementation = CPython\nversion_info = {}\ninclude-system-site-packages = false\n",
        abs.display(),
        version
    );
    fs::write(prefix.join("pyvenv.cfg"), text)
        .with_context(|| format!("写入 pyvenv.cfg 失败: {}", prefix.display()))?;
    Ok(())
}

/// 生成标准 venv 激活脚本（`Scripts/Activate.ps1`、`activate.bat`、`deactivate.bat`）。
///
/// PyCharm 等 IDE 打开内置终端时调用这些脚本激活环境（提示符出现 `(项目名)` 前缀）。
/// 全部由脚本自身位置推导前缀，不含绝对路径，随目录搬迁仍可用。
pub fn write_activation_scripts(prefix: &Path) -> Result<()> {
    let scripts = prefix.join("Scripts");
    util::ensure_dir(&scripts)?;
    // 提示符前缀用项目目录名（.venv 的父目录），与 uv 的显示习惯一致
    let project = prefix
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| ".venv".to_string());

    // 注意：脚本内容必须纯 ASCII——PowerShell 5.1 会把无 BOM 的 UTF-8
    // 中文注释按 GBK 误读，可能破坏脚本结构
    const PS1: &str = r#"# love venv activation script (invoked by IDE terminals; paths derived from script location)
$scriptDir = if ($PSScriptRoot) { $PSScriptRoot } else { Split-Path -Parent $MyInvocation.MyCommand.Path }
$env:VIRTUAL_ENV = (Resolve-Path (Join-Path $scriptDir '..')).Path
$global:_LOVE_OLD_PATH = $env:PATH
$global:_LOVE_OLD_PROMPT = $function:prompt
$env:PATH = "$scriptDir;$env:VIRTUAL_ENV;$env:PATH"
$env:PYTHONNOUSERSITE = '1'
function global:prompt { "(__PROMPT__) PS $(Get-Location)> " }
function global:deactivate {
    $env:PATH = $global:_LOVE_OLD_PATH
    $function:prompt = $global:_LOVE_OLD_PROMPT
    Remove-Item Env:VIRTUAL_ENV -ErrorAction SilentlyContinue
}
"#;
    const BAT: &str = r#"@echo off
rem love venv activation script (cmd terminals)
set "_OLD_VIRTUAL_PATH=%PATH%"
set "_OLD_VIRTUAL_PROMPT=%PROMPT%"
for %%I in ("%~dp0..") do set "VIRTUAL_ENV=%%~fI"
set "PATH=%~dp0;%VIRTUAL_ENV%;%PATH%"
set "PYTHONNOUSERSITE=1"
set "PROMPT=(__PROMPT__) $P$G"
"#;
    const DEACTIVATE_BAT: &str = r#"@echo off
if defined _OLD_VIRTUAL_PATH set "PATH=%_OLD_VIRTUAL_PATH%"
if defined _OLD_VIRTUAL_PROMPT set "PROMPT=%_OLD_VIRTUAL_PROMPT%"
set "_OLD_VIRTUAL_PATH="
set "_OLD_VIRTUAL_PROMPT="
set "VIRTUAL_ENV="
"#;

    fs::write(
        scripts.join("Activate.ps1"),
        PS1.replace("__PROMPT__", &project),
    )?;
    fs::write(
        scripts.join("activate.bat"),
        BAT.replace("__PROMPT__", &project),
    )?;
    fs::write(scripts.join("deactivate.bat"), DEACTIVATE_BAT)?;
    Ok(())
}

/// 入口脚本统一由这个分发器执行，脚本本身只需要相对定位
pub fn write_runner(prefix: &Path) -> Result<()> {
    let dir = prefix.join("love");
    util::ensure_dir(&dir)?;
    let runner = r#"import sys
import importlib.metadata as md


def _load(name):
    eps = md.entry_points()
    if hasattr(eps, "select"):
        return list(eps.select(name=name))
    out = []
    for group in eps.values():
        for ep in group:
            if ep.name == name:
                out.append(ep)
    return out


def main():
    if len(sys.argv) < 2:
        raise SystemExit("love: 缺少入口点名称")
    name = sys.argv.pop(1)
    sys.argv[0] = name
    for ep in _load(name):
        func = ep.load()
        raise SystemExit(func())
    raise SystemExit("love: 环境中没有入口点 %s" % name)


main()
"#;
    fs::write(dir.join("_run.py"), runner)?;
    Ok(())
}

pub fn write_activate_scripts(prefix: &Path) -> Result<()> {
    let ps1 = r#"# 由 love 生成：只依赖脚本自身位置，不含绝对路径
$__love_prefix = $PSScriptRoot
if (-not (Test-Path (Join-Path $__love_prefix "Scripts"))) { $null }
$env:PATH = "$__love_prefix;$__love_prefix\Scripts;" + $env:PATH
$env:LOVE_PREFIX = $__love_prefix
if ($env:PYTHONHOME) { Remove-Item Env:PYTHONHOME -ErrorAction SilentlyContinue }
Write-Host "love: 已激活 $__love_prefix"
"#;
    fs::write(prefix.join("activate.ps1"), ps1)?;

    let sh = r#"#!/bin/sh
__love_prefix=$(cd "$(dirname "${BASH_SOURCE:-$0}")" && pwd)
export PATH="$__love_prefix/bin:$PATH"
export LOVE_PREFIX="$__love_prefix"
unset PYTHONHOME
echo "love: 已激活 $__love_prefix"
"#;
    fs::write(prefix.join("activate.sh"), sh)?;
    Ok(())
}

pub fn now_string() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}", now.as_secs())
}

/// 从 dist-info 目录枚举已安装包
pub fn installed_packages(prefix: &Path) -> Vec<PackageRef> {
    let site = tags::site_packages(prefix, 0, 0);
    let site = if site.exists() {
        site
    } else {
        detect_site(prefix)
    };
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(&site) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(".dist-info") {
                if let Some((pkg, ver)) = stem.rsplit_once('-') {
                    out.push(PackageRef {
                        name: pkg.to_string(),
                        version: ver.to_string(),
                    });
                }
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn detect_site(prefix: &Path) -> std::path::PathBuf {
    if prefix.join("Lib").is_dir() {
        return prefix.join("Lib").join("site-packages");
    }
    if let Ok(entries) = fs::read_dir(prefix.join("lib")) {
        for e in entries.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.starts_with("python3.") {
                return e.path().join("site-packages");
            }
        }
    }
    prefix.join("Lib").join("site-packages")
}
