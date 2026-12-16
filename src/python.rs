//! 解释器获取：从 python-build-standalone 取一份**可整目录搬迁**的 CPython。
//!
//! 这是「环境能整体搬走」的前提：前缀里的解释器是完整发行版，
//! `sys.prefix` 由可执行文件自身位置推导，不依赖 pyvenv.cfg 里的绝对路径。

use anyhow::{anyhow, Context, Result};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

use crate::http::Client;
use crate::pep440::Version;
use crate::tags::Platform;
use crate::util;

const RELEASE_API: &str =
    "https://api.github.com/repos/astral-sh/python-build-standalone/releases/latest";

/// 把 GitHub 原始地址套上加速度前缀；自定义前缀可用 `{url}` 指定插入位置
pub(crate) fn mirror_url(original: &str, mirror: Option<&str>) -> String {
    let Some(prefix) = mirror.map(str::trim).filter(|s| !s.is_empty()) else {
        return original.to_string();
    };
    if prefix.contains("{url}") {
        return prefix.replace("{url}", original);
    }
    format!("{}/{}", prefix.trim_end_matches('/'), original)
}

pub fn store_dir() -> Result<PathBuf> {
    Ok(util::love_home()?.join("python"))
}

/// 在本地已下载的解释器里找满足要求的最高版本
pub fn find_installed(req: &str) -> Result<Option<(Version, PathBuf)>> {
    let store = store_dir()?;
    if !store.exists() {
        return Ok(None);
    }
    let mut best: Option<(Version, PathBuf)> = None;
    for entry in fs::read_dir(&store)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(ver_str) = name.split('-').next() else {
            continue;
        };
        let Ok(ver) = Version::parse(ver_str) else {
            continue;
        };
        if !version_matches(req, &ver) {
            continue;
        }
        if best.as_ref().map(|(b, _)| ver > *b).unwrap_or(true) {
            best = Some((ver, entry.path()));
        }
    }
    Ok(best)
}

fn version_matches(req: &str, ver: &Version) -> bool {
    let req = req.trim();
    if req.is_empty() {
        return true;
    }
    let parts: Vec<&str> = req.split('.').collect();
    for (i, p) in parts.iter().enumerate() {
        let Ok(n) = p.parse::<u64>() else {
            return false;
        };
        let actual = ver.release.get(i).copied().unwrap_or(0);
        if actual != n {
            return false;
        }
    }
    true
}

pub fn ensure(
    req: &str,
    offline: bool,
    chains: &crate::github::Chains,
) -> Result<(Version, PathBuf)> {
    if let Some((ver, dir)) = find_installed(req)? {
        return Ok((ver, dir));
    }
    if offline {
        return Err(anyhow!(
            "离线模式下本地没有 Python {}，请先在线执行一次 `love python install {}`",
            req,
            req
        ));
    }
    fetch(req, chains)
}

/// 从 python-build-standalone 下载并解压
pub fn fetch(req: &str, chains: &crate::github::Chains) -> Result<(Version, PathBuf)> {
    let platform = Platform::current();
    let triple = platform.triple();
    let client = Client::new(false)?;

    eprintln!("  查询 python-build-standalone 发布信息…");
    let mut body = None;
    for prefix in &chains.metadata {
        let url = mirror_url(RELEASE_API, Some(prefix));
        match client.get_text(&url, "application/vnd.github+json") {
            Ok(text) => {
                eprintln!("  经加速源 {} 获取发布信息", prefix);
                body = Some(text);
                break;
            }
            Err(e) => eprintln!("  ! 加速源 {} 查询失败（{}），尝试下一个", prefix, e),
        }
    }
    let body = match body {
        Some(body) => body,
        None => client.get_text(RELEASE_API, "application/vnd.github+json")?,
    };
    let release: Value = serde_json::from_str(&body).context("解析 GitHub 发布信息失败")?;
    let tag = release
        .get("tag_name")
        .and_then(|t| t.as_str())
        .ok_or_else(|| anyhow!("发布信息缺少 tag_name"))?
        .to_string();

    let mut best: Option<(Version, String)> = None;
    let assets = release
        .get("assets")
        .and_then(|a| a.as_array())
        .ok_or_else(|| anyhow!("发布信息缺少 assets"))?;
    for asset in assets {
        let Some(name) = asset.get("name").and_then(|n| n.as_str()) else {
            continue;
        };
        if !name.starts_with("cpython-")
            || !name.ends_with(&format!("{}-install_only.tar.gz", triple))
        {
            continue;
        }
        let rest = name.trim_start_matches("cpython-");
        let ver_part = match rest.split('+').next() {
            Some(v) => v,
            None => continue,
        };
        let Ok(ver) = Version::parse(ver_part) else {
            continue;
        };
        if ver.is_prerelease() || !version_matches(req, &ver) {
            continue;
        }
        if best.as_ref().map(|(b, _)| ver > *b).unwrap_or(true) {
            best = Some((ver, name.to_string()));
        }
    }

    let (version, asset) =
        best.ok_or_else(|| anyhow!("发布 {} 中没有匹配 Python {} 的 {} 资产", tag, req, triple))?;

    let official_url = format!(
        "https://github.com/astral-sh/python-build-standalone/releases/download/{}/{}",
        tag, asset
    );
    let cache = util::love_home()?.join("cache").join("python").join(&asset);
    let mut attempts: Vec<Option<&str>> = chains.asset.iter().map(|m| Some(m.as_str())).collect();
    attempts.push(None);
    let mut downloaded = false;
    let mut last_err = None;
    for mirror in attempts {
        let url = mirror_url(&official_url, mirror);
        if let Some(prefix) = mirror {
            eprintln!("  经加速源 {} 下载解释器", prefix);
        }
        let mut progress = crate::progress::MultiProgress::with_title("下载 CPython 解释器");
        let bar = progress.add(format!("CPython {} ({})", version, triple));
        let attempt = client.download(&url, &cache, None, Some(&bar));
        progress.finish();
        match attempt {
            Ok(()) => {
                downloaded = true;
                break;
            }
            Err(e) => {
                if mirror.is_none() {
                    return Err(e);
                }
                eprintln!("  ! 加速源下载失败（{}），尝试下一个", e);
                last_err = Some(e);
            }
        }
    }
    if !downloaded {
        return Err(last_err.unwrap_or_else(|| anyhow!("解释器下载失败")));
    }

    let store = store_dir()?;
    let dest = store.join(format!("{}-{}", version.raw, triple));
    if dest.exists() {
        util::remove_dir_all_force(&dest).ok();
    }
    util::ensure_dir(&store)?;
    extract_install_only(&cache, &dest)?;
    Ok((version, dest))
}

/// `install_only` 包内顶层目录固定为 `python/`
fn extract_install_only(archive_path: &Path, dest: &Path) -> Result<()> {
    let file = fs::File::open(archive_path)
        .with_context(|| format!("打开包失败: {}", archive_path.display()))?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    let tmp = std::path::PathBuf::from(format!("{}.extract", dest.display()));
    if tmp.exists() {
        util::remove_dir_all_force(&tmp).ok();
    }
    util::ensure_dir(&tmp)?;
    archive.unpack(&tmp)?;

    let inner = tmp.join("python");
    let src = if inner.is_dir() { inner } else { tmp.clone() };
    if dest.exists() {
        util::remove_dir_all_force(dest).ok();
    }
    fs::rename(&src, dest).or_else(|_| {
        util::copy_dir_all(&src, dest)?;
        Ok::<(), anyhow::Error>(())
    })?;
    util::remove_dir_all_force(&tmp).ok();
    Ok(())
}

/// 把解释器树复制进前缀，并清空可能带来绝对路径的预置内容
pub fn install_into_prefix(python_dir: &Path, prefix: &Path, version: &str) -> Result<()> {
    eprintln!("  布置解释器到前缀: {}", prefix.display());
    util::copy_dir_all(python_dir, prefix)?;

    // 清空 site-packages：环境的依赖必须完全由 love.lock 决定
    let mut sites = vec![prefix.join("Lib").join("site-packages")];
    if let Some(p) = find_posix_site(prefix) {
        sites.push(p);
    }
    for site in sites {
        if site.exists() {
            for entry in fs::read_dir(&site)? {
                let e = entry?;
                if e.file_name() == "__pycache__" {
                    continue;
                }
                if e.file_type()?.is_dir() {
                    util::remove_dir_all_force(&e.path()).ok();
                } else {
                    util::remove_file_force(&e.path()).ok();
                }
            }
        }
    }

    // 清空预置脚本（它们带绝对 shebang，正是迁移会坏掉的东西）
    let scripts = if cfg!(target_os = "windows") {
        prefix.join("Scripts")
    } else {
        prefix.join("bin")
    };
    if scripts.exists() {
        for entry in fs::read_dir(&scripts)? {
            let e = entry?;
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("python") || name.starts_with("pip") {
                if !name.starts_with("python") {
                    if e.file_type()?.is_dir() {
                        util::remove_dir_all_force(&e.path()).ok();
                    } else {
                        util::remove_file_force(&e.path()).ok();
                    }
                }
                continue;
            }
            if e.file_type()?.is_dir() {
                util::remove_dir_all_force(&e.path()).ok();
            } else {
                util::remove_file_force(&e.path()).ok();
            }
        }
    }

    let exe = crate::tags::python_exe(prefix);
    if !exe.exists() {
        return Err(anyhow!(
            "解释器树里没有找到可执行文件: {}（version {}）",
            exe.display(),
            version
        ));
    }
    Ok(())
}

fn find_posix_site(prefix: &Path) -> Option<PathBuf> {
    let lib = prefix.join("lib");
    if !lib.is_dir() {
        return None;
    }
    for e in fs::read_dir(lib).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with("python3.") {
            return Some(e.path().join("site-packages"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_prefix_wraps_github_urls() {
        let original = "https://github.com/astral-sh/python-build-standalone/releases/download/tag/file.tar.gz";
        assert_eq!(mirror_url(original, None), original);
        assert_eq!(mirror_url(original, Some("")), original);
        assert_eq!(
            mirror_url(original, Some("https://gh-proxy.com/")),
            format!("https://gh-proxy.com/{}", original)
        );
    }

    #[test]
    fn mirror_supports_url_placeholder() {
        assert_eq!(
            mirror_url(
                "https://api.github.com/repos/example",
                Some("https://proxy.example/fetch?target={url}")
            ),
            "https://proxy.example/fetch?target=https://api.github.com/repos/example"
        );
    }
}
