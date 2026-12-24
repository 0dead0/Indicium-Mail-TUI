//! UI rendering: panes, modals, overlays.

pub mod accounts;
pub mod attachment_viewer;
pub mod compose;
pub mod file_picker;
pub mod help;
pub mod info;
pub mod layout;
pub mod list;
pub mod menubar;
pub mod move_modal;
pub mod onboarding;
pub mod reader;
pub mod search;
pub mod settings;
pub mod sidebar;
pub mod status;
pub mod thread;
pub mod toast;

use ratatui::Frame;

use crate::app::App;
use crate::keymap::Mode;

/// Top-level draw function.
pub fn draw(f: &mut Frame, app: &mut App) {
    let chunks = layout::root_layout(f.area(), app.sidebar_frac, app.list_frac);
    // Stash geometry for mouse hit-testing.
    app.ui_frame = f.area();
    app.ui_main = ratatui::layout::Rect {
        x: chunks.sidebar.x,
        y: chunks.sidebar.y,
        width: chunks.sidebar.width + chunks.list.width + chunks.reader.width,
        height: chunks.sidebar.height,
    };
    app.ui_menu = chunks.menu_bar;
    app.ui_sidebar = chunks.sidebar;
    app.ui_list = chunks.list;
    app.ui_reader = chunks.reader;
    menubar::render_menu_bar(f, chunks.menu_bar, app);
    sidebar::render(f, chunks.sidebar, app);
    list::render(f, chunks.list, app);
    reader::render(f, chunks.reader, app);
    if app.mode == Mode::Search {
        search::render(f, chunks.status, app);
    } else {
        status::render(f, chunks.status, app);
    }
    // Dropdown floats over the body when a menu is open.
    menubar::render_dropdown(f, chunks.menu_bar, app);
    if app.mode == Mode::Compose {
        compose::render(f, f.area(), app);
    }
    if app.mode == Mode::Onboarding {
        onboarding::render(f, f.area(), app);
    }
    if app.mode == Mode::Help {
        help::render(f, f.area());
    }
    if app.mode == Mode::Settings {
        settings::render_modal(f, f.area(), app);
    }
    if app.mode == Mode::Accounts {
        accounts::render_modal(f, f.area(), app);
    }
    if app.mode == Mode::Move {
        move_modal::render_modal(f, f.area(), app);
    }
    if app.mode == Mode::Info {
        info::render(f, f.area());
    }
    if app.mode == Mode::FilePicker {
        file_picker::render(f, f.area(), app);
    }
    if app.mode == Mode::AttachmentViewer {
        attachment_viewer::render(f, f.area(), app);
    }
    if app.mode == Mode::Thread {
        thread::render(f, f.area(), app);
    }
    if app.mode == Mode::HtmlViewer {
        if let Some((ref content, scroll)) = app.html_viewer {
            attachment_viewer::render_html_viewer(f, f.area(), content, scroll);
        }
    }
    // Toast always renders last so it floats above all other content.
    toast::render(f, f.area(), app);
}

/// Sanitize text destined for a single-line UI field so control characters
/// (such as CR/LF from folded email headers) cannot corrupt terminal layout.
pub(crate) fn sanitize_single_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(' ');
            }
            '\n' | '\t' | '\u{0085}' | '\u{2028}' | '\u{2029}' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::InMemoryDataSource;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::sync::Arc;

    fn sample_app_in_mode(mode: Mode) -> App {
        let mut app = App::new(Arc::new(InMemoryDataSource::sample()));
        app.mode = mode;
        app
    }

    fn render_bottom_row(app: &mut App, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        let buf = terminal.backend().buffer();
        let y = height - 1;
        (0..width)
            .map(|x| buf[(x, y)].symbol())
            .collect::<String>()
    }

    #[test]
    fn sanitize_single_line_replaces_breaks_and_strips_controls() {
        // Given: a single-line field containing CRLF, LF, CR, tab, and control characters
        let raw = "Hello\r\nWkrótce\nTwoja\t\x1b[31msubskrypcja\r\x00!";

        // When: sanitizing the text for single-line rendering
        let cleaned = sanitize_single_line(raw);

        // Then: line breaks and tabs become spaces and other control characters are removed
        assert_eq!(cleaned, "Hello Wkrótce Twoja [31msubskrypcja !");
        assert!(!cleaned.chars().any(char::is_control));
    }

    #[test]
    fn search_mode_renders_only_search_bar_on_bottom_row() {
        // Given: an app in Search mode with a short query
        let mut app = sample_app_in_mode(Mode::Search);
        app.backend_status = "idle".to_string();

        // When: drawing the full UI frame
        let bottom = render_bottom_row(&mut app, 120, 24);

        // Then: the bottom row shows only the search bar without trailing status bar text
        assert!(bottom.contains("Esc: clear"), "expected search bar text, got: {bottom:?}");
        assert!(!bottom.contains("[Esc] clear"), "status bar leaked into search bar: {bottom:?}");
        assert!(!bottom.contains("SEARCH"), "status mode leaked into search bar: {bottom:?}");
        assert!(!bottom.contains("idle"), "backend status leaked into search bar: {bottom:?}");
    }
}
