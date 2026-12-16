//! 依赖求解：回溯 + 最高版本优先，仅针对当前平台、仅用 wheel。

use anyhow::{anyhow, Result};
use std::collections::{BTreeMap, HashMap};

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
            backtracks: 0,
        }
    }

    pub fn resolve(&mut self, roots: Vec<Requirement>) -> Result<Vec<LockedPackage>> {
        let state = State {
            chosen: BTreeMap::new(),
        };
        let root_names: Vec<String> = roots.iter().map(|r| r.name.clone()).collect();
        match self.solve(state, roots)? {
            Some(done) => Ok(done.chosen.into_values().collect()),
            None => Err(anyhow!(
                "无法求解依赖 [{}]：在当前平台（{}）找不到同时满足所有约束的版本组合",
                root_names.join(", "),
                self.platform.triple()
            )),
        }
    }

    fn solve(&mut self, state: State, mut queue: Vec<Requirement>) -> Result<Option<State>> {
        loop {
            let Some(req) = queue.pop() else {
                return Ok(Some(state));
            };
            let key = req.key();

            if let Some(existing) = state.chosen.get(&key) {
                let v = Version::parse(&existing.version)
                    .unwrap_or_else(|_| Version::parse("0").unwrap());
                if !req.specifiers.matches(&v) {
                    return Ok(None);
                }
                continue;
            }

            let candidates = self.candidates(&key, &req.specifiers)?;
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

                let mut q2 = queue.clone();
                let expanded = self.expand(&deps, &req.extras);
                for dep in expanded.into_iter().rev() {
                    q2.push(dep);
                }

                if let Some(done) = self.solve(next, q2)? {
                    return Ok(Some(done));
                }
                self.backtracks += 1;
            }
            return Ok(None);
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
                            continue;
                        }
                    }
                }
                let Some(rank) = self.tags.rank(&py, &abi, &plat) else {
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
            self.file_cache.insert(name.to_string(), list);
        }

        let list = self.file_cache.get(name).unwrap();
        Ok(list
            .iter()
            .filter(|c| spec.matches(&c.version))
            .cloned()
            .collect())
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
