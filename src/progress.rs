//! 终端进度显示：对齐 `uv sync` 的**多行原地刷新**风格。
//!
//! 屏幕上同时画：
//! - 一行标题：`⠋ 下载依赖包  (18/24)`（旋转图标 / 完成✔ / 失败✖ + 标题 + 完成数/总数）；
//! - 每个**正在下载**的包各占一行：`name  ━━━━━━━━━━━━  3.31 MiB/6.01 MiB`。
//!
//! 取舍：
//! 1) 只有 stderr 是终端、支持 ANSI 且宽度足够时才「就地刷新」；否则退化成逐行日志；
//! 2) 绘制交给独立的 ticker 线程，下载线程只改计数器，避免多线程抢终端；
//! 3) 已完成的包从列表里消失（只体现在标题计数里），失败的包保留一行红字，
//!    避免屏幕被已完成条目占满；
//! 4) 结束后整段擦除，让终端回到干净状态。

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::util;

const RESET: &str = "\x1b[0m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const CYAN: &str = "\x1b[36m";
const TRACK: &str = "\x1b[90m";
const HIDE_CURSOR: &str = "\x1b[?25l";
const SHOW_CURSOR: &str = "\x1b[?25h";

/// 等宽字体缺字时（老 conhost + Consolas）用 ASCII 兜底，避免画出一排方框
const SPINNER_FANCY: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_PLAIN: [&str; 4] = ["|", "/", "-", "\\"];
/// 进度条最小/最大列宽（标题与体积之外的剩余空间分配给它）
const BAR_MIN_W: usize = 12;
const BAR_MAX_W: usize = 40;
/// 包名列宽夹取范围
const NAME_MIN_W: usize = 8;
const NAME_MAX_W: usize = 18;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Pending,
    Running,
    Done,
    Failed,
}

struct Slot {
    label: String,
    total: u64,
    done: u64,
    status: Status,
    note: String,
    started: Option<Instant>,
    elapsed: Duration,
    /// 最近一次采样时间与字节数，用于估算瞬时速度
    last_sample: Option<(Instant, u64)>,
    /// 平滑后的下载速度（字节/秒）
    speed: f64,
}

struct Inner {
    slots: Mutex<Vec<Slot>>,
    /// 当前屏幕上已绘制的行数（含标题行），0 表示屏幕干净
    drawn_lines: Mutex<usize>,
    tick: Mutex<u64>,
    /// 串行化「渲染 → 输出 → 行数记账」：下载线程的 begin/settle 与 ticker
    /// 线程会并发重绘，不加锁时两个线程可能都用过期的 drawn_lines 重绘，
    /// 光标上移的步数和屏幕上的实际行数对不上，残留出重复的标题与进度行。
    paint: Mutex<()>,
    title: String,
    tty: bool,
    color: bool,
    fancy: bool,
    width: usize,
}

/// 一组任务共享同一块多行进度显示。
pub struct MultiProgress {
    inner: Arc<Inner>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    cursor_hidden: bool,
}

/// 单个任务的句柄，可跨线程克隆使用
#[derive(Clone)]
pub struct Bar {
    inner: Arc<Inner>,
    idx: usize,
}

impl MultiProgress {
    /// 默认标题的便捷构造器（当前所有调用方都显式传标题，保留以便复用）
    #[allow(dead_code)]
    pub fn new() -> MultiProgress {
        Self::with_title("处理中")
    }

    pub fn with_title(title: impl Into<String>) -> MultiProgress {
        // Windows 控制台打不开 VT 时不能原地刷新，否则转义序列会原样打印；
        // 终端太窄则直接退回逐行日志。
        // LOVE_PROGRESS_FORCE_TTY=1 供自动化验证强开多行模式（输出可被重定向抓取）。
        let width = terminal_width();
        let forced = std::env::var("LOVE_PROGRESS_FORCE_TTY")
            .map(|v| v == "1")
            .unwrap_or(false);
        let tty = forced || (std::io::stderr().is_terminal() && ansi_supported() && width >= 60);
        let color = tty && color_allowed();
        let inner = Arc::new(Inner {
            slots: Mutex::new(Vec::new()),
            drawn_lines: Mutex::new(0),
            tick: Mutex::new(0),
            paint: Mutex::new(()),
            title: title.into(),
            tty,
            color,
            fancy: fancy_glyphs(),
            width,
        });

        let stop = Arc::new(AtomicBool::new(false));
        let handle = if tty {
            let worker = inner.clone();
            let flag = stop.clone();
            Some(std::thread::spawn(move || {
                while !flag.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(90));
                    if flag.load(Ordering::Relaxed) {
                        break;
                    }
                    worker.repaint();
                }
            }))
        } else {
            None
        };

        let mut mp = MultiProgress {
            inner,
            stop,
            handle,
            cursor_hidden: false,
        };
        mp.hide_cursor();
        mp
    }

    /// 注册一个任务，返回可跨线程更新的句柄
    pub fn add(&self, label: impl Into<String>) -> Bar {
        let mut slots = self.inner.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots.push(Slot {
            label: sanitize(&label.into()),
            total: 0,
            done: 0,
            status: Status::Pending,
            note: String::new(),
            started: None,
            elapsed: Duration::ZERO,
            last_sample: None,
            speed: 0.0,
        });
        Bar {
            inner: self.inner.clone(),
            idx: slots.len() - 1,
        }
    }

    fn hide_cursor(&mut self) {
        if self.inner.tty && self.inner.color && !self.cursor_hidden {
            write_err(HIDE_CURSOR);
            self.cursor_hidden = true;
        }
    }

    fn stop_ticker(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    /// 停止刷新并擦除进度行，让终端回到干净状态
    pub fn finish(&mut self) {
        self.stop_ticker();
        if self.inner.tty {
            self.inner.erase();
        }
        self.restore_cursor();
    }

    /// 与 `finish` 同义：多行显示下都是「擦除后交还屏幕」
    pub fn finish_and_clear(&mut self) {
        self.finish();
    }

    fn restore_cursor(&mut self) {
        if self.cursor_hidden {
            write_err(SHOW_CURSOR);
            self.cursor_hidden = false;
        }
    }
}

impl Drop for MultiProgress {
    fn drop(&mut self) {
        self.stop_ticker();
        self.restore_cursor();
    }
}

impl Bar {
    /// 开始任务，`total` 为 0 表示总大小未知
    pub fn begin(&self, total: u64) {
        self.update(|s| {
            s.total = total;
            s.status = Status::Running;
            if s.started.is_none() {
                s.started = Some(Instant::now());
            }
            s.last_sample = Some((Instant::now(), s.done));
            s.speed = 0.0;
        });
        // 立刻画一帧，让标题/进度条在首个 tick（≤90ms）之前就出现
        if self.inner.tty {
            self.inner.repaint();
        }
    }

    pub fn advance(&self, n: u64) {
        self.update(|s| {
            s.done = s.done.saturating_add(n);
            let now = Instant::now();
            match s.last_sample {
                Some((last_at, last_bytes)) => {
                    let dt = now.duration_since(last_at).as_secs_f64();
                    // 采样窗口太短时数值抖动大，累计满 200ms 再更新
                    if dt >= 0.2 {
                        let instant = s.done.saturating_sub(last_bytes) as f64 / dt;
                        // 指数平滑，避免个别卡顿让速度数字乱跳
                        s.speed = if s.speed <= 0.0 {
                            instant
                        } else {
                            s.speed * 0.7 + instant * 0.3
                        };
                        s.last_sample = Some((now, s.done));
                    }
                }
                None => s.last_sample = Some((now, s.done)),
            }
        });
    }

    pub fn done(&self, note: impl Into<String>) {
        let note = sanitize(&note.into());
        self.update(|s| {
            s.note = note;
            s.status = Status::Done;
            if s.total == 0 {
                s.total = s.done;
            }
            s.elapsed = s.started.map(|t| t.elapsed()).unwrap_or(Duration::ZERO);
        });
        self.settle();
    }

    pub fn fail(&self, note: impl Into<String>) {
        let note = sanitize(&note.into());
        self.update(|s| {
            s.note = note;
            s.status = Status::Failed;
            s.elapsed = s.started.map(|t| t.elapsed()).unwrap_or(Duration::ZERO);
        });
        self.settle();
    }

    fn update<F: FnOnce(&mut Slot)>(&self, f: F) {
        let mut slots = self.inner.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = slots.get_mut(self.idx) {
            f(slot);
        }
    }

    /// 状态变化时立刻刷新一次；非终端则直接落一行日志
    fn settle(&self) {
        if self.inner.tty {
            self.inner.repaint();
            return;
        }
        let slots = self.inner.slots.lock().unwrap_or_else(|e| e.into_inner());
        let Some(s) = slots.get(self.idx) else {
            return;
        };
        let icon = match (s.status, self.inner.fancy) {
            (Status::Failed, true) => "✖",
            (Status::Failed, false) => "x",
            (_, true) => "✔",
            (_, false) => "+",
        };
        let note = if s.note.is_empty() {
            let size = util::human_size(s.total.max(s.done));
            let secs = s.elapsed.as_secs_f64();
            if secs >= 0.1 {
                format!(
                    "{}  ({}/s)",
                    size,
                    iec_size((s.done as f64 / secs).round() as u64)
                )
            } else {
                size
            }
        } else {
            s.note.clone()
        };
        eprintln!("  {} {}  {}", icon, s.label, note);
    }
}

impl Inner {
    fn repaint(&self) {
        // 整个「取快照 → 输出 → 更新行数」必须在同一把锁里完成，
        // 否则 ticker 线程与下载线程会各自整块重绘，屏幕出现重复行
        let _guard = self.paint.lock().unwrap_or_else(|e| e.into_inner());
        let frame = {
            let slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            if slots.is_empty() {
                Vec::new()
            } else {
                let mut tick = self.tick.lock().unwrap_or_else(|e| e.into_inner());
                *tick += 1;
                self.render_frame(&slots, *tick)
            }
        };
        self.paint_frame(frame);
    }

    /// 擦除整块进度区域：传一个空帧即可（paint_frame 会清掉旧行并复位光标）
    fn erase(&self) {
        let _guard = self.paint.lock().unwrap_or_else(|e| e.into_inner());
        self.paint_frame(Vec::new());
    }

    /// 把 `frame` 画到屏幕上，并用光标上移覆盖掉上一帧。
    ///
    /// 约定：画完后光标停在「新帧最后一行的下一行、第 0 列」，下次重绘时
    /// 再按已绘行数上移回去。帧变短时要多清几行旧内容并把光标拉回。
    fn paint_frame(&self, frame: Vec<String>) {
        let old = *self.drawn_lines.lock().unwrap_or_else(|e| e.into_inner());
        let k2 = frame.len();
        let mut out = String::new();
        if old > 0 {
            // 回到上一帧顶部
            out.push_str(&format!("\x1b[{}A", old));
        }
        for line in &frame {
            out.push_str("\x1b[2K"); // 清整行，避免残留
            out.push_str(line);
            out.push('\n');
        }
        if k2 < old {
            // 帧变短：清掉下方残留的旧行
            for _ in k2..old {
                out.push_str("\x1b[2K\n");
            }
            // 光标回到「新帧下方」，保持与 drawn_lines 一致
            out.push_str(&format!("\x1b[{}A", old - k2));
        }
        if !out.is_empty() {
            write_err(&out);
        }
        *self.drawn_lines.lock().unwrap_or_else(|e| e.into_inner()) = k2;
    }

    /// 组装一帧：标题行 + 每个活跃（运行中/失败）任务一行
    fn render_frame(&self, slots: &[Slot], tick: u64) -> Vec<String> {
        let done = slots.iter().filter(|s| s.status == Status::Done).count();
        let failed = slots.iter().filter(|s| s.status == Status::Failed).count();
        let total = slots.len();
        let all_settled = done + failed == total;

        let icon: String = if failed > 0 && all_settled {
            (if self.fancy { "✖" } else { "x" }).to_string()
        } else if all_settled {
            (if self.fancy { "✔" } else { "+" }).to_string()
        } else {
            self.spinner(tick)
        };
        let style = if failed > 0 && all_settled {
            RED
        } else if all_settled {
            GREEN
        } else {
            CYAN
        };
        let total_speed: f64 = slots
            .iter()
            .filter(|s| s.status == Status::Running)
            .map(|s| s.speed)
            .sum();
        let mut header = format!(
            "  {} {}  ({}/{})",
            self.paint(style, &icon),
            self.title,
            done,
            total
        );
        if total_speed > 0.0 {
            header.push_str(&format!("  {}", speed_text(total_speed)));
        }
        let mut lines = vec![header];

        // 只展示运行中与失败的：已完成的从列表消失，仅体现在标题计数里
        let visible: Vec<&Slot> = slots
            .iter()
            .filter(|s| matches!(s.status, Status::Running | Status::Failed))
            .collect();
        if visible.is_empty() {
            return lines;
        }

        let name_col = visible
            .iter()
            .map(|s| disp_width(&s.label))
            .max()
            .unwrap_or(0)
            .clamp(NAME_MIN_W, NAME_MAX_W);
        let size_col = visible
            .iter()
            .filter(|s| s.status == Status::Running)
            .map(|s| disp_width(&size_text(s)))
            .max()
            .unwrap_or(0);
        let speed_col = visible
            .iter()
            .filter(|s| s.status == Status::Running)
            .map(|s| disp_width(&speed_text(s.speed)))
            .max()
            .unwrap_or(0);
        let bar_w = if size_col == 0 {
            0
        } else {
            // 缩进 + 名字 + 间隔 + 间隔 + 体积 + 间隔 + 速度
            let fixed = 2 + name_col + 2 + 2 + size_col + 2 + speed_col;
            if fixed + BAR_MIN_W > self.width {
                // 太窄：优先保住速度与体积，放弃进度条
                0
            } else {
                self.width.saturating_sub(fixed).clamp(BAR_MIN_W, BAR_MAX_W)
            }
        };

        for s in &visible {
            let name = fit(&s.label, name_col);
            if s.status == Status::Failed {
                let icon = if self.fancy { "✖" } else { "x" };
                let note = if s.note.is_empty() {
                    "失败"
                } else {
                    s.note.as_str()
                };
                lines.push(format!("  {}  {} {}", name, self.paint(RED, icon), note));
            } else {
                let ratio = if s.total > 0 {
                    (s.done as f64 / s.total as f64).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let size = size_text(s);
                let speed = speed_text(s.speed);
                if bar_w == 0 {
                    lines.push(format!(
                        "  {}  {:>width$}  {:>swidth$}",
                        name,
                        size,
                        speed,
                        width = size_col,
                        swidth = speed_col
                    ));
                } else {
                    let bar = self.render_bar(ratio, bar_w);
                    lines.push(format!(
                        "  {}  {}  {:>width$}  {:>swidth$}",
                        name,
                        bar,
                        size,
                        speed,
                        width = size_col,
                        swidth = speed_col
                    ));
                }
            }
        }
        lines
    }

    fn render_bar(&self, ratio: f64, width: usize) -> String {
        let filled = (ratio.clamp(0.0, 1.0) * width as f64).round() as usize;
        let filled = filled.min(width);
        // 进度条统一用 ━（BOX DRAWINGS HEAVY HORIZONTAL）对齐 uv：
        // Consolas / Cascadia 等现代等宽字体普遍支持，即便老终端缺盲文/✔
        // 字形时也不影响进度条本身的观感；只有旋转图标与 ✔/✖ 走 fancy 兜底。
        let ch = "━";
        format!(
            "{}{}",
            self.paint(GREEN, &ch.repeat(filled)),
            self.paint(TRACK, &ch.repeat(width - filled))
        )
    }

    fn spinner(&self, tick: u64) -> String {
        if self.fancy {
            SPINNER_FANCY[tick as usize % SPINNER_FANCY.len()].to_string()
        } else {
            SPINNER_PLAIN[tick as usize % SPINNER_PLAIN.len()].to_string()
        }
    }

    fn paint(&self, style: &str, text: &str) -> String {
        if !self.color || style.is_empty() || text.is_empty() {
            return text.to_string();
        }
        format!("{}{}{}", style, text, RESET)
    }
}

fn write_err(text: &str) {
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(text.as_bytes());
    let _ = err.flush();
}

/// 体积文本：运行中条目的 `已下载/总大小`，对齐 uv 的 IEC 单位（KiB/MiB，两位小数）
fn size_text(s: &Slot) -> String {
    if s.total > 0 {
        format!("{}/{}", iec_size(s.done), iec_size(s.total))
    } else {
        iec_size(s.done)
    }
}

/// 速度文本：`3.42 MiB/s`；采样不足时显示 `--`
fn speed_text(speed: f64) -> String {
    if speed <= 0.0 {
        "--".to_string()
    } else {
        format!("{}/s", iec_size(speed.round() as u64))
    }
}

/// IEC 单位（1024 进制）：<1024 显示整数 B，否则两位小数 + KiB/MiB/GiB
fn iec_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{:.2} {}", size, UNITS[unit])
    }
}

/// 行内不允许换行/控制字符，否则会把进度行画烂
fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

#[cfg(test)]
fn strip_ansi(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        // CSI：ESC [ 参数 终止字节(0x40..=0x7E)
        if chars.peek() == Some(&'[') {
            chars.next();
            for n in chars.by_ref() {
                if ('@'..='~').contains(&n) {
                    break;
                }
            }
        } else {
            chars.next();
        }
    }
    out
}

fn disp_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

fn char_width(c: char) -> usize {
    let u = c as u32;
    // 只把真正的宽字符（CJK / 假名 / 韩文 / 全角 / emoji）算成 2 列，
    // 否则 ✔ ✖ ━ 这类符号会被高估，整行对不齐
    if (0x1100..=0x115F).contains(&u)
        || (0x2E80..=0xA4CF).contains(&u)
        || (0xAC00..=0xD7A3).contains(&u)
        || (0xF900..=0xFAFF).contains(&u)
        || (0xFE30..=0xFE6F).contains(&u)
        || (0xFF00..=0xFF60).contains(&u)
        || (0xFFE0..=0xFFE6).contains(&u)
        || (0x1F300..=0x1F9FF).contains(&u)
    {
        2
    } else {
        1
    }
}

/// 截断/右补空格到指定显示宽度
fn fit(s: &str, width: usize) -> String {
    let mut out = String::new();
    let mut w = 0;
    let mut truncated = false;
    for c in s.chars() {
        let cw = char_width(c);
        if w + cw > width {
            truncated = true;
            break;
        }
        out.push(c);
        w += cw;
    }
    if truncated && w < width {
        out.push('…');
        w += 1;
    }
    while w < width {
        out.push(' ');
        w += 1;
    }
    out
}

fn color_allowed() -> bool {
    if std::env::var_os("NO_COLOR").is_some() {
        return false;
    }
    if std::env::var("CLICOLOR").map(|v| v == "0").unwrap_or(false) {
        return false;
    }
    if std::env::var("TERM").map(|v| v == "dumb").unwrap_or(false) {
        return false;
    }
    true
}

/// 是否能安全输出 ANSI 控制序列
fn ansi_supported() -> bool {
    if std::env::var_os("CLICOLOR_FORCE").is_some() || std::env::var_os("FORCE_COLOR").is_some() {
        return true;
    }
    enable_vt()
}

/// 当前终端字体能否渲染 ✔ 与盲文点阵：Windows Terminal 可以，老 conhost 不行
fn fancy_glyphs() -> bool {
    if !cfg!(windows) {
        return true;
    }
    std::env::var_os("WT_SESSION").is_some()
        || std::env::var_os("WT_PROFILE_ID").is_some()
        || std::env::var("TERM_PROGRAM")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
}

fn terminal_width() -> usize {
    if let Ok(v) = std::env::var("COLUMNS") {
        if let Ok(n) = v.trim().parse::<usize>() {
            return n.clamp(50, 200);
        }
    }
    if let Some(n) = console_width() {
        return n.clamp(50, 200);
    }
    100
}

#[cfg(windows)]
fn console_width() -> Option<usize> {
    #[repr(C)]
    struct Coord {
        x: i16,
        y: i16,
    }
    #[repr(C)]
    struct SmallRect {
        left: i16,
        top: i16,
        right: i16,
        bottom: i16,
    }
    #[repr(C)]
    struct ScreenBufferInfo {
        size: Coord,
        cursor: Coord,
        attributes: u16,
        window: SmallRect,
        max_window: Coord,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(which: u32) -> *mut std::ffi::c_void;
        fn GetConsoleScreenBufferInfo(
            handle: *mut std::ffi::c_void,
            info: *mut ScreenBufferInfo,
        ) -> i32;
    }

    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4; // (DWORD)-12

    unsafe {
        let handle = GetStdHandle(STD_ERROR_HANDLE);
        if handle.is_null() {
            return None;
        }
        let mut info = std::mem::zeroed::<ScreenBufferInfo>();
        if GetConsoleScreenBufferInfo(handle, &mut info) == 0 {
            return None;
        }
        let w = info.window.right - info.window.left + 1;
        if w > 0 {
            return Some(w as usize);
        }
        None
    }
}

#[cfg(not(windows))]
fn console_width() -> Option<usize> {
    None
}

#[cfg(windows)]
fn enable_vt() -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(which: u32) -> *mut std::ffi::c_void;
        fn GetConsoleMode(handle: *mut std::ffi::c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: *mut std::ffi::c_void, mode: u32) -> i32;
    }

    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

    unsafe {
        let handle = GetStdHandle(STD_ERROR_HANDLE);
        if handle.is_null() {
            return false;
        }
        let mut mode = 0u32;
        if GetConsoleMode(handle, &mut mode) == 0 {
            return false;
        }
        SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
    }
}

#[cfg(not(windows))]
fn enable_vt() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inner(width: usize) -> Inner {
        Inner {
            slots: Mutex::new(Vec::new()),
            drawn_lines: Mutex::new(0),
            tick: Mutex::new(0),
            paint: Mutex::new(()),
            title: "下载依赖包".to_string(),
            tty: true,
            color: true,
            fancy: true,
            width,
        }
    }

    fn slot(label: &str, total: u64, done: u64, status: Status) -> Slot {
        Slot {
            label: label.into(),
            total,
            done,
            status,
            note: String::new(),
            started: None,
            elapsed: Duration::ZERO,
            last_sample: None,
            speed: 0.0,
        }
    }

    #[test]
    fn fits_and_pads_by_display_width() {
        assert_eq!(fit("abc", 5), "abc  ");
        assert_eq!(disp_width(&fit("abcdef", 3)), 3);
        assert_eq!(disp_width(&fit("安装", 5)), 5);
    }

    #[test]
    fn sanitizes_newlines() {
        assert_eq!(sanitize("a\nb\r\tc"), "a b  c");
    }

    #[test]
    fn iec_size_matches_uv_style() {
        assert_eq!(iec_size(0), "0 B");
        assert_eq!(iec_size(512), "512 B");
        assert_eq!(iec_size(1024), "1.00 KiB");
        assert_eq!(iec_size(6 * 1024 * 1024), "6.00 MiB");
        assert!(iec_size(3 * 1024 * 1024 * 1024).ends_with("GiB"));
    }

    #[test]
    fn renders_header_plus_one_line_per_active_slot() {
        let inner = inner(100);
        let slots = vec![
            slot("requests-2.32.3-py3-none-any.whl", 100, 40, Status::Running),
            slot("certifi-2024.8.30-py3-none-any.whl", 0, 0, Status::Pending),
            slot("idna-3.10-py3-none-any.whl", 100, 60, Status::Done),
        ];
        let frame = inner.render_frame(&slots, 7);
        // 标题 + 1 个活跃条目（Pending/Done 不占行）
        assert_eq!(frame.len(), 2, "帧行数: {:#?}", frame);
        let head = strip_ansi(&frame[0]);
        assert!(head.contains("下载依赖包"), "标题: {head}");
        assert!(head.contains("(1/3)"), "完成计数: {head}");
        let body = strip_ansi(&frame[1]);
        assert!(body.contains("requests"), "显示活跃包名: {body}");
        // 体积文本用 IEC 单位
        assert!(body.contains("KiB") || body.contains("B"), "体积: {body}");
    }

    #[test]
    fn completed_slots_only_count_in_header() {
        let inner = inner(100);
        let slots = vec![
            slot("a.whl", 100, 100, Status::Done),
            slot("b.whl", 100, 100, Status::Done),
            slot("c.whl", 100, 50, Status::Running),
        ];
        let frame = inner.render_frame(&slots, 1);
        assert_eq!(frame.len(), 2, "已完成的不占行: {:#?}", frame);
        assert!(strip_ansi(&frame[0]).contains("(2/3)"));
        assert!(strip_ansi(&frame[1]).contains("c.whl"));
        // 全部完成后只剩标题行（带✔），计数 3/3
        let all_done = vec![
            slot("a.whl", 100, 100, Status::Done),
            slot("b.whl", 100, 100, Status::Done),
        ];
        let frame2 = inner.render_frame(&all_done, 2);
        assert_eq!(frame2.len(), 1, "全完成只剩标题: {:#?}", frame2);
        assert!(strip_ansi(&frame2[0]).contains("(2/2)"));
    }

    #[test]
    fn shows_per_package_and_total_speed() {
        let inner = inner(110);
        let mut s = slot(
            "numpy-2.0.0-cp312-cp312-win_amd64.whl",
            12 * 1024 * 1024,
            3 * 1024 * 1024,
            Status::Running,
        );
        s.speed = 2.5 * 1024.0 * 1024.0;
        let frame = inner.render_frame(&[s], 1);
        let head = strip_ansi(&frame[0]);
        assert!(head.contains("2.50 MiB/s"), "标题总速度: {head}");
        let body = strip_ansi(&frame[1]);
        assert!(body.contains("3.00 MiB/12.00 MiB"), "体积: {body}");
        assert!(body.contains("2.50 MiB/s"), "单包速度: {body}");
    }

    #[test]
    fn frame_never_exceeds_terminal_width() {
        for width in [60, 80, 100, 200] {
            let inner = inner(width);
            let mut first = slot(
                "a-very-long-wheel-file-name-that-wont-fit.whl",
                12 * 1024 * 1024,
                3 * 1024 * 1024,
                Status::Running,
            );
            first.speed = 12.5 * 1024.0 * 1024.0;
            let mut second = slot(
                "numpy-2.0.0-cp312-cp312-win_amd64.whl",
                123,
                12,
                Status::Running,
            );
            second.speed = 512.0;
            let frame = inner.render_frame(&[first, second], 1);
            for line in &frame {
                let plain = strip_ansi(line);
                assert!(
                    disp_width(&plain) <= width,
                    "width={} 行溢出 ({}): {}",
                    width,
                    disp_width(&plain),
                    plain
                );
            }
        }
    }

    #[test]
    fn failed_slot_shows_red_note_line() {
        let inner = inner(100);
        let mut s = slot("broken.whl", 100, 40, Status::Failed);
        s.note = "哈希校验失败".into();
        let frame = inner.render_frame(&[s], 1);
        assert_eq!(frame.len(), 2);
        let body = strip_ansi(&frame[1]);
        assert!(body.contains("broken.whl"), "{body}");
        assert!(body.contains("哈希校验失败"), "{body}");
    }

    #[test]
    fn paint_frame_tracks_drawn_lines_and_erases() {
        let inner = Arc::new(inner(100));
        inner.paint_frame(vec!["header".to_string(), "bar".to_string()]);
        assert_eq!(*inner.drawn_lines.lock().unwrap(), 2);
        inner.paint_frame(vec!["header".to_string()]); // 帧变短
        assert_eq!(*inner.drawn_lines.lock().unwrap(), 1);
        inner.erase();
        assert_eq!(*inner.drawn_lines.lock().unwrap(), 0);
    }
}
