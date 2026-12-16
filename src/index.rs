//! PyPI Simple 索引（PEP 691 JSON）与 PEP 658 元数据获取。
//!
//! 关键点：解析阶段**只取 `.metadata` 旁挂文件**，不下载 wheel 本体。
//! 这是能让解析跑得动的核心机制。

use anyhow::{anyhow, Context, Result};
use serde_json::Value;

use crate::http::Client;
use crate::pep508::normalize_name;

pub const SIMPLE_ACCEPT: &str =
    "application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html;q=0.5, text/html;q=0.4";

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub filename: String,
    pub url: String,
    pub sha256: Option<String>,
    pub requires_python: Option<String>,
    pub yanked: bool,
    pub metadata_available: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Metadata {
    pub requires_dist: Vec<String>,
    pub requires_python: Option<String>,
}

pub struct IndexClient<'a> {
    http: &'a Client,
    base: String,
    /// 主索引：包不存在要报错；额外索引（如 PyTorch 源）：404 时返回空列表
    required: bool,
}

impl<'a> IndexClient<'a> {
    pub fn with_base(http: &'a Client, base: String, required: bool) -> IndexClient<'a> {
        IndexClient {
            http,
            base,
            required,
        }
    }

    fn project_url(&self, name: &str) -> String {
        format!(
            "{}/{}/",
            self.base.trim_end_matches('/'),
            normalize_name(name)
        )
    }

    /// 列出某项目的全部发布文件
    pub fn files(&self, name: &str) -> Result<Vec<FileEntry>> {
        let url = self.project_url(name);
        let body = match self.http.get_text(&url, SIMPLE_ACCEPT) {
            Ok(b) => b,
            Err(e) => {
                // 额外索引上包不存在是常态：PyPI 返回 404，PyTorch 源返回 403
                let msg = format!("{:#}", e);
                if !self.required && (msg.contains("404") || msg.contains("403")) {
                    return Ok(Vec::new());
                }
                return Err(e).with_context(|| format!("获取项目索引失败: {}", name));
            }
        };
        let trimmed = body.trim_start();
        if trimmed.starts_with('{') {
            parse_json_index(trimmed, &url)
        } else {
            parse_html_index(trimmed, &url)
        }
    }

    /// 取某个发布的 METADATA（PEP 658）
    pub fn metadata(&self, entry: &FileEntry) -> Result<Metadata> {
        if entry.metadata_available {
            let meta_url = format!("{}.metadata", entry.url);
            match self.http.get_text(&meta_url, "text/plain, */*") {
                Ok(body) => return Ok(parse_metadata(&body)),
                Err(e) => {
                    // 索引声明有元数据但取不到时，退化为下载 wheel 读取 dist-info
                    eprintln!("  ! 元数据获取失败，回退到 wheel 内 METADATA: {}", e);
                }
            }
        }
        let tmp = crate::util::love_home()?
            .join("cache")
            .join("meta")
            .join(&entry.filename);
        self.http
            .download(&entry.url, &tmp, entry.sha256.as_deref(), None)?;
        read_metadata_from_wheel(&tmp)
    }
}

fn parse_json_index(body: &str, base_url: &str) -> Result<Vec<FileEntry>> {
    let v: Value = serde_json::from_str(body)
        .with_context(|| format!("解析 Simple JSON 失败: {}", base_url))?;
    let mut out = Vec::new();
    let Some(files) = v.get("files").and_then(|f| f.as_array()) else {
        return Ok(out);
    };
    for f in files {
        let Some(filename) = f.get("filename").and_then(|x| x.as_str()) else {
            continue;
        };
        let url = f
            .get("url")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string();
        let sha256 = f
            .get("hashes")
            .and_then(|h| h.get("sha256"))
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        let requires_python = f
            .get("requires-python")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        let yanked = f
            .get("yanked")
            .map(|y| !y.is_null() && y != &Value::Bool(false))
            .unwrap_or(false);
        let metadata_available = f
            .get("dist-info-metadata")
            .or_else(|| f.get("data-dist-info-metadata"))
            .map(|m| !m.is_null() && m != &Value::Bool(false))
            .unwrap_or(false);
        out.push(FileEntry {
            filename: filename.to_string(),
            url,
            sha256,
            requires_python,
            yanked,
            metadata_available,
        });
    }
    Ok(out)
}

/// 极简 HTML 索引解析，覆盖非 PEP 691 的老索引
fn parse_html_index(body: &str, base_url: &str) -> Result<Vec<FileEntry>> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(pos) = rest.find("<a ") {
        rest = &rest[pos..];
        let end = match rest.find('>') {
            Some(e) => e,
            None => break,
        };
        let tag = &rest[..end];
        rest = &rest[end..];
        let Some(href) = attr(tag, "href") else {
            continue;
        };
        let filename = href
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .split('#')
            .next()
            .unwrap_or_default()
            .to_string();
        // PyTorch 等索引的文件名带 URL 编码（如 torch-2.15.0%2Bcu126），解码还原
        let filename = percent_decode(&filename);
        if !filename.ends_with(".whl") && !filename.ends_with(".tar.gz") {
            continue;
        }
        let url = if href.starts_with("http") {
            href.clone()
        } else {
            format!(
                "{}/{}",
                base_url.trim_end_matches('/'),
                href.trim_start_matches("./")
            )
        };
        // URL 里的 #sha256 片段只用于取哈希，请求/拼 .metadata 时必须去掉
        let url = url.split('#').next().unwrap_or(&url).to_string();
        let requires_python = attr(tag, "data-requires-python").map(|s| html_unescape(&s));
        let metadata_available = tag.contains("data-dist-info-metadata")
            && !tag.contains("data-dist-info-metadata=\"false\"");
        let sha256 = href
            .split('#')
            .nth(1)
            .and_then(|frag| frag.strip_prefix("sha256="))
            .map(|s| s.to_string());
        out.push(FileEntry {
            filename,
            url,
            sha256,
            requires_python,
            yanked: tag.contains("data-yanked"),
            metadata_available,
        });
    }
    if out.is_empty() {
        return Err(anyhow!("索引页没有解析出任何文件: {}", base_url));
    }
    Ok(out)
}

/// 解码 URL 百分号编码（%2B → + 等），非法序列原样保留
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let pat = format!("{}=\"", name);
    let idx = tag.find(&pat)? + pat.len();
    let rest = &tag[idx..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn html_unescape(s: &str) -> String {
    s.replace("&gt;", ">")
        .replace("&lt;", "<")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

pub fn parse_metadata(body: &str) -> Metadata {
    let mut meta = Metadata::default();
    for line in body.lines() {
        if line.trim().is_empty() {
            break;
        }
        if let Some(v) = line.strip_prefix("Requires-Dist:") {
            meta.requires_dist.push(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("Requires-Python:") {
            meta.requires_python = Some(v.trim().to_string());
        }
    }
    meta
}

fn read_metadata_from_wheel(path: &std::path::Path) -> Result<Metadata> {
    let file = std::fs::File::open(path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name().to_string();
        if name.ends_with(".dist-info/METADATA") {
            let mut buf = String::new();
            use std::io::Read;
            entry.read_to_string(&mut buf)?;
            return Ok(parse_metadata(&buf));
        }
    }
    Err(anyhow!("wheel 内未找到 METADATA: {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_pytorch_style_filenames() {
        assert_eq!(
            percent_decode("torch-2.15.0%2Bcu126-cp314-win_amd64.whl"),
            "torch-2.15.0+cu126-cp314-win_amd64.whl"
        );
        assert_eq!(
            percent_decode("rich-13.9.4-py3-none-any.whl"),
            "rich-13.9.4-py3-none-any.whl"
        );
        assert_eq!(percent_decode("bad%zz"), "bad%zz");
    }

    #[test]
    fn parses_metadata_headers() {
        let body = "Metadata-Version: 2.1\nName: requests\nRequires-Python: >=3.8\nRequires-Dist: certifi>=2017.4.17\nRequires-Dist: charset_normalizer<4,>=2 ; python_version >= \"3.9\"\n\n描述正文\n";
        let m = parse_metadata(body);
        assert_eq!(m.requires_python.as_deref(), Some(">=3.8"));
        assert_eq!(m.requires_dist.len(), 2);
    }

    #[test]
    fn parses_json_index_shape() {
        let body = r#"{"files":[
            {"filename":"rich-13.9.4-py3-none-any.whl","url":"https://f/rich-13.9.4-py3-none-any.whl","hashes":{"sha256":"abc"},"requires-python":">=3.8","yanked":false,"dist-info-metadata":{"sha256":"def"}}
        ]}"#;
        let files = parse_json_index(body, "https://pypi.org/simple/rich/").unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].sha256.as_deref(), Some("abc"));
        assert!(files[0].metadata_available);
    }
}
