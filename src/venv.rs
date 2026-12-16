//! `love venv rm`：删除当前项目的 `.venv`。
//!
//! Windows 上运行中的解释器会锁住文件，直接删会失败甚至留下半个目录。
//! 所以先枚举「可执行文件位于 .venv 内」的进程：
//! - 不带 `-f`：列出进程并询问是否终止；
//! - 带 `-f`：直接终止后删除。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::project::ENV_DIR;
use crate::util;

struct Occupant {
    pid: u32,
    name: String,
    path: String,
}

fn venv_dir(root: &Path) -> PathBuf {
    root.join(ENV_DIR)
}

/// 解析 PowerShell 输出的 `pid|name|path`
fn parse_occupants(text: &str) -> Vec<Occupant> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            let mut parts = line.splitn(3, '|');
            let pid = parts.next()?.trim().parse::<u32>().ok()?;
            let name = parts.next()?.trim().to_string();
            let path = parts.next()?.trim().to_string();
            if path.is_empty() {
                return None;
            }
            Some(Occupant { pid, name, path })
        })
        .collect()
}

/// 列出可执行文件路径位于 `dir` 下的进程
fn occupying_processes(dir: &Path) -> Result<Vec<Occupant>> {
    #[cfg(not(windows))]
    {
        let _ = dir;
        Ok(Vec::new())
    }
    #[cfg(windows)]
    {
        const SCRIPT: &str = r#"Get-Process -ErrorAction SilentlyContinue | ForEach-Object { try { $p = $_.Path; if ($p -and $p.StartsWith('__DIR__', [StringComparison]::OrdinalIgnoreCase)) { '{0}|{1}|{2}' -f $_.Id, $_.ProcessName, $p } } catch {} }"#;
        let quoted = dir.display().to_string().replace('\'', "''");
        let script = SCRIPT.replace("__DIR__", &quoted);
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .context("调用 PowerShell 枚举占用进程失败")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            eprintln!("  ! 无法枚举占用进程（{}），继续尝试删除", stderr.trim());
            return Ok(Vec::new());
        }
        Ok(parse_occupants(&String::from_utf8_lossy(&output.stdout)))
    }
}

fn kill_process(pid: u32) -> Result<()> {
    let status = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F", "/T"])
        .output()
        .with_context(|| format!("终止 PID {} 失败", pid))?;
    if status.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&status.stderr);
        bail!("终止 PID {} 失败：{}", pid, stderr.trim())
    }
}

fn confirm(prompt: &str) -> Result<bool> {
    print!("{} [y/N]: ", prompt);
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    let answer = answer.trim().to_ascii_lowercase();
    Ok(matches!(answer.as_str(), "y" | "yes" | "是"))
}

pub fn remove(root: &Path, force: bool) -> Result<()> {
    let dir = venv_dir(root);
    if !dir.exists() {
        println!("{} 不存在，无需删除", dir.display());
        return Ok(());
    }

    let occupants = occupying_processes(&dir)?;
    if occupants.is_empty() {
        util::remove_dir_all_force(&dir)?;
        println!("已删除 {}", dir.display());
        return Ok(());
    }

    println!("以下进程正在占用 {}：", dir.display());
    for p in &occupants {
        println!("  PID {:<7} {:<16} {}", p.pid, p.name, p.path);
    }
    if force {
        println!("-f 已启用，直接终止这些进程。");
    } else if !confirm("是否终止这些进程并删除 .venv？")? {
        println!("已取消，未删除 {}", dir.display());
        return Ok(());
    }

    let mut failures = Vec::new();
    for p in &occupants {
        match kill_process(p.pid) {
            Ok(()) => println!("  已终止 PID {}（{}）", p.pid, p.name),
            Err(e) => failures.push(format!("{:#}", e)),
        }
    }
    if !failures.is_empty() {
        for f in &failures {
            eprintln!("  ! {}", f);
        }
        bail!(
            "有 {} 个进程无法终止，未删除 {}",
            failures.len(),
            dir.display()
        );
    }

    // 等句柄随进程退出释放，再删目录
    std::thread::sleep(Duration::from_millis(300));
    util::remove_dir_all_force(&dir)?;
    println!("已删除 {}", dir.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_powershell_lines() {
        let text = "1234|python|C:\\proj\\.venv\\Scripts\\python.exe\n\n5678|pythonw|C:\\proj\\.venv\\Scripts\\pythonw.exe\nbad-line\n9|no-path|";
        let list = parse_occupants(text);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].pid, 1234);
        assert_eq!(list[0].name, "python");
        assert!(list[1].path.ends_with("pythonw.exe"));
    }

    #[test]
    fn removes_plain_venv_directory() {
        let dir = std::env::temp_dir().join(format!(
            "love-venv-rm-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(dir.join(ENV_DIR).join("Lib")).unwrap();
        std::fs::write(dir.join(ENV_DIR).join("Lib").join("x.py"), "x").unwrap();
        remove(&dir, false).unwrap();
        assert!(!dir.join(ENV_DIR).exists());
        std::fs::remove_dir_all(&dir).ok();
    }
}
