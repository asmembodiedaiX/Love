//! `love convert`：把 requirements.txt 转换为 love.toml。
//!
//! 支持注释、空行、反斜杠续行、`--hash=` 行内选项、`-r/--requirement` 递归包含，
//! 以及 `--index-url` / `--extra-index-url`（写入 `[tool.love]`）。
//! 不支持的 pip 选项（`-c`、`-e`、`--find-links` 等）会跳过并给出提示。

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

use crate::pep508::Requirement;
use crate::project::{LoveConfig, Manifest, ManifestProject, ToolConfig};

#[derive(Debug)]
pub struct ConvertReport {
    pub dependencies: usize,
    pub skipped: usize,
    pub output: PathBuf,
    pub warnings: Vec<String>,
}

#[derive(Default)]
struct Parsed {
    dependencies: Vec<String>,
    index_url: Option<String>,
    extra_index_urls: Vec<String>,
    skipped: usize,
    warnings: Vec<String>,
}

impl Parsed {
    fn warn(&mut self, file: &Path, lineno: usize, msg: &str) {
        self.warnings
            .push(format!("{}:{}: {}", file.display(), lineno, msg));
        self.skipped += 1;
    }
}

pub fn convert(input: &Path, output: &Path, force: bool) -> Result<ConvertReport> {
    if output.exists() && !force {
        bail!("{} 已存在，使用 --force 覆盖", output.display());
    }

    let mut parsed = Parsed::default();
    let mut stack = Vec::new();
    parse_file(input, &mut parsed, &mut stack)?;

    let manifest = Manifest {
        project: ManifestProject {
            name: project_name(output),
            requires_python: ">=3.9".to_string(),
            dependencies: parsed.dependencies.clone(),
        },
        tool: if parsed.index_url.is_some() || !parsed.extra_index_urls.is_empty() {
            Some(ToolConfig {
                love: Some(LoveConfig {
                    index_url: parsed.index_url.clone(),
                    cpython_mirror: None,
                    extra_index_urls: parsed.extra_index_urls.clone(),
                    sources: Default::default(),
                }),
            })
        } else {
            None
        },
    };
    let text = toml::to_string_pretty(&manifest).context("生成 love.toml 失败")?;

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建目录 {} 失败", parent.display()))?;
        }
    }
    std::fs::write(output, text).with_context(|| format!("写入 {} 失败", output.display()))?;

    Ok(ConvertReport {
        dependencies: parsed.dependencies.len(),
        skipped: parsed.skipped,
        output: output.to_path_buf(),
        warnings: parsed.warnings,
    })
}

fn project_name(output: &Path) -> String {
    output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().to_string())
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .and_then(|d| d.file_name().map(|n| n.to_string_lossy().to_string()))
        })
        .unwrap_or_else(|| "app".to_string())
}

fn parse_file(path: &Path, acc: &mut Parsed, stack: &mut Vec<PathBuf>) -> Result<()> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("读取 {} 失败", path.display()))?;
    let text = raw.strip_prefix('\u{feff}').unwrap_or(&raw);

    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if stack.contains(&canonical) {
        bail!("requirements 文件循环引用: {}", path.display());
    }
    stack.push(canonical);

    for (lineno, logical) in logical_lines(text) {
        let line = strip_comment(&logical);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('-') {
            handle_option(path, lineno, line, acc, stack)?;
            continue;
        }
        let req_str = strip_inline_options(line);
        Requirement::parse(&req_str).map_err(|e| {
            anyhow::anyhow!(
                "{}:{}: 无法解析依赖 `{}`: {}",
                path.display(),
                lineno,
                req_str,
                e
            )
        })?;
        if !acc.dependencies.iter().any(|d| d == &req_str) {
            acc.dependencies.push(req_str);
        }
    }

    stack.pop();
    Ok(())
}

/// 把以 `\` 结尾的物理行拼成逻辑行，返回 `(起始行号, 内容)`
fn logical_lines(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut start = 0usize;
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim_end();
        if buf.is_empty() {
            start = idx + 1;
        }
        if let Some(stripped) = line.strip_suffix('\\') {
            buf.push_str(stripped);
            buf.push(' ');
            continue;
        }
        buf.push_str(line);
        out.push((start, std::mem::take(&mut buf)));
    }
    if !buf.trim().is_empty() {
        out.push((start, buf));
    }
    out
}

/// 去掉 `#` 注释（行首或空白后的 `#`）
fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return &line[..i];
        }
    }
    line
}

/// 去掉 pip 附加在依赖后的 `--hash=...` 选项
fn strip_inline_options(line: &str) -> String {
    let mut end = line.len();
    if let Some(pos) = line.find(" --hash=") {
        end = pos;
    }
    line[..end].trim().to_string()
}

fn split_option(line: &str) -> (String, Option<String>) {
    if let Some((k, v)) = line.split_once('=') {
        if k.starts_with('-') && !k.contains(char::is_whitespace) {
            let v = v.trim().trim_matches('"').trim_matches('\'').to_string();
            return (k.to_string(), Some(v));
        }
    }
    let mut parts = line.splitn(2, char::is_whitespace);
    let flag = parts.next().unwrap_or("").to_string();
    let value = parts
        .next()
        .map(|s| s.trim().trim_matches('"').trim_matches('\'').to_string())
        .filter(|s| !s.is_empty());
    (flag, value)
}

fn handle_option(
    file: &Path,
    lineno: usize,
    line: &str,
    acc: &mut Parsed,
    stack: &mut Vec<PathBuf>,
) -> Result<()> {
    let (flag, value) = split_option(line);
    match flag.as_str() {
        "-r" | "--requirement" => {
            let Some(v) = value else {
                acc.warn(file, lineno, "`-r` 缺少文件路径，已跳过");
                return Ok(());
            };
            let base = file.parent().unwrap_or_else(|| Path::new("."));
            let inc = base.join(&v);
            parse_file(&inc, acc, stack)?;
        }
        "-i" | "--index-url" => {
            if let Some(v) = value {
                acc.index_url = Some(v);
            } else {
                acc.warn(file, lineno, "`--index-url` 缺少地址，已跳过");
            }
        }
        "--extra-index-url" => {
            if let Some(v) = value {
                if !acc.extra_index_urls.contains(&v) {
                    acc.extra_index_urls.push(v);
                }
            } else {
                acc.warn(file, lineno, "`--extra-index-url` 缺少地址，已跳过");
            }
        }
        "-e" | "--editable" => {
            acc.warn(file, lineno, "暂不支持可编辑安装（-e/--editable），已跳过");
        }
        "-c" | "--constraint" => {
            acc.warn(file, lineno, "暂不支持约束文件（-c/--constraint），已跳过");
        }
        _ => {
            acc.warn(file, lineno, &format!("不支持的选项 `{}`，已跳过", flag));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "love-convert-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn converts_requirements_with_comments_continuations_and_options() {
        let dir = temp_dir("basic");
        let req = dir.join("requirements.txt");
        std::fs::write(
            &req,
            concat!(
                "# 顶部注释\n",
                "flask>=3.0  # 行内注释\n",
                "requests[socks]==2.32.3 ; python_version >= \"3.9\"\n",
                "-i https://mirrors.aliyun.com/pypi/simple\n",
                "--extra-index-url https://download.pytorch.org/whl/cu126\n",
                "torch \\\n",
                "  --hash=sha256:abc \\\n",
                "  --hash=sha256:def\n",
                "flask>=3.0\n",
                "-e .\n",
                "--find-links ./wheels\n",
            ),
        )
        .unwrap();
        let out = dir.join("love.toml");
        let report = convert(&req, &out, false).unwrap();
        assert_eq!(report.dependencies, 3);
        assert_eq!(report.skipped, 2);

        let text = std::fs::read_to_string(&out).unwrap();
        assert!(text.contains("name = \""));
        assert!(text.contains("requires-python = \">=3.9\""));
        assert!(text.contains("flask>=3.0"));
        assert!(text.contains("requests[socks]==2.32.3 ; python_version >= "));
        assert!(text.contains("python_version >= "));
        assert!(text.contains("torch"));
        assert_eq!(text.matches("flask>=3.0").count(), 1, "重复依赖应去重: {text}");
        assert!(text.contains("[tool.love]"));
        assert!(text.contains("https://mirrors.aliyun.com/pypi/simple"));
        assert!(text.contains("https://download.pytorch.org/whl/cu126"));
        assert!(!text.contains("--hash"));

        // 已存在且未指定 --force 时拒绝覆盖
        assert!(convert(&req, &out, false).is_err());
        assert!(convert(&req, &out, true).is_ok());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn resolves_nested_requirement_files_relative_to_parent() {
        let dir = temp_dir("nested");
        let sub = dir.join("req");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("base.txt"), "six==1.17.0\n").unwrap();
        let req = dir.join("requirements.txt");
        std::fs::write(&req, "-r req/base.txt\nrich>=13.7\n").unwrap();
        let out = dir.join("love.toml");
        let report = convert(&req, &out, false).unwrap();
        assert_eq!(report.dependencies, 2);
        let text = std::fs::read_to_string(&out).unwrap();
        assert!(text.contains("six==1.17.0"));
        assert!(text.contains("rich>=13.7"));
        assert!(!text.contains("[tool.love]"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reports_line_number_for_invalid_requirement() {
        let dir = temp_dir("invalid");
        let req = dir.join("requirements.txt");
        std::fs::write(&req, "# ok\nflask\nnot a valid requirement ===\n").unwrap();
        let err = convert(&req, &dir.join("love.toml"), false).unwrap_err();
        let msg = format!("{:#}", err);
        assert!(msg.contains("requirements.txt:3:"), "应带行号: {msg}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn splits_logical_lines_and_comments() {
        let lines = logical_lines("a \\\n b\n# c\n\nd");
        assert_eq!(lines[0], (1, "a   b".to_string()));
        assert_eq!(lines[1], (3, "# c".to_string()));
        assert_eq!(lines[2], (4, String::new()));
        assert_eq!(lines[3], (5, "d".to_string()));
        assert_eq!(strip_comment("flask  # x"), "flask  ");
        assert_eq!(strip_comment("url#frag"), "url#frag");
        assert_eq!(strip_comment("# whole"), "");
    }
}
