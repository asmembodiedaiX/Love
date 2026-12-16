//! `love torch config`：一键配置 torch 的安装源（CPU / CUDA）。
//!
//! CUDA 版 torch 必须做包级索引绑定（[tool.love.sources]），否则 PyPI 上
//! 版本号更高的 CPU 版总会胜出。该命令把这段配置封装成一次选择。

use std::io::Write;
use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::project::Project;

const PYTORCH_BASE: &str = "https://download.pytorch.org/whl";

/// cu126 / cu130 等短名补全为完整索引地址；含 :// 的输入视为完整 URL
pub fn normalize_cuda(input: &str) -> String {
    let s = input.trim();
    if s.contains("://") {
        s.trim_end_matches('/').to_string()
    } else {
        format!("{}/{}", PYTORCH_BASE, s.trim_matches('/'))
    }
}

/// 应用选择到 love.toml。choice 为 None 表示 CPU 版，Some(url) 表示 CUDA 版。
pub fn apply(project: &Project, cuda_url: Option<&str>) -> Result<()> {
    let path = project.root.join(crate::project::MANIFEST);
    let text = std::fs::read_to_string(&path)?;
    let mut doc: toml::Value = toml::from_str(&text).context("解析 love.toml 失败")?;
    let root = doc.as_table_mut().context("love.toml 顶层不是表")?;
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

    match cuda_url {
        Some(url) => {
            let arr = love
                .entry("extra-index-urls")
                .or_insert_with(|| toml::Value::Array(Vec::new()))
                .as_array_mut()
                .context("extra-index-urls 不是数组")?;
            if !arr.iter().any(|u| u.as_str() == Some(url)) {
                arr.push(toml::Value::String(url.to_string()));
            }
            let sources = love
                .entry("sources")
                .or_insert_with(|| toml::Value::Table(Default::default()))
                .as_table_mut()
                .context("sources 不是表")?;
            sources.insert("torch".to_string(), toml::Value::String(url.to_string()));
        }
        None => {
            // CPU 版：解除 torch 的索引绑定；若 pytorch 源不再被任何包使用，一并移除
            let mut pytorch_still_used = false;
            if let Some(sources) = love.get_mut("sources").and_then(|s| s.as_table_mut()) {
                sources.remove("torch");
                pytorch_still_used = sources.values().any(|v| {
                    v.as_str()
                        .map(|u| u.contains("pytorch.org"))
                        .unwrap_or(false)
                });
                if sources.is_empty() {
                    love.remove("sources");
                }
            }
            if !pytorch_still_used {
                if let Some(arr) = love
                    .get_mut("extra-index-urls")
                    .and_then(|a| a.as_array_mut())
                {
                    arr.retain(|u| {
                        !u.as_str()
                            .map(|s| s.contains("pytorch.org"))
                            .unwrap_or(false)
                    });
                    if arr.is_empty() {
                        love.remove("extra-index-urls");
                    }
                }
            }
        }
    }

    std::fs::write(&path, toml::to_string_pretty(&doc)?)?;
    Ok(())
}

/// 交互式选择：返回 None（CPU）或 Some(CUDA 索引 URL)
fn interactive(project: &Project) -> Result<Option<String>> {
    let current = match project.sources.get("torch") {
        Some(url) => format!("CUDA（{}）", url),
        None => "CPU（PyPI 默认源）".to_string(),
    };
    println!("torch 安装源配置（当前：{}）", current);
    println!("  1) CPU 版（PyPI 默认源）");
    println!("  2) CUDA 12.6（cu126）");
    println!("  3) CUDA 12.8（cu128）");
    println!("  4) CUDA 13.0（cu130）");
    println!("  5) 自定义 CUDA 索引地址");
    print!("请选择 [1-5]: ");
    std::io::stdout().flush()?;

    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let choice = line.trim();
    match choice {
        "1" | "" => Ok(None),
        "2" => Ok(Some(normalize_cuda("cu126"))),
        "3" => Ok(Some(normalize_cuda("cu128"))),
        "4" => Ok(Some(normalize_cuda("cu130"))),
        "5" => {
            print!("输入索引地址（如 cu126 或完整 URL）: ");
            std::io::stdout().flush()?;
            let mut url = String::new();
            std::io::stdin().read_line(&mut url)?;
            let url = url.trim();
            if url.is_empty() {
                bail!("未输入索引地址");
            }
            Ok(Some(normalize_cuda(url)))
        }
        _ => bail!("无效选择: {}", choice),
    }
}

pub fn config(root: &Path, cpu: bool, cuda: Option<String>) -> Result<()> {
    let project = Project::load(root)?;
    let choice = if cpu {
        None
    } else if let Some(c) = cuda {
        Some(normalize_cuda(&c))
    } else {
        interactive(&project)?
    };

    apply(&project, choice.as_deref())?;
    match &choice {
        Some(url) => println!("已配置 CUDA 版 torch：{}", url),
        None => println!("已配置 CPU 版 torch（PyPI 默认源）"),
    }

    let has_torch = project.dependencies.iter().any(|d| {
        crate::pep508::Requirement::parse(d)
            .map(|r| crate::pep508::normalize_name(&r.name) == "torch")
            .unwrap_or(false)
    });
    if has_torch {
        println!("注意：若 torch 的版本约束高于索引内最新版本，解析会失败，请适当放宽。");
    } else {
        println!("尚未声明 torch 依赖，可执行 `love add torch` 添加。");
    }
    println!("执行 `love lock && love sync` 使配置生效。");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project_with(text: &str) -> (Project, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("love-torchcfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(crate::project::MANIFEST), text).unwrap();
        (Project::load(&dir).unwrap(), dir)
    }

    #[test]
    fn cuda_then_cpu_roundtrip() {
        let (p, dir) =
            project_with("[project]\nname = \"demo\"\ndependencies = [\"torch>=2.14\"]\n");
        apply(&p, Some("https://download.pytorch.org/whl/cu126")).unwrap();
        let text = std::fs::read_to_string(dir.join(crate::project::MANIFEST)).unwrap();
        assert!(text.contains("cu126"), "应写入 CUDA 索引: {text}");
        let p2 = Project::load(&dir).unwrap();
        assert_eq!(
            p2.sources.get("torch").map(|s| s.as_str()),
            Some("https://download.pytorch.org/whl/cu126")
        );
        assert!(p2.extra_index_urls.len() == 1);

        apply(&p2, None).unwrap();
        let p3 = Project::load(&dir).unwrap();
        assert!(p3.sources.get("torch").is_none(), "CPU 应解除绑定");
        assert!(p3.extra_index_urls.is_empty(), "CPU 应移除 pytorch 索引");
        // 依赖声明本身不受影响
        assert!(p3.dependencies.iter().any(|d| d.contains("torch")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cuda_normalization() {
        assert_eq!(
            normalize_cuda("cu126"),
            "https://download.pytorch.org/whl/cu126"
        );
        assert_eq!(
            normalize_cuda("https://download.pytorch.org/whl/cu130/"),
            "https://download.pytorch.org/whl/cu130"
        );
    }
}
