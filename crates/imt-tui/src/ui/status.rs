//! Status bar at the bottom.

use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::app::App;
use crate::keymap::Mode;
use crate::theme;
use crate::ui::sanitize_single_line;

/// Render the status bar.
pub fn render(f: &mut Frame, area: Rect, app: &App) {
    let mode = match app.mode {
        Mode::Normal => "NORMAL",
        Mode::Menu => "MENU",
        Mode::Compose => "COMPOSE",
        Mode::Search => "SEARCH",
        Mode::Help => "HELP",
        Mode::Onboarding => "ONBOARDING",
        Mode::Settings => "SETTINGS",
        Mode::Accounts => "ACCOUNTS",
        Mode::Move => "MOVE",
        Mode::Info => "INFO",
        Mode::FilePicker => "FILES",
        Mode::AttachmentViewer => "ATTACHMENTS",
        Mode::HtmlViewer => "HTML",
        Mode::Thread => "THREAD",
    };
    let hints = match app.mode {
        Mode::Normal if app.message_filter_active() => {
            let q = sanitize_single_line(app.search_input.value());
            let q = if q.chars().count() > 24 {
                format!("{}…", q.chars().take(23).collect::<String>())
            } else {
                q
            };
            format!(
                "[filter: {q}]  [Esc] clear  [/] refine  │  [↑↓] move  [Enter] open  [?] help  [q] quit"
            )
        }
        Mode::Normal => "[↑↓] move  [←→] pane  [Enter] open  [Tab] pane  │  [c] compose  [r] reply  [a] attachments  │  [/] search  [F10] menu  [?] help  [q] quit".to_string(),
        Mode::Menu => "[←→ / Tab] menus  [↑↓] open / select  [Enter] run  [Esc] exit".to_string(),
        Mode::Compose => "[Tab] next  [Ctrl+G] AI reply  [Ctrl+S] send  [Ctrl+D] save  [Esc] cancel".to_string(),
        Mode::Search => "[↑↓] move hits  [/] type  [Enter] keep filter  [Esc] clear".to_string(),
        Mode::Help => "[Esc] close".to_string(),
        Mode::Onboarding => "[Tab] next  [Shift-Tab] prev  [Ctrl+S] save  [Esc] cancel  [←/→] cycle".to_string(),
        Mode::Settings => "[Tab] next  [Space] toggle  [←/→] cycle  [Ctrl+S] save  [Esc] cancel".to_string(),
        Mode::Accounts => "[↑↓] up/down  [e] edit  [Enter] select  [d] delete  [a] add  [Esc] cancel".to_string(),
        Mode::Move => "[↑↓] move  [Enter] select  [Esc] cancel".to_string(),
        Mode::Info => "Esc / q / i  close".to_string(),
        Mode::FilePicker => "[↑↓] move  [Space] select  [Enter] confirm  [Backspace] up  [Esc] cancel".to_string(),
        Mode::AttachmentViewer => "[↑↓] navigate  [Enter] view  [s] save  [Esc] close".to_string(),
        Mode::HtmlViewer => "[↑↓] scroll  [o / Esc] close".to_string(),
        Mode::Thread => "[↑↓] select message  [PgUp/PgDn] scroll  [a] attachments  [Esc] close".to_string(),
    };
    let backend_status = sanitize_single_line(&app.backend_status);
    let (sync_text, sync_style) = if app.is_busy() {
        (format!(" {} {} ", app.spinner_frame(), backend_status), theme::accent())
    } else if backend_status.is_empty() {
        (" ready ".to_string(), theme::success())
    } else {
        (format!(" {} ", backend_status), theme::success())
    };
    let line = Line::from(vec![
        Span::styled(format!(" {} ", mode), theme::accent()),
        Span::styled(format!(" {} ", hints), theme::muted()),
        Span::styled(sync_text, sync_style),
    ]);
    let p = Paragraph::new(line).style(theme::status());
    f.render_widget(p, area);
}
