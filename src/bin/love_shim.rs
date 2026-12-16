//! 原生入口启动器。
//!
//! 它被复制成 `<prefix>/Scripts/<命令名>.exe`，运行时只做两件事：
//! 1. 从自己的**文件名**得到入口点名称（不写入任何绝对路径）；
//! 2. 从自己所在目录**推导**前缀，调用 venv 解释器执行 `love/_run.py <名称>`。
//!
//! 因此整个环境目录被移动、被拷到别的机器，这个 .exe 依然指向正确的位置。

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn fail(msg: impl std::fmt::Display) -> ! {
    eprintln!("love-shim: {}", msg);
    std::process::exit(1);
}

fn main() {
    let exe: PathBuf = env::current_exe().unwrap_or_else(|e| fail(format!("无法定位自身: {}", e)));
    let name = exe
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let scripts = exe
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| fail("无法定位 Scripts 目录"));
    let prefix = scripts
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| fail("无法定位环境前缀"));

    // 优先走 Scripts 下的 venv 解释器副本（与 pyvenv.cfg 配合无警告）
    let python = if cfg!(target_os = "windows") {
        let venv_py = scripts.join("python.exe");
        if venv_py.exists() {
            venv_py
        } else {
            prefix.join("python.exe")
        }
    } else {
        prefix.join("bin").join("python3")
    };
    if !python.exists() {
        fail(format!("找不到解释器: {}", python.display()));
    }

    let runner = prefix.join("love").join("_run.py");
    if !runner.exists() {
        fail(format!("找不到入口分发器: {}", runner.display()));
    }

    let status = Command::new(&python)
        .arg(&runner)
        .arg(&name)
        .args(env::args().skip(1))
        .env("PYTHONNOUSERSITE", "1")
        .status()
        .unwrap_or_else(|e| fail(format!("启动失败: {}", e)));

    std::process::exit(status.code().unwrap_or(1));
}
