//! 依赖求解：回溯 + 最高版本优先，仅针对当前平台、仅用 wheel。

use anyhow::{anyhow, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::index::{FileEntry, IndexClient};
use crate::pep440::{SpecifierSet, Version};
use crate::pep508::{marker_env, normalize_name, Marker, MarkerEnv, Requirement};
use crate::tags::{parse_wheel_filename, Platform, TagSet};

const BACKTRACK_LIMIT: usize = 5000;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LockedPackage {
    pub name: String,
    pub version: String,
    pub filename: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(
        rename = "requires-dist",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub requires_dist: Vec<String>,
}

#[derive(Clone)]
struct Candidate {
    name: String,
    version: Version,
    entry: FileEntry,
}

#[derive(Clone)]
struct State {
    chosen: BTreeMap<String, LockedPackage>,
    /// 已展开过的 extras（包名 → extras 集合），用于后到的 `pkg[extra]` 增量展开
    expanded_extras: BTreeMap<String, HashSet<String>>,
}

/// 待处理的需求，附带产生它的已选包（根依赖为 None）
#[derive(Clone)]
struct Pending {
    req: Requirement,
    source: Option<String>,
}

/// 求解结果：成功，或失败时返回与冲突相关的决策包集合（用于冲突导向回跳）
enum Outcome {
    Solved(State),
    Conflict(BTreeSet<String>),
}

pub struct Resolver<'a> {
    indexes: &'a [IndexClient<'a>],
    /// 包级索引绑定：归一化包名 → indexes 下标；绑定的包只从该索引取候选
    sources: std::collections::HashMap<String, usize>,
    tags: TagSet,
    env: MarkerEnv,
    python_version: Version,
    platform: Platform,
    /// 每个项目的候选缓存
    file_cache: HashMap<String, Vec<Candidate>>,
    /// 包无可用候选时的原因说明（用于求解失败的诊断）
    notes: HashMap<String, String>,
    backtracks: usize,
}

impl<'a> Resolver<'a> {
    pub fn new(
        indexes: &'a [IndexClient<'a>],
        python_version: Version,
        sources: std::collections::HashMap<String, usize>,
    ) -> Resolver<'a> {
        let platform = Platform::current();
        let tags = platform.python_tags(python_version.major(), python_version.minor());
        let env = marker_env(&python_version, &platform);
        Resolver {
            indexes,
            sources,
            tags,
            env,
            python_version,
            platform,
            file_cache: HashMap::new(),
            notes: HashMap::new(),
            backtracks: 0,
        }
    }

    pub fn resolve(&mut self, roots: Vec<Requirement>) -> Result<Vec<LockedPackage>> {
        let state = State {
            chosen: BTreeMap::new(),
            expanded_extras: BTreeMap::new(),
        };
        let root_names: Vec<String> = roots.iter().map(|r| r.name.clone()).collect();
        let mut queue: Vec<Pending> = roots
            .into_iter()
            .rev()
            .map(|req| Pending { req, source: None })
            .collect();
        // 依赖树较深时递归回溯会占用大量栈空间，放到大栈线程中求解
        let outcome = std::thread::scope(|scope| {
            let handle = std::thread::Builder::new()
                .name("love-resolver".into())
                .stack_size(64 * 1024 * 1024)
                .spawn_scoped(scope, || self.solve(state, &mut queue))
                .expect("创建求解线程失败");
            handle
                .join()
                .unwrap_or_else(|_| Err(anyhow!("求解线程异常退出")))
        })?;
        match outcome {
            Outcome::Solved(done) => Ok(done.chosen.into_values().collect()),
            Outcome::Conflict(_) => {
                let mut msg = format!(
                    "无法求解依赖 [{}]：在当前平台（{}）找不到同时满足所有约束的版本组合",
                    root_names.join(", "),
                    self.platform.triple()
                );
                for name in &root_names {
                    if let Some(note) = self.notes.get(&normalize_name(name)) {
                        msg.push_str(&format!("\n  - {}: {}", name, note));
                    }
                }
                Err(anyhow!(msg))
            }
        }
    }

    /// 冲突导向回溯：子问题失败时返回与冲突相关的决策包集合，
    /// 若当前决策包不在集合中，说明换它的版本也无济于事，直接向上回跳。
    fn solve(&mut self, state: State, queue: &mut Vec<Pending>) -> Result<Outcome> {
        let mut state = state;
        loop {
            let Some(pending) = queue.pop() else {
                return Ok(Outcome::Solved(state));
            };
            let req = pending.req;
            let key = req.key();

            if let Some(existing) = state.chosen.get(&key) {
                let v = Version::parse(&existing.version)
                    .unwrap_or_else(|_| Version::parse("0").unwrap());
                if !req.specifiers.matches(&v) {
                    let mut conflict = BTreeSet::new();
                    conflict.insert(key.clone());
                    if let Some(src) = pending.source.clone() {
                        conflict.insert(src);
                    }
                    return Ok(Outcome::Conflict(conflict));
                }
                // 已选包后到的新 extras：补充展开其额外依赖
                let mut new_extras = Vec::new();
                let applied = state.expanded_extras.entry(key.clone()).or_default();
                for e in &req.extras {
                    if applied.insert(e.clone()) {
                        new_extras.push(e.clone());
                    }
                }
                if !new_extras.is_empty() {
                    let requires_dist = existing.requires_dist.clone();
                    let expanded = self.expand(&requires_dist, &new_extras);
                    for dep in expanded.into_iter().rev() {
                        queue.push(Pending {
                            req: dep,
                            source: Some(key.clone()),
                        });
                    }
                }
                continue;
            }

            let candidates = self.candidates(&key, &req.specifiers)?;
            if candidates.is_empty() {
                // 该包没有任何可用候选：冲突取决于提出需求的来源
                let mut conflict = BTreeSet::new();
                if let Some(src) = pending.source.clone() {
                    conflict.insert(src);
                }
                return Ok(Outcome::Conflict(conflict));
            }

            let mut union: BTreeSet<String> = BTreeSet::new();
            for cand in candidates {
                if self.backtracks > BACKTRACK_LIMIT {
                    return Err(anyhow!("求解回溯次数超过上限，请显式收敛版本约束"));
                }
                let deps = match self.metadata_of(&cand) {
                    Ok(d) => d,
                    Err(e) => {
                        eprintln!("  ! 跳过 {} {}: {}", cand.name, cand.version, e);
                        self.backtracks += 1;
                        continue;
                    }
                };

                let pkg = LockedPackage {
                    name: key.clone(),
                    version: cand.version.raw.clone(),
                    filename: cand.entry.filename.clone(),
                    url: cand.entry.url.clone(),
                    sha256: cand.entry.sha256.clone(),
                    requires_dist: deps.clone(),
                };

                let mut next = state.clone();
                next.chosen.insert(key.clone(), pkg);
                let applied = next.expanded_extras.entry(key.clone()).or_default();
                for e in &req.extras {
                    applied.insert(e.clone());
                }

                let mut child_queue = queue.clone();
                let expanded = self.expand(&deps, &req.extras);
                for dep in expanded.into_iter().rev() {
                    child_queue.push(Pending {
                        req: dep,
                        source: Some(key.clone()),
                    });
                }

                match self.solve(next, &mut child_queue)? {
                    Outcome::Solved(done) => return Ok(Outcome::Solved(done)),
                    Outcome::Conflict(set) => {
                        self.backtracks += 1;
                        if !set.contains(&key) {
                            // 本包的选择与冲突无关，直接回跳跳过其余候选
                            return Ok(Outcome::Conflict(set));
                        }
                        for name in set {
                            if name != key {
                                union.insert(name);
                            }
                        }
                    }
                }
            }
            // 所有候选都失败：本包选择已穷尽，失败归因于其余相关决策
            if union.is_empty() {
                if let Some(src) = pending.source.clone() {
                    union.insert(src);
                }
            }
            return Ok(Outcome::Conflict(union));
        }
    }

    /// 把 Requires-Dist 按当前环境标记与 extras 展开成具体需求
    fn expand(&self, requires_dist: &[String], extras: &[String]) -> Vec<Requirement> {
        let mut out = Vec::new();
        for raw in requires_dist {
            match Requirement::parse(raw) {
                Ok(req) => {
                    if req.url.is_some() {
                        eprintln!("  ! 忽略直接 URL 依赖: {}", raw);
                        continue;
                    }
                    if self.marker_allows(req.marker.as_ref(), extras) {
                        out.push(req);
                    }
                }
                Err(e) => eprintln!("  ! 无法解析依赖 `{}`: {}", raw, e),
            }
        }
        out
    }

    fn marker_allows(&self, marker: Option<&Marker>, extras: &[String]) -> bool {
        let Some(m) = marker else {
            return true;
        };
        if m.evaluate(&self.env) {
            return true;
        }
        extras
            .iter()
            .any(|e| m.evaluate(&self.env.with_extras(&[e.clone()])))
    }

    fn metadata_of(&mut self, cand: &Candidate) -> Result<Vec<String>> {
        let md = self.indexes[0].metadata(&cand.entry)?;
        if let Some(rp) = &md.requires_python {
            if let Ok(spec) = SpecifierSet::parse(rp) {
                if !spec.matches(&self.python_version) {
                    return Err(anyhow!("要求 Python {}", rp));
                }
            }
        }
        Ok(md.requires_dist)
    }

    fn candidates(&mut self, name: &str, spec: &SpecifierSet) -> Result<Vec<Candidate>> {
        if !self.file_cache.contains_key(name) {
            let mut files = Vec::new();
            let bound = self.sources.get(&normalize_name(name)).copied();
            for (i, idx) in self.indexes.iter().enumerate() {
                // 绑定了索引的包只从指定索引解析（CUDA torch 必须如此，
                // 否则 PyPI 上版本更高的 CPU 版总会胜出）
                if bound.map(|b| b != i).unwrap_or(false) {
                    continue;
                }
                files.extend(idx.files(name)?);
            }
            let mut by_version: BTreeMap<Version, (usize, FileEntry)> = BTreeMap::new();
            let total_files = files.len();
            // 记录被过滤掉的最高版本，用于失败时给出可读原因
            let mut python_rejected: Option<(Version, String)> = None;
            let mut platform_rejected: Option<Version> = None;
            for entry in files {
                if !entry.filename.ends_with(".whl") || entry.yanked {
                    continue;
                }
                let Some((_, ver_str, py, abi, plat)) = parse_wheel_filename(&entry.filename)
                else {
                    continue;
                };
                let Ok(ver) = Version::parse(&ver_str) else {
                    continue;
                };
                // requires-python 过滤
                if let Some(rp) = &entry.requires_python {
                    if let Ok(spec_rp) = SpecifierSet::parse(rp) {
                        if !spec_rp.matches(&self.python_version) {
                            if python_rejected
                                .as_ref()
                                .map(|(v, _)| ver > *v)
                                .unwrap_or(true)
                            {
                                python_rejected = Some((ver, rp.clone()));
                            }
                            continue;
                        }
                    }
                }
                let Some(rank) = self.tags.rank(&py, &abi, &plat) else {
                    if platform_rejected
                        .as_ref()
                        .map(|v| ver > *v)
                        .unwrap_or(true)
                    {
                        platform_rejected = Some(ver);
                    }
                    continue;
                };
                by_version
                    .entry(ver)
                    .and_modify(|(best, best_entry)| {
                        if rank < *best {
                            *best = rank;
                            *best_entry = entry.clone();
                        }
                    })
                    .or_insert((rank, entry));
            }
            let mut list: Vec<Candidate> = by_version
                .into_iter()
                .map(|(version, (_, entry))| Candidate {
                    name: normalize_name(name),
                    version,
                    entry,
                })
                .collect();
            list.sort_by(|a, b| b.version.cmp(&a.version));
            if list.is_empty() {
                let note = if total_files == 0 {
                    "索引中没有找到该包".to_string()
                } else if let Some((v, rp)) = python_rejected {
                    format!(
                        "最新版本 {} 要求 Python {}，当前解释器为 {}（请切换 Python 版本或调整 requires-python）",
                        v.raw, rp, self.python_version.raw
                    )
                } else if let Some(v) = platform_rejected {
                    format!(
                        "版本 {} 没有适配当前平台（{}）的 wheel",
                        v.raw,
                        self.platform.triple()
                    )
                } else {
                    "没有可用的 wheel 发布".to_string()
                };
                self.notes.insert(name.to_string(), note);
            }
            self.file_cache.insert(name.to_string(), list);
        }

        let list = self.file_cache.get(name).unwrap();
        let filtered: Vec<Candidate> = list
            .iter()
            .filter(|c| spec.matches(&c.version))
            .cloned()
            .collect();
        if filtered.is_empty() && !list.is_empty() {
            let available: Vec<String> = list
                .iter()
                .take(5)
                .map(|c| c.version.raw.clone())
                .collect();
            self.notes.insert(
                name.to_string(),
                format!("没有满足版本约束的可用版本（可用：{}）", available.join(", ")),
            );
        }
        Ok(filtered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locked_package_serializes_requires_dist() {
        let p = LockedPackage {
            name: "requests".into(),
            version: "2.32.3".into(),
            filename: "requests-2.32.3-py3-none-any.whl".into(),
            url: "https://example/x.whl".into(),
            sha256: Some("abc".into()),
            requires_dist: vec!["certifi>=2017.4.17".into()],
        };
        let s = toml::to_string(&p).unwrap();
        assert!(s.contains("requires-dist"));
        let back: LockedPackage = toml::from_str(&s).unwrap();
        assert_eq!(back.requires_dist.len(), 1);
    }
}
