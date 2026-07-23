use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;
use std::time::Duration;

use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, MouseButton, MouseEvent, MouseEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Wrap},
    Frame, Terminal,
};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

// ==========================================
// 数据结构定义
// ==========================================

/// 重复文件组
#[derive(Clone, Debug)]
struct DuplicateGroup {
    file_size: u64,
    hash: String,
    files: Vec<PathBuf>,
}

/// 扫描线程向主 UI 线程传递的进度消息
enum ScanMessage {
    Progress(String),   // 当前正在处理的文件路径
    Count(usize),       // 已发现的文件总数
    Completed(Vec<DuplicateGroup>), // 扫描完成后的结果
    Failed(String),     // 扫描失败错误信息
}

/// 界面焦点状态
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum Focus {
    Left,  // 聚焦在左侧重复组
    Right, // 聚焦在右侧文件列表
}

/// 结果页面的交互状态
struct ResultsState {
    groups: Vec<DuplicateGroup>,
    left_selected_idx: usize,
    left_scroll_offset: usize,
    
    right_highlighted_idx: usize,
    right_scroll_offset: usize,
    
    marked_for_deletion: HashSet<(usize, usize)>, // 记录标记删除的索引对：(组索引, 文件索引)
    focus: Focus,
    message: Option<(String, bool)>, // (提示内容, 是否是错误信息)
}

/// 应用程序的总体状态机
enum AppState {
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

/// 缓存每个可点击组件的矩形区域（用于鼠标碰撞检测）
#[derive(Default, Clone)]
struct Rects {
    // 配置页区域
    path_input: Rect,
    start_button: Rect,
    // 进度页区域
    cancel_button: Rect,
    // 结果页区域
    left_pane: Rect,
    right_pane: Rect,
    delete_button: Rect,
    back_button: Rect,
}

struct App {
    state: AppState,
    rects: Rects,
}

// ==========================================
// 辅助工具函数
// ==========================================

/// 安全读取文件并生成 SHA256 哈希
fn hash_file_safe(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = [0; 16384]; // 16KB 缓冲区
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => hasher.update(&buffer[..count]),
            Err(_) => return None,
        }
    }
    Some(format!("{:x}", hasher.finalize()))
}

/// 格式化文件大小
fn format_size(size: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;

    if size >= GB {
        format!("{:.2} GB", size as f64 / GB as f64)
    } else if size >= MB {
        format!("{:.2} MB", size as f64 / MB as f64)
    } else if size >= KB {
        format!("{:.2} KB", size as f64 / KB as f64)
    } else {
        format!("{} B", size)
    }
}

/// 检查坐标 (x, y) 是否在矩形 Rect 范围内（支持鼠标点击碰撞）
fn inside_rect(x: u16, y: u16, rect: Rect) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

// ==========================================
// 核心逻辑实现
// ==========================================

/// 扫描引擎（运行于独立后台线程，不阻塞 UI 渲染）
fn run_scanner(path: PathBuf, tx: Sender<ScanMessage>) {
    if !path.exists() || !path.is_dir() {
        let _ = tx.send(ScanMessage::Failed("错误：路径不存在或不是一个文件夹目录。".to_string()));
        return;
    }

    // 阶段 1: 扫描并按文件大小归类
    let mut files_by_size: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    let mut count = 0;

    for entry in WalkDir::new(&path).into_iter().filter_map(|e| e.ok()) {
        if tx.send(ScanMessage::Count(count)).is_err() {
            return; // 若主线程关闭了通道，尽早退出扫描
        }

        if entry.file_type().is_file() {
            if let Ok(metadata) = entry.metadata() {
                let size = metadata.len();
                if size > 0 { // 忽略空文件
                    files_by_size.entry(size).or_default().push(entry.into_path());
                    count += 1;
                }
            }
        }
    }

    // 筛选出大小相同、可能存在重复的文件组
    let potential_duplicates: Vec<(u64, Vec<PathBuf>)> = files_by_size
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .collect();

    let mut groups = Vec::new();

    // 阶段 2: 深入哈希计算，确认重复
    for (size, paths) in potential_duplicates {
        let mut by_hash: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for path in paths {
            if tx.send(ScanMessage::Progress(path.to_string_lossy().into_owned())).is_err() {
                return;
            }

            if let Some(hash) = hash_file_safe(&path) {
                by_hash.entry(hash).or_default().push(path);
            }
        }

        for (hash, paths) in by_hash {
            if paths.len() > 1 {
                groups.push(DuplicateGroup {
                    file_size: size,
                    hash,
                    files: paths,
                });
            }
        }
    }

    // 按文件大小降序排列，以便用户优先清理大文件
    groups.sort_by(|a, b| b.file_size.cmp(&a.file_size));

    let _ = tx.send(ScanMessage::Completed(groups));
}

/// 触发启动后台扫描线程
fn start_scanning(app: &mut App) {
    if let AppState::Config { path_input, .. } = &app.state {
        let path_str = path_input.trim().to_string();
        if path_str.is_empty() {
            app.state = AppState::Config {
                path_input: path_str,
                error_msg: Some("提示：请输入有效的目录路径。".to_string()),
            };
            return;
        }

        let path = PathBuf::from(path_str);
        let (tx, rx) = channel();
        let path_clone = path.clone();

        let handle = thread::spawn(move || {
            run_scanner(path_clone, tx);
        });

        app.state = AppState::Scanning {
            path: path.to_string_lossy().into_owned(),
            progress_msg: "正在准备扫描工作...".to_string(),
            files_found: 0,
            rx,
            _thread_handle: Some(handle),
        };
    }
}

/// 强制中止扫描进度并退回主页
fn cancel_scanning(app: &mut App) {
    app.state = AppState::Config {
        path_input: String::new(),
        error_msg: Some("提示：扫描任务已被用户中止。".to_string()),
    };
}

/// 执行文件删除操作（带有安全兜底逻辑）
fn execute_deletion(state: &mut ResultsState) {
    // 安全检查：防止用户把同一个文件的所有副本全部勾选删光。必须保留至少一份。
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

    // 真正物理删除磁盘上的文件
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

    // 重构本地文件信息，移除已删除的文件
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

    // 重置交互状态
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

// ==========================================
// 输入事件分发（键盘 & 鼠标）
// ==========================================

fn handle_key_event(app: &mut App, code: KeyCode) {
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

fn handle_mouse_click(app: &mut App, x: u16, y: u16) {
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
                        // 鼠标单机右侧列表文件直接标记/取消标记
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

// ==========================================
// 界面渲染（Rendering）
// ==========================================

fn draw_ui(frame: &mut Frame, app: &mut App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // 标题区域
            Constraint::Min(10),   // 内容核心区域
            Constraint::Length(3), // 底部操作说明及提示栏
        ])
        .split(frame.area());

    // 1. 标题渲染
    let title_block = Block::default()
        .borders(Borders::ALL)
        .title(" 重复文件查找器 (Duplicate File Finder) ");
    let title_text = Paragraph::new(Line::from(vec![
        Span::raw("使用 Rust & Ratatui 构建 | "),
        Span::styled("支持完整的鼠标点击和键盘导航", Style::default().fg(Color::Cyan)),
    ]))
    .block(title_block);
    frame.render_widget(title_text, chunks[0]);

    // 2. 主体状态渲染
    match &app.state {
        AppState::Config { path_input, error_msg } => {
            let layout = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(3), // 路径输入
                    Constraint::Length(3), // 按钮
                    Constraint::Min(1),    // 错误信息显示区
                ])
                .split(chunks[1]);

            app.rects.path_input = layout[0];
            app.rects.start_button = layout[1];

            // 路径输入框
            let path_block = Block::default()
                .borders(Borders::ALL)
                .title(" 1. 请输入要扫描的目标目录路径 (键盘打字输入 / 支持鼠标点击聚焦) ");
            let path_para = Paragraph::new(path_input.as_str()).block(path_block);
            frame.render_widget(path_para, layout[0]);

            // 渲染输入光标位置
            let cursor_x = app.rects.path_input.x + 1 + path_input.len() as u16;
            let cursor_y = app.rects.path_input.y + 1;
            if cursor_x < app.rects.path_input.x + app.rects.path_input.width - 1 {
                frame.set_cursor_position((cursor_x, cursor_y));
            }

            // 开始扫描按钮（带键盘标识）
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
                    Constraint::Length(5), // 扫描进度状态盒
                    Constraint::Length(3), // 取消按钮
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
                    Constraint::Min(5),    // 双列表容器
                    Constraint::Length(3), // 底部按钮组
                ])
                .split(chunks[1]);

            let lists_split = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(40), // 左侧重复组
                    Constraint::Percentage(60), // 右侧关联副本
                ])
                .split(main_split[0]);

            app.rects.left_pane = lists_split[0];
            app.rects.right_pane = lists_split[1];

            // 依聚焦状态高亮外边框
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

            // ---- 左侧：渲染重复文件组 ----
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

            // ---- 右侧：渲染该组关联文件 ----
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

            // ---- 底部：动作按钮区 ----
            let buttons_layout = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(50), // 删除按钮
                    Constraint::Percentage(50), // 返回主页
                ])
                .split(main_split[1]);

            app.rects.delete_button = buttons_layout[0];
            app.rects.back_button = buttons_layout[1];

            // 标注快捷键，同时支持点击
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

    // 3. 全局页脚状态提示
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

// ==========================================
// 主事件流循环
// ==========================================

fn run_app<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
) -> io::Result<()> {
    loop {
        // 当扫描子线程有数据时，UI 线程进行非阻塞接收
        if let AppState::Scanning { rx, .. } = &app.state {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    ScanMessage::Progress(p) => {
                        if let AppState::Scanning { progress_msg, .. } = &mut app.state {
                            *progress_msg = p;
                        }
                    }
                    ScanMessage::Count(c) => {
                        if let AppState::Scanning { files_found, .. } = &mut app.state {
                            *files_found = c;
                        }
                    }
                    ScanMessage::Failed(err) => {
                        app.state = AppState::Config {
                            path_input: String::new(),
                            error_msg: Some(err),
                        };
                    }
                    ScanMessage::Completed(groups) => {
                        app.state = AppState::Results(ResultsState {
                            groups,
                            left_selected_idx: 0,
                            left_scroll_offset: 0,
                            right_highlighted_idx: 0,
                            right_scroll_offset: 0,
                            marked_for_deletion: HashSet::new(),
                            focus: Focus::Left,
                            message: None,
                        });
                    }
                }
            }
        }

        // 重新渲染终端帧
        terminal.draw(|f| draw_ui(f, app))?;

        // 轮询检查系统输入（每隔 50ms 触发一次，高响应低消耗）
        if event::poll(Duration::from_millis(50))? {
            let ev = event::read()?;
            match ev {
                Event::Key(key_event) => {
                    if key_event.kind == event::KeyEventKind::Press {
                        // 终端的标准强制退键盘拦截 Ctrl+C
                        if key_event.modifiers.contains(event::KeyModifiers::CONTROL) {
                            if let KeyCode::Char('c') | KeyCode::Char('C') = key_event.code {
                                return Ok(());
                            }
                        }
                        handle_key_event(app, key_event.code);
                    }
                }
                Event::Mouse(mouse_event) => {
                    if mouse_event.kind == MouseEventKind::Down(MouseButton::Left) {
                        handle_mouse_click(app, mouse_event.column, mouse_event.row);
                    }
                }
                _ => {}
            }
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 开启终端原始模式（Raw Mode）并启动备用独立屏幕，捕获鼠标数据
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App {
        state: AppState::Config {
            path_input: String::new(),
            error_msg: None,
        },
        rects: Rects::default(),
    };

    let run_result = run_app(&mut terminal, &mut app);

    // 退出前做屏幕还原和环境恢复
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    if let Err(err) = run_result {
        println!("[Error] 进程遇到异常中断: {:?}", err);
    }

    Ok(())
}