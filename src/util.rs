//! 通用工具：目录、哈希、路径拷贝、人类可读体积。

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

pub fn love_home() -> Result<PathBuf> {
    if let Ok(p) = std::env::var("LOVE_HOME") {
        return Ok(PathBuf::from(p));
    }
    let base = if cfg!(target_os = "windows") {
        std::env::var("USERPROFILE").context("未找到 USERPROFILE")?
    } else {
        std::env::var("HOME").context("未找到 HOME")?
    };
    Ok(PathBuf::from(base).join(".love"))
}

pub fn ensure_dir(p: &Path) -> Result<()> {
    fs::create_dir_all(p).with_context(|| format!("创建目录失败: {}", p.display()))
}

/// 全局配置 `~/.love/config.toml`（提示音、GitHub 加速探测结果等）
pub fn global_config_path() -> Result<PathBuf> {
    Ok(love_home()?.join("config.toml"))
}

/// 去掉只读属性。tar 解出来的文件常带 0444，Windows 上会挡住删除。
pub fn make_writable(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return;
        }
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
        if meta.is_dir() {
            if let Ok(entries) = fs::read_dir(path) {
                for e in entries.flatten() {
                    make_writable(&e.path());
                }
            }
        }
    }
}

/// 删除目录，必要时先解除只读
pub fn remove_dir_all_force(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    if fs::remove_dir_all(path).is_ok() {
        return Ok(());
    }
    make_writable(path);
    #[cfg(windows)]
    {
        // Rust 标准库的递归删除在部分 Windows 环境会顽固报 os error 145
        // （重试也无效），系统 rd 走另一套删除路径，实测可靠
        let status = std::process::Command::new("cmd")
            .args(["/c", "rd", "/s", "/q"])
            .arg(path)
            .status();
        if matches!(status, Ok(s) if s.success()) && !path.exists() {
            return Ok(());
        }
    }
    // 短暂等待后重试，吸收杀毒/索引造成的 delete-pending
    let mut last_err = None;
    for _ in 0..10 {
        match fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
    Err(last_err.unwrap()).with_context(|| format!("删除目录失败: {}", path.display()))
}

pub fn remove_file_force(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    if fs::remove_file(path).is_ok() {
        return Ok(());
    }
    make_writable(path);
    fs::remove_file(path).with_context(|| format!("删除文件失败: {}", path.display()))
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file =
        fs::File::open(path).with_context(|| format!("打开文件失败: {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// 递归复制目录，保留符号链接指向（不跟随）
pub fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    ensure_dir(dst)?;
    for entry in fs::read_dir(src).with_context(|| format!("读取目录失败: {}", src.display()))?
    {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&from)?;
        if meta.is_dir() {
            copy_dir_all(&from, &to)?;
        } else if meta.file_type().is_symlink() {
            let target = fs::read_link(&from)?;
            if cfg!(target_os = "windows") {
                // Windows 上权限不足时退化为复制实体
                if fs::copy(&from, &to).is_err() {
                    copy_symlink(&target, &to)?;
                }
            } else {
                copy_symlink(&target, &to)?;
            }
        } else {
            fs::copy(&from, &to)
                .with_context(|| format!("复制失败: {} -> {}", from.display(), to.display()))?;
        }
    }
    Ok(())
}

fn copy_symlink(target: &Path, to: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, to)?;
        Ok(())
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, to)?;
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, to);
        anyhow::bail!("当前平台不支持符号链接")
    }
}

/// 把相对路径与基准目录拼接，并按词法解析 `..`（不要求路径真实存在）
pub fn normalize_join(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for part in rel.replace('\\', "/").split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// 逻辑 CPU 核数；查询失败时回退 4，保证至少有一点并行度
pub fn cpu_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .max(1)
}

/// IO 密集型任务的建议并发数：`cpu_count × multiplier`，再夹取到 `[lo, hi]`。
///
/// 经验值（用户给定）：
/// - 通用稳妥起点 2×；网络下载/远程调用这类高 IO 等待场景可放到 4×~10×；
/// - 本地磁盘（尤其 HDD）不宜过高，2~3×，SSD 可到 4~6×。
/// 这里只做纯估算，不替调用方决定具体倍率。
pub fn io_workers(multiplier: usize, lo: usize, hi: usize) -> usize {
    cpu_count()
        .saturating_mul(multiplier)
        .clamp(lo.max(1), hi.max(lo.max(1)))
}

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{:.1} {}", size, UNITS[unit])
    }
}

/// 判断文件是否值得做“绝对路径扫描”（小的文本文件）
pub fn looks_like_text(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() > 2 * 1024 * 1024 {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        ext.as_str(),
        "pyc"
            | "pyd"
            | "dll"
            | "exe"
            | "so"
            | "dylib"
            | "zip"
            | "gz"
            | "whl"
            | "tzst"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "ico"
            | "bin"
            | "dat"
            | "pdb"
            | "lib"
            | "a"
            | "o"
            | "obj"
    ) {
        return false;
    }
    match fs::File::open(path) {
        Ok(mut f) => {
            let mut buf = [0u8; 1024];
            let n = f.read(&mut buf).unwrap_or(0);
            !buf[..n].contains(&0)
        }
        Err(_) => false,
    }
}
