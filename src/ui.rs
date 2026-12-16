//! 共享的方向键选择菜单。

use anyhow::{bail, Result};
use console::{style, Key, Term};

fn render_items(term: &Term, items: &[String], selected: usize) -> Result<()> {
    for (i, item) in items.iter().enumerate() {
        let line = if i == selected {
            style(format!("❯ {}", item)).cyan().bold().to_string()
        } else {
            format!("  {}", item)
        };
        term.write_line(&line)?;
    }
    Ok(())
}

fn navigation_target(key: &Key, selected: usize, len: usize) -> Option<usize> {
    match key {
        Key::ArrowUp if selected > 0 => Some(selected - 1),
        Key::ArrowDown if selected + 1 < len => Some(selected + 1),
        _ => None,
    }
}

/// ↑/↓ 移动高亮，Enter 确认，Esc/q 取消；移动时按全局配置播放提示音
pub fn select(prompt: &str, items: &[String], current: usize) -> Result<Option<usize>> {
    if items.is_empty() {
        bail!("选择菜单没有可选项");
    }
    let term = Term::stdout();
    if !term.is_term() {
        bail!("交互式选择需要在终端中运行");
    }
    let mut selected = current.min(items.len() - 1);
    term.write_line(prompt)?;
    render_items(&term, items, selected)?;

    loop {
        let key = term.read_key()?;
        match &key {
            Key::Enter => {
                term.clear_last_lines(items.len())?;
                return Ok(Some(selected));
            }
            Key::Escape | Key::CtrlC | Key::Char('q') => {
                term.clear_last_lines(items.len())?;
                return Ok(None);
            }
            _ => {}
        }
        if let Some(next) = navigation_target(&key, selected, items.len()) {
            selected = next;
            crate::audio::navigation_tick();
            term.clear_last_lines(items.len())?;
            render_items(&term, items, selected)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_arrow_moves_exactly_one_item() {
        assert_eq!(navigation_target(&Key::ArrowUp, 6, 8), Some(5));
        assert_eq!(navigation_target(&Key::ArrowDown, 5, 8), Some(6));
        assert_eq!(navigation_target(&Key::ArrowUp, 0, 8), None);
        assert_eq!(navigation_target(&Key::ArrowDown, 7, 8), None);
    }
}
