//! `love github search`：并发探测 GitHub 加速源，把可用结果写入全局配置。
//!
//! 探测分两种能力，分别保存，避免只探测一种能力误杀可用源：
//! - `api-mirrors`：能代理 `api.github.com`（CPython 发布信息）
//! - `asset-mirrors`：能代理 `github.com` 的 release 资源
//!
//! 每次执行都会重新查询并探测，不复用上次结果。

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::util;

struct Candidate {
    name: &'static str,
    url: &'static str,
}

/// 候选加速前缀；是否可用完全由探测结果决定
const CANDIDATES: &[Candidate] = &[
    Candidate {
        name: "GH Proxy",
        url: "https://gh-proxy.com",
    },
    Candidate {
        name: "GHFast",
        url: "https://ghfast.top",
    },
    Candidate {
        name: "ghproxy.net",
        url: "https://ghproxy.net",
    },
    Candidate {
        name: "GHProxy 镜像",
        url: "https://mirror.ghproxy.com",
    },
    Candidate {
        name: "GitMirror",
        url: "https://hub.gitmirror.com",
    },
    Candidate {
        name: "gh.llkk.cc",
        url: "https://gh.llkk.cc",
    },
    Candidate {
        name: "GHProxy.cc",
        url: "https://ghproxy.cc",
    },
];

/// 发布信息 API：CPython 下载的第一步
const API_PROBE: &str = "https://api.github.com/repos/astral-sh/python-build-standalone";
/// 小体积 release 资源：验证 github.com 下载通道
const ASSET_PROBE: &str =
    "https://github.com/astral-sh/uv/releases/latest/download/uv-installer.ps1";

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(6))
        .timeout_read(PROBE_TIMEOUT)
        .user_agent(concat!("love/", env!("CARGO_PKG_VERSION")))
        .build()
}

/// 最终使用的加速源顺序
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Chains {
    pub metadata: Vec<String>,
    pub asset: Vec<String>,
}

/// 全局配置里保存的探测结果
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stored {
    pub api: Vec<String>,
    pub asset: Vec<String>,
}

fn list_at(doc: &toml::Value, key: &str) -> Vec<String> {
    doc.get("github")
        .and_then(|g| g.get(key))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn stored_at(path: &Path) -> Stored {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Stored::default();
    };
    let Ok(doc) = toml::from_str::<toml::Value>(&text) else {
        return Stored::default();
    };
    Stored {
        api: list_at(&doc, "api-mirrors"),
        asset: list_at(&doc, "asset-mirrors"),
    }
}

fn store_at(path: &Path, stored: &Stored) -> Result<()> {
    let mut doc = if path.exists() {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("读取 {} 失败", path.display()))?;
        toml::from_str::<toml::Value>(&text)
            .with_context(|| format!("解析 {} 失败", path.display()))?
    } else {
        toml::Value::Table(Default::default())
    };
    let root = doc.as_table_mut().context("config.toml 顶层不是表")?;
    let github = root
        .entry("github".to_string())
        .or_insert_with(|| toml::Value::Table(Default::default()))
        .as_table_mut()
        .context("config.toml 的 github 不是表")?;
    let to_array = |items: &[String]| {
        toml::Value::Array(
            items
                .iter()
                .map(|s| toml::Value::String(s.clone()))
                .collect(),
        )
    };
    github.insert("api-mirrors".to_string(), to_array(&stored.api));
    github.insert("asset-mirrors".to_string(), to_array(&stored.asset));

    if let Some(parent) = path.parent() {
        util::ensure_dir(parent)?;
    }
    let mut out = toml::to_string_pretty(&doc)?;
    if !out.ends_with('\n') {
        out.push('\n');
    }
    std::fs::write(path, out).with_context(|| format!("写入 {} 失败", path.display()))?;
    Ok(())
}

pub fn stored() -> Stored {
    util::global_config_path()
        .map(|p| stored_at(&p))
        .unwrap_or_default()
}

/// 显式指定（环境变量或 love.toml）优先；否则使用全局探测结果
pub fn chains(explicit: Option<String>) -> Chains {
    let explicit = explicit
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty());
    if let Some(url) = explicit {
        return Chains {
            metadata: vec![url.clone()],
            asset: vec![url],
        };
    }
    let stored = stored();
    Chains {
        metadata: stored.api,
        asset: stored.asset,
    }
}

fn short_error(err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, _) => format!("HTTP {}", code),
        ureq::Error::Transport(t) => {
            let text = t.to_string().to_lowercase();
            if text.contains("timed out") || text.contains("timeout") {
                "超时".to_string()
            } else {
                "连接失败".to_string()
            }
        }
    }
}

fn probe_api(agent: &ureq::Agent, prefix: &str) -> Result<Duration, String> {
    let url = crate::python::mirror_url(API_PROBE, Some(prefix));
    let started = Instant::now();
    let resp = agent
        .get(&url)
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(short_error)?;
    let status = resp.status();
    if status != 200 {
        return Err(format!("HTTP {}", status));
    }
    let body = resp
        .into_string()
        .map_err(|e| format!("读取响应失败: {}", e))?;
    if !body.contains("\"full_name\"") {
        return Err("响应不是发布信息".to_string());
    }
    Ok(started.elapsed())
}

fn probe_asset(agent: &ureq::Agent, prefix: &str) -> Result<Duration, String> {
    let url = crate::python::mirror_url(ASSET_PROBE, Some(prefix));
    let started = Instant::now();
    let resp = agent.get(&url).call().map_err(short_error)?;
    let status = resp.status();
    if status != 200 {
        return Err(format!("HTTP {}", status));
    }
    let body = resp
        .into_string()
        .map_err(|e| format!("读取响应失败: {}", e))?;
    if body.len() < 500 {
        return Err(format!("响应过小（{} 字节）", body.len()));
    }
    Ok(started.elapsed())
}

struct Outcome {
    name: &'static str,
    url: &'static str,
    api: Result<Duration, String>,
    asset: Result<Duration, String>,
}

fn probe_candidate(candidate: &Candidate) -> Outcome {
    let agent = agent();
    Outcome {
        name: candidate.name,
        url: candidate.url,
        api: probe_api(&agent, candidate.url),
        asset: probe_asset(&agent, candidate.url),
    }
}

fn show(result: &Result<Duration, String>) -> String {
    match result {
        Ok(d) => format!("{:.1} s", d.as_secs_f64()),
        Err(e) => e.clone(),
    }
}

fn pad(text: &str, width: usize) -> String {
    let mut out = text.to_string();
    out.push_str(&" ".repeat(width.saturating_sub(crate::mirrors::display_width(text))));
    out
}

/// 探测全部候选加速源，成功后把结果写入全局配置
pub fn search(offline: bool) -> Result<()> {
    if offline {
        bail!("离线模式无法探测加速源，请去掉 --offline 后重试");
    }
    println!(
        "探测 GitHub 加速源（{} 个候选，单次超时 {} s）",
        CANDIDATES.len(),
        PROBE_TIMEOUT.as_secs()
    );
    let outcomes: Vec<Outcome> = std::thread::scope(|scope| {
        let handles: Vec<_> = CANDIDATES
            .iter()
            .map(|c| scope.spawn(move || probe_candidate(c)))
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join().unwrap_or_else(|_| Outcome {
                    name: "?",
                    url: "?",
                    api: Err("探测线程崩溃".to_string()),
                    asset: Err("探测线程崩溃".to_string()),
                })
            })
            .collect()
    });

    let name_width = outcomes
        .iter()
        .map(|o| crate::mirrors::display_width(o.name))
        .max()
        .unwrap_or(0);
    let url_width = outcomes.iter().map(|o| o.url.len()).max().unwrap_or(0);
    let api_width = outcomes
        .iter()
        .map(|o| crate::mirrors::display_width(&show(&o.api)))
        .max()
        .unwrap_or(0);
    println!(
        "  {} {} {} {}",
        pad("名称", name_width),
        pad("加速前缀", url_width),
        pad("发布信息", api_width),
        "release 资源"
    );
    for o in &outcomes {
        println!(
            "  {} {} {} {}",
            pad(o.name, name_width),
            pad(o.url, url_width),
            pad(&show(&o.api), api_width),
            show(&o.asset)
        );
    }

    let mut api: Vec<(&'static str, Duration)> = outcomes
        .iter()
        .filter_map(|o| o.api.as_ref().ok().map(|d| (o.url, *d)))
        .collect();
    api.sort_by_key(|(_, d)| *d);
    let mut asset: Vec<(&'static str, Duration)> = outcomes
        .iter()
        .filter_map(|o| o.asset.as_ref().ok().map(|d| (o.url, *d)))
        .collect();
    asset.sort_by_key(|(_, d)| *d);

    let stored = Stored {
        api: api.iter().map(|(u, _)| u.to_string()).collect(),
        asset: asset.iter().map(|(u, _)| u.to_string()).collect(),
    };
    let path = util::global_config_path()?;
    store_at(&path, &stored)?;

    let join = |items: &[(&'static str, Duration)]| {
        if items.is_empty() {
            "无（将直连官方 GitHub）".to_string()
        } else {
            items
                .iter()
                .map(|(u, d)| format!("{}（{:.1} s）", u, d.as_secs_f64()))
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    println!();
    println!("发布信息 API：{}", join(&api));
    println!("release 资源：{}", join(&asset));
    println!("已写入 {}", path.display());
    println!("CPython 下载会按上述顺序优先尝试加速源，失败自动回退官方 GitHub。");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_config(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "love-github-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("config.toml")
    }

    #[test]
    fn stores_both_capability_lists_and_preserves_other_keys() {
        let path = temp_config("store");
        std::fs::write(&path, "audio = false\n").unwrap();
        let stored = Stored {
            api: vec!["https://gh-proxy.com".to_string()],
            asset: vec![
                "https://gh-proxy.com".to_string(),
                "https://ghproxy.net".to_string(),
            ],
        };
        store_at(&path, &stored).unwrap();
        assert_eq!(stored_at(&path), stored);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("audio = false"));
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn missing_config_yields_no_mirrors() {
        let path = temp_config("missing");
        assert_eq!(stored_at(&path), Stored::default());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn explicit_mirror_takes_precedence_and_trailing_slash_is_trimmed() {
        let chains = chains(Some("https://gh-proxy.com/".to_string()));
        assert_eq!(chains.metadata, vec!["https://gh-proxy.com".to_string()]);
        assert_eq!(chains.asset, vec!["https://gh-proxy.com".to_string()]);
    }
}
