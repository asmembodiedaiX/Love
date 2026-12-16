//! `love cpython`：列出并交互式切换 CPython 的 GitHub 下载加速源。
//!
//! 配置写入 `[tool.love] cpython-mirror`。值是加在原始 GitHub URL 前的前缀，
//! 自定义值也可包含 `{url}` 占位符；空值表示直连官方地址。

use std::io::Write;
use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::project::Project;

struct Mirror {
    name: &'static str,
    /// 空串表示官方直连
    url: &'static str,
}

const MIRRORS: &[Mirror] = &[
    Mirror {
        name: "GH Proxy",
        url: "https://gh-proxy.com",
    },
    Mirror {
        name: "GHFast",
        url: "https://ghfast.top",
    },
    Mirror {
        name: "GHProxy 镜像",
        url: "https://mirror.ghproxy.com",
    },
    Mirror {
        name: "ghproxy.net",
        url: "https://ghproxy.net",
    },
    Mirror {
        name: "官方 GitHub（默认）",
        url: "",
    },
];

fn same_url(a: &str, b: &str) -> bool {
    a.trim().trim_end_matches('/') == b.trim().trim_end_matches('/')
}

fn current_mirror(project: Option<&Project>) -> String {
    std::env::var("LOVE_CPYTHON_MIRROR")
        .ok()
        .or_else(|| project.and_then(|p| p.cpython_mirror.clone()))
        .unwrap_or_default()
}

fn display_name(url: &str) -> &str {
    if url.is_empty() {
        return "官方 GitHub（默认）";
    }
    MIRRORS
        .iter()
        .find(|m| same_url(m.url, url))
        .map(|m| m.name)
        .unwrap_or("自定义加速前缀")
}

fn display_url(url: &str) -> &str {
    if url.is_empty() {
        "直连 api.github.com / github.com"
    } else {
        url
    }
}

/// 列出内置 CPython 加速源并标记当前源；没有 love.toml 时也可使用
pub fn list(root: &Path) {
    let project = Project::load(root).ok();
    let current = current_mirror(project.as_ref());
    println!("CPython 下载加速源（* 为当前源）：");
    for mirror in MIRRORS {
        let marker = if same_url(mirror.url, &current) {
            "*"
        } else {
            " "
        };
        println!(
            "  {} {} {}",
            marker,
            crate::mirrors::name_column(mirror.name),
            display_url(mirror.url)
        );
    }
    if display_name(&current) == "自定义加速前缀" {
        println!(
            "  * {} {}",
            crate::mirrors::name_column("自定义加速前缀"),
            current
        );
    }
    println!("\n执行 `love cpython config` 交互式切换加速源。");
}

/// 将 CPython 加速前缀写入 love.toml；空串表示移除配置并恢复官方直连
fn apply(project: &Project, url: &str) -> Result<()> {
    let path = project.root.join(crate::project::MANIFEST);
    let raw = std::fs::read_to_string(&path)?;
    let text = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let mut doc: toml::Value = toml::from_str(text).context("解析 love.toml 失败")?;
    let root = doc.as_table_mut().context("love.toml 顶层不是表")?;

    if url.is_empty() {
        if let Some(love) = root
            .get_mut("tool")
            .and_then(|t| t.as_table_mut())
            .and_then(|t| t.get_mut("love"))
            .and_then(|l| l.as_table_mut())
        {
            love.remove("cpython-mirror");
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
            "cpython-mirror".to_string(),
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

/// 方向键菜单交互；返回 None 表示 Esc 取消，Some 为最终加速前缀
fn interactive(current: &str) -> Result<Option<String>> {
    println!(
        "CPython 加速源配置（当前：{}，{}）",
        display_name(current),
        display_url(current)
    );
    let mut items: Vec<String> = MIRRORS
        .iter()
        .map(|m| {
            format!(
                "{} {}",
                crate::mirrors::name_column(m.name),
                display_url(m.url)
            )
        })
        .collect();
    items.push("自定义加速前缀（可用 {url} 占位）".to_string());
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

    print!("输入加速前缀（如 https://gh-proxy.com，可含 {{url}}）: ");
    std::io::stdout().flush()?;
    let mut url = String::new();
    std::io::stdin().read_line(&mut url)?;
    let url = url.trim().trim_end_matches('/');
    if url.is_empty() {
        bail!("未输入加速前缀");
    }
    if !url.starts_with("https://") && !url.starts_with("http://") {
        bail!("加速前缀必须以 http:// 或 https:// 开头");
    }
    Ok(Some(url.to_string()))
}

pub fn config(root: &Path) -> Result<()> {
    let project = Project::load(root)?;
    let current = current_mirror(Some(&project));
    let Some(url) = interactive(&current)? else {
        println!("已取消，配置未修改。");
        return Ok(());
    };
    apply(&project, &url)?;
    println!("已配置 CPython 加速源：{}", display_name(&url));
    println!("地址：{}", display_url(&url));
    println!("下次需要下载 CPython 时使用该源；加速失败会回退官方 GitHub。");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    fn project_with(text: &str) -> (Project, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "love-cpython-cfg-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(crate::project::MANIFEST), text).unwrap();
        (Project::load(&dir).unwrap(), dir)
    }

    #[test]
    fn applies_cpython_mirror_and_preserves_package_indexes() {
        let (project, dir) = project_with(
            "[project]\nname = \"demo\"\ndependencies = []\n\n[tool.love]\nindex-url = \"https://pypi.tuna.tsinghua.edu.cn/simple\"\nextra-index-urls = [\"https://example.com/simple\"]\n",
        );
        apply(&project, MIRRORS[0].url).unwrap();
        let updated = Project::load(&dir).unwrap();
        assert_eq!(updated.cpython_mirror.as_deref(), Some(MIRRORS[0].url));
        assert!(updated.index_url.is_some());
        assert_eq!(updated.extra_index_urls.len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn official_removes_cpython_mirror_only() {
        let (project, dir) = project_with(
            "[project]\nname = \"demo\"\ndependencies = []\n\n[tool.love]\nindex-url = \"https://mirrors.aliyun.com/pypi/simple\"\ncpython-mirror = \"https://gh-proxy.com\"\n",
        );
        apply(&project, "").unwrap();
        let updated = Project::load(&dir).unwrap();
        assert!(updated.cpython_mirror.is_none());
        assert!(updated.index_url.is_some());
        std::fs::remove_dir_all(&dir).ok();
    }
}
