//! 按锁文件把环境装出来。
//!
//! `sync` 是幂等的：已经装好的包不会重装，锁文件里被删掉的包会被清理，
//! 只有版本变化或缺失时才真正落盘。

use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::http::Client;
use crate::lock::LockFile;
use crate::pep440::Version;
use crate::prefix::{self, PackageRef};
use crate::progress::{Bar, MultiProgress};
use crate::project::Project;
use crate::resolver::LockedPackage;
use crate::tags;
use crate::util;
use crate::wheel;

pub fn wheel_cache_path(filename: &str) -> Result<PathBuf> {
    Ok(util::love_home()?
        .join("cache")
        .join("wheels")
        .join(filename))
}

pub struct SyncReport {
    pub created: bool,
    pub installed: usize,
    pub removed: usize,
    pub linked: usize,
    pub copied: usize,
    pub packages: usize,
}

pub fn sync(
    project: &Project,
    lock: &LockFile,
    offline: bool,
    rebuild: bool,
) -> Result<SyncReport> {
    let prefix = project.env_dir();
    let wanted = if lock.python.is_empty() {
        project.minimum_python()
    } else {
        lock.python.clone()
    };

    let chains = crate::github::chains(project.effective_cpython_mirror());
    let (py_version, py_dir) = crate::python::ensure(&wanted, offline, &chains)?;
    if !py_version.raw.starts_with(&wanted) && !wanted.starts_with(&py_version.raw) {
        eprintln!(
            "  ! 本地解释器 {} 与要求的 {} 不完全一致，继续使用本地版本",
            py_version.raw, wanted
        );
    }

    let platform = tags::Platform::current().triple();
    let mut created = false;
    let mut removed = 0usize;
    let mut current: BTreeMap<String, String> = BTreeMap::new();

    if rebuild || !prefix.exists() {
        prefix::create(&prefix, &py_dir, &py_version.raw)?;
        created = true;
    } else {
        let meta = prefix::read_meta(&prefix)?;
        // 解释器或平台变了，整个前缀必须重建
        if meta.python != py_version.raw || (!meta.platform.is_empty() && meta.platform != platform)
        {
            prefix::create(&prefix, &py_dir, &py_version.raw)?;
            created = true;
        } else {
            for p in &meta.packages {
                current.insert(p.name.clone(), p.version.clone());
            }
        }
    }

    // 1) 清理锁文件里已经不存在的包
    let wanted_names: BTreeSet<String> = lock.packages.iter().map(|p| p.name.clone()).collect();
    let stale: Vec<String> = current
        .keys()
        .filter(|k| !wanted_names.contains(*k))
        .cloned()
        .collect();
    for name in stale {
        if uninstall(&prefix, &name)? {
            removed += 1;
        }
        current.remove(&name);
    }

    // 2) 先算清哪些包需要安装，再把它们的 wheel 并行下载下来
    let client = Client::new(offline)?;
    let todo: Vec<&LockedPackage> = lock
        .packages
        .iter()
        .filter(|p| {
            !(current.get(&p.name) == Some(&p.version)
                && dist_info_path(&prefix, &p.name).is_some())
        })
        .collect();
    download_wheels(&client, &todo)?;

    // 3) 串行落到前缀：解压共享、链接是本地文件系统操作，并行收益有限
    let mut linked = 0usize;
    let mut copied = 0usize;
    let mut installed = 0usize;
    let mut progress = MultiProgress::with_title("安装依赖包");
    let mut failure: Option<anyhow::Error> = None;
    for pkg in &todo {
        let bar = progress.add(&pkg.filename);
        match install_one(&prefix, pkg, &mut current) {
            Ok((report, removed_old)) => {
                linked += report.linked;
                copied += report.copied;
                installed += 1;
                if removed_old {
                    removed += 1;
                }
                bar.done(format!("链接 {} 个文件", report.linked));
            }
            Err(e) => {
                bar.fail(format!("{:#}", e));
                failure = Some(e);
                break;
            }
        }
    }
    progress.finish_and_clear();
    if let Some(e) = failure {
        return Err(e);
    }

    // 4) 记录真实安装内容
    prefix::write_pyvenv_cfg(&prefix, &py_version.raw)?;
    wheel::write_venv_python(&prefix)?;
    prefix::write_activation_scripts(&prefix)?;
    let mut meta = prefix::read_meta(&prefix)?;
    meta.packages = lock
        .packages
        .iter()
        .map(|p| PackageRef {
            name: p.name.clone(),
            version: p.version.clone(),
        })
        .collect();
    meta.python = py_version.raw.clone();
    meta.platform = platform;
    prefix::write_meta(&prefix, &meta)?;

    Ok(SyncReport {
        created,
        installed,
        removed,
        linked,
        copied,
        packages: lock.packages.len(),
    })
}

/// 装一个包：必要时先按 RECORD 卸掉旧版本，再解压 staging、链接进前缀
fn install_one(
    prefix: &Path,
    pkg: &LockedPackage,
    current: &mut BTreeMap<String, String>,
) -> Result<(wheel::LinkReport, bool)> {
    let replaced = current.contains_key(&pkg.name);
    if replaced {
        uninstall(prefix, &pkg.name)?;
        current.remove(&pkg.name);
    }

    let dest = wheel_cache_path(&pkg.filename)?;
    let key = pkg.sha256.clone().unwrap_or_else(|| pkg.filename.clone());
    let staged =
        wheel::stage(&dest, &key).with_context(|| format!("解压 wheel 失败: {}", pkg.filename))?;
    let stage_path = wheel::stage_dir(&key)?;
    let report = wheel::link_into_prefix(prefix, &stage_path, &staged.console_scripts)?;
    current.insert(pkg.name.clone(), pkg.version.clone());
    Ok((report, replaced))
}

/// 并发下载一批 wheel，每个包一条进度条
fn download_wheels(client: &Client, pkgs: &[&LockedPackage]) -> Result<()> {
    if pkgs.is_empty() {
        return Ok(());
    }
    let mut progress = MultiProgress::with_title("下载依赖包");
    let mut items: Vec<(String, PathBuf, Option<String>, String, Bar)> = Vec::new();
    for pkg in pkgs {
        let bar = progress.add(&pkg.filename);
        items.push((
            pkg.url.clone(),
            wheel_cache_path(&pkg.filename)?,
            pkg.sha256.clone(),
            pkg.filename.clone(),
            bar,
        ));
    }

    let next = AtomicUsize::new(0);
    let failures: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let workers = worker_count(items.len());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some((url, dest, sha, name, bar)) = items.get(i) else {
                    return;
                };
                if let Err(e) = client.download(url, dest, sha.as_deref(), Some(bar)) {
                    let mut list = failures.lock().unwrap_or_else(|e| e.into_inner());
                    list.push(format!("{}: {:#}", name, e));
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap_or_default();
    progress.finish();
    if failures.is_empty() {
        return Ok(());
    }
    bail!(
        "下载失败（{} 个）:\n  {}",
        failures.len(),
        failures.join("\n  ")
    )
}

/// 并行度：网络下载属高 IO 等待场景，默认取 CPU 核数 ×4（夹取到 4~24），
/// 可用 LOVE_JOBS 覆盖；最终不超过待下载包数
fn worker_count(n: usize) -> usize {
    let wanted = std::env::var("LOVE_JOBS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or_else(|| util::io_workers(4, 4, 24));
    wanted.min(n).max(1)
}

/// 用 RECORD 精确卸载一个包（同时清掉它带来的入口脚本）
pub fn uninstall(prefix: &Path, name: &str) -> Result<bool> {
    let Some(dist_info) = dist_info_path(prefix, name) else {
        return Ok(false);
    };
    let site = tags::site_dir(prefix);
    let record = dist_info.join("RECORD");
    if let Ok(text) = fs::read_to_string(&record) {
        for line in text.lines() {
            let path = line.split(',').next().unwrap_or("").trim();
            if path.is_empty() {
                continue;
            }
            let target = util::normalize_join(&site, path);
            // 只删前缀内部的文件，防止 RECORD 里出现逃逸路径
            if target.starts_with(prefix) {
                util::remove_file_force(&target).ok();
            }
        }
    }
    util::remove_dir_all_force(&dist_info).ok();
    Ok(true)
}

/// 找到某个包对应的 .dist-info 目录
pub fn dist_info_path(prefix: &Path, name: &str) -> Option<PathBuf> {
    let site = tags::site_dir(prefix);
    let want = crate::pep508::normalize_name(name);
    let entries = fs::read_dir(&site).ok()?;
    for e in entries.flatten() {
        let fname = e.file_name().to_string_lossy().to_string();
        let Some(stem) = fname.strip_suffix(".dist-info") else {
            continue;
        };
        let pkg = stem.rsplit_once('-').map(|(a, _)| a).unwrap_or(stem);
        if crate::pep508::normalize_name(pkg) == want {
            return Some(e.path());
        }
    }
    None
}

/// 只下载 wheel 到本地缓存，供后续离线安装使用
pub fn fetch_wheels(lock: &LockFile, offline: bool) -> Result<usize> {
    let client = Client::new(offline)?;
    let pkgs: Vec<&LockedPackage> = lock.packages.iter().collect();
    let mut n = 0;
    for pkg in &pkgs {
        if !wheel_cache_path(&pkg.filename)?.exists() {
            n += 1;
        }
    }
    download_wheels(&client, &pkgs)?;
    Ok(n)
}

/// 解析 `requires-python` 里能用的版本号
pub fn python_from_lock(lock: &LockFile) -> Option<Version> {
    Version::parse(&lock.python).ok()
}

pub fn require_lock(project: &Project) -> Result<LockFile> {
    let path = project.lock_path();
    if !path.exists() {
        bail!("没有找到 love.lock，请先执行 `love lock`");
    }
    LockFile::load(&path)
}
