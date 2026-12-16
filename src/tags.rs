//! 平台信息与 wheel 兼容标签。
//!
//! 只做「当前机器 + 当前解释器」这一种解析目标（MVP 范围），
//! 不做多平台 universal 解析。

use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Platform {
    /// `windows` / `linux` / `macos`
    pub os: String,
    /// `x86_64` / `aarch64`
    pub arch: String,
}

impl Platform {
    pub fn current() -> Platform {
        let os = if cfg!(target_os = "windows") {
            "windows"
        } else if cfg!(target_os = "macos") {
            "macos"
        } else {
            "linux"
        };
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x86_64",
            "aarch64" => "aarch64",
            other => other,
        };
        Platform {
            os: os.to_string(),
            arch: arch.to_string(),
        }
    }

    pub fn sys_platform(&self) -> &'static str {
        match self.os.as_str() {
            "windows" => "win32",
            "macos" => "darwin",
            _ => "linux",
        }
    }

    pub fn platform_system(&self) -> &'static str {
        match self.os.as_str() {
            "windows" => "Windows",
            "macos" => "Darwin",
            _ => "Linux",
        }
    }

    pub fn os_name(&self) -> &'static str {
        if self.os == "windows" {
            "nt"
        } else {
            "posix"
        }
    }

    pub fn platform_machine(&self) -> String {
        match (self.os.as_str(), self.arch.as_str()) {
            ("windows", "x86_64") => "AMD64".to_string(),
            ("windows", _) => "ARM64".to_string(),
            ("macos", "aarch64") => "arm64".to_string(),
            (_, other) => other.to_string(),
        }
    }

    /// python-build-standalone 的资产三元组
    pub fn triple(&self) -> String {
        match (self.os.as_str(), self.arch.as_str()) {
            ("windows", "x86_64") => "x86_64-pc-windows-msvc".to_string(),
            ("windows", _) => "aarch64-pc-windows-msvc".to_string(),
            ("macos", "aarch64") => "aarch64-apple-darwin".to_string(),
            ("macos", _) => "x86_64-apple-darwin".to_string(),
            (_, "aarch64") => "aarch64-unknown-linux-gnu".to_string(),
            _ => "x86_64-unknown-linux-gnu".to_string(),
        }
    }

    /// wheel 文件名里使用的平台标签
    fn wheel_platforms(&self) -> Vec<String> {
        match (self.os.as_str(), self.arch.as_str()) {
            ("windows", "x86_64") => vec!["win_amd64".to_string()],
            ("windows", _) => vec!["win_arm64".to_string()],
            ("macos", "aarch64") => vec!["macosx_11_0_arm64".to_string()],
            ("macos", _) => vec!["macosx_10_9_x86_64".to_string()],
            (_, "aarch64") => {
                let mut v = Vec::new();
                for minor in (17..=40).rev() {
                    v.push(format!("manylinux_2_{}_aarch64", minor));
                }
                v.push("manylinux2014_aarch64".to_string());
                v.push("linux_aarch64".to_string());
                v
            }
            _ => {
                let mut v = Vec::new();
                for minor in (17..=40).rev() {
                    v.push(format!("manylinux_2_{}_x86_64", minor));
                }
                v.push("manylinux2014_x86_64".to_string());
                v.push("manylinux2010_x86_64".to_string());
                v.push("manylinux1_x86_64".to_string());
                v.push("linux_x86_64".to_string());
                v
            }
        }
    }

    /// 由优到劣排列的兼容标签集合
    pub fn python_tags(&self, py_major: u64, py_minor: u64) -> TagSet {
        let mut ranked: Vec<String> = Vec::new();
        let cp = format!("cp{}{}", py_major, py_minor);

        for plat in self.wheel_platforms() {
            ranked.push(format!("{}-{}-{}", cp, cp, plat));
            // abi3：cp32 起都可用
            for minor in (2..=py_minor).rev() {
                ranked.push(format!("{}-abi3-{}", cp, plat));
                if minor != py_minor {
                    break;
                }
            }
            for minor in (2..=py_minor).rev() {
                ranked.push(format!("cp3{}-abi3-{}", minor, plat));
            }
            ranked.push(format!("{}-none-{}", cp, plat));
            ranked.push(format!("py{}{}-none-{}", py_major, py_minor, plat));
            ranked.push(format!("py{}-none-{}", py_major, plat));
        }

        ranked.push(format!("{}-none-any", cp));
        ranked.push(format!("py{}{}-none-any", py_major, py_minor));
        ranked.push(format!("py{}-none-any", py_major));
        ranked.push("py2.py3-none-any".to_string());
        ranked.push("py3-none-any".to_string());

        TagSet { ranked }
    }
}

#[derive(Debug, Clone)]
pub struct TagSet {
    ranked: Vec<String>,
}

impl TagSet {
    /// 返回兼容程度序号，越小越好；不兼容返回 None
    pub fn rank(&self, python_tag: &str, abi_tag: &str, platform_tag: &str) -> Option<usize> {
        let mut best: Option<usize> = None;
        for py in python_tag.split('.') {
            for abi in abi_tag.split('.') {
                for plat in platform_tag.split('.') {
                    let key = format!("{}-{}-{}", py, abi, plat);
                    if let Some(idx) = self.ranked.iter().position(|t| t == &key) {
                        best = Some(best.map_or(idx, |b: usize| b.min(idx)));
                    }
                }
            }
        }
        best
    }
}

/// 解析 wheel 文件名，返回 (发行名, 版本, python标签, abi标签, 平台标签)
pub fn parse_wheel_filename(filename: &str) -> Option<(String, String, String, String, String)> {
    let stem = filename.strip_suffix(".whl")?;
    let parts: Vec<&str> = stem.split('-').collect();
    if parts.len() < 5 {
        return None;
    }
    let n = parts.len();
    Some((
        parts[0].to_string(),
        parts[1].to_string(),
        parts[n - 3].to_string(),
        parts[n - 2].to_string(),
        parts[n - 1].to_string(),
    ))
}

/// 推导站点包目录（Windows 的 Lib/site-packages 与 POSIX 的 lib/pythonX.Y/site-packages）
pub fn site_dir(prefix: &Path) -> std::path::PathBuf {
    if prefix.join("Lib").is_dir() {
        return prefix.join("Lib").join("site-packages");
    }
    if let Ok(entries) = std::fs::read_dir(prefix.join("lib")) {
        for e in entries.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.starts_with("python3.") {
                return e.path().join("site-packages");
            }
        }
    }
    prefix.join("Lib").join("site-packages")
}

/// 在给定前缀下推导 site-packages 路径（Windows 与 POSIX 两种布局）
pub fn site_packages(prefix: &Path, py_major: u64, py_minor: u64) -> std::path::PathBuf {
    let win = prefix.join("Lib").join("site-packages");
    if cfg!(target_os = "windows") || prefix.join("Lib").is_dir() {
        return win;
    }
    prefix
        .join("lib")
        .join(format!("python{}.{}", py_major, py_minor))
        .join("site-packages")
}

/// 解释器可执行文件路径
pub fn python_exe(prefix: &Path) -> std::path::PathBuf {
    if cfg!(target_os = "windows") || prefix.join("python.exe").exists() {
        prefix.join("python.exe")
    } else {
        prefix.join("bin").join("python3")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wheel_names() {
        let (name, ver, py, abi, plat) =
            parse_wheel_filename("requests-2.32.3-py3-none-any.whl").unwrap();
        assert_eq!(name, "requests");
        assert_eq!(ver, "2.32.3");
        assert_eq!(
            (py.as_str(), abi.as_str(), plat.as_str()),
            ("py3", "none", "any")
        );

        let (_, _, py, abi, plat) =
            parse_wheel_filename("numpy-2.3.2-cp314-cp314-win_amd64.whl").unwrap();
        assert_eq!(
            (py.as_str(), abi.as_str(), plat.as_str()),
            ("cp314", "cp314", "win_amd64")
        );
    }

    #[test]
    fn ranks_platform_wheel_above_pure_python() {
        let p = Platform::current();
        let tags = p.python_tags(3, 14);
        let plat = p.wheel_platforms();
        let native = tags.rank("cp314", "cp314", &plat[0]).unwrap();
        let anyrank = tags.rank("py3", "none", "any").unwrap();
        assert!(native < anyrank);
        assert!(tags.rank("cp27", "cp27m", "win32").is_none() || p.os != "windows");
    }

    #[test]
    fn abi3_is_compatible() {
        let p = Platform::current();
        let tags = p.python_tags(3, 14);
        let plat = p.wheel_platforms();
        assert!(tags.rank("cp39", "abi3", &plat[0]).is_some());
    }
}
