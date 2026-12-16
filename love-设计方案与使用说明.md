# love —— 可整目录搬迁的 Python 环境管理器

> 详细设计方案与使用说明
> 版本：0.1.0 ｜ 实现：Rust（单二进制） ｜ 目标平台：Windows（Linux/macOS 路径已实现，未实测）

---

## 1. 为什么做这个工具

`uv` 解决了「装得快」，`conda` 解决了「能装二进制依赖」，但两者在**内网/隔离环境**里都有一道坎：

- venv 本质是「指向 base 解释器的薄壳」，`pyvenv.cfg` 里有绝对路径，搬目录必坏；
- conda 环境能搬，但整套工具链、渠道元数据、求解器都很重；
- uv 的 `.venv` 里大多是到全局缓存的硬链接，直接拷走会指向源机器。

`love` 的定位：**保留 uv 的使用手感（单二进制、锁文件、秒级安装），同时把「环境目录可以直接搬走」当成第一等设计约束**，而不是事后补一个 `conda-pack`。

一句话概括设计取舍：

> 用「自包含前缀 + 零绝对路径生成物 + 内容寻址缓存 + 可校验迁移包」换取可搬迁性，
> 代价是必须自带解释器、必须自己实现 wheel 安装与入口脚本生成。

### 1.1 与 uv / conda 的定位对比

| 维度 | uv | conda / miniforge | love |
|---|---|---|---|
| 包来源 | PyPI wheel | conda-forge 二进制包 | PyPI wheel |
| 环境形态 | venv（薄壳） | 自包含前缀 | **自包含前缀** |
| 搬目录 | 会坏 | 基本可行（脚本文本会坏） | **设计目标，`verify` 可验证** |
| 非 Python 依赖 | 不支持 | 支持（CUDA/编译器/MPI） | 不支持（不在本期范围） |
| 锁文件 | universal `uv.lock` | `environment.yml`（不锁） | 当前平台 `love.lock` |
| 离线迁移 | `--offline` + cache | 手工打包 | `export` / `import` + 完整性校验 |
| 实现语言 | Rust | Python + C++/Rust 求解器 | Rust |

---

## 2. 核心概念

| 概念 | 含义 |
|---|---|
| **项目** | 含 `love.toml` 的目录，是命令的工作根 |
| **锁文件** | `love.lock`，记录精确到 wheel 文件与 sha256 的解析结果 |
| **前缀（prefix）** | `.venv/`，一个完整的、可搬迁的 Python 运行环境根目录 |
| **staging** | `~/.love/cache/stage/v2/<sha256>/`，wheel 解压后的中间形态，多环境共享 |
| **迁移包（bundle）** | 目录或 `.tar.gz`，内含 `env/` + `love.lock` + `bundle.json`（逐文件哈希清单） |
| **零绝对路径不变量** | 前缀内所有**生成物**都不得写入绝对路径，见 §5.4 |

### 2.1 磁盘布局

```
项目根/
├── love.toml                # 项目清单（PEP 621 子集）
├── love.lock                # 锁定结果
└── .venv/                   # ← 前缀：这个目录可以整体搬走
    ├── python.exe
    ├── Lib/site-packages/
    ├── Scripts/pygmentize.exe      # 原生启动器，运行时自解析路径
    ├── love/_run.py                # 入口点分发器
    ├── love/prefix.json            # 前缀元数据
    ├── activate.ps1 / activate.sh
    └── ...

~/.love/                      # 可用 LOVE_HOME 覆盖
├── python/<版本>-<三元组>/     # 缓存的完整 CPython（python-build-standalone）
├── cache/
│   ├── http/<url哈希>.body    # 索引页与 .metadata 的磁盘缓存（离线基础）
│   ├── wheels/<文件名>.whl     # wheel 原始文件
│   ├── stage/v2/<sha256>/     # wheel 解压中间态（内容寻址）
│   └── python/                # 解释器压缩包
└── tmp/                       # 导出/导入的临时目录
```

---

## 3. 总体架构

```
                 ┌──────────── CLI (clap) ────────────┐
                 │ init lock add sync fetch run list  │
                 │ verify export import python doctor │
                 │ cache format                       │
                 └───────┬────────────────────────────┘
                         │
   ┌─────────────────────┼──────────────────────────┐
   │                     │                          │
 pepping            resolver                    installer
 pep440/pep508   index → 候选 → 回溯        wheel → staging → link
   │                     │                          │
   └──────────┬──────────┴──────────┬───────────────┘
              │                     │
          http 客户端            prefix / python / bundle / verify
        （磁盘缓存 + 断网）      （布局、解释器、迁移、自检）
```

数据流（`lock` + `sync`）：

```
love.toml
   │ 解析 PEP 508
   ▼
[Requirement] ──► 索引(PEP 691 JSON) ──► 候选版本(wheel + 平台标签过滤)
                          │
                          │ PEP 658 .metadata（不下载 wheel）
                          ▼
                   Requires-Dist / Requires-Python
                          │
                     回溯求解（最高版本优先）
                          ▼
                     love.lock（含 sha256）
                          │
        ┌─────────────────┴──────────────────┐
        ▼                                    ▼
   下载 wheel → staging 解压 → 硬链接进前缀   生成入口启动器 + 写 prefix.json
                     │
                     ▼
              .venv（可搬迁）
```

---

## 4. 模块职责

| 文件 | 职责 | 关键点 |
|---|---|---|
| `src/main.rs` | CLI 定义与命令分发 | `--offline` 全局开关；`run` 注入 PATH |
| `src/pep440.rs` | 版本解析、排序、约束匹配 | 预发布排序、`~=`、`==1.2.*`、本地版本 |
| `src/pep508.rs` | 依赖表达式与 marker 求值 | `and/or/not/in`、extras、名称规范化 |
| `src/tags.rs` | 平台信息与 wheel 兼容标签 | cpXY / abi3 / py3-none-any 排序 |
| `src/http.rs` | HTTP + 磁盘缓存 + 下载校验 | 缓存是离线模式的前提 |
| `src/index.rs` | Simple 索引与 PEP 658 元数据 | JSON 优先，HTML 兜底 |
| `src/resolver.rs` | 回溯求解 | 候选缓存、回溯预算 |
| `src/lock.rs` | 锁文件读写 | TOML，人可读可 diff |
| `src/wheel.rs` | wheel 解压、分类、链接、入口生成 | 两阶段：staging → prefix |
| `src/install.rs` | 同步、增量 diff、RECORD 卸载 | 幂等 |
| `src/python.rs` | 解释器获取与布置 | PBS `install_only` |
| `src/prefix.rs` | 前缀布局、元数据、分发器、激活脚本 | 不变量落地处 |
| `src/bundle.rs` | 导出/导入/物化/校验 | 逐文件 sha256 |
| `src/verify.rs` | 可搬迁性自检 | 三类违规检测 |
| `src/bin/love_shim.rs` | 原生入口启动器 | 仅靠自身路径推导；调用 `Scripts/python.exe`（venv 解释器） |
| `src/progress.rs` | uv 风格多行彩色进度条 | 标题行（含合计速度）+ 每个活跃下载一条进度条（体积 + 单包速度），光标上移原地刷新；非终端/窄终端自动降级为逐行日志 |
| `src/format.rs` | TOML 格式化 | 解析后重排，保留键顺序，注释不保留 |
| `src/cache.rs` | 缓存清理 | 逐项统计体积后稳健删除 |
| `src/util.rs` | 目录、哈希、稳健删除、路径归一 | Windows 只读文件处理 |

---

## 5. 关键机制

### 5.1 索引与元数据：只取「元数据」，不取整包

解析阶段需要知道每个候选版本的依赖，但不需要 wheel 本体。

1. 请求 `https://pypi.org/simple/<name>/`，`Accept: application/vnd.pypi.simple.v1+json`（PEP 691）；
2. 每条文件记录里的 `data-dist-info-metadata`（PEP 658）表示存在旁挂元数据；
3. 只请求 `<wheel-url>.metadata`，读 `Requires-Dist` / `Requires-Python`；
4. 索引页与 `.metadata` 都进磁盘缓存，断网后仍可复算。

> 工程上还有一条隐含假设：**同一版本的所有 wheel 的依赖必须一致**。有了它，一个版本的多个平台 wheel 只需一次元数据请求。

### 5.2 求解

- 只针对**当前平台 + 当前解释器**求解（不做 universal 多平台解析）；
- 只接受 wheel，不做 sdist 构建；
- 候选排序：版本降序 → 同版本取平台标签最优的 wheel；
- 冲突处理：回溯到上一个决策点换更低版本，回溯次数有上限（防死循环）；
- marker 求值基于目标解释器版本与平台；extras 通过「按单个 extra 分别求值」展开。

### 5.3 安装：三阶段

```
wheel 文件 → ① 下载到 ~/.love/cache/wheels（校验 sha256）
           → ② 解压到 ~/.love/cache/stage/v2/<sha256>/
                 ├── site-packages/   （普通文件，含 dist-info）
                 ├── scripts/         （.data/scripts）
                 ├── include/         （.data/headers）
                 └── root/            （.data/data）
           → ③ 硬链接进前缀（跨盘自动退化为复制）
```

两阶段的意义：

1. **同一 wheel 只解压一次**，多个环境共享同一份实体；
2. **导出时必须物化**，否则迁移包会隐式依赖源机器的全局缓存（见 §5.6）。

安装时额外做两件事：

- 解析 `entry_points.txt`，为每个 `console_scripts` 生成入口启动器；
- 记录到 `love/prefix.json` 的 `packages` 列表，作为增量同步的基线。

**并行下载与进度条（对齐 `uv sync`）**：`sync` / `fetch` 先把待装 wheel 全部并行拉下来，再串行解压与链接——后两者是本地文件系统操作，并行收益有限。

- **并发度按 CPU 核数估算**：网络下载是高 IO 等待场景，默认并发 = `CPU 逻辑核数 × 4`（夹取到 4~24），可用 `LOVE_JOBS` 覆盖；不再写死 8。经验依据：IO 密集型任务线程数 ≈ `核数 × (1 + IO 等待/计算)`，纯网络等待可放到 4×~10×，故取 4× 作为稳妥起点。
- **进度条为 uv 风格的多行原地刷新**：第一行是标题 `⠋ 下载依赖包  (18/24)  12.3 MiB/s`（旋转图标 / 完成 ✔ / 失败 ✖ + 标题 + 完成数/总数 + 全部在下载包的合计速度），其下每个**正在下载**的包各占一行 `name  ━━━━━━━━━━━━  3.31 MiB/6.01 MiB  1.24 MiB/s`；单包速度是 200ms 采样窗口的瞬时速度再做指数平滑（0.7 旧值 + 0.3 新值），未采到样本时显示 `--`。已完成的包从列表消失（只体现在标题计数里），失败的包保留一行红字，避免屏幕被已完成条目占满。由独立 ticker 线程按 90ms 用「光标上移 + 清行」重绘整块区域，结束后整段擦除；重绘用单把锁把「渲染 → 输出 → 行数记账」串行化，避免 ticker 与下载线程并发重绘时按过期行数上移、在屏幕上残留重复的标题与进度行；终端过窄时优先保住体积与速度、放弃进度条。
- **降级**：终端不支持 ANSI、宽度不足 60 列或输出被重定向（非 TTY）时，自动退化为逐行日志（每完成一个包落一行 `✔ 包名 体积  (平均速度)`）；老 conhost 缺字形时图标与进度条回退为 ASCII（`+` / `=` / `|/-\`）。

**分段并行下载（大 wheel）**：单个 wheel ≥64MB 且服务器支持 HTTP Range 时（HEAD 探测 `Accept-Ranges: bytes`），自动切为**分段并行下载**——并发 worker 数 = `CPU 逻辑核数 × 2`（夹取到 4~16，每段 32MB，预分配文件、按偏移分区写入，无需二次合并拷贝）；分段失败或服务器不按 206 返回时自动回退单线程。最终文件统一走 sha256 校验，分段内容正确性由锁文件哈希兜底。CUDA 版 torch（约 2.5GB）等超大 wheel 因此可充分利用带宽。

### 5.4 可重定位：零绝对路径不变量

**会坏的地方**与对策：

| 典型破坏点 | venv 的做法 | love 的做法 |
|---|---|---|
| 解释器定位 | `pyvenv.cfg` 写 `home=/abs/...` | 前缀自带完整 CPython，`sys.prefix` 由可执行文件位置推导 |
| 入口脚本 | shebang 写死绝对路径 | 原生 `.exe` 启动器按自身路径推导前缀；或相对 shim |
| `.pth` / 文本内嵌路径 | 可能残留 | `verify` 扫描并报错 |
| 依赖实体 | 硬链接到全局缓存 | 导出时逐文件物化 |
| 符号链接 | 指向外部 | `verify` 检测跨前缀链接 |

**不变量**：前缀内由 love 生成的所有文件都不得包含绝对路径。因此：

- 入口脚本只有两种形态，都不含绝对路径：
  - Windows：`Scripts/<命令>.exe` —— 运行时由 `current_exe()` 得到 `Scripts` 目录，再取父目录作为前缀；
  - POSIX：`bin/<命令>` —— `exec "$(dirname "$0")/../bin/python3" "$(dirname "$0")/../love/_run.py" <名称>`。
- 入口点名称不写死在脚本里，而是**从启动器自身的文件名**得到，再交给 `_run.py` 用 `importlib.metadata` 解析；
- 激活脚本用 `$PSScriptRoot` / `$(dirname "$0")`，不用绝对路径。

**自检规则**（`love verify`）扫描三类问题：

1. 文本文件中出现当前前缀的绝对路径；
2. 指向前缀外部的符号链接；
3. 绝对 shebang（`#!C:\...` 或 `#!/usr/...`）。

任一条命中即退出码 2，可直接挂到 CI。

### 5.5 入口点分发

```
Scripts\pygmentize.exe
        │  ① 由文件名得到 "pygmentize"
        ▼
python.exe  love\_run.py  pygmentize  [原始参数]
        │  ② sys.argv.pop(1)，并令 sys.argv[0] = 入口名
        ▼
importlib.metadata.entry_points(name="pygmentize") → ep.load()()
```

好处：一个 278 KB 的启动器可被复制成任意多个命令；升级解释器或移动目录都不需要重写任何脚本。

**IDE 识别（PyCharm）**：`sync` 会生成标准 venv 的两件套——`pyvenv.cfg`（`home` 指向前缀**自身**，自包含）和 `Scripts/python.exe`（复制 CPython 的 **venvlauncher**，即 `Lib/venv/scripts/nt/venvlauncher.exe`，与标准 `-m venv` 产物一致）。PyCharm 按标准 venv 布局即可识别；若未自动配置，手动 *Add Interpreter → Existing* 选择 `.venv/Scripts/python.exe`。`pyvenv.cfg` 是**唯一**含绝对路径的生成物：`sync` 重写、`export` 排除、`import` 重建、`verify` 豁免；手动整目录拷贝后需重跑 `love sync` 刷新（与 uv 的 venv 同一限制）。注意 love 环境不内置 pip，装包请走 `love add`。

**终端自动激活**：`sync` 还会生成 `Scripts/Activate.ps1`、`activate.bat`、`deactivate.bat`（纯 ASCII，路径全部由脚本位置推导），PyCharm 打开内置终端时自动激活环境，提示符显示 `(项目名)` 前缀，与 uv 行为一致。

### 5.6 离线迁移

导出（`love export`）：

1. 以「物化」方式复制前缀（硬链接全部变成实体文件）到 `env/`；
2. 复制 `love.lock`；
3. `--with-wheels` 时把用到的 wheel 一起放进 `wheels/`（便于目标机重建或在同平台改造）；
4. 对**每个文件**计算 sha256，写入 `bundle.json`；
5. 目标是 `*.tar.gz` 时先导出到临时目录再打包（压缩后体积约为原环境的 1/3）。

导出全程有进度显示：`物化环境文件` → `复制 wheel 缓存`（`--with-wheels` 时）→ `压缩打包`
（目标为 `*.tar.gz` 时），每步都是多行原地刷新（标题带完成数/总数与实时速度、单行带进度条与
已处理/总量），非终端环境自动退化为逐行日志。

导入（`love import`）：

1. 解包（如是压缩包）；
2. 按 `bundle.json` 逐个校验 sha256，**任一不匹配即拒绝落地**；
3. 复制 `env/` 到目标位置；
4. 对落地结果跑一次 `verify` 自检，确认无绝对路径残留。

两种运输形态：

| 形态 | 适用场景 | 示例 |
|---|---|---|
| 目录 | U 盘、内网共享盘、rsync | `love export D:\handoff\env-bundle --with-wheels` |
| 单文件 | 邮件/网盘/审批流传输 | `love export env.tar.gz --with-wheels` |

> 最轻的用法：连 `love` 都不需要，直接把 `.venv` 目录拷到目标机就能跑——
> 因为不变量保证它自包含；`love verify` 只用于「确认没坏」。

### 5.7 增量同步（幂等）

`love sync` 的逻辑：

```
0. 缺 love.lock 或 love.toml 比 lock 新 → 先自动解析并写回 lock（无需手动 love lock）
锁文件包集合 W，前缀已记录集合 C
1. 若前缀不存在 / 解释器版本不符 / 平台不符 / --rebuild → 整体重建
2. C 中不属于 W 的包 → 按 RECORD 逐文件删除（含其入口脚本）
3. 筛出待装集合：已装且 dist-info 存在 → 跳过；版本不同 → 先卸后装
4. 待装 wheel 并行下载（默认 CPU 核数 ×4，夹取 4~24，彩色多行进度条）
5. 串行解压 staging、链接进前缀，重写 prefix.json
```

`RECORD` 的路径是相对 `site-packages` 的，可能含 `../../../Scripts/xxx`，因此按词法归一化后还要校验「仍在前缀内部」，避免误删外部文件。

实测：新增一个包只装 1 个（6 个文件），删除一个包只删 1 个，其余 539 个文件零改动。

---

## 6. 数据格式

### 6.1 `love.toml`（项目清单）

```toml
[project]
name = "demo"
requires-python = ">=3.14"
dependencies = [
  "rich>=13.7",
  "pygments>=2.17",
  "httpx[socks]>=0.27 ; sys_platform != 'emscripten'",
]

# 可选：索引源配置
[tool.love]
# 覆盖主索引（默认 https://pypi.org/simple，也可用 LOVE_INDEX_URL 环境变量覆盖）
# index-url = "https://pypi.tuna.tsinghua.edu.cn/simple"
# CPython 下载加速前缀（也可用 love cpython config 交互配置；可含 {url} 占位符）
# cpython-mirror = "https://gh-proxy.com"
# 额外索引，与主索引合并候选（包不存在时自动跳过，404/403 均容忍）
extra-index-urls = ["https://download.pytorch.org/whl/cu126"]

# 包级索引绑定：指定包只从该索引解析（CUDA 版 torch 必须配置，
# 否则 PyPI 上版本号更高的 CPU 版总会胜出）
[tool.love.sources]
torch = "https://download.pytorch.org/whl/cu126"
```

- 只支持 PEP 621 的 `project.name` / `project.requires-python` / `project.dependencies` 三个字段；
- 依赖字符串走 PEP 508（版本约束、extras、marker 都支持）；
- `requires-python` 的最低版本号会被用来挑选解释器（`>=3.14` → 取 3.14）；
- `[tool.love]` 为可选索引配置：`index-url` 覆盖主索引、`extra-index-urls` 增加合并索引、`[tool.love.sources]` 做包级索引绑定（PyTorch CUDA、私有源等场景）。
- 主索引可用 `love mirrors ls` 查看、`love mirrors config` 交互式切换（内置清华、阿里、腾讯、中科大、华为、网易及官方源，也支持自定义 URL）。只改写 `index-url`，保留额外索引与包级绑定。
- CPython 加速源可用 `love cpython ls` 查看、`love cpython config` 交互式切换。`cpython-mirror` 同时作用于 GitHub 发布元数据与安装包 URL，加速失败会回退官方地址；`LOVE_CPYTHON_MIRROR` 环境变量优先于项目配置。已有本地解释器不会重复下载。
- 未显式配置 `cpython-mirror` 时，下载会使用 `love github search` 探测出的全局加速源；该命令每次执行都重新探测，结果写入 `~/.love/config.toml` 的 `[github]`（`api-mirrors` 代理 GitHub API，`asset-mirrors` 代理 release 资源，按延迟排序）。显式配置优先于全局探测结果。
- 以上清单改写命令均不保留注释与自定义排版。

### 6.2 `love.lock`（锁文件）

```toml
version = 1
requires-python = ">=3.14"
python = "3.14.10"
platform = "x86_64-pc-windows-msvc"

[[package]]
name = "rich"
version = "15.0.0"
filename = "rich-15.0.0-py3-none-any.whl"
url = "https://files.pythonhosted.org/packages/.../rich-15.0.0-py3-none-any.whl"
sha256 = "0b5c2f..."
requires-dist = [
  "markdown-it-py>=2.2.0",
  "pygments<3.0.0,>=2.13.0",
]
```

- `python` 与 `platform` 记录这份解对应的运行环境，`sync` 发现不匹配会自动重建前缀；
- `filename` 已确定到具体 wheel，因此锁文件本身即可描述「装哪个文件」；
- 锁文件是人可读的 TOML，便于 code review 与 diff。

### 6.3 `love/prefix.json`（前缀元数据）

```json
{
  "format": 1,
  "python": "3.14.10",
  "platform": "x86_64-pc-windows-msvc",
  "created": "1765321200",
  "packages": [
    { "name": "markdown-it-py", "version": "4.0.0" },
    { "name": "pygments", "version": "2.21.0" },
    { "name": "rich", "version": "15.0.0" }
  ]
}
```

增量同步的基线；迁移后也能据此核对「环境里到底装了什么」。

### 6.4 `bundle.json`（迁移包清单）

```json
{
  "format": 1,
  "created": "1765321200",
  "python": "3.14.10",
  "platform": "x86_64-pc-windows-msvc",
  "lock_sha256": "9f2c...",
  "file_count": 1903,
  "total_bytes": 153271040,
  "files": [
    { "path": "env/Lib/site-packages/rich/__init__.py", "size": 1024, "sha256": "ab12..." },
    { "path": "wheels/rich-15.0.0-py3-none-any.whl", "size": 245678, "sha256": "cd34..." }
  ]
}
```

`path` 始终相对于迁移包根目录，导入时逐个重算哈希比对。

---

## 7. 命令参考

全局参数：`--offline`（等价于 `LOVE_OFFLINE=1`），所有命令可用。

| 命令 | 作用 |
|---|---|
| `love init [路径] [--name N] [--python 3.14]` | 初始化 uv 风格项目脚手架：创建 `love.toml`、`.python-version`、`.gitignore`、`main.py`；路径默认当前目录，不存在则创建；`love.toml` 已存在则拒绝初始化，其余已有文件保留不覆盖 |
| `love lock` | 解析依赖并写 `love.lock`（通常**不必手动执行**：`love sync` 会在缺 lock 或 `love.toml` 比 lock 新时自动解析） |
| `love add <依赖>... [--no-sync]` | 添加依赖：更新 `love.toml` 与 `love.lock`，**默认自动 `sync` 安装到 `.venv`**（`--no-sync` 只更新文件）；同名依赖更新约束，可一次多个；裸名称自动回填 `>=解析版本`；先试解，求解失败则两个文件都不改动 |
| `love torch config [--cpu \| --cuda <版本>]` | 一键配置 torch 安装源：无参数进入交互式选择（CPU / cu126 / cu128 / cu130 / 自定义），自动写入 `[tool.love]` 的索引与 `[tool.love.sources]` 绑定；`--cpu` 解除绑定，`--cuda cu126` 直接指定。配置后执行 `love lock && love sync` 生效 |
| `love mirrors ls` | 列出内置国内 PyPI 镜像（清华、阿里、腾讯、中科大、华为、网易）与官方源，并用 `*` 标记当前主索引；无 `love.toml` 时也可使用 |
| `love mirrors config` | 方向键菜单交互式选择主索引：`↑/↓` 移动高亮、`Enter` 确认、`Esc` 取消，默认定位当前镜像（含自定义 URL）；移动时默认播放提示音；写回 `love.toml` 的 `[tool.love] index-url`，选择官方源则移除该字段恢复默认；保留 CUDA 额外索引和包级绑定 |
| `love cpython ls` | 列出内置 CPython GitHub 加速源与官方直连，并用 `*` 标记当前源；无 `love.toml` 时也可使用 |
| `love cpython config` | 方向键菜单选择 CPython 加速源：`↑/↓` 移动、`Enter` 确认、`Esc` 取消，支持自定义前缀及 `{url}` 占位符；移动时默认播放提示音；写入 `[tool.love] cpython-mirror`，选择官方源则移除该字段；加速失败回退官方 GitHub |
| `love audio config <on\|off>` | 开启/关闭方向键选择提示音，默认开启；全局写入 `~/.love/config.toml` 的 `audio = true/false`（`LOVE_HOME` 可改变根目录），不修改项目配置 |
| `love github search` | 每次执行都会并发查询并探测全部内置 GitHub 加速源（发布信息 API + release 资源两项能力分别探测，单次超时 10s），把可用结果按延迟写入 `~/.love/config.toml` 的 `[github]`；CPython 下载据此顺序优先尝试，失败回退官方 GitHub；探测不到可用源时清空该配置 |
| `love sync [--rebuild]` | 让环境与锁文件一致（增量、幂等）。**只需 `love.toml`**：缺 `love.lock` 或 `love.toml` 比 lock 新（手动改过依赖/索引）时自动先解析并写回 lock，无需先 `love lock` |
| `love fetch` | 只下载 wheel 到缓存，不建环境（预热离线） |
| `love run [命令] [参数...]` | 在前缀环境中执行命令；**无参数直接启动 Python（交互式）**，`love run x.py` 等价于 `python x.py` |
| `love list` | 列出环境中已安装的包 |
| `love verify` | 可搬迁性自检（有违规退出码 2） |
| `love export <路径> [--with-wheels] [--force]` | 导出迁移包（目录或 `*.tar.gz`） |
| `love import <路径> [--to 目录] [--force] [--no-verify]` | 导入迁移包并自检 |
| `love python list` / `love python install <版本>` | 查看/下载解释器 |
| `love cache clear [--all]` | 清空缓存（wheel、staging、索引、解释器压缩包、临时目录）；`--all` 连同已下载的 CPython 解释器一起删除 |
| `love venv rm [-f]` | 删除当前项目的 `.venv`；有进程正在使用它时先列出 PID / 进程名 / 路径并询问是否终止（回车或 `n` 取消），`-f` 直接终止后删除 |
| `love doctor` | 打印版本、路径、平台、锁文件概况 |
| `love format <路径>` | 就地格式化 `.toml`（如 `love.toml`）：规范等号空格、数组多行缩进、去 BOM，保留键顺序，幂等（**注释不保留**） |

### 7.1 常用示例

```powershell
# 1. 新建项目（生成 love.toml、.python-version、.gitignore、main.py）
love init demo --python 3.14
Set-Location demo

# 2. 编辑 love.toml 的 dependencies 后直接 sync（自动解析并写 love.lock）
love sync

# 2b. 或者直接添加依赖（自动更新 love.toml + love.lock 并 sync）
love add "rich>=13.8" six

# 3. 在环境里跑东西
love run                          # 直接进入 Python 交互式
love run script.py                # 等价于 python script.py
love run python -c "import rich; print(rich.__version__)"
love run pygmentize -V

# 4. 导出（两种形态）
love export D:\handoff\demo-env --with-wheels
love export demo-env.tar.gz --with-wheels

# 5. 目标机（可完全断网）
love import D:\handoff\demo-env --to .venv

# 6. 自检
love verify

# 7. 格式化项目清单（统一排版，注释不保留）
love format love.toml

# 8. 安装 CUDA 版 torch：一条命令选择 CPU / CUDA（自动写入索引绑定）
love torch config            # 交互式选择 CPU / cu126 / cu128 / cu130 / 自定义
love torch config --cuda cu126
love torch config --cpu      # 切回 CPU 版
# 配置后重新 lock + sync（PyTorch 索引版本可能滞后于 PyPI，约束不要高于其最新版）
love add torch

# 9. 查看并交互式切换国内 PyPI 镜像
love mirrors ls
love mirrors config          # ↑/↓ 选择，Enter 确认，Esc 取消；下次 love sync 自动按新源重新解析

# 10. 查看并交互式切换 CPython 下载加速源
love cpython ls
love cpython config          # 同样支持 ↑/↓、Enter、Esc；仅新下载解释器时使用
love audio config off        # 关闭方向键提示音（love audio config on 重新开启）

# 11. 探测 GitHub 加速源（结果写入全局配置，之后下载 CPython 自动使用）
love github search

# 12. 删除项目的 .venv（被进程占用时先列出并询问；-f 直接终止）
love venv rm
```

### 7.2 环境变量

| 变量 | 作用 |
|---|---|
| `LOVE_HOME` | 覆盖全局目录（默认 `~/.love`），便于隔离测试 |
| `LOVE_OFFLINE=1` | 全局离线：只用缓存，缺东西直接报错 |
| `LOVE_INDEX_URL` | 覆盖索引地址（默认 `https://pypi.org/simple`），可指向内网镜像 |
| `LOVE_CPYTHON_MIRROR` | 覆盖 CPython 下载加速前缀，优先于 `love.toml` 的 `cpython-mirror` |
| `LOVE_PREFIX` | `love run` 时注入给子进程，值为当前前缀 |
| `LOVE_JOBS` | wheel 下载并发数（默认 CPU 核数 ×4，夹取 4~24） |
| `NO_COLOR` / `FORCE_COLOR` | 关闭 / 强制开启进度条颜色（遵循通用终端约定） |

### 7.3 退出码

| 码 | 含义 |
|---|---|
| 0 | 成功 |
| 1 | 一般错误（网络、解析、校验失败等，stderr 有中文说明） |
| 2 | `verify` 发现可搬迁性违规 |
| 其它 | `love run` 透传子进程退出码 |

---

## 8. 典型工作流

### 8.1 方案 A：整目录搬运（最轻，适合内网 U 盘）

```powershell
# 开发机
love lock
love sync
love verify                      # 确认无绝对路径残留
Compress-Archive -Path .venv -DestinationPath demo-env.zip

# 目标机
Expand-Archive demo-env.zip -DestinationPath D:\apps\demo
D:\apps\demo\.venv\python.exe -c "import rich; print('ok')"
```

不需要在目标机安装 `love`，也不需要联网。

### 8.2 方案 B：带校验的迁移包（推荐）

```powershell
# 开发机
love export demo-env.tar.gz --with-wheels

# 目标机
love import demo-env.tar.gz --to D:\apps\demo\.venv
love verify
```

导入时会逐文件比对 sha256，中途损坏或被篡改会直接拒绝。

### 8.3 方案 C：目标机重建（适合要换 Python 小版本或做审计）

迁移包里带了 `wheels/` 时，可以把它们放进目标机的 wheel 缓存，再按锁文件重建：

```powershell
# 目标机：先准备解释器（可从源机整体拷 ~/.love/python）
love python install 3.14

# 把迁移包里的 wheel 放进缓存，然后完全离线重建
Copy-Item D:\handoff\demo-env\wheels\*.whl "$env:USERPROFILE\.love\cache\wheels\"
love sync --offline --rebuild
```

> 本期索引只支持 HTTP(S)，`file://` 本地索引尚未实现，因此离线重建走「缓存命中」而不是「本地索引」。

### 8.4 内网镜像

```powershell
$env:LOVE_INDEX_URL = "https://mirrors.example.com/pypi/simple"
love lock
```

索引页与 `.metadata` 会缓存到 `~/.love/cache/http`，之后该机器可切到 `--offline` 复算。

---

## 9. 故障排查

| 现象 | 原因 | 处理 |
|---|---|---|
| `离线模式下缺少缓存: …` | 该 URL 从未在线访问过 | 先在线跑一次 `lock` / `sync` / `fetch` |
| `哈希校验失败` | 迁移包被改动或传输损坏 | 重新 `export`；确认没有中间环节改文件 |
| `目标目录非空` | 目标已有内容 | 确认后加 `--force` |
| `没有可用的兼容 wheel` | 该版本只发了 sdist 或平台不匹配 | 换版本；本期不支持源码构建 |
| `求解回溯次数超过上限` | 约束互相拉扯 | 显式收敛版本约束（如固定某个包的版本） |
| `无法解析依赖 …` | 依赖声明里有不支持的写法 | 检查 `Requires-Dist` 内容；直接 URL 依赖会被跳过 |
| `love-shim: 找不到解释器` | 前缀被裁剪或只拷了 Scripts | 拷完整 `env/` 目录 |
| Windows 上删除环境失败 | 文件只读（PBS 解压特性） | 已内置解除只读；若仍失败检查进程占用 |
| `love run` 找不到命令 | 命令不在 `Scripts/`，也不在 PATH | 用 `love run python -m <模块>` 或安装对应包 |

---

## 10. 设计取舍与已知限制

### 10.1 有意为之的取舍

| 取舍 | 原因 |
|---|---|
| 自带完整 CPython（约 49 MB 下载 / 更占磁盘） | 换取 `sys.prefix` 自推导，这是可搬迁的地基 |
| 只装 wheel | 源码构建会引入编译器与不确定性，破坏「同锁同结果」 |
| 只解当前平台 | universal 解析需要 fork 求解器，复杂度陡增，本期不做 |
| 入口用 .exe 启动器而非 shebang | Windows 只认 PE；且启动器可自解析路径 |
| 导出时全部物化复制 | 硬链接会让迁移包隐式依赖源机缓存 |

### 10.2 已知限制

1. 不支持 sdist 构建（没有 `setup.py` / `pyproject.toml` 构建流程）；
2. 不支持 universal 锁文件，`love.lock` 与平台绑定；
3. extras 只在直接依赖上展开，已选中包的额外 extras 不二次展开；
4. 无 workspace / dependency-groups / 依赖覆盖语法；
5. 求解器是带回溯预算的贪心，不是完整 PubGrub，复杂冲突可能提前报错；
6. 没有包签名验证，只有 sha256 完整性校验（与锁文件一致）；
7. Linux/macOS 代码路径已实现但未在真机验证。

---

## 11. 后续路线

1. **sdist 构建**：PEP 517 隔离构建 + 构建依赖自身的求解（需要两层解析）；
2. **universal 解析**：按 marker 分叉求解，锁文件记录 `resolution-markers`；
3. **增量下载优化**：按需拉取 `.metadata` 的并发与去重；
4. **内网镜像协议**：`file://` 索引完善、离线 wheelhouse 一键生成；
5. **环境差异对比**：`love diff <bundle>` 输出两个环境的包差异；
6. **签名与合规**：可选的 bundle 签名（Ed25519），用于强管控内网。

---

## 12. 附录

### 12.1 不变量清单

| 编号 | 不变量 | 检查方式 |
|---|---|---|
| I1 | 前缀内生成物不含绝对路径 | `love verify` |
| I2 | 入口启动器不含入口名以外的硬编码 | 代码审查 / `verify` |
| I3 | 前缀内无指向外部的符号链接 | `love verify` |
| I4 | 迁移包内每个文件的 sha256 与清单一致 | `love import` |
| I5 | `sync` 后前缀内容与 `love.lock` 一致 | `sync` 的 diff + `prefix.json` |
| I6 | 同一 wheel 的 staging 只解压一次 | `cache/stage/v2/<sha256>/love-stage.json` |

### 12.2 实测参考（Windows 11 / x86_64）

| 指标 | 数值 |
|---|---|
| 依赖规模 | rich + pygments → 4 个包 |
| 解释器下载 | Python 3.14.10，49.1 MB |
| 环境体积 | 1903 个文件 / 146.2 MB |
| 安装方式 | 539 个文件硬链接，0 复制 |
| 整目录复制耗时 | 约 1.5 s |
| 迁移包（tar.gz） | 46.7 MB |
| 导入校验 | 1903 个文件逐个 sha256 |
| 增量新增一个包 | 6 个文件，其余零改动 |
| 单元测试 | 51 个（PEP 440 / PEP 508 / wheel 解析 / 标签匹配 / 进度条多行渲染与速度 / 分段下载 / TOML 格式化 / 清单改写 / 依赖版本回填 / torch 配置 / PyPI 与 CPython 镜像配置 / 项目初始化 / 音频配置与菜单导航 / GitHub 加速源探测 / venv 占用进程解析） |

### 12.3 快速验证清单（发布前）

```powershell
cargo build --release
cargo test
love init smoke --python 3.14
love lock && love sync
love run python -c "import sys; print(sys.prefix)"
love verify
love export ..\smoke.tar.gz --with-wheels --force
$env:LOVE_HOME="..\.love-clean"; $env:LOVE_OFFLINE="1"
love import ..\smoke.tar.gz --to .venv
love run python -c "import sys; print('ok', sys.prefix)"
```