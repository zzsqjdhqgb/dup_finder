use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::thread;

use crossterm::event::KeyCode;
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Wrap},
    Frame,
};

use crate::engine::{format_size, run_scanner, DuplicateGroup, ScanMessage};

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum Focus {
    Left,
    Right,
}

pub struct ResultsState {
    pub groups: Vec<DuplicateGroup>,
    pub left_selected_idx: usize,
    pub left_scroll_offset: usize,
    
    pub right_highlighted_idx: usize,
    pub right_scroll_offset: usize,
    
    pub marked_for_deletion: HashSet<(usize, usize)>,
    pub focus: Focus,
    pub message: Option<(String, bool)>,
}

pub enum AppState {
    Config {
        path_input: String,
        error_msg: Option<String>,
    },
    Scanning {
        path: String,
        progress_msg: String,
        files_found: usize,
        rx: Receiver<ScanMessage>,
        _thread_handle: Option<thread::JoinHandle<()>>,
    },
    Results(ResultsState),
}

#[derive(Default, Clone)]
pub struct Rects {
    pub path_input: Rect,
    pub start_button: Rect,
    pub cancel_button: Rect,
    pub left_pane: Rect,
    pub right_pane: Rect,
    pub delete_button: Rect,
    pub back_button: Rect,
}

pub struct App {
    pub state: AppState,
    pub rects: Rects,
}

/// 检查坐标 (x, y) 是否在矩形 Rect 范围内
pub fn inside_rect(x: u16, y: u16, rect: Rect) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

/// 核心修复：清洗路径字符串（剥离引号、展开波浪号 ~）
fn sanitize_and_expand_path(input: &str) -> Option<PathBuf> {
    let mut s = input.trim().to_string();
    
    // 1. 去除首尾的双引号 " 或单引号 '
    if (s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')) {
        if s.len() >= 2 {
            s = s[1..s.len() - 1].to_string();
        }
    }
    s = s.trim().to_string();
    
    if s.is_empty() {
        return None;
    }
    
    // 2. 针对 Unix/macOS 系统展开波浪号 ~
    if s.starts_with('~') {
        if s == "~" {
            if let Some(home) = std::env::var_os("HOME") {
                return Some(PathBuf::from(home));
            }
        } else if s.starts_with("~/") || s.starts_with("~\\") {
            if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
                let mut path = PathBuf::from(home);
                path.push(&s[2..]);
                return Some(path);
            }
        }
    }
    
    Some(PathBuf::from(s))
}

pub fn start_scanning(app: &mut App) {
    if let AppState::Config { path_input, .. } = &app.state {
        // 使用路径清洗函数处理输入
        let sanitized = match sanitize_and_expand_path(path_input) {
            Some(p) => p,
            None => {
                app.state = AppState::Config {
                    path_input: path_input.clone(),
                    error_msg: Some("提示：请输入有效的目录路径。".to_string()),
                };
                return;
            }
        };

        let path_str = sanitized.to_string_lossy().into_owned();
        let (tx, rx) = channel();
        let path_clone = sanitized.clone();

        let handle = thread::spawn(move || {
            run_scanner(path_clone, tx);
        });

        app.state = AppState::Scanning {
            path: path_str,
            progress_msg: "正在准备扫描工作...".to_string(),
            files_found: 0,
            rx,
            _thread_handle: Some(handle),
        };
    }
}

pub fn cancel_scanning(app: &mut App) {
    app.state = AppState::Config {
        path_input: String::new(),
        error_msg: Some("提示：扫描任务已被用户中止。".to_string()),
    };
}

pub fn execute_deletion(state: &mut ResultsState) {
    let mut illegal_groups = Vec::new();
    for (g_idx, group) in state.groups.iter().enumerate() {
        let marked_count = group
            .files
            .iter()
            .enumerate()
            .filter(|(f_idx, _)| state.marked_for_deletion.contains(&(g_idx, *f_idx)))
            .count();
        if marked_count > 0 && marked_count == group.files.len() {
            illegal_groups.push(g_idx);
        }
    }

    if !illegal_groups.is_empty() {
        state.message = Some((
            "错误：不能将同一组的所有备份全部删除！每组请至少保留一个原始文件。".to_string(),
            true,
        ));
        return;
    }

    let mut deleted = 0;
    let mut failed = 0;

    for &(g_idx, f_idx) in &state.marked_for_deletion {
        if g_idx < state.groups.len() && f_idx < state.groups[g_idx].files.len() {
            let path = &state.groups[g_idx].files[f_idx];
            if std::fs::remove_file(path).is_ok() {
                deleted += 1;
            } else {
                failed += 1;
            }
        }
    }

    let mut new_groups = Vec::new();
    for group in state.groups.iter().cloned() {
        let mut remaining = Vec::new();
        for file in group.files {
            if file.exists() {
                remaining.push(file);
            }
        }
        if remaining.len() > 1 {
            new_groups.push(DuplicateGroup {
                file_size: group.file_size,
                hash: group.hash,
                files: remaining,
            });
        }
    }

    state.groups = new_groups;
    state.marked_for_deletion.clear();
    state.left_selected_idx = 0;
    state.left_scroll_offset = 0;
    state.right_highlighted_idx = 0;
    state.right_scroll_offset = 0;
    state.focus = Focus::Left;

    state.message = Some((
        format!("操作完成！成功删除 {} 个文件，失败 {} 个文件。", deleted, failed),
        failed > 0,
    ));
}

pub fn handle_key_event(app: &mut App, code: KeyCode) {
    match &mut app.state {
        AppState::Config { path_input, .. } => match code {
            KeyCode::Char(c) => path_input.push(c),
            KeyCode::Backspace => {
                path_input.pop();
            }
            KeyCode::Enter => start_scanning(app),
            _ => {}
        },
        AppState::Scanning { .. } => match code {
            KeyCode::Esc => cancel_scanning(app),
            _ => {}
        },
        AppState::Results(res_state) => match code {
            KeyCode::Tab => {
                res_state.focus = match res_state.focus {
                    Focus::Left => Focus::Right,
                    Focus::Right => Focus::Left,
                };
            }
            KeyCode::Char('b') | KeyCode::Char('B') | KeyCode::Esc => {
                app.state = AppState::Config {
                    path_input: String::new(),
                    error_msg: None,
                };
            }
            KeyCode::Char('d') | KeyCode::Char('D') => {
                execute_deletion(res_state);
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::Char('K') => match res_state.focus {
                Focus::Left => {
                    let total = res_state.groups.len();
                    if total > 0 && res_state.left_selected_idx > 0 {
                        res_state.left_selected_idx -= 1;
                        if res_state.left_selected_idx < res_state.left_scroll_offset {
                            res_state.left_scroll_offset = res_state.left_selected_idx;
                        }
                        res_state.right_highlighted_idx = 0;
                        res_state.right_scroll_offset = 0;
                    }
                }
                Focus::Right => {
                    if !res_state.groups.is_empty() {
                        let total = res_state.groups[res_state.left_selected_idx].files.len();
                        if total > 0 && res_state.right_highlighted_idx > 0 {
                            res_state.right_highlighted_idx -= 1;
                            if res_state.right_highlighted_idx < res_state.right_scroll_offset {
                                res_state.right_scroll_offset = res_state.right_highlighted_idx;
                            }
                        }
                    }
                }
            },
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Char('J') => match res_state.focus {
                Focus::Left => {
                    let total = res_state.groups.len();
                    let height = (app.rects.left_pane.height.saturating_sub(2) as usize).max(1);
                    if total > 0 && res_state.left_selected_idx < total - 1 {
                        res_state.left_selected_idx += 1;
                        if res_state.left_selected_idx >= res_state.left_scroll_offset + height {
                            res_state.left_scroll_offset = res_state.left_selected_idx - height + 1;
                        }
                        res_state.right_highlighted_idx = 0;
                        res_state.right_scroll_offset = 0;
                    }
                }
                Focus::Right => {
                    if !res_state.groups.is_empty() {
                        let total = res_state.groups[res_state.left_selected_idx].files.len();
                        let height = (app.rects.right_pane.height.saturating_sub(2) as usize).max(1);
                        if total > 0 && res_state.right_highlighted_idx < total - 1 {
                            res_state.right_highlighted_idx += 1;
                            if res_state.right_highlighted_idx >= res_state.right_scroll_offset + height {
                                res_state.right_scroll_offset = res_state.right_highlighted_idx - height + 1;
                            }
                        }
                    }
                }
            },
            KeyCode::Char(' ') => {
                if res_state.focus == Focus::Right && !res_state.groups.is_empty() {
                    let key = (res_state.left_selected_idx, res_state.right_highlighted_idx);
                    if res_state.marked_for_deletion.contains(&key) {
                        res_state.marked_for_deletion.remove(&key);
                    } else {
                        res_state.marked_for_deletion.insert(key);
                    }
                }
            }
            _ => {}
        },
    }
}

pub fn handle_mouse_click(app: &mut App, x: u16, y: u16) {
    match &mut app.state {
        AppState::Config { .. } => {
            if inside_rect(x, y, app.rects.start_button) {
                start_scanning(app);
            }
        }
        AppState::Scanning { .. } => {
            if inside_rect(x, y, app.rects.cancel_button) {
                cancel_scanning(app);
            }
        }
        AppState::Results(res_state) => {
            if inside_rect(x, y, app.rects.delete_button) {
                execute_deletion(res_state);
            } else if inside_rect(x, y, app.rects.back_button) {
                app.state = AppState::Config {
                    path_input: String::new(),
                    error_msg: None,
                };
            } else if inside_rect(x, y, app.rects.left_pane) {
                res_state.focus = Focus::Left;
                let rect = app.rects.left_pane;
                if y > rect.y && y < rect.y + rect.height - 1 {
                    let clicked_row = (y - rect.y - 1) as usize;
                    let clicked_idx = res_state.left_scroll_offset + clicked_row;
                    if clicked_idx < res_state.groups.len() {
                        res_state.left_selected_idx = clicked_idx;
                        res_state.right_highlighted_idx = 0;
                        res_state.right_scroll_offset = 0;
                    }
                }
            } else if inside_rect(x, y, app.rects.right_pane) {
                res_state.focus = Focus::Right;
                let rect = app.rects.right_pane;
                if !res_state.groups.is_empty() && y > rect.y && y < rect.y + rect.height - 1 {
                    let clicked_row = (y - rect.y - 1) as usize;
                    let clicked_idx = res_state.right_scroll_offset + clicked_row;
                    if clicked_idx < res_state.groups[res_state.left_selected_idx].files.len() {
                        res_state.right_highlighted_idx = clicked_idx;
                        let key = (res_state.left_selected_idx, clicked_idx);
                        if res_state.marked_for_deletion.contains(&key) {
                            res_state.marked_for_deletion.remove(&key);
                        } else {
                            res_state.marked_for_deletion.insert(key);
                        }
                    }
                }
            }
        }
    }
}

pub fn draw_ui(frame: &mut Frame, app: &mut App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(10),
            Constraint::Length(3),
        ])
        .split(frame.area());

    let title_block = Block::default()
        .borders(Borders::ALL)
        .title(" 重复文件查找器 (Duplicate File Finder) ");
    let title_text = Paragraph::new(Line::from(vec![
        Span::raw("使用 Rust & Ratatui 构建 | "),
        Span::styled("支持完整的鼠标点击和键盘导航", Style::default().fg(Color::Cyan)),
    ]))
    .block(title_block);
    frame.render_widget(title_text, chunks[0]);

    match &app.state {
        AppState::Config { path_input, error_msg } => {
            let layout = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(3),
                    Constraint::Length(3),
                    Constraint::Min(1),
                ])
                .split(chunks[1]);

            app.rects.path_input = layout[0];
            app.rects.start_button = layout[1];

            let path_block = Block::default()
                .borders(Borders::ALL)
                .title(" 1. 请输入要扫描的目标目录路径 (键盘打字输入 / 支持鼠标点击聚焦) ");
            let path_para = Paragraph::new(path_input.as_str()).block(path_block);
            frame.render_widget(path_para, layout[0]);

            let cursor_x = app.rects.path_input.x + 1 + path_input.len() as u16;
            let cursor_y = app.rects.path_input.y + 1;
            if cursor_x < app.rects.path_input.x + app.rects.path_input.width - 1 {
                frame.set_cursor_position((cursor_x, cursor_y));
            }

            let btn_block = Block::default()
                .borders(Borders::ALL)
                .style(Style::default().bg(Color::Blue).fg(Color::White));
            let btn_para = Paragraph::new(" 开始扫描 (Enter / 鼠标点击此行) ")
                .alignment(ratatui::layout::Alignment::Center)
                .block(btn_block);
            frame.render_widget(btn_para, layout[1]);

            if let Some(err) = error_msg {
                let err_para = Paragraph::new(err.as_str()).style(Style::default().fg(Color::Red));
                frame.render_widget(err_para, layout[2]);
            }
        }
        AppState::Scanning { path, progress_msg, files_found, .. } => {
            let layout = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(5),
                    Constraint::Length(3),
                    Constraint::Min(1),
                ])
                .split(chunks[1]);

            app.rects.cancel_button = layout[1];

            let status_text = format!(
                "目标路径: {}\n已扫描文件数量: {}\n正在分析: {}",
                path, files_found, progress_msg
            );
            let status_block = Block::default()
                .borders(Borders::ALL)
                .title(" 硬盘扫描中，请稍候... ");
            let status_para = Paragraph::new(status_text)
                .wrap(Wrap { trim: true })
                .block(status_block);
            frame.render_widget(status_para, layout[0]);

            let cancel_block = Block::default()
                .borders(Borders::ALL)
                .style(Style::default().bg(Color::Red).fg(Color::White));
            let cancel_para = Paragraph::new(" 取消扫描 (Esc / 鼠标点击此行) ")
                .alignment(ratatui::layout::Alignment::Center)
                .block(cancel_block);
            frame.render_widget(cancel_para, layout[1]);
        }
        AppState::Results(res_state) => {
            let main_split = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Min(5),
                    Constraint::Length(3),
                ])
                .split(chunks[1]);

            let lists_split = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(40),
                    Constraint::Percentage(60),
                ])
                .split(main_split[0]);

            app.rects.left_pane = lists_split[0];
            app.rects.right_pane = lists_split[1];

            let left_border_style = if res_state.focus == Focus::Left {
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            };

            let right_border_style = if res_state.focus == Focus::Right {
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            };

            let left_height = (lists_split[0].height.saturating_sub(2) as usize).max(1);
            let total_groups = res_state.groups.len();
            let mut left_lines = Vec::new();
            let end_idx = std::cmp::min(total_groups, res_state.left_scroll_offset + left_height);

            for i in res_state.left_scroll_offset..end_idx {
                let group = &res_state.groups[i];
                let display_str = format!(
                    " 大小: {} | 副本数量: {}",
                    format_size(group.file_size),
                    group.files.len()
                );
                let style = if i == res_state.left_selected_idx {
                    Style::default().bg(Color::Cyan).fg(Color::Black).add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                left_lines.push(Line::from(vec![Span::styled(display_str, style)]));
            }

            while left_lines.len() < left_height {
                left_lines.push(Line::raw(""));
            }

            let left_title = format!(" 重复文件组 (共 {} 组) | [Tab]切换面板 ", total_groups);
            let left_block = Block::default()
                .borders(Borders::ALL)
                .border_style(left_border_style)
                .title(left_title);
            frame.render_widget(Paragraph::new(left_lines).block(left_block), lists_split[0]);

            let mut right_lines = Vec::new();
            let right_height = (lists_split[1].height.saturating_sub(2) as usize).max(1);

            if total_groups > 0 && res_state.left_selected_idx < total_groups {
                let current_group = &res_state.groups[res_state.left_selected_idx];
                let files = &current_group.files;
                let total_files = files.len();
                let right_end_idx = std::cmp::min(total_files, res_state.right_scroll_offset + right_height);

                for f_idx in res_state.right_scroll_offset..right_end_idx {
                    let file_path = &files[f_idx];
                    let is_marked = res_state.marked_for_deletion.contains(&(res_state.left_selected_idx, f_idx));
                    let checkbox = if is_marked { "[x] " } else { "[ ] " };
                    let path_str = file_path.to_string_lossy();
                    let display_str = format!("{}{}", checkbox, path_str);

                    let style = if f_idx == res_state.right_highlighted_idx && res_state.focus == Focus::Right {
                        Style::default().bg(Color::Cyan).fg(Color::Black).add_modifier(Modifier::BOLD)
                    } else if is_marked {
                        Style::default().fg(Color::Red)
                    } else {
                        Style::default()
                    };

                    right_lines.push(Line::from(vec![Span::styled(display_str, style)]));
                }
            } else {
                right_lines.push(Line::raw(" (暂无选中文件组)"));
            }

            while right_lines.len() < right_height {
                right_lines.push(Line::raw(""));
            }

            let right_title = " 选中组的副本列表 | [空格键/点击] 标记删除 ";
            let right_block = Block::default()
                .borders(Borders::ALL)
                .border_style(right_border_style)
                .title(right_title);
            frame.render_widget(Paragraph::new(right_lines).block(right_block), lists_split[1]);

            let buttons_layout = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(50),
                    Constraint::Percentage(50),
                ])
                .split(main_split[1]);

            app.rects.delete_button = buttons_layout[0];
            app.rects.back_button = buttons_layout[1];

            let delete_block = Block::default().borders(Borders::ALL).style(Style::default().bg(Color::Red).fg(Color::White));
            let delete_para = Paragraph::new(" 执行删除选中文件 (D / 鼠标点击此栏) ")
                .alignment(ratatui::layout::Alignment::Center)
                .block(delete_block);
            frame.render_widget(delete_para, buttons_layout[0]);

            let back_block = Block::default().borders(Borders::ALL).style(Style::default().bg(Color::Gray).fg(Color::Black));
            let back_para = Paragraph::new(" 返回配置主页 (B / 鼠标点击此栏) ")
                .alignment(ratatui::layout::Alignment::Center)
                .block(back_block);
            frame.render_widget(back_para, buttons_layout[1]);
        }
    }

    let text = match &app.state {
        AppState::Config { .. } => "操作说明: 键盘打字输入目录后，点击下方大按钮或按 [Enter] 开始扫描本目录。",
        AppState::Scanning { .. } => "操作说明: 正在遍历文件目录并生成哈希检验指纹，您可以点击取消或按 [Esc] 终止。",
        AppState::Results(res_state) => {
            if let Some((msg, _)) = &res_state.message {
                msg.as_str()
            } else {
                "操作说明: [Tab]切换面板 | [↑/↓/J/K]移动光标 | [空格/点击]勾选删除 | [D]执行物理删除 | [B]返回"
            }
        }
    };

    let mut style = Style::default();
    if let AppState::Results(res_state) = &app.state {
        if let Some((_, is_err)) = &res_state.message {
            style = if *is_err {
                style.fg(Color::Red).add_modifier(Modifier::BOLD)
            } else {
                style.fg(Color::Green).add_modifier(Modifier::BOLD)
            };
        }
    }

    let footer_block = Block::default().borders(Borders::ALL);
    frame.render_widget(Paragraph::new(text).style(style).block(footer_block), chunks[2]);
}