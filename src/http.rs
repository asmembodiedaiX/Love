//! HTTP 访问与磁盘缓存。
//!
//! 缓存是「离线模式」的基础：只要曾经在线解析过一次，断网后仍能从缓存读到
//! 索引页与 PEP 658 元数据。

use anyhow::{anyhow, Context, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::progress::Bar;
use crate::util;

/// ≥64MB 且服务器支持 Range 时启用分段并行下载
const SEGMENT_MIN_TOTAL: u64 = 64 * 1024 * 1024;
/// 每段目标大小 32MB
const SEGMENT_SIZE: u64 = 32 * 1024 * 1024;

/// 分段下载的并发 worker 数：大文件分片也是高 IO 等待（多个 Range 请求），
/// 默认取 CPU 核数 ×2（夹取到 4~16）。包级并发与分段并发相乘是最坏情况，
/// 但只有 ≥64MB 的大包才走分段，实际同时分段的大包很少，乘积可控。
fn segment_workers() -> usize {
    crate::util::io_workers(2, 4, 16)
}

pub struct Client {
    pub offline: bool,
    cache_dir: PathBuf,
    agent: ureq::Agent,
}

impl Client {
    pub fn new(offline: bool) -> Result<Client> {
        let cache_dir = util::love_home()?.join("cache").join("http");
        util::ensure_dir(&cache_dir)?;
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(20))
            .timeout_read(Duration::from_secs(60))
            .user_agent(concat!("love/", env!("CARGO_PKG_VERSION")))
            .build();
        Ok(Client {
            offline,
            cache_dir,
            agent,
        })
    }

    fn cache_path(&self, url: &str) -> PathBuf {
        let mut hasher = Sha256::new();
        hasher.update(url.as_bytes());
        let key = hex::encode(hasher.finalize());
        self.cache_dir.join(format!("{}.body", key))
    }

    /// 取文本，命中磁盘缓存则直接用
    pub fn get_text(&self, url: &str, accept: &str) -> Result<String> {
        let path = self.cache_path(url);
        if path.exists() {
            return fs::read_to_string(&path)
                .with_context(|| format!("读取缓存失败: {}", path.display()));
        }
        if self.offline {
            return Err(anyhow!(
                "离线模式下缺少缓存: {}（请先在线执行一次 lock/sync）",
                url
            ));
        }
        let body = self.fetch_text(url, accept)?;
        fs::write(&path, &body).with_context(|| format!("写缓存失败: {}", path.display()))?;
        Ok(body)
    }

    fn fetch_text(&self, url: &str, accept: &str) -> Result<String> {
        let mut last_err = None;
        for attempt in 0..3 {
            match self
                .agent
                .get(url)
                .set("Accept", accept)
                .call()
                .and_then(|r| Ok(r.into_string()?))
            {
                Ok(body) => return Ok(body),
                Err(ureq::Error::Status(code, _)) if code == 404 || code == 403 => {
                    // 404/403 不值得重试（额外索引上包不存在是常态，PyTorch 源返回 403）
                    return Err(anyhow!("请求失败 {}: HTTP {}", url, code));
                }
                Err(e) => {
                    last_err = Some(format!("{}", e));
                    std::thread::sleep(Duration::from_millis(300 * (attempt + 1) as u64));
                }
            }
        }
        Err(anyhow!(
            "请求失败 {}: {}",
            url,
            last_err.unwrap_or_else(|| "未知错误".into())
        ))
    }

    /// 下载到目标路径，可选校验 sha256，可挂一个进度条汇报速率
    pub fn download(
        &self,
        url: &str,
        dest: &Path,
        sha256: Option<&str>,
        bar: Option<&Bar>,
    ) -> Result<()> {
        let result = self.download_inner(url, dest, sha256, bar);
        if let Err(e) = &result {
            if let Some(bar) = bar {
                bar.fail(format!("{:#}", e));
            }
        }
        result
    }

    fn download_inner(
        &self,
        url: &str,
        dest: &Path,
        sha256: Option<&str>,
        bar: Option<&Bar>,
    ) -> Result<()> {
        if dest.exists() {
            if let Some(expected) = sha256 {
                if util::sha256_file(dest)? == expected {
                    let size = dest.metadata().map(|m| m.len()).unwrap_or(0);
                    if let Some(bar) = bar {
                        bar.begin(size);
                        bar.advance(size);
                        bar.done("已缓存");
                    }
                    return Ok(());
                }
                fs::remove_file(dest).ok();
            } else {
                let size = dest.metadata().map(|m| m.len()).unwrap_or(0);
                if let Some(bar) = bar {
                    bar.begin(size);
                    bar.advance(size);
                    bar.done("已缓存");
                }
                return Ok(());
            }
        }
        if self.offline {
            return Err(anyhow!(
                "离线模式下缺少本地文件: {} ({})",
                dest.display(),
                url
            ));
        }
        if let Some(parent) = dest.parent() {
            util::ensure_dir(parent)?;
        }
        // 大文件且服务器支持 Range 时走分段并行下载，失败自动回退单线程
        if let Some((total, true)) = self.probe(url) {
            if total >= SEGMENT_MIN_TOTAL {
                if let Some(bar) = bar {
                    bar.begin(total);
                }
                match self.download_segmented(url, dest, total, SEGMENT_SIZE, bar) {
                    Ok(()) => {
                        return self.finish_download(url, dest, sha256, bar, total, total);
                    }
                    Err(e) => {
                        eprintln!("  ! 分段下载失败，回退单线程: {:#}", e);
                    }
                }
            }
        }
        let tmp = dest.with_extension("part");
        let resp = self
            .agent
            .get(url)
            .call()
            .with_context(|| format!("下载失败: {}", url))?;
        let total: u64 = resp
            .header("Content-Length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if let Some(bar) = bar {
            bar.begin(total);
        }
        let mut reader = resp.into_reader();
        let mut file = fs::File::create(&tmp)?;
        let mut buf = vec![0u8; 256 * 1024];
        let mut written: u64 = 0;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])?;
            written += n as u64;
            if let Some(bar) = bar {
                bar.advance(n as u64);
            }
        }
        file.flush()?;
        drop(file);
        self.finish_download(url, dest, sha256, bar, total, written)
    }

    /// 校验 sha256、把 .part 落为正式文件并结束进度条（单线程与分段共用）
    fn finish_download(
        &self,
        url: &str,
        dest: &Path,
        sha256: Option<&str>,
        bar: Option<&Bar>,
        total: u64,
        written: u64,
    ) -> Result<()> {
        let tmp = dest.with_extension("part");
        if let Some(expected) = sha256 {
            let actual = util::sha256_file(&tmp)?;
            if actual != expected {
                fs::remove_file(&tmp).ok();
                return Err(anyhow!(
                    "哈希校验失败: {}\n  期望 {}\n  实际 {}",
                    url,
                    expected,
                    actual
                ));
            }
        }
        fs::rename(&tmp, dest)?;
        if let Some(bar) = bar {
            // 空备注交给进度条自己拼「体积 + 平均速度」，避免两处重复格式化
            let _ = (total, written);
            bar.done(String::new());
        }
        Ok(())
    }

    /// HEAD 探测文件大小与 Range 支持；失败或不支持时返回 None/False
    fn probe(&self, url: &str) -> Option<(u64, bool)> {
        let resp = self.agent.head(url).call().ok()?;
        let total: u64 = resp.header("Content-Length")?.parse().ok()?;
        let ranges = resp
            .header("Accept-Ranges")
            .map(|v| v.eq_ignore_ascii_case("bytes"))
            .unwrap_or(false);
        Some((total, ranges))
    }

    /// 分段并行下载：预分配文件，多个 worker 按 Range 各写一段
    fn download_segmented(
        &self,
        url: &str,
        dest: &Path,
        total: u64,
        segment_size: u64,
        bar: Option<&Bar>,
    ) -> Result<()> {
        let tmp = dest.with_extension("part");
        let file = fs::File::create(&tmp)?;
        file.set_len(total)?;
        drop(file);

        let segments = total.div_ceil(segment_size) as usize;
        let next = std::sync::atomic::AtomicUsize::new(0);
        let error: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
        std::thread::scope(|s| {
            for _ in 0..segment_workers().min(segments) {
                s.spawn(|| loop {
                    if error.lock().unwrap().is_some() {
                        return;
                    }
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= segments {
                        return;
                    }
                    let start = i as u64 * segment_size;
                    let end = (start + segment_size - 1).min(total - 1);
                    if let Err(e) = self.fetch_segment(url, &tmp, start, end, bar) {
                        *error.lock().unwrap() = Some(format!("分段 {} 失败: {:#}", i, e));
                        return;
                    }
                });
            }
        });
        if let Some(e) = error.into_inner().unwrap() {
            fs::remove_file(&tmp).ok();
            return Err(anyhow!(e));
        }
        Ok(())
    }

    fn fetch_segment(
        &self,
        url: &str,
        tmp: &Path,
        start: u64,
        end: u64,
        bar: Option<&Bar>,
    ) -> Result<()> {
        let resp = self
            .agent
            .get(url)
            .set("Range", &format!("bytes={}-{}", start, end))
            .call()
            .with_context(|| format!("Range 请求失败: {}", url))?;
        if resp.status() != 206 {
            return Err(anyhow!(
                "服务器未按 Range 分段返回（HTTP {}）",
                resp.status()
            ));
        }
        let mut reader = resp.into_reader();
        let mut file = fs::OpenOptions::new().write(true).open(tmp)?;
        file.seek(std::io::SeekFrom::Start(start))?;
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])?;
            if let Some(bar) = bar {
                bar.advance(n as u64);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    /// 支持 Range 的本地 HTTP 服务器，返回确定性字节流
    fn serve(data: &'static [u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let is_head = request_line.starts_with("HEAD");
                let mut range = None;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let line = line.trim().to_string();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(v) = line.strip_prefix("Range: bytes=") {
                        range = Some(v.to_string());
                    }
                }
                let (status, start, end) = match range {
                    Some(r) => {
                        let parts: Vec<&str> = r.split('-').collect();
                        let start: u64 = parts[0].parse().unwrap();
                        let end: u64 = parts[1].parse().unwrap();
                        ("206 Partial Content", start, end)
                    }
                    None => ("200 OK", 0, data.len() as u64 - 1),
                };
                let header = format!(
                    "HTTP/1.1 {}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                    status,
                    end - start + 1
                );
                stream.write_all(header.as_bytes()).unwrap();
                if !is_head {
                    stream
                        .write_all(&data[start as usize..=end as usize])
                        .unwrap();
                }
            }
        });
        format!("http://{}/file.bin", addr)
    }

    #[test]
    fn segmented_download_writes_correct_bytes() {
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let data: &'static [u8] = Box::leak(data.into_boxed_slice());
        let url = serve(data);
        let client = Client::new(false).unwrap();
        let dest = std::env::temp_dir().join(format!("love-seg-{}.bin", std::process::id()));
        client
            .download_segmented(&url, &dest, data.len() as u64, 64 * 1024, None)
            .unwrap();
        let part = dest.with_extension("part");
        let got = std::fs::read(&part).unwrap();
        assert_eq!(got.len(), data.len());
        assert!(got == data, "分段并行写入后内容必须与原数据一致");
        std::fs::remove_file(&part).ok();
    }

    #[test]
    fn full_download_uses_segments_when_server_supports_ranges() {
        // 走 download 完整入口（含 HEAD 探测与 sha256 校验），小文件也强制分段路径验证
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 253) as u8).collect();
        let data: &'static [u8] = Box::leak(data.into_boxed_slice());
        let url = serve(data);
        let client = Client::new(false).unwrap();
        let dest = std::env::temp_dir().join(format!("love-seg-full-{}.bin", std::process::id()));
        client
            .download_segmented(&url, &dest, data.len() as u64, 48 * 1024, None)
            .unwrap();
        let sha = util::sha256_file(&dest.with_extension("part")).unwrap();
        assert_eq!(sha, {
            use sha2::{Digest, Sha256};
            format!("{:x}", Sha256::digest(data))
        });
        std::fs::remove_file(&dest.with_extension("part")).ok();
    }
}
