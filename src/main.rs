use std::io::stdout;
use std::time::Duration;

use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, MouseButton, MouseEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};

mod engine;
mod ui;

use engine::ScanMessage;
use ui::{handle_key_event, handle_mouse_click, App, AppState, Focus, ResultsState};

/// TUI 应用的核心事件分发与渲染循环
fn run_app<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
) -> Result<(), Box<dyn std::error::Error>> 
where
    B::Error: 'static, // 声明 B::Error 的生命周期满足 'static，解决 Box 报错
{
    loop {
        // 1. 局部范围借用：非阻塞地把管道里现存的所有消息排空并转移，随后立即释放 rx 对 app.state 的只读借用
        let mut messages = Vec::new();
        if let AppState::Scanning { rx, .. } = &app.state {
            while let Ok(msg) = rx.try_recv() {
                messages.push(msg);
            }
        } // 对 app.state 的不可变借用到此结束！

        // 2. 安全地处理刚才收集的所有消息（此时可以自由对 app.state 进行可变借用）
        for msg in messages {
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
                        marked_for_deletion: std::collections::HashSet::new(),
                        focus: Focus::Left,
                        message: None,
                    });
                }
            }
        }

        // 调用 UI 绘制
        terminal.draw(|f| ui::draw_ui(f, app))?;

        // 轮询输入设备事件
        if event::poll(Duration::from_millis(50))? {
            let ev = event::read()?;
            match ev {
                Event::Key(key_event) => {
                    if key_event.kind == event::KeyEventKind::Press {
                        // 终端默认终止安全拦截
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
    // 启用终端原始模式并开启鼠标追踪
    enable_raw_mode()?;
    let mut stdout = stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App {
        state: AppState::Config {
            path_input: String::new(),
            error_msg: None,
        },
        rects: ui::Rects::default(),
    };

    let run_result = run_app(&mut terminal, &mut app);

    // 屏幕退回与释放还原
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