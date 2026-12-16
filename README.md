# love

可整目录搬迁的 Python 环境管理器：保留 `uv` 式的单二进制 / 锁文件 / 快速安装手感，同时把「`.venv` 目录可以直接拷走」作为第一等设计约束。

- 单二进制（Rust），自带完整 CPython（来自 python-build-standalone）
- PyPI wheel 解析与安装，不依赖系统 Python / pip / venv
- 自包含前缀 + 零绝对路径生成物，`love verify` 可校验可搬迁性
- 支持离线缓存与带逐文件 sha256 校验的迁移包（`export` / `import`）

详细设计与机制说明见 [love-设计方案与使用说明.md](love-设计方案与使用说明.md)。

## 安装

从 GitHub Releases 下载（PowerShell）：

```powershell
powershell -ExecutionPolicy ByPass -c "irm https://github.com/asmmbodiedyhX/Love/releases/latest/download/install.ps1 | iex"
```

脚本会把 `love.exe` 与 `love-shim.exe` 安装到 `%USERPROFILE%\.local\bin` 并加入用户 `PATH`（重开终端生效）。下载慢时可先设置加速前缀：

```powershell
$env:LOVE_INSTALL_MIRROR = 'https://gh-proxy.com'
```

## 快速开始

```powershell
love init demo --python 3.13
Set-Location demo
love add graphrag          # 更新 love.toml + love.lock 并自动 sync 到 .venv
love run python -c "import sys; print(sys.prefix)"
love run -m json.tool --help  # 等价于 python -m json.tool --help
```

从现有的 `requirements.txt` 迁移：

```powershell
love convert requirements.txt love.toml
love sync
```

`love convert` 支持注释、续行、`-r` 递归包含、`--index-url` / `--extra-index-url`，会跳过 `-e`、`-c` 等不支持的选项并给出提示。

## 常用命令

| 命令 | 作用 |
|---|---|
| `love init [路径] [--name N] [--python 3.13]` | 初始化项目（`love.toml`、`.python-version`、`.gitignore`、`main.py`） |
| `love add <依赖>... [--no-sync]` | 添加/更新依赖，默认自动 `sync`；求解失败时不改动任何文件 |
| `love sync [--rebuild]` | 按 `love.toml` / `love.lock` 增量同步环境；缺锁或清单更新时自动重新解析 |
| `love lock` | 仅解析依赖并写 `love.lock` |
| `love convert <requirements.txt> [love.toml] [--force]` | 把 requirements.txt 转换为 love.toml |
| `love fetch` | 只下载 wheel 到缓存，便于随后离线安装 |
| `love run [命令] [参数...]` | 在环境里执行命令；无参数启动交互式 Python；支持 `.py`、`-m 模块`、入口点脚本（如 `love run graphrag ...`） |
| `love list` / `love verify` | 列出已装包 / 可搬迁性自检（有违规时退出码 2） |
| `love export <路径> [--with-wheels]` / `love import <路径> [--to 目录]` | 导出 / 导入带完整性校验的迁移包 |
| `love python list` / `love python install <版本>` | 查看 / 下载解释器 |
| `love mirrors ls|config` | 查看 / 交互式切换 PyPI 镜像 |
| `love cpython ls|config` | 查看 / 交互式切换 CPython 下载加速源 |
| `love github search` | 探测全部内置 GitHub 加速源并按延迟写入全局配置 |
| `love torch config [--cpu \| --cuda cu126]` | 配置 torch CPU / CUDA 安装源 |
| `love venv rm [-f]` | 删除当前项目的 `.venv`（占用时询问或 `-f` 直接终止） |
| `love format <love.toml>` | 格式化 TOML（统一排版，不保留注释） |
| `love cache clear [--all]` | 清空缓存；`--all` 连同已下载的解释器 |
| `love doctor` | 打印版本、路径、平台、锁文件概况 |

全局参数 `--offline`（或环境变量 `LOVE_OFFLINE=1`）适用于所有命令。
项目根目录通过向上查找 `love.toml` 自动定位，可在项目子目录中直接执行 `love run` 等命令。

## love.toml 示例

```toml
[project]
name = "demo"
requires-python = ">=3.13,<3.14"
dependencies = [
    "graphrag>=3.3.0",
    "rich>=13.8",
]

# 可选：索引与下载源配置
[tool.love]
# index-url = "https://pypi.tuna.tsinghua.edu.cn/simple"
# cpython-mirror = "https://gh-proxy.com"
# extra-index-urls = ["https://download.pytorch.org/whl/cu126"]

# 可选：包级索引绑定（CUDA 版 torch 需要）
# [tool.love.sources]
# torch = "https://download.pytorch.org/whl/cu126"
```

## 环境变量

| 变量 | 作用 |
|---|---|
| `LOVE_HOME` | 覆盖全局目录（默认 `~/.love`） |
| `LOVE_OFFLINE=1` | 全局离线，只使用本地缓存 |
| `LOVE_INDEX_URL` | 覆盖主索引地址 |
| `LOVE_CPYTHON_MIRROR` | 覆盖 CPython 下载加速前缀 |
| `LOVE_JOBS` | wheel 下载并发数 |
| `NO_COLOR` / `FORCE_COLOR` | 关闭 / 强制开启进度条颜色 |

## 从源码构建

```powershell
cargo build --release
cargo test
# 产物：target\release\love.exe、target\release\love-shim.exe
```

推送到 `main` 分支后，GitHub Actions 会自动重新构建 `love.exe` / `love-shim.exe`，生成并发布 `install.ps1` 到 `latest` Release。

## 已知限制

- 仅支持当前平台、仅安装 wheel，不支持 sdist 构建
- `love.lock` 与平台/Python 版本绑定，非 universal 锁文件
- 无 workspace、dependency-groups 等高级语法
- 求解器为带回溯预算（冲突导向回跳）的版本优先搜索，极端冲突场景可能失败并给出原因
- Linux / macOS 路径已实现但未在真机验证
