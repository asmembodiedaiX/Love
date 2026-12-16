//! 离线迁移：导出成「自包含目录」或单个压缩包，落地后校验。
//!
//! 导出的关键动作是**物化**：环境里的文件可能是到全局 staging 的硬链接，
//! 直接打包会让目标机依赖源机的缓存，因此逐个复制成真实文件。

use anyhow::{bail, Context, Result};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::progress::{Bar, MultiProgress};
use crate::project::Project;
use crate::util;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FileRec {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BundleManifest {
    pub format: u32,
    pub created: String,
    pub python: String,
    pub platform: String,
    pub lock_sha256: String,
    pub file_count: usize,
    pub total_bytes: u64,
    pub files: Vec<FileRec>,
}

pub struct ExportSummary {
    pub files: usize,
    pub bytes: u64,
    pub path: PathBuf,
}

pub fn export(
    project: &Project,
    out: &Path,
    with_wheels: bool,
    force: bool,
) -> Result<ExportSummary> {
    let env = project.env_dir();
    if !env.exists() {
        bail!("环境不存在，请先执行 `love sync`");
    }
    let lock_path = project.lock_path();
    if !lock_path.exists() {
        bail!("锁文件不存在，请先执行 `love lock`");
    }

    let archive_mode =
        out.to_string_lossy().ends_with(".tar.gz") || out.to_string_lossy().ends_with(".tgz");

    let target_dir = if archive_mode {
        util::love_home()?
            .join("tmp")
            .join(format!("bundle-{}", std::process::id()))
    } else {
        out.to_path_buf()
    };

    if target_dir.exists() {
        if !force {
            bail!(
                "导出目标已存在: {}（如需覆盖请加 --force）",
                target_dir.display()
            );
        }
        util::remove_dir_all_force(&target_dir)?;
    }
    util::ensure_dir(&target_dir)?;

    let mut progress = MultiProgress::with_title("导出离线包");
    let mut skipped: Vec<String> = Vec::new();

    // 物化：先扫一遍算出总量，进度条才有比例可画
    let mut est_files = 0usize;
    let mut est_bytes = 0u64;
    walk_totals(
        &env,
        Some(&env.join("pyvenv.cfg")),
        &mut est_files,
        &mut est_bytes,
    )?;
    let bar = progress.add("物化环境文件");
    bar.begin(est_bytes);
    let mut files = Vec::new();
    let mut total: u64 = 0;
    copy_tree_hashed(
        &env,
        &target_dir.join("env"),
        &target_dir,
        &mut files,
        &mut total,
        &bar,
    )?;
    bar.done(format!("{} 个文件", files.len()));

    fs::copy(&lock_path, target_dir.join("love.lock"))?;
    let lock_sha = util::sha256_file(&target_dir.join("love.lock"))?;

    let meta = crate::prefix::read_meta(&env).unwrap_or(crate::prefix::PrefixMeta {
        format: crate::prefix::FORMAT,
        python: String::new(),
        platform: crate::tags::Platform::current().triple(),
        created: crate::prefix::now_string(),
        packages: Vec::new(),
    });

    if with_wheels {
        let wheels_dir = target_dir.join("wheels");
        util::ensure_dir(&wheels_dir)?;
        let lock = crate::lock::LockFile::load(&lock_path)?;
        // 先探出哪些 wheel 在本地缓存里，缺失的留到最后统一提示，
        // 免得在进度条绘制期间往 stderr 插行把画面打烂
        let mut cached: Vec<(String, PathBuf, u64)> = Vec::new();
        let mut bytes = 0u64;
        for pkg in &lock.packages {
            let src = crate::install::wheel_cache_path(&pkg.filename)?;
            if src.exists() {
                let size = fs::metadata(&src).map(|m| m.len()).unwrap_or(0);
                bytes += size;
                cached.push((pkg.filename.clone(), src, size));
            } else {
                skipped.push(pkg.filename.clone());
            }
        }
        let bar = progress.add("复制 wheel 缓存");
        bar.begin(bytes);
        for (name, src, size) in &cached {
            let dest = wheels_dir.join(name);
            fs::copy(src, &dest).with_context(|| format!("复制 wheel 失败: {}", name))?;
            let mut rec = Vec::new();
            let mut len = 0;
            record_file(&dest, &Path::new("wheels").join(name), &mut rec, &mut len)?;
            files.extend(rec);
            total += len;
            bar.advance(*size);
        }
        bar.done(format!("{} 个 wheel", cached.len()));
    }

    let manifest = BundleManifest {
        format: 1,
        created: crate::prefix::now_string(),
        python: meta.python,
        platform: meta.platform,
        lock_sha256: lock_sha,
        file_count: files.len(),
        total_bytes: total,
        files,
    };
    fs::write(
        target_dir.join("bundle.json"),
        serde_json::to_string_pretty(&manifest)?,
    )?;

    if archive_mode {
        if out.exists() {
            fs::remove_file(out).ok();
        }
        let bar = progress.add("压缩打包");
        bar.begin(tar_stream_size(&target_dir)?);
        pack_tar_gz(&target_dir, out, &bar)?;
        let packed = fs::metadata(out).map(|m| m.len()).unwrap_or(0);
        bar.done(util::human_size(packed));
    }

    // 先收掉进度块再删临时目录：目录里有几千个文件，删除期间若 ticker 还在跑，
    // 会一直重绘「已完成」的标题行
    progress.finish();
    if archive_mode {
        util::remove_dir_all_force(&target_dir).ok();
    }
    for name in &skipped {
        eprintln!("  ! 本地缓存缺少 wheel，跳过: {}", name);
    }

    Ok(ExportSummary {
        files: manifest.file_count,
        bytes: manifest.total_bytes,
        path: out.to_path_buf(),
    })
}

fn record_file(path: &Path, rel: &Path, out: &mut Vec<FileRec>, total: &mut u64) -> Result<()> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Ok(());
    }
    let size = meta.len();
    let sha = util::sha256_file(path)?;
    out.push(FileRec {
        path: rel.to_string_lossy().replace('\\', "/"),
        size,
        sha256: sha,
    });
    *total += size;
    Ok(())
}

fn copy_tree_hashed(
    src: &Path,
    dst: &Path,
    root: &Path,
    out: &mut Vec<FileRec>,
    total: &mut u64,
    bar: &Bar,
) -> Result<()> {
    util::ensure_dir(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ft = entry.file_type()?;
        // pyvenv.cfg 含本机绝对路径，不进迁移包；import 时按新位置重建
        if to
            .strip_prefix(root)
            .map(|r| r == Path::new("env/pyvenv.cfg"))
            .unwrap_or(false)
        {
            continue;
        }
        if ft.is_dir() {
            copy_tree_hashed(&from, &to, root, out, total, bar)?;
        } else if ft.is_symlink() {
            // 符号链接直接物化成实体文件，保证跨机可用
            let n = fs::copy(&from, &to)
                .with_context(|| format!("物化链接失败: {}", from.display()))?;
            record_file(&to, to.strip_prefix(root)?, out, total)?;
            bar.advance(n);
        } else {
            let n = fs::copy(&from, &to)
                .with_context(|| format!("复制失败: {} -> {}", from.display(), to.display()))?;
            record_file(&to, to.strip_prefix(root)?, out, total)?;
            bar.advance(n);
        }
    }
    Ok(())
}

/// 递归统计目录下的文件数与总字节，供进度条当总量；`skip` 用于排除单个文件
fn walk_totals(dir: &Path, skip: Option<&Path>, files: &mut usize, bytes: &mut u64) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if skip == Some(path.as_path()) {
            continue;
        }
        if entry.file_type()?.is_dir() {
            walk_totals(&path, skip, files, bytes)?;
        } else {
            *files += 1;
            *bytes += fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        }
    }
    Ok(())
}

/// 预估 tar 流长度：每个条目一个 512 字节头，文件数据按 512 对齐，结尾两个空块。
/// 用它当压缩进度条的总量，屏幕上的数字才不会被 tar 元数据撑爆。
fn tar_stream_size(dir: &Path) -> Result<u64> {
    let mut total = 1024u64;
    tar_entries_size(dir, &mut total)?;
    Ok(total)
}

fn tar_entries_size(dir: &Path, total: &mut u64) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        *total += 512;
        if entry.file_type()?.is_dir() {
            tar_entries_size(&path, total)?;
        } else {
            let len = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            *total += (len + 511) / 512 * 512;
        }
    }
    Ok(())
}

pub fn import(bundle: &Path, target: &Path, force: bool, verify: bool) -> Result<()> {
    if !bundle.exists() {
        bail!("迁移包不存在: {}", bundle.display());
    }
    let mut work_dir: Option<PathBuf> = None;
    let bundle_dir = if bundle.is_file() {
        let dir = util::love_home()?
            .join("tmp")
            .join(format!("unpack-{}", std::process::id()));
        if dir.exists() {
            fs::remove_dir_all(&dir).ok();
        }
        util::ensure_dir(&dir)?;
        eprintln!("  解包 {}", bundle.display());
        unpack_tar_gz(bundle, &dir)?;
        work_dir = Some(dir.clone());
        dir
    } else {
        bundle.to_path_buf()
    };

    let manifest_path = bundle_dir.join("bundle.json");
    let manifest: BundleManifest = serde_json::from_str(
        &fs::read_to_string(&manifest_path)
            .with_context(|| format!("缺少 {}", manifest_path.display()))?,
    )?;

    let src_env = bundle_dir.join("env");
    if !src_env.exists() {
        bail!("迁移包缺少 env/ 目录: {}", bundle_dir.display());
    }

    if verify {
        eprintln!("  校验 {} 个文件…", manifest.file_count);
        let mut bad = 0;
        for rec in &manifest.files {
            let p = bundle_dir.join(rec.path.replace('/', std::path::MAIN_SEPARATOR_STR));
            match util::sha256_file(&p) {
                Ok(sha) if sha == rec.sha256 => {}
                _ => {
                    bad += 1;
                    eprintln!("  ! 校验失败: {}", rec.path);
                }
            }
        }
        if bad > 0 {
            bail!("迁移包完整性校验失败，{} 个文件不匹配", bad);
        }
    }

    if target.exists() {
        let non_empty = fs::read_dir(target)?.next().is_some();
        if non_empty && !force {
            bail!("目标目录非空: {}（如需覆盖请加 --force）", target.display());
        }
        if non_empty {
            util::remove_dir_all_force(target)?;
        }
    }
    util::ensure_dir(target)?;
    eprintln!("  落地到 {}", target.display());
    util::copy_dir_all(&src_env, target)?;
    // pyvenv.cfg 不进迁移包，落地时按新位置重建，保证 IDE 能识别且解释器可用
    crate::prefix::write_pyvenv_cfg(target, &manifest.python)?;

    if verify {
        match crate::verify::check_prefix(target) {
            Ok(report) if report.violations.is_empty() => {
                eprintln!("  落地自检通过：无绝对路径残留");
            }
            Ok(report) => {
                eprintln!("  ! 落地自检发现 {} 处可疑路径", report.violations.len());
                for v in report.violations.iter().take(10) {
                    eprintln!("    - {}", v);
                }
            }
            Err(e) => eprintln!("  ! 落地自检失败: {}", e),
        }
    }

    if let Some(dir) = work_dir {
        fs::remove_dir_all(dir).ok();
    }
    Ok(())
}

/// 把写入字节数报给进度条：tar 先写到这里，再进 gzip，统计的是未压缩量
struct CountingWriter<'a, W: std::io::Write> {
    inner: W,
    bar: &'a Bar,
}

impl<W: std::io::Write> std::io::Write for CountingWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.bar.advance(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn pack_tar_gz(dir: &Path, out: &Path, bar: &Bar) -> Result<()> {
    let file = fs::File::create(out)?;
    let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let counter = CountingWriter {
        inner: encoder,
        bar,
    };
    let mut builder = tar::Builder::new(counter);
    builder.append_dir_all(".", dir)?;
    // into_inner 会先收尾 tar，再拿回 gzip 层显式 finish，保证尾部完整写出
    let counter = builder.into_inner()?;
    let mut file = counter.inner.finish()?;
    file.flush()?;
    Ok(())
}

fn unpack_tar_gz(archive: &Path, dest: &Path) -> Result<()> {
    let file = fs::File::open(archive)?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut ar = tar::Archive::new(decoder);
    ar.unpack(dest)?;
    Ok(())
}
