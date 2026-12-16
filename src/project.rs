//! 项目清单 `love.toml` 与项目内约定路径。

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

pub const MANIFEST: &str = "love.toml";

/// 从 `start` 开始逐级向上查找 love.toml
fn find_manifest(start: &Path) -> Option<PathBuf> {
    let mut dir = Some(start);
    while let Some(d) = dir {
        let candidate = d.join(MANIFEST);
        if candidate.is_file() {
            return Some(candidate);
        }
        dir = d.parent();
    }
    None
}
pub const LOCKFILE: &str = "love.lock";
pub const ENV_DIR: &str = ".venv";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ManifestProject {
    pub name: String,
    #[serde(rename = "requires-python", default)]
    pub requires_python: String,
    #[serde(default)]
    pub dependencies: Vec<String>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct LoveConfig {
    /// 覆盖默认主索引（PyPI）
    #[serde(rename = "index-url", default)]
    pub index_url: Option<String>,
    /// CPython 下载加速前缀，例如 https://gh-proxy.com；空表示直连 GitHub
    #[serde(rename = "cpython-mirror", default)]
    pub cpython_mirror: Option<String>,
    /// 额外索引，与主索引合并候选版本。
    /// 例如 PyTorch CUDA 源：https://download.pytorch.org/whl/cu126
    #[serde(rename = "extra-index-urls", default)]
    pub extra_index_urls: Vec<String>,
    /// 包级索引绑定：指定包只从某个索引解析。
    /// CUDA 版 torch 必须用它——否则 PyPI 上版本号更高的 CPU 版总会胜出。
    /// 例：`[tool.love.sources] torch = "https://download.pytorch.org/whl/cu126"`
    #[serde(default)]
    pub sources: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ToolConfig {
    pub love: Option<LoveConfig>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Manifest {
    pub project: ManifestProject,
    #[serde(default)]
    pub tool: Option<ToolConfig>,
}

#[derive(Debug, Clone)]
pub struct Project {
    pub root: PathBuf,
    pub name: String,
    pub requires_python: String,
    pub dependencies: Vec<String>,
    pub index_url: Option<String>,
    pub cpython_mirror: Option<String>,
    pub extra_index_urls: Vec<String>,
    /// 包级索引绑定（包名 → 索引 URL）
    pub sources: std::collections::BTreeMap<String, String>,
}

impl Project {
    pub fn load(root: &Path) -> Result<Project> {
        // 从当前目录向上查找 love.toml，允许在项目子目录中执行命令
        let path = match find_manifest(root) {
            Some(p) => p,
            None => {
                let probe = root.join(MANIFEST);
                bail!(
                    "未找到 {}，请先执行 `love init`（路径: {}）",
                    MANIFEST,
                    probe.display()
                );
            }
        };
        let project_root = path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| root.to_path_buf());
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("读取 {} 失败", path.display()))?;
        let manifest: Manifest =
            toml::from_str(&text).with_context(|| format!("解析 {} 失败", path.display()))?;
        let req_py = if manifest.project.requires_python.trim().is_empty() {
            ">=3.9".to_string()
        } else {
            manifest.project.requires_python
        };
        let love = manifest.tool.and_then(|t| t.love).unwrap_or_default();
        Ok(Project {
            root: project_root,
            name: manifest.project.name,
            requires_python: req_py,
            dependencies: manifest.project.dependencies,
            index_url: love.index_url,
            cpython_mirror: love.cpython_mirror,
            extra_index_urls: love.extra_index_urls,
            sources: love.sources,
        })
    }

    /// 全部索引地址：主索引 + 额外索引 + 包级绑定索引（去重，保持顺序）。
    /// 主索引仍可用 LOVE_INDEX_URL 环境变量覆盖。
    pub fn indexes(&self) -> Vec<String> {
        let main = std::env::var("LOVE_INDEX_URL")
            .ok()
            .or_else(|| self.index_url.clone())
            .unwrap_or_else(|| "https://pypi.org/simple".to_string());
        let mut out = vec![main];
        for url in self.extra_index_urls.iter().chain(self.sources.values()) {
            if !out.contains(url) {
                out.push(url.clone());
            }
        }
        out
    }

    /// 实际使用的 CPython 加速前缀：环境变量优先于项目配置
    pub fn effective_cpython_mirror(&self) -> Option<String> {
        std::env::var("LOVE_CPYTHON_MIRROR")
            .ok()
            .or_else(|| self.cpython_mirror.clone())
    }

    pub fn save(&self) -> Result<()> {
        let manifest = Manifest {
            project: ManifestProject {
                name: self.name.clone(),
                requires_python: self.requires_python.clone(),
                dependencies: self.dependencies.clone(),
            },
            tool: {
                let has = self.index_url.is_some()
                    || self.cpython_mirror.is_some()
                    || !self.extra_index_urls.is_empty()
                    || !self.sources.is_empty();
                has.then(|| ToolConfig {
                    love: Some(LoveConfig {
                        index_url: self.index_url.clone(),
                        cpython_mirror: self.cpython_mirror.clone(),
                        extra_index_urls: self.extra_index_urls.clone(),
                        sources: self.sources.clone(),
                    }),
                })
            },
        };
        let text = toml::to_string_pretty(&manifest)?;
        std::fs::write(self.root.join(MANIFEST), text)?;
        Ok(())
    }

    pub fn lock_path(&self) -> PathBuf {
        self.root.join(LOCKFILE)
    }

    /// 用新的依赖列表改写 love.toml。
    /// 走通用文档树，保留未知字段与原有键顺序；注释与自定义排版不保留。
    pub fn set_dependencies(&self, deps: &[String]) -> Result<()> {
        let path = self.root.join(MANIFEST);
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("读取 {} 失败", path.display()))?;
        let text = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        let mut doc: toml::Value =
            toml::from_str(text).with_context(|| format!("解析 {} 失败", path.display()))?;
        let project = doc
            .get_mut("project")
            .and_then(|p| p.as_table_mut())
            .context("love.toml 缺少 [project] 表")?;
        project.insert(
            "dependencies".to_string(),
            toml::Value::Array(
                deps.iter()
                    .map(|d| toml::Value::String(d.clone()))
                    .collect(),
            ),
        );
        let mut out = toml::to_string_pretty(&doc)?;
        if !out.ends_with('\n') {
            out.push('\n');
        }
        std::fs::write(&path, out).with_context(|| format!("写回 {} 失败", path.display()))?;
        Ok(())
    }

    pub fn env_dir(&self) -> PathBuf {
        self.root.join(ENV_DIR)
    }

    /// 从 `requires-python` 里取一个可用来挑选解释器的最低版本
    pub fn minimum_python(&self) -> String {
        let s = &self.requires_python;
        let mut digits = String::new();
        for ch in s.chars() {
            if ch.is_ascii_digit() || ch == '.' {
                digits.push(ch);
            } else if !digits.is_empty() {
                break;
            }
        }
        let trimmed = digits.trim_matches('.').to_string();
        if trimmed.is_empty() {
            "3.14".to_string()
        } else {
            trimmed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_dependencies_preserves_unknown_fields() {
        let dir = std::env::temp_dir().join(format!("love-proj-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(MANIFEST);
        std::fs::write(
            &path,
            "[project]\nname = \"demo\"\nrequires-python = \">=3.14\"\ndependencies = [\"rich\"]\ncustom = 1\n",
        )
        .unwrap();
        let p = Project {
            root: dir.clone(),
            name: "demo".into(),
            requires_python: ">=3.14".into(),
            dependencies: vec!["rich".into()],
            index_url: None,
            cpython_mirror: None,
            extra_index_urls: Vec::new(),
            sources: Default::default(),
        };
        p.set_dependencies(&["rich".to_string(), "six".to_string()])
            .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("custom = 1"), "应保留未知字段: {text}");
        assert!(text.contains("\"six\""), "应追加依赖: {text}");
        assert!(
            text.contains("requires-python = \">=3.14\""),
            "其它字段不变: {text}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn load_searches_parent_directories() {
        let dir = std::env::temp_dir().join(format!("love-proj-parent-{}", std::process::id()));
        let nested = dir.join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(
            dir.join(MANIFEST),
            "[project]\nname = \"demo\"\ndependencies = [\"rich\"]\n",
        )
        .unwrap();
        let p = Project::load(&nested).unwrap();
        assert_eq!(p.root, dir);
        assert_eq!(p.name, "demo");
        assert_eq!(p.dependencies, vec!["rich".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parses_love_index_config() {
        let dir = std::env::temp_dir().join(format!("love-idx-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(MANIFEST),
            "[project]\nname = \"demo\"\ndependencies = [\"torch>=2.15.0\"]\n\n[tool.love]\nextra-index-urls = [\"https://download.pytorch.org/whl/cu126\"]\n",
        )
        .unwrap();
        let p = Project::load(&dir).unwrap();
        let idx = p.indexes();
        assert_eq!(idx.len(), 2);
        assert_eq!(idx[0], "https://pypi.org/simple");
        assert_eq!(idx[1], "https://download.pytorch.org/whl/cu126");
        std::fs::remove_dir_all(&dir).ok();
    }
}
