//! `love format`：把 TOML 解析成文档树，再按统一风格写回。
//!
//! 保留全部键值与原有键顺序（`preserve_order`），数组统一多行缩进；
//! 注意：注释与自定义排版（对齐空格等）无法保留。

use anyhow::{bail, Context, Result};
use std::path::Path;

/// 就地格式化一个 TOML 文件，返回文件是否有改动
pub fn format_toml(path: &Path) -> Result<bool> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext != "toml" {
        bail!("只支持 .toml 文件: {}", path.display());
    }

    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("读取文件失败: {}", path.display()))?;
    // UTF-8 BOM 会让解析器报错，先剥掉
    let text = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let value: toml::Value =
        toml::from_str(text).with_context(|| format!("TOML 解析失败: {}", path.display()))?;

    let mut formatted = toml::to_string_pretty(&value).context("TOML 序列化失败")?;
    if !formatted.ends_with('\n') {
        formatted.push('\n');
    }

    if formatted == text {
        return Ok(false);
    }
    std::fs::write(path, formatted).with_context(|| format!("写回文件失败: {}", path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    #[test]
    fn normalizes_layout_and_keeps_order() {
        let messy = "[project]\nname   =    \"demo\"\nrequires-python=\">=3.14\"\ndependencies=[ \"rich\", \"pygments\" ]\n";
        let value: toml::Value = toml::from_str(messy).unwrap();
        let out = toml::to_string_pretty(&value).unwrap();
        assert!(out.contains("name = \"demo\""), "应规范等号两侧空格: {out}");
        assert!(out.contains("\"rich\""), "应保留数组项: {out}");
        let name_pos = out.find("name").unwrap();
        let req_pos = out.find("requires-python").unwrap();
        assert!(name_pos < req_pos, "应保持原有键顺序: {out}");
    }
}
