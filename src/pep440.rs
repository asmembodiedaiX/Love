//! PEP 440 版本与版本约束。
//!
//! 只实现包管理真正需要的子集：版本排序、`==`/`>=`/`~=` 等约束匹配、
//! 预发布处理。刻意不做到 100% 规范（本地版本号只做基本的数字/字符串比较）。

use std::cmp::Ordering;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PreKind {
    Alpha,
    Beta,
    Rc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub epoch: u64,
    pub release: Vec<u64>,
    pub pre: Option<(PreKind, u64)>,
    pub post: Option<u64>,
    pub dev: Option<u64>,
    pub local: Option<String>,
    /// 原始字符串，用于 `===` 与报错展示
    pub raw: String,
}

impl Version {
    pub fn parse(input: &str) -> Result<Version, String> {
        let raw = input.trim().to_string();
        if raw.is_empty() {
            return Err("空版本号".into());
        }
        let mut s = raw.as_str();

        // epoch: N!
        let mut epoch = 0u64;
        if let Some(pos) = s.find('!') {
            epoch = s[..pos]
                .parse()
                .map_err(|_| format!("非法的 epoch: {}", &s[..pos]))?;
            s = &s[pos + 1..];
        }

        // local: +abc.1
        let mut local = None;
        if let Some(pos) = s.find('+') {
            local = Some(s[pos + 1..].to_ascii_lowercase());
            s = &s[..pos];
        }

        let lower = s.to_ascii_lowercase();
        let bytes = lower.as_bytes();
        let mut i = 0usize;

        // release 段
        let mut release: Vec<u64> = Vec::new();
        loop {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if start == i {
                return Err(format!("版本号缺少数字段: {}", raw));
            }
            release.push(
                lower[start..i]
                    .parse()
                    .map_err(|_| format!("版本号数字溢出: {}", raw))?,
            );
            if i < bytes.len()
                && bytes[i] == b'.'
                && i + 1 < bytes.len()
                && bytes[i + 1].is_ascii_digit()
            {
                i += 1;
            } else {
                break;
            }
        }

        let mut pre = None;
        let mut post = None;
        let mut dev = None;
        let rest = &lower[i..];

        // 依次处理 pre / post / dev，顺序上允许任意排列
        let mut cursor = 0usize;
        while cursor < rest.len() {
            let tail = &rest[cursor..];
            if tail.starts_with('.') {
                cursor += 1;
                continue;
            }
            if tail.starts_with('-') || tail.starts_with('_') {
                cursor += 1;
                continue;
            }
            if tail.starts_with("post") || tail.starts_with("rev") || tail.starts_with("r") {
                if tail.starts_with("post") {
                    cursor += 4;
                } else if tail.starts_with("rev") {
                    cursor += 3;
                } else {
                    cursor += 1;
                }
                // 允许关键字与数字之间有 . - _ 分隔符，如 `1.0.post.1`
                cursor += skip_separator(&rest[cursor..]);
                let (num, used) = take_number(&rest[cursor..]);
                post = Some(num.unwrap_or(0));
                cursor += used;
                continue;
            }
            if tail.starts_with("dev") {
                cursor += 3;
                cursor += skip_separator(&rest[cursor..]);
                let (num, used) = take_number(&rest[cursor..]);
                dev = Some(num.unwrap_or(0));
                cursor += used;
                continue;
            }
            let mut matched = false;
            for (k, kind) in [
                ("alpha", PreKind::Alpha),
                ("beta", PreKind::Beta),
                ("preview", PreKind::Rc),
                ("pre", PreKind::Rc),
                ("rc", PreKind::Rc),
                ("a", PreKind::Alpha),
                ("b", PreKind::Beta),
                ("c", PreKind::Rc),
            ] {
                if tail.starts_with(k) {
                    cursor += k.len();
                    // 允许关键字与数字之间有 . - _ 分隔符，如 `2.0a.0`
                    cursor += skip_separator(&rest[cursor..]);
                    let (num, used) = take_number(&rest[cursor..]);
                    pre = Some((kind, num.unwrap_or(0)));
                    cursor += used;
                    matched = true;
                    break;
                }
            }
            if !matched {
                return Err(format!("无法解析版本号尾部: {} ({})", raw, tail));
            }
        }

        Ok(Version {
            epoch,
            release,
            pre,
            post,
            dev,
            local,
            raw,
        })
    }

    pub fn is_prerelease(&self) -> bool {
        self.pre.is_some() || self.dev.is_some()
    }

    /// 主版本号，用于 wheel 标签（cp314 之类）
    pub fn major(&self) -> u64 {
        self.release.first().copied().unwrap_or(0)
    }

    pub fn minor(&self) -> u64 {
        self.release.get(1).copied().unwrap_or(0)
    }
}

fn skip_separator(s: &str) -> usize {
    match s.as_bytes().first() {
        Some(b'.') | Some(b'-') | Some(b'_') => 1,
        _ => 0,
    }
}

fn take_number(s: &str) -> (Option<u64>, usize) {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        (None, 0)
    } else {
        (s[..i].parse().ok(), i)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.raw)
    }
}

/// 比较用的中间态：负无穷 / 具体值 / 正无穷
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    NegInf,
    Pre(PreKind, u64),
    Num(u64),
    PosInf,
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        if let ord @ (Ordering::Less | Ordering::Greater) = self.epoch.cmp(&other.epoch) {
            return ord;
        }

        let max_len = self.release.len().max(other.release.len());
        for i in 0..max_len {
            let a = self.release.get(i).copied().unwrap_or(0);
            let b = other.release.get(i).copied().unwrap_or(0);
            match a.cmp(&b) {
                Ordering::Equal => {}
                ord => return ord,
            }
        }

        // 纯 dev 版本要排在所有 pre 之前：1.0.dev1 < 1.0a1
        let self_pre = match (self.pre, self.post, self.dev) {
            (None, None, Some(_)) => Key::NegInf,
            (Some((k, n)), _, _) => Key::Pre(k, n),
            _ => Key::PosInf,
        };
        let other_pre = match (other.pre, other.post, other.dev) {
            (None, None, Some(_)) => Key::NegInf,
            (Some((k, n)), _, _) => Key::Pre(k, n),
            _ => Key::PosInf,
        };
        match self_pre.cmp(&other_pre) {
            Ordering::Equal => {}
            ord => return ord,
        }

        let self_post = self.post.map(Key::Num).unwrap_or(Key::NegInf);
        let other_post = other.post.map(Key::Num).unwrap_or(Key::NegInf);
        match self_post.cmp(&other_post) {
            Ordering::Equal => {}
            ord => return ord,
        }

        let self_dev = self.dev.map(Key::Num).unwrap_or(Key::PosInf);
        let other_dev = other.dev.map(Key::Num).unwrap_or(Key::PosInf);
        match self_dev.cmp(&other_dev) {
            Ordering::Equal => {}
            ord => return ord,
        }

        cmp_local(self.local.as_deref(), other.local.as_deref())
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn cmp_local(a: Option<&str>, b: Option<&str>) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(a), Some(b)) => {
            let pa: Vec<&str> = a.split('.').collect();
            let pb: Vec<&str> = b.split('.').collect();
            for i in 0..pa.len().max(pb.len()) {
                match (pa.get(i), pb.get(i)) {
                    (Some(x), Some(y)) => {
                        let nx = x.parse::<u64>();
                        let ny = y.parse::<u64>();
                        let ord = match (nx, ny) {
                            (Ok(x), Ok(y)) => x.cmp(&y),
                            (Ok(_), Err(_)) => Ordering::Greater,
                            (Err(_), Ok(_)) => Ordering::Less,
                            (Err(_), Err(_)) => x.cmp(y),
                        };
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    (Some(_), None) => return Ordering::Greater,
                    (None, Some(_)) => return Ordering::Less,
                    (None, None) => break,
                }
            }
            Ordering::Equal
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Eq,
    NotEq,
    Lt,
    Le,
    Gt,
    Ge,
    Compatible,
    ArbitraryEq,
}

#[derive(Debug, Clone)]
pub struct Specifier {
    pub op: Op,
    pub version: String,
    pub wildcard: bool,
}

impl Specifier {
    fn parse(input: &str) -> Result<Specifier, String> {
        let s = input.trim();
        let (op, rest) = if let Some(r) = s.strip_prefix("===") {
            (Op::ArbitraryEq, r)
        } else if let Some(r) = s.strip_prefix("==") {
            (Op::Eq, r)
        } else if let Some(r) = s.strip_prefix("!=") {
            (Op::NotEq, r)
        } else if let Some(r) = s.strip_prefix("<=") {
            (Op::Le, r)
        } else if let Some(r) = s.strip_prefix(">=") {
            (Op::Ge, r)
        } else if let Some(r) = s.strip_prefix("~=") {
            (Op::Compatible, r)
        } else if let Some(r) = s.strip_prefix('<') {
            (Op::Lt, r)
        } else if let Some(r) = s.strip_prefix('>') {
            (Op::Gt, r)
        } else {
            return Err(format!("无法识别的版本约束: {}", input));
        };
        let rest = rest.trim();
        if rest.is_empty() {
            return Err(format!("版本约束缺少版本号: {}", input));
        }
        let wildcard = rest.ends_with(".*");
        let version = if wildcard {
            rest[..rest.len() - 2].to_string()
        } else {
            rest.to_string()
        };
        // 提前校验，避免错误延后到求解阶段
        Version::parse(&version)?;
        Ok(Specifier {
            op,
            version,
            wildcard,
        })
    }

    pub fn matches(&self, v: &Version) -> bool {
        if self.op == Op::ArbitraryEq {
            return v.raw.eq_ignore_ascii_case(&self.version);
        }
        let spec = match Version::parse(&self.version) {
            Ok(s) => s,
            Err(_) => return false,
        };
        match self.op {
            Op::Eq => {
                if self.wildcard {
                    prefix_match(&spec, v)
                } else if spec.local.is_some() {
                    v == &spec
                } else {
                    strip_local(v).cmp(&strip_local(&spec)) == Ordering::Equal
                }
            }
            Op::NotEq => {
                if self.wildcard {
                    !prefix_match(&spec, v)
                } else {
                    strip_local(v).cmp(&strip_local(&spec)) != Ordering::Equal
                }
            }
            Op::Lt => strip_local(v) < strip_local(&spec),
            Op::Le => strip_local(v) <= strip_local(&spec),
            Op::Gt => strip_local(v) > strip_local(&spec),
            Op::Ge => strip_local(v) >= strip_local(&spec),
            Op::Compatible => {
                // ~=1.4.5 等价于 >=1.4.5, ==1.4.*
                let mut upper = spec.clone();
                if upper.release.len() < 2 {
                    return false;
                }
                upper.release.pop();
                upper.pre = None;
                upper.post = None;
                upper.dev = None;
                v >= &spec && prefix_match(&upper, v)
            }
            Op::ArbitraryEq => unreachable!(),
        }
    }

    pub fn mentions_prerelease(&self) -> bool {
        Version::parse(&self.version)
            .map(|v| v.is_prerelease())
            .unwrap_or(false)
    }
}

fn strip_local(v: &Version) -> Version {
    let mut c = v.clone();
    c.local = None;
    c
}

fn prefix_match(spec: &Version, v: &Version) -> bool {
    if spec.epoch != v.epoch {
        return false;
    }
    for (i, n) in spec.release.iter().enumerate() {
        if v.release.get(i).copied().unwrap_or(0) != *n {
            return false;
        }
    }
    true
}

#[derive(Debug, Clone, Default)]
pub struct SpecifierSet {
    pub specs: Vec<Specifier>,
}

impl SpecifierSet {
    pub fn parse(input: &str) -> Result<SpecifierSet, String> {
        let mut specs = Vec::new();
        for part in split_top_level(input, ',') {
            let p = part.trim();
            if p.is_empty() {
                continue;
            }
            specs.push(Specifier::parse(p)?);
        }
        Ok(SpecifierSet { specs })
    }

    pub fn allows_prerelease(&self) -> bool {
        self.specs.iter().any(|s| s.mentions_prerelease())
    }

    pub fn matches(&self, v: &Version) -> bool {
        if v.is_prerelease() && !self.allows_prerelease() {
            return false;
        }
        self.specs.iter().all(|s| s.matches(v))
    }
}

pub fn split_top_level(input: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut cur = String::new();
    for ch in input.chars() {
        match quote {
            Some(q) => {
                cur.push(ch);
                if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    cur.push(ch);
                }
                '(' | '[' => {
                    depth += 1;
                    cur.push(ch);
                }
                ')' | ']' => {
                    depth -= 1;
                    cur.push(ch);
                }
                c if c == sep && depth == 0 => {
                    out.push(std::mem::take(&mut cur));
                }
                _ => cur.push(ch),
            },
        }
    }
    out.push(cur);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn local_version_ranks_higher() {
        // PyTorch CUDA 版（2.15.0+cu126）应优先于 PyPI 的 2.15.0
        assert!(v("2.15.0+cu126") > v("2.15.0"));
        assert!(v("2.15.0+cu126") < v("2.15.1"));
        let spec = SpecifierSet::parse(">=2.15.0").unwrap();
        assert!(spec.matches(&v("2.15.0+cu126")));
    }

    #[test]
    fn orders_like_pep440() {
        let ordered = [
            "1.0.dev1",
            "1.0a1",
            "1.0a2",
            "1.0b1",
            "1.0rc1",
            "1.0",
            "1.0.post1",
            "1.1",
            "2!1.0",
        ];
        for w in ordered.windows(2) {
            assert!(v(w[0]) < v(w[1]), "{} 应小于 {}", w[0], w[1]);
        }
    }

    #[test]
    fn pads_release_segments() {
        assert_eq!(v("1.0").cmp(&v("1.0.0")), Ordering::Equal);
        assert!(v("1.0.1") > v("1.0"));
        assert!(v("1.10") > v("1.9"));
    }

    #[test]
    fn matches_specifiers() {
        assert!(SpecifierSet::parse(">=1.4.5").unwrap().matches(&v("2.0")));
        assert!(SpecifierSet::parse("~=1.4.5").unwrap().matches(&v("1.4.9")));
        assert!(!SpecifierSet::parse("~=1.4.5").unwrap().matches(&v("1.5.0")));
        assert!(SpecifierSet::parse("==1.2.*").unwrap().matches(&v("1.2.7")));
        assert!(!SpecifierSet::parse("==1.2.*").unwrap().matches(&v("1.3.0")));
        assert!(SpecifierSet::parse("!=1.2.7").unwrap().matches(&v("1.2.8")));
    }

    #[test]
    fn accepts_separator_between_prerelease_keyword_and_number() {
        assert_eq!(v("2.0a.0").cmp(&v("2.0a0")), Ordering::Equal);
        assert_eq!(v("1.0.rc.1").cmp(&v("1.0rc1")), Ordering::Equal);
        assert_eq!(v("1.0.post.1").cmp(&v("1.0.post1")), Ordering::Equal);
        let spec = SpecifierSet::parse("<2.0a.0,>=1.37.4").unwrap();
        assert!(spec.matches(&v("1.37.4")));
        assert!(!spec.matches(&v("2.0")));
    }

    #[test]
    fn excludes_prerelease_by_default() {
        let spec = SpecifierSet::parse(">=1.0").unwrap();
        assert!(!spec.matches(&v("2.0b1")));
        let spec = SpecifierSet::parse(">=2.0b1").unwrap();
        assert!(spec.matches(&v("2.0b2")));
    }
}
