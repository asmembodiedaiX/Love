mod audio;
mod bundle;
mod cache;
mod convert;
mod cpython;
mod format;
mod github;
mod http;
mod index;
mod install;
mod lock;
mod mirrors;
mod pep440;
mod pep508;
mod prefix;
mod progress;
mod project;
mod python;
mod resolver;
mod tags;
mod torch;
mod ui;
mod util;
mod venv;
mod verify;
mod wheel;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::http::Client;
use crate::index::IndexClient;
use crate::lock::LockFile;
use crate::pep440::Version;
use crate::pep508::Requirement;
use crate::project::Project;
use crate::resolver::Resolver;

#[derive(Parser)]
#[command(name = "love", version, about = "可整目录搬迁的 Python 环境管理器")]
struct Cli {
    /// 完全离线：只使用本地缓存
    #[arg(long, global = true)]
    offline: bool,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 初始化 uv 风格的项目脚手架（默认当前目录）
    Init {
        /// 项目目录；不存在时创建，默认当前目录
        path: Option<PathBuf>,
        #[arg(long)]
        name: Option<String>,
        /// 形如 3.14 或 >=3.12
        #[arg(long)]
        python: Option<String>,
    },
    /// 解析依赖并写入 love.lock
    Lock,
    /// 添加依赖：更新 love.toml、love.lock 并自动 sync（同名依赖更新约束）
    Add {
        /// PEP 508 依赖声明，如 "rich>=13.7"，可一次给多个
        #[arg(required = true)]
        requirements: Vec<String>,
        /// 只更新 love.toml 与 love.lock，不自动安装到 .venv
        #[arg(long)]
        no_sync: bool,
    },
    /// 按锁文件创建/更新环境
    Sync {
        /// 丢弃现有环境重建
        #[arg(long)]
        rebuild: bool,
    },
    /// 只下载 wheel 到本地缓存（便于随后离线安装）
    Fetch,
    /// torch 安装配置（选择 CPU / CUDA 版）
    Torch {
        #[command(subcommand)]
        cmd: TorchCmd,
    },
    /// 列出或交互式切换 Python 包主索引镜像
    Mirrors {
        #[command(subcommand)]
        action: MirrorCmd,
    },
    /// 列出或交互式切换 CPython 的 GitHub 下载加速源
    Cpython {
        #[command(subcommand)]
        action: CpythonCmd,
    },
    /// 配置方向键菜单的选择提示音
    Audio {
        #[command(subcommand)]
        action: AudioCmd,
    },
    /// 探测 GitHub 加速源（结果写入全局配置）
    Github {
        #[command(subcommand)]
        action: GithubCmd,
    },
    /// 管理当前项目的 .venv 环境目录
    Venv {
        #[command(subcommand)]
        action: VenvCmd,
    },
    /// 在环境里执行命令（无参数启动 Python；love run x.py 等价于 python x.py）
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        argv: Vec<String>,
    },
    /// 列出环境里的包
    List,
    /// 自检：完整性 + 可搬迁性
    Verify,
    /// 导出可离线迁移的包
    Export {
        path: PathBuf,
        /// 一并带上 wheel，便于在目标机重建
        #[arg(long)]
        with_wheels: bool,
        #[arg(long)]
        force: bool,
    },
    /// 导入迁移包
    Import {
        path: PathBuf,
        /// 落地目录（默认当前项目的 .venv）
        #[arg(long)]
        to: Option<PathBuf>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        no_verify: bool,
    },
    /// 管理解释器
    Python {
        #[command(subcommand)]
        action: PythonCmd,
    },
    /// 管理本地缓存
    Cache {
        #[command(subcommand)]
        action: CacheCmd,
    },
    /// 打印诊断信息
    Doctor,
    /// 格式化 TOML 文件（统一排版，注意：注释不保留）
    Format {
        /// 要格式化的 .toml 文件路径（如 love.toml）
        path: PathBuf,
    },
    /// 把 requirements.txt 转换为 love.toml
    Convert {
        /// 输入的 requirements 文件（如 requirements.txt）
        input: PathBuf,
        /// 输出的 love.toml 路径
        #[arg(default_value = "love.toml")]
        output: PathBuf,
        /// 覆盖已存在的输出文件
        #[arg(short, long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum PythonCmd {
    /// 列出本地已下载的解释器
    List,
    /// 下载并缓存一个解释器
    Install { version: String },
}

#[derive(Subcommand)]
enum TorchCmd {
    /// 选择 torch 安装源（无参数进入交互式选择），并写入 love.toml
    Config {
        /// 使用 CPU 版（PyPI 默认源，解除 CUDA 索引绑定）
        #[arg(long, conflicts_with = "cuda")]
        cpu: bool,
        /// 使用 CUDA 版：cu126 / cu128 / cu130 等短名或完整索引 URL
        #[arg(long)]
        cuda: Option<String>,
    },
}

#[derive(Subcommand)]
enum MirrorCmd {
    /// 列出内置国内镜像与官方源，并标记当前主索引
    Ls,
    /// 通过方向键菜单选择镜像并写入 love.toml
    Config,
}

#[derive(Subcommand)]
enum CpythonCmd {
    /// 列出内置 CPython 加速源并标记当前源
    Ls,
    /// 通过方向键菜单选择 CPython 加速源并写入 love.toml
    Config,
}

#[derive(Copy, Clone, ValueEnum)]
enum AudioState {
    On,
    Off,
}

#[derive(Subcommand)]
enum AudioCmd {
    /// 开启或关闭方向键提示音（默认开启，全局保存）
    Config {
        #[arg(value_enum)]
        state: AudioState,
    },
}

#[derive(Subcommand)]
enum GithubCmd {
    /// 并发探测全部内置加速源，可用结果按延迟写入全局配置
    Search,
}

#[derive(Subcommand)]
enum VenvCmd {
    /// 删除当前项目的 .venv（有进程占用时列出并询问，-f 直接终止）
    Rm {
        /// 不询问，直接终止占用 .venv 的进程
        #[arg(short, long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum CacheCmd {
    /// 清空缓存（wheel、staging、索引、解释器压缩包、临时目录）
    Clear {
        /// 连同已下载的 CPython 解释器一起删除
        #[arg(long)]
        all: bool,
    },
}

fn main() {
    let cli = Cli::parse();
    let offline = cli.offline
        || std::env::var("LOVE_OFFLINE")
            .map(|v| v == "1")
            .unwrap_or(false);
    if let Err(e) = run(cli, offline) {
        eprintln!("错误: {:#}", e);
        std::process::exit(1);
    }
}

fn run(cli: Cli, offline: bool) -> Result<()> {
    let root = std::env::current_dir()?;
    match cli.command {
        Cmd::Init { path, name, python } => cmd_init(&root, path, name, python),
        Cmd::Lock => cmd_lock(&root, offline),
        Cmd::Add {
            requirements,
            no_sync,
        } => cmd_add(&root, &requirements, offline, no_sync),
        Cmd::Sync { rebuild } => cmd_sync(&root, offline, rebuild),
        Cmd::Fetch => {
            let project = Project::load(&root)?;
            let lock = install::require_lock(&project)?;
            let n = install::fetch_wheels(&lock, offline)?;
            println!("新增 {} 个 wheel 到本地缓存", n);
            Ok(())
        }
        Cmd::Run { argv } => cmd_run(&root, argv),
        Cmd::List => cmd_list(&root),
        Cmd::Verify => cmd_verify(&root),
        Cmd::Export {
            path,
            with_wheels,
            force,
        } => {
            let project = Project::load(&root)?;
            let summary = bundle::export(&project, &path, with_wheels, force)?;
            println!(
                "已导出 {} 个文件 / {} → {}",
                summary.files,
                util::human_size(summary.bytes),
                summary.path.display()
            );
            println!("目标机执行: love import {}", summary.path.display());
            Ok(())
        }
        Cmd::Import {
            path,
            to,
            force,
            no_verify,
        } => {
            let target = match to {
                Some(t) => t,
                None => Project::load(&root)?.env_dir(),
            };
            bundle::import(&path, &target, force, !no_verify)?;
            println!("已落地到 {}", target.display());
            Ok(())
        }
        Cmd::Python { action } => match action {
            PythonCmd::List => cmd_python_list(),
            PythonCmd::Install { version } => {
                let chains = github::chains(
                    Project::load(&root)
                        .ok()
                        .and_then(|p| p.effective_cpython_mirror()),
                );
                let (ver, dir) = python::ensure(&version, offline, &chains)?;
                println!("Python {} → {}", ver.raw, dir.display());
                Ok(())
            }
        },
        Cmd::Doctor => cmd_doctor(&root, offline),
        Cmd::Torch { cmd } => match cmd {
            TorchCmd::Config { cpu, cuda } => torch::config(&root, cpu, cuda),
        },
        Cmd::Mirrors { action } => match action {
            MirrorCmd::Ls => {
                mirrors::list(&root);
                Ok(())
            }
            MirrorCmd::Config => mirrors::config(&root),
        },
        Cmd::Cpython { action } => match action {
            CpythonCmd::Ls => {
                cpython::list(&root);
                Ok(())
            }
            CpythonCmd::Config => cpython::config(&root),
        },
        Cmd::Audio { action } => match action {
            AudioCmd::Config { state } => {
                let enabled = matches!(state, AudioState::On);
                let path = audio::set_enabled(enabled)?;
                println!(
                    "选择提示音已{}（{}）",
                    if enabled { "开启" } else { "关闭" },
                    path.display()
                );
                Ok(())
            }
        },
        Cmd::Github { action } => match action {
            GithubCmd::Search => github::search(offline),
        },
        Cmd::Venv { action } => match action {
            VenvCmd::Rm { force } => venv::remove(&root, force),
        },
        Cmd::Cache { action } => match action {
            CacheCmd::Clear { all } => cmd_cache_clear(all),
        },
        Cmd::Format { path } => {
            if format::format_toml(&path)? {
                println!("已格式化 {}", path.display());
            } else {
                println!("{} 已是规范格式，无需改动", path.display());
            }
            Ok(())
        }
        Cmd::Convert {
            input,
            output,
            force,
        } => {
            let report = convert::convert(&input, &output, force)?;
            for warning in &report.warnings {
                eprintln!("  ! {}", warning);
            }
            println!(
                "已转换 {} 个依赖 → {}{}",
                report.dependencies,
                report.output.display(),
                if report.skipped > 0 {
                    format!("（跳过 {} 项）", report.skipped)
                } else {
                    String::new()
                }
            );
            Ok(())
        }
    }
}

fn cmd_init(
    base: &Path,
    path: Option<PathBuf>,
    name: Option<String>,
    python: Option<String>,
) -> Result<()> {
    let root = path
        .map(|p| if p.is_absolute() { p } else { base.join(p) })
        .unwrap_or_else(|| base.to_path_buf());
    if root.exists() && !root.is_dir() {
        bail!("项目路径不是目录: {}", root.display());
    }
    std::fs::create_dir_all(&root)?;
    let manifest_path = root.join(project::MANIFEST);
    if manifest_path.exists() {
        bail!("{} 已存在，不覆盖", manifest_path.display());
    }

    let name = name.unwrap_or_else(|| {
        root.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "app".to_string())
    });
    let python = python
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "3.12".to_string());
    let req = if python.starts_with('>') || python.starts_with('=') || python.starts_with('<') {
        python.clone()
    } else {
        format!(">={}", python)
    };
    let project = Project {
        root: root.clone(),
        name: name.clone(),
        requires_python: req,
        dependencies: Vec::new(),
        index_url: None,
        cpython_mirror: None,
        extra_index_urls: Vec::new(),
        sources: Default::default(),
    };
    project.save()?;

    let mut created = vec![project::MANIFEST.to_string()];
    let mut preserved = Vec::new();
    let scaffold = [
        (".python-version", format!("{}\n", python)),
        (
            ".gitignore",
            ".venv/\n__pycache__/\n*.py[cod]\n".to_string(),
        ),
        (
            "main.py",
            "def main():\n    print(\"Hello from love!\")\n\n\nif __name__ == \"__main__\":\n    main()\n"
                .to_string(),
        ),
    ];
    for (filename, content) in scaffold {
        let target = root.join(filename);
        if target.exists() {
            preserved.push(filename.to_string());
            continue;
        }
        std::fs::write(&target, content)
            .with_context(|| format!("写入 {} 失败", target.display()))?;
        created.push(filename.to_string());
    }

    println!("已初始化项目 `{}`（{}）", name, root.display());
    for filename in created {
        println!("  创建 {}", filename);
    }
    for filename in preserved {
        println!("  保留 {}（已存在，未覆盖）", filename);
    }
    println!("下一步：`love add <依赖>` 添加依赖，或编辑 love.toml 后执行 `love sync`");
    println!("运行示例：`love run main.py`");
    Ok(())
}

/// 用给定的直接依赖列表求解出锁文件（`lock` 与 `add` 共用）
fn resolve_lock(project: &Project, deps: &[String], offline: bool) -> Result<LockFile> {
    let chains = github::chains(project.effective_cpython_mirror());
    let (python_version, _dir) = python::ensure(&project.minimum_python(), offline, &chains)?;

    eprintln!(
        "解析 {} 个直接依赖（Python {} / {}）",
        deps.len(),
        python_version.raw,
        tags::Platform::current().triple()
    );

    let http = Client::new(offline)?;
    let base_urls = project.indexes();
    if base_urls.len() > 1 {
        eprintln!("使用 {} 个索引源（含额外索引）", base_urls.len());
    }
    let indexes: Vec<IndexClient> = base_urls
        .iter()
        .enumerate()
        .map(|(i, url)| IndexClient::with_base(&http, url.clone(), i == 0))
        .collect();
    let mut sources = std::collections::HashMap::new();
    for (pkg, url) in &project.sources {
        if let Some(pos) = base_urls.iter().position(|u| u == url) {
            sources.insert(crate::pep508::normalize_name(pkg), pos);
            eprintln!("  {} 绑定索引 {}", pkg, url);
        }
    }
    let mut resolver = Resolver::new(&indexes, python_version.clone(), sources);

    let mut roots = Vec::new();
    for dep in deps {
        roots.push(
            Requirement::parse(dep)
                .map_err(|e| anyhow::anyhow!("解析依赖 `{}` 失败: {}", dep, e))?,
        );
    }

    let packages = resolver.resolve(roots)?;
    Ok(LockFile {
        version: 1,
        requires_python: project.requires_python.clone(),
        python: python_version.raw.clone(),
        platform: tags::Platform::current().triple(),
        packages,
    })
}

fn cmd_lock(root: &Path, offline: bool) -> Result<()> {
    let project = Project::load(root)?;
    let lock = resolve_lock(&project, &project.dependencies, offline)?;
    lock.save(&project.lock_path())?;
    println!(
        "已锁定 {} 个包 → {}",
        lock.packages.len(),
        project.lock_path().display()
    );
    Ok(())
}

fn cmd_add(root: &Path, requirements: &[String], offline: bool, no_sync: bool) -> Result<()> {
    let project = Project::load(root)?;

    // 1. 合并依赖：同名（规范化后）替换约束，否则追加
    let mut deps = project.dependencies.clone();
    // (deps 下标, 原始声明, 规范化包名, 是否需要回填版本, 变更说明)
    struct Pending {
        idx: Option<usize>,
        raw: String,
        norm: String,
        need_pin: bool,
        note: String,
    }
    let mut pending: Vec<Pending> = Vec::new();
    for req_str in requirements {
        let req = Requirement::parse(req_str)
            .map_err(|e| anyhow::anyhow!("解析依赖 `{}` 失败: {}", req_str, e))?;
        let norm = pep508::normalize_name(&req.name);
        // 裸名称（可带 extras / marker，但没有版本约束）时才需要回填版本
        let need_pin = req.specifiers.specs.is_empty();
        let existing = deps.iter().position(|d| {
            Requirement::parse(d)
                .map(|r| pep508::normalize_name(&r.name) == norm)
                .unwrap_or(false)
        });
        match existing {
            Some(pos) if deps[pos] != *req_str => {
                let note = format!("{} → {}", deps[pos], req_str);
                deps[pos] = req_str.clone();
                pending.push(Pending {
                    idx: Some(pos),
                    raw: req_str.clone(),
                    norm,
                    need_pin,
                    note,
                });
            }
            Some(_) => pending.push(Pending {
                idx: None,
                raw: req_str.clone(),
                norm,
                need_pin: false,
                note: format!("{}（已存在，不变）", req_str),
            }),
            None => {
                deps.push(req_str.clone());
                pending.push(Pending {
                    idx: Some(deps.len() - 1),
                    raw: req_str.clone(),
                    norm,
                    need_pin,
                    note: String::new(),
                });
            }
        }
    }

    // 2. 先用合并后的依赖试解；求解失败则不落盘，love.toml 保持原样
    let lock = resolve_lock(&project, &deps, offline)?;

    // 3. 裸名称的依赖用锁文件里解析到的精确版本回填为 `名称>=版本`
    for item in pending.iter_mut() {
        if !item.need_pin {
            continue;
        }
        let Some(idx) = item.idx else {
            continue;
        };
        let Some(pkg) = lock
            .packages
            .iter()
            .find(|p| pep508::normalize_name(&p.name) == item.norm)
        else {
            continue;
        };
        let pinned = pin_requirement(&item.raw, &pkg.version);
        deps[idx] = pinned.clone();
        item.note = format!("{}（新增，解析版本 {}）", pinned, pkg.version);
        item.raw = pinned;
    }

    // 4. 求解成功才同时更新两个文件
    project.set_dependencies(&deps)?;
    lock.save(&project.lock_path())?;
    for item in &pending {
        if item.note.is_empty() {
            println!("  {}（新增）", item.raw);
        } else {
            println!("  {}", item.note);
        }
    }
    println!(
        "已更新 {} 与 {}（锁内共 {} 个包）",
        project::MANIFEST,
        project::LOCKFILE,
        lock.packages.len()
    );
    if no_sync {
        println!("执行 `love sync` 安装到 .venv");
        return Ok(());
    }
    // 默认直接同步到 .venv，与 `love sync` 等价
    cmd_sync(root, offline, false)
}

/// 把裸依赖声明改写成带下限版本的形式，保留 extras 与 marker：
/// `six` → `six>=1.17.0`，`httpx[socks]` → `httpx[socks]>=0.28.1`，
/// `foo ; python_version>"3.12"` → `foo>=1.0 ; python_version>"3.12"`
fn pin_requirement(raw: &str, version: &str) -> String {
    if let Some((head, marker)) = raw.split_once(';') {
        format!("{}>={} ; {}", head.trim(), version, marker.trim())
    } else {
        format!("{}>={}", raw.trim(), version)
    }
}

#[cfg(test)]
mod tests {
    use super::{cmd_init, pin_requirement};

    #[test]
    fn init_creates_uv_style_scaffold_without_overwriting() {
        let base = std::env::temp_dir().join(format!("love-init-test-{}", std::process::id()));
        let root = base.join("demo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("main.py"), "# keep me\n").unwrap();

        cmd_init(
            &base,
            Some(std::path::PathBuf::from("demo")),
            None,
            Some("3.12".to_string()),
        )
        .unwrap();
        let manifest = std::fs::read_to_string(root.join("love.toml")).unwrap();
        assert!(manifest.contains("name = \"demo\""));
        assert!(manifest.contains("requires-python = \">=3.12\""));
        assert_eq!(
            std::fs::read_to_string(root.join(".python-version")).unwrap(),
            "3.12\n"
        );
        assert!(root.join(".gitignore").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("main.py")).unwrap(),
            "# keep me\n"
        );
        assert!(cmd_init(&base, Some("demo".into()), None, None).is_err());
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn pins_bare_requirements() {
        assert_eq!(pin_requirement("six", "1.17.0"), "six>=1.17.0");
        assert_eq!(
            pin_requirement("httpx[socks]", "0.28.1"),
            "httpx[socks]>=0.28.1"
        );
        assert_eq!(
            pin_requirement("foo ; python_version>\"3.12\"", "1.0"),
            "foo>=1.0 ; python_version>\"3.12\""
        );
    }
}

/// `love sync` 以 love.toml 为唯一输入：缺 love.lock、或 love.toml 比 lock 新
/// （手动改过依赖/索引）时自动重新解析并写回 lock，无需手动先 `love lock`。
/// lock 已是最新时直接复用，不做无谓的网络解析。
fn ensure_lock(project: &Project, offline: bool) -> Result<LockFile> {
    let lock_path = project.lock_path();
    let manifest = project.root.join(crate::project::MANIFEST);
    let manifest_mtime = std::fs::metadata(&manifest).and_then(|m| m.modified()).ok();
    let lock_mtime = std::fs::metadata(&lock_path)
        .and_then(|m| m.modified())
        .ok();
    let fresh = lock_path.exists()
        && match (manifest_mtime, lock_mtime) {
            (Some(m), Some(l)) => l >= m,
            // 取不到时间戳时按新鲜处理，避免每次 sync 都重解析
            _ => true,
        };
    if fresh {
        return install::require_lock(project);
    }

    if lock_path.exists() {
        eprintln!("love.toml 已更新，重新解析依赖…");
    } else {
        eprintln!("未找到 love.lock，自动解析依赖…");
    }
    let lock = resolve_lock(project, &project.dependencies, offline)?;
    lock.save(&lock_path)?;
    eprintln!(
        "已锁定 {} 个包 → {}",
        lock.packages.len(),
        lock_path.display()
    );
    Ok(lock)
}

fn cmd_sync(root: &Path, offline: bool, rebuild: bool) -> Result<()> {
    let project = Project::load(root)?;
    let lock = ensure_lock(&project, offline)?;
    let report = install::sync(&project, &lock, offline, rebuild)?;
    println!(
        "环境就绪：共 {} 个包，本次新增 {}、移除 {}，链接 {} 个文件，复制 {} 个文件{}",
        report.packages,
        report.installed,
        report.removed,
        report.linked,
        report.copied,
        if report.created { "（新建）" } else { "" }
    );
    println!("环境目录: {}", project.env_dir().display());
    Ok(())
}

fn cmd_run(root: &Path, argv: Vec<String>) -> Result<()> {
    let project = Project::load(root)?;
    let env = project.env_dir();
    if !env.exists() {
        bail!("环境不存在，请先执行 `love sync`");
    }

    let scripts = if cfg!(target_os = "windows") {
        env.join("Scripts")
    } else {
        env.join("bin")
    };
    let mut path_parts = vec![scripts.clone(), env.clone()];
    if let Ok(old) = std::env::var("PATH") {
        path_parts.push(PathBuf::from(old));
    }
    let path = std::env::join_paths(path_parts).context("拼装 PATH 失败")?;

    // 优先使用标准 venv 布局的解释器：根目录解释器与 pyvenv.cfg 同目录，
    // 直接运行会触发 PBS 的 site 警告；Scripts 副本则行为与原生 venv 一致
    let venv_py = scripts.join("python.exe");
    let interpreter = if venv_py.exists() {
        venv_py
    } else {
        tags::python_exe(&env)
    };

    // 无参数 → 直接启动环境 Python（交互式）；
    // `love run x.py` → 等价于 `love run python x.py`
    let (target, args): (Option<PathBuf>, &[String]) = if argv.is_empty() {
        (Some(interpreter), &argv[..])
    } else {
        let first = &argv[0];
        if first == "python" || first == "python3" {
            (Some(interpreter), &argv[1..])
        } else if first.starts_with('-') {
            // 以 - 开头（如 -m module、-c code、-V）视为传给解释器的参数
            (Some(interpreter), &argv[..])
        } else if first.to_ascii_lowercase().ends_with(".py") {
            (Some(interpreter), &argv[..])
        } else if cfg!(target_os = "windows") && scripts.join(format!("{}.cmd", first)).exists() {
            (Some(scripts.join(format!("{}.cmd", first))), &argv[1..])
        } else if scripts.join(first).exists() {
            (Some(scripts.join(first)), &argv[1..])
        } else {
            (None, &argv[1..])
        }
    };

    let mut cmd = if let Some(t) = target {
        if cfg!(target_os = "windows") && t.extension().map(|e| e == "cmd").unwrap_or(false) {
            let mut c = Command::new("cmd");
            c.arg("/c").arg(&t);
            c
        } else {
            Command::new(&t)
        }
    } else {
        Command::new(&argv[0])
    };
    cmd.args(args)
        .env("PATH", path)
        .env("LOVE_PREFIX", &env)
        .env("PYTHONNOUSERSITE", "1")
        .env_remove("PYTHONHOME")
        .env_remove("PYTHONPATH");

    let status = cmd.status().context("启动子进程失败")?;
    std::process::exit(status.code().unwrap_or(1));
}

fn cmd_list(root: &Path) -> Result<()> {
    let project = Project::load(root)?;
    let env = project.env_dir();
    if !env.exists() {
        bail!("环境不存在，请先执行 `love sync`");
    }
    let packages = prefix::installed_packages(&env);
    for p in &packages {
        println!("{:<32} {}", p.name, p.version);
    }
    println!("共 {} 个包", packages.len());
    Ok(())
}

fn cmd_verify(root: &Path) -> Result<()> {
    let project = Project::load(root)?;
    let env = project.env_dir();
    if !env.exists() {
        bail!("环境不存在，请先执行 `love sync`");
    }
    let report = verify::check_prefix(&env)?;
    println!(
        "扫描 {} 个文件 / {}",
        report.files,
        util::human_size(report.bytes)
    );
    if report.violations.is_empty() {
        println!("可搬迁性检查通过：没有绝对路径残留");
        Ok(())
    } else {
        println!(
            "发现 {} 处可能导致迁移失败的问题：",
            report.violations.len()
        );
        for v in report.violations.iter().take(50) {
            println!("  - {}", v);
        }
        std::process::exit(2);
    }
}

fn cmd_python_list() -> Result<()> {
    let store = python::store_dir()?;
    if !store.exists() {
        println!("还没有下载任何解释器");
        return Ok(());
    }
    for entry in std::fs::read_dir(&store)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            println!("{}", entry.file_name().to_string_lossy());
        }
    }
    Ok(())
}

fn cmd_cache_clear(all: bool) -> Result<()> {
    let report = cache::clear(all)?;
    if report.entries.is_empty() {
        println!("缓存已为空（{}）", util::love_home()?.display());
        return Ok(());
    }
    for (name, bytes) in &report.entries {
        println!("  删除 {:<16} {}", name, util::human_size(*bytes));
    }
    println!(
        "已释放 {}（{} 个文件）",
        util::human_size(report.bytes),
        report.files
    );
    if all {
        println!("已下载的 CPython 解释器也已删除，下次 sync 需要重新下载");
    } else {
        println!("已保留下载的 CPython 解释器；如需一并清理：love cache clear --all");
    }
    Ok(())
}

fn cmd_doctor(root: &Path, offline: bool) -> Result<()> {
    println!("love {}", env!("CARGO_PKG_VERSION"));
    println!("工作目录: {}", root.display());
    println!("LOVE_HOME: {}", util::love_home()?.display());
    println!("平台: {}", tags::Platform::current().triple());
    println!("离线模式: {}", offline);
    if let Ok(p) = Project::load(root) {
        println!("项目: {} (requires-python {})", p.name, p.requires_python);
        println!("环境目录: {}", p.env_dir().display());
        if let Ok(lock) = install::require_lock(&p) {
            println!(
                "锁文件: {} 个包，python {}，平台 {}",
                lock.packages.len(),
                lock.python,
                lock.platform
            );
            if let Some(v) = install::python_from_lock(&lock) {
                let _ = Version::parse(&v.raw);
            }
        }
    }
    Ok(())
}
