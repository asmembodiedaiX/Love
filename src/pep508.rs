//! PEP 508 依赖声明与环境标记（marker）求值。
//!
//! 支持 `name[extra] >=1.0,<2 ; sys_platform == "win32"` 这类常见写法，
//! 以及 marker 的 and / or / not / in / 括号组合。

use crate::pep440::{SpecifierSet, Version};
use std::collections::BTreeMap;

/// 把包名规范化为 PEP 503 形式（小写，连续的 -_. 折叠为单个 -）
pub fn normalize_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut last_sep = false;
    for ch in name.chars() {
        if ch == '-' || ch == '_' || ch == '.' {
            if !last_sep {
                out.push('-');
                last_sep = true;
            }
        } else {
            out.push(ch.to_ascii_lowercase());
            last_sep = false;
        }
    }
    out.trim_matches('-').to_string()
}

#[derive(Debug, Clone)]
pub struct Requirement {
    pub name: String,
    pub extras: Vec<String>,
    pub specifiers: SpecifierSet,
    pub marker: Option<Marker>,
    pub url: Option<String>,
}

impl Requirement {
    pub fn parse(input: &str) -> Result<Requirement, String> {
        let raw = input.trim().to_string();
        if raw.is_empty() {
            return Err("空的依赖声明".into());
        }
        let (head, marker_src) = split_marker(&raw)?;
        let head = head.trim();

        // `name @ url` 形式：MVP 只记录不使用
        let (head, url) = match head.find('@') {
            Some(pos) => (
                head[..pos].trim().to_string(),
                Some(head[pos + 1..].trim().to_string()),
            ),
            None => (head.to_string(), None),
        };

        let mut chars = head.char_indices();
        let mut name_end = head.len();
        for (idx, ch) in chars.by_ref() {
            if ch == '['
                || ch == '('
                || ch == '<'
                || ch == '>'
                || ch == '='
                || ch == '!'
                || ch == '~'
                || ch == ' '
            {
                name_end = idx;
                break;
            }
        }
        let name = head[..name_end].trim().to_string();
        if name.is_empty() {
            return Err(format!("依赖缺少包名: {}", raw));
        }

        let mut rest = head[name_end..].trim().to_string();
        let mut extras = Vec::new();
        if rest.starts_with('[') {
            let close = rest
                .find(']')
                .ok_or_else(|| format!("extras 未闭合: {}", raw))?;
            for e in rest[1..close].split(',') {
                let e = e.trim();
                if !e.is_empty() {
                    extras.push(normalize_name(e));
                }
            }
            rest = rest[close + 1..].trim().to_string();
        }

        // 去掉可选的外层括号
        let spec_src = if rest.is_empty() {
            String::new()
        } else if rest.starts_with('(') && rest.ends_with(')') {
            rest[1..rest.len() - 1].to_string()
        } else {
            rest
        };
        let specifiers = SpecifierSet::parse(&spec_src)?;

        let marker = match marker_src {
            Some(m) if !m.trim().is_empty() => Some(Marker::parse(&m)?),
            _ => None,
        };

        Ok(Requirement {
            name,
            extras,
            specifiers,
            marker,
            url,
        })
    }

    pub fn key(&self) -> String {
        normalize_name(&self.name)
    }
}

fn split_marker(input: &str) -> Result<(String, Option<String>), String> {
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for (idx, ch) in input.char_indices() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                '\'' | '"' => quote = Some(ch),
                '(' | '[' => depth += 1,
                ')' | ']' => depth -= 1,
                ';' if depth == 0 => {
                    return Ok((input[..idx].to_string(), Some(input[idx + 1..].to_string())))
                }
                _ => {}
            },
        }
    }
    if quote.is_some() {
        return Err(format!("引号未闭合: {}", input));
    }
    Ok((input.to_string(), None))
}

#[derive(Debug, Clone)]
pub enum Marker {
    And(Box<Marker>, Box<Marker>),
    Or(Box<Marker>, Box<Marker>),
    Not(Box<Marker>),
    Compare(String, CmpOp, String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    NotEq,
    Lt,
    Le,
    Gt,
    Ge,
    Compatible,
    In,
    NotIn,
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Ident(String),
    Str(String),
    Op(CmpOp),
    LParen,
    RParen,
}

fn lex_marker(src: &str) -> Result<Vec<Token>, String> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '(' {
            tokens.push(Token::LParen);
            i += 1;
            continue;
        }
        if c == ')' {
            tokens.push(Token::RParen);
            i += 1;
            continue;
        }
        if c == '\'' || c == '"' {
            let quote = c;
            i += 1;
            let mut buf = String::new();
            while i < chars.len() && chars[i] != quote {
                buf.push(chars[i]);
                i += 1;
            }
            if i >= chars.len() {
                return Err(format!("marker 中的字符串未闭合: {}", src));
            }
            i += 1;
            tokens.push(Token::Str(buf));
            continue;
        }
        // 双字符运算符
        let two: String = chars[i..(i + 2).min(chars.len())].iter().collect();
        let two_op = match two.as_str() {
            "==" => Some(CmpOp::Eq),
            "!=" => Some(CmpOp::NotEq),
            "<=" => Some(CmpOp::Le),
            ">=" => Some(CmpOp::Ge),
            "~=" => Some(CmpOp::Compatible),
            _ => None,
        };
        if let Some(op) = two_op {
            tokens.push(Token::Op(op));
            i += 2;
            continue;
        }
        if c == '<' {
            tokens.push(Token::Op(CmpOp::Lt));
            i += 1;
            continue;
        }
        if c == '>' {
            tokens.push(Token::Op(CmpOp::Gt));
            i += 1;
            continue;
        }
        // 标识符（含 `not in` 的两段式需要后处理）
        let mut buf = String::new();
        while i < chars.len()
            && !chars[i].is_whitespace()
            && !matches!(
                chars[i],
                '(' | ')' | '<' | '>' | '=' | '!' | '~' | '\'' | '"'
            )
        {
            buf.push(chars[i]);
            i += 1;
        }
        if buf.is_empty() {
            return Err(format!("marker 中存在无法识别的字符 '{}': {}", c, src));
        }
        tokens.push(Token::Ident(buf));
    }
    Ok(tokens)
}

struct MarkerParser {
    tokens: Vec<Token>,
    pos: usize,
    src: String,
}

impl MarkerParser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        let t = self.tokens.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn parse_or(&mut self) -> Result<Marker, String> {
        let mut left = self.parse_and()?;
        while let Some(Token::Ident(kw)) = self.peek() {
            if !kw.eq_ignore_ascii_case("or") {
                break;
            }
            self.next();
            let right = self.parse_and()?;
            left = Marker::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Marker, String> {
        let mut left = self.parse_term()?;
        while let Some(Token::Ident(kw)) = self.peek() {
            if !kw.eq_ignore_ascii_case("and") {
                break;
            }
            self.next();
            let right = self.parse_term()?;
            left = Marker::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_term(&mut self) -> Result<Marker, String> {
        match self.peek() {
            Some(Token::Ident(kw)) if kw.eq_ignore_ascii_case("not") => {
                self.next();
                Ok(Marker::Not(Box::new(self.parse_term()?)))
            }
            Some(Token::LParen) => {
                self.next();
                let inner = self.parse_or()?;
                match self.next() {
                    Some(Token::RParen) => Ok(inner),
                    _ => Err(format!("marker 缺失右括号: {}", self.src)),
                }
            }
            _ => self.parse_comparison(),
        }
    }

    fn parse_value(&mut self) -> Result<String, String> {
        match self.next() {
            Some(Token::Str(s)) => Ok(s),
            Some(Token::Ident(s)) => Ok(s),
            other => Err(format!(
                "marker 期望一个值，实际为 {:?}: {}",
                other, self.src
            )),
        }
    }

    fn parse_comparison(&mut self) -> Result<Marker, String> {
        let lhs = self.parse_value()?;
        // `in` / `not in`
        let op = match self.next() {
            Some(Token::Op(op)) => op,
            Some(Token::Ident(kw)) if kw.eq_ignore_ascii_case("in") => CmpOp::In,
            Some(Token::Ident(kw)) if kw.eq_ignore_ascii_case("not") => match self.next() {
                Some(Token::Ident(kw2)) if kw2.eq_ignore_ascii_case("in") => CmpOp::NotIn,
                _ => return Err(format!("marker 中 `not` 后应为 in: {}", self.src)),
            },
            other => {
                return Err(format!(
                    "marker 期望比较运算符，实际为 {:?}: {}",
                    other, self.src
                ))
            }
        };
        let rhs = self.parse_value()?;
        Ok(Marker::Compare(lhs, op, rhs))
    }
}

impl Marker {
    pub fn parse(src: &str) -> Result<Marker, String> {
        let tokens = lex_marker(src)?;
        if tokens.is_empty() {
            return Err(format!("空的 marker: {}", src));
        }
        let mut p = MarkerParser {
            tokens,
            pos: 0,
            src: src.to_string(),
        };
        let m = p.parse_or()?;
        if p.pos != p.tokens.len() {
            return Err(format!("marker 存在多余内容: {}", src));
        }
        Ok(m)
    }

    pub fn evaluate(&self, env: &MarkerEnv) -> bool {
        match self {
            Marker::And(a, b) => a.evaluate(env) && b.evaluate(env),
            Marker::Or(a, b) => a.evaluate(env) || b.evaluate(env),
            Marker::Not(a) => !a.evaluate(env),
            Marker::Compare(lhs, op, rhs) => {
                let l = env.resolve(lhs);
                let r = env.resolve(rhs);
                match op {
                    CmpOp::In => r.contains(&l),
                    CmpOp::NotIn => !r.contains(&l),
                    CmpOp::Eq => values_equal(&l, &r),
                    CmpOp::NotEq => !values_equal(&l, &r),
                    CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge | CmpOp::Compatible => {
                        let (Ok(lv), Ok(rv)) = (Version::parse(&l), Version::parse(&r)) else {
                            return false;
                        };
                        match op {
                            CmpOp::Lt => lv < rv,
                            CmpOp::Le => lv <= rv,
                            CmpOp::Gt => lv > rv,
                            CmpOp::Ge => lv >= rv,
                            CmpOp::Compatible => {
                                let spec = format!("~={}", r);
                                SpecifierSet::parse(&spec)
                                    .map(|s| s.matches(&lv))
                                    .unwrap_or(false)
                            }
                            _ => unreachable!(),
                        }
                    }
                }
            }
        }
    }
}

fn values_equal(l: &str, r: &str) -> bool {
    if let (Ok(lv), Ok(rv)) = (Version::parse(l), Version::parse(r)) {
        if !lv.release.is_empty() && !rv.release.is_empty() {
            return lv == rv;
        }
    }
    l.eq_ignore_ascii_case(r)
}

/// marker 求值环境：既包含当前解释器信息，也包含当前被处理的 extra
#[derive(Debug, Clone, Default)]
pub struct MarkerEnv {
    pub vars: BTreeMap<String, String>,
    pub extras: Vec<String>,
}

impl MarkerEnv {
    pub fn new(overrides: BTreeMap<String, String>) -> MarkerEnv {
        MarkerEnv {
            vars: overrides,
            extras: Vec::new(),
        }
    }

    pub fn with_extras(&self, extras: &[String]) -> MarkerEnv {
        MarkerEnv {
            vars: self.vars.clone(),
            extras: extras.to_vec(),
        }
    }

    fn resolve(&self, name: &str) -> String {
        let key = name.to_ascii_lowercase();
        // 未被求值环境覆盖的字面量（例如 'win32'）原样返回
        match key.as_str() {
            "extra" => self.extras.join(","),
            _ => self
                .vars
                .get(&key)
                .cloned()
                .unwrap_or_else(|| name.to_string()),
        }
    }
}

/// 依据 Python 解释器信息构造 marker 求值环境
pub fn marker_env(python_version: &Version, platform: &crate::tags::Platform) -> MarkerEnv {
    let mut vars = BTreeMap::new();
    let full = format!("{}.{}", python_version.major(), python_version.minor());
    vars.insert("python_version".to_string(), full.clone());
    vars.insert(
        "python_full_version".to_string(),
        python_version.raw.clone(),
    );
    vars.insert("implementation_name".to_string(), "cpython".to_string());
    vars.insert(
        "implementation_version".to_string(),
        python_version.raw.clone(),
    );
    vars.insert(
        "platform_python_implementation".to_string(),
        "CPython".to_string(),
    );
    vars.insert(
        "sys_platform".to_string(),
        platform.sys_platform().to_string(),
    );
    vars.insert(
        "platform_system".to_string(),
        platform.platform_system().to_string(),
    );
    vars.insert("os_name".to_string(), platform.os_name().to_string());
    vars.insert(
        "platform_machine".to_string(),
        platform.platform_machine().to_string(),
    );
    vars.insert(
        "python_version_major".to_string(),
        python_version.major().to_string(),
    );
    MarkerEnv::new(vars)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tags::Platform;

    fn env() -> MarkerEnv {
        marker_env(&Version::parse("3.14.2").unwrap(), &Platform::current())
    }

    #[test]
    fn parses_requirement_with_extras_and_marker() {
        let r = Requirement::parse("requests[socks] >=2.31,<3 ; python_version >= '3.9'").unwrap();
        assert_eq!(r.name, "requests");
        assert_eq!(r.extras, vec!["socks"]);
        assert_eq!(r.specifiers.specs.len(), 2);
        assert!(r.marker.unwrap().evaluate(&env()));
    }

    #[test]
    fn normalizes_names() {
        assert_eq!(normalize_name("Zope.Interface"), "zope-interface");
        assert_eq!(normalize_name("my__pkg"), "my-pkg");
    }

    #[test]
    fn evaluates_boolean_markers() {
        let m = Marker::parse("sys_platform == 'win32' and python_version >= '3.10'").unwrap();
        let e = env();
        let expected = Platform::current().sys_platform() == "win32";
        assert_eq!(m.evaluate(&e), expected);

        let m2 = Marker::parse("(sys_platform == 'linux' or sys_platform == 'darwin')").unwrap();
        assert!(!m2.evaluate(&e) || Platform::current().sys_platform() != "win32");
    }

    #[test]
    fn evaluates_extra_marker() {
        let m = Marker::parse("extra == 'dev'").unwrap();
        let e = env();
        assert!(!m.evaluate(&e));
        assert!(m.evaluate(&e.with_extras(&["dev".to_string()])));
    }
}
