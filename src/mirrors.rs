//! `love mirrors`：列出并交互式切换 Python 包主索引镜像。
//!
//! 只修改 `[tool.love] index-url`，不动 CUDA 使用的 `extra-index-urls`
//! 和包级 `sources` 绑定；CPython 解释器下载地址也不受此影响。

use std::io::Write;
use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::project::Project;

const OFFICIAL_URL: &str = "https://pypi.org/simple";

struct Mirror {
    name: &'static str,
    url: &'static str,
}

/// 常用国内 PyPI 镜像；官方源放在最后，供恢复默认使用
const MIRRORS: &[Mirror] = &[
    Mirror {
        name: "清华大学 TUNA",
        url: "https://pypi.tuna.tsinghua.edu.cn/simple",
    },
    Mirror {
        name: "阿里云",
        url: "https://mirrors.aliyun.com/pypi/simple",
    },
    Mirror {
        name: "腾讯云",
        url: "https://mirrors.cloud.tencent.com/pypi/simple",
    },
    Mirror {
        name: "中科大 USTC",
        url: "https://pypi.mirrors.ustc.edu.cn/simple",
    },
    Mirror {
        name: "华为云",
        url: "https://repo.huaweicloud.com/repository/pypi/simple",
    },
    Mirror {
        name: "网易",
        url: "https://mirrors.163.com/pypi/simple",
    },
    Mirror {
        name: "官方 PyPI（默认）",
        url: OFFICIAL_URL,
    },
];

const NAME_COLUMN: usize = 18;

/// 内置名称只含 ASCII、CJK 和全角括号：ASCII 占 1 列，其余占 2 列。
/// Rust 的 `{:<18}` 按字符数补齐，不能用于中英文混排的终端对齐。
pub(crate) fn display_width(text: &str) -> usize {
    text.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum()
}

pub(crate) fn name_column(name: &str) -> String {
    let mut out = name.to_string();
    let padding = NAME_COLUMN.saturating_sub(display_width(name));
    out.push_str(&" ".repeat(padding));
    out
}

fn same_url(a: &str, b: &str) -> bool {
    a.trim().trim_end_matches('/') == b.trim().trim_end_matches('/')
}

fn current_url(project: Option<&Project>) -> String {
    std::env::var("LOVE_INDEX_URL")
        .ok()
        .or_else(|| project.and_then(|p| p.index_url.clone()))
        .unwrap_or_else(|| OFFICIAL_URL.to_string())
}

fn display_name(url: &str) -> &str {
    MIRRORS
        .iter()
        .find(|m| same_url(m.url, url))
        .map(|m| m.name)
        .unwrap_or("自定义镜像")
}

/// 列出内置镜像并标记当前主索引；没有 love.toml 时也可单独使用
pub fn list(root: &Path) {
    let project = Project::load(root).ok();
    let current = current_url(project.as_ref());
    println!("Python 包索引镜像（* 为当前主索引）：");
    for mirror in MIRRORS {
        let marker = if same_url(mirror.url, &current) {
            "*"
        } else {
            " "
        };
        println!("  {} {} {}", marker, name_column(mirror.name), mirror.url);
    }
    if display_name(&current) == "自定义镜像" {
        println!("  * {} {}", name_column("自定义镜像"), current);
    }
    println!("\n执行 `love mirrors config` 交互式切换主索引。");
}

/// 将主索引写入 love.toml；选择官方源时移除 index-url，恢复默认行为
fn apply(project: &Project, url: &str) -> Result<()> {
    let path = project.root.join(crate::project::MANIFEST);
    let raw = std::fs::read_to_string(&path)?;
    let text = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let mut doc: toml::Value = toml::from_str(text).context("解析 love.toml 失败")?;
    let root = doc.as_table_mut().context("love.toml 顶层不是表")?;

    if same_url(url, OFFICIAL_URL) {
        if let Some(love) = root
            .get_mut("tool")
            .and_then(|t| t.as_table_mut())
            .and_then(|t| t.get_mut("love"))
            .and_then(|l| l.as_table_mut())
        {
            love.remove("index-url");
        }
    } else {
        let tool = root
            .entry("tool")
            .or_insert_with(|| toml::Value::Table(Default::default()))
            .as_table_mut()
            .context("tool 不是表")?;
        let love = tool
            .entry("love")
            .or_insert_with(|| toml::Value::Table(Default::default()))
            .as_table_mut()
            .context("tool.love 不是表")?;
        love.insert(
            "index-url".to_string(),
            toml::Value::String(url.trim_end_matches('/').to_string()),
        );
    }

    let mut out = toml::to_string_pretty(&doc)?;
    if !out.ends_with('\n') {
        out.push('\n');
    }
    std::fs::write(&path, out)?;
    Ok(())
}

/// 方向键菜单交互；返回 None 表示 Esc 取消，Some 为最终索引地址
fn interactive(current: &str) -> Result<Option<String>> {
    println!(
        "主索引镜像配置（当前：{}，{}）",
        display_name(current),
        current
    );
    let mut items: Vec<String> = MIRRORS
        .iter()
        .map(|m| format!("{} {}", name_column(m.name), m.url))
        .collect();
    items.push("自定义索引地址".to_string());
    let current_index = MIRRORS
        .iter()
        .position(|m| same_url(m.url, current))
        .unwrap_or(MIRRORS.len());

    let selection = crate::ui::select(
        "请选择（↑/↓ 移动，Enter 确认，Esc 取消）",
        &items,
        current_index,
    )?;
    let Some(n) = selection else {
        return Ok(None);
    };
    if n < MIRRORS.len() {
        return Ok(Some(MIRRORS[n].url.to_string()));
    }

    print!("输入完整索引地址: ");
    std::io::stdout().flush()?;
    let mut url = String::new();
    std::io::stdin().read_line(&mut url)?;
    let url = url.trim().trim_end_matches('/');
    if url.is_empty() {
        bail!("未输入索引地址");
    }
    if !url.starts_with("https://") && !url.starts_with("http://") {
        bail!("索引地址必须以 http:// 或 https:// 开头");
    }
    Ok(Some(url.to_string()))
}

pub fn config(root: &Path) -> Result<()> {
    let project = Project::load(root)?;
    let current = current_url(Some(&project));
    let Some(url) = interactive(&current)? else {
        println!("已取消，配置未修改。");
        return Ok(());
    };
    apply(&project, &url)?;
    println!("已配置主索引：{}", display_name(&url));
    println!("地址：{}", url.trim_end_matches('/'));
    println!("执行 `love sync` 使配置生效（会自动重新解析依赖）。");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    fn project_with(text: &str) -> (Project, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "love-mirrors-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(crate::project::MANIFEST), text).unwrap();
        (Project::load(&dir).unwrap(), dir)
    }

    #[test]
    fn applies_mirror_and_preserves_other_index_config() {
        let (project, dir) = project_with(
            "[project]\nname = \"demo\"\ndependencies = [\"torch\"]\ncustom = 1\n\n[tool.love]\nextra-index-urls = [\"https://download.pytorch.org/whl/cu126\"]\n\n[tool.love.sources]\ntorch = \"https://download.pytorch.org/whl/cu126\"\n",
        );
        apply(&project, MIRRORS[0].url).unwrap();
        let updated = Project::load(&dir).unwrap();
        assert_eq!(updated.index_url.as_deref(), Some(MIRRORS[0].url));
        assert_eq!(updated.extra_index_urls.len(), 1);
        assert!(updated.sources.contains_key("torch"));
        let text = std::fs::read_to_string(dir.join(crate::project::MANIFEST)).unwrap();
        assert!(text.contains("custom = 1"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn official_restores_default_without_touching_extras() {
        let (project, dir) = project_with(
            "[project]\nname = \"demo\"\ndependencies = []\n\n[tool.love]\nindex-url = \"https://mirrors.aliyun.com/pypi/simple\"\nextra-index-urls = [\"https://example.com/simple\"]\n",
        );
        apply(&project, OFFICIAL_URL).unwrap();
        let updated = Project::load(&dir).unwrap();
        assert!(updated.index_url.is_none());
        assert_eq!(updated.extra_index_urls.len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pads_names_to_equal_terminal_width() {
        for mirror in MIRRORS {
            assert_eq!(display_width(&name_column(mirror.name)), NAME_COLUMN);
        }
    }

    #[test]
    fn compares_urls_ignoring_trailing_slash() {
        assert!(same_url(MIRRORS[0].url, &format!("{}/", MIRRORS[0].url)));
        assert!(!same_url(MIRRORS[0].url, OFFICIAL_URL));
    }
}
