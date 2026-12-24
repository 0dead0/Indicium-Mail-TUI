//! Message reader pane: headers + body + attachments.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Wrap};
use ratatui::Frame;

use crate::app::App;
use crate::keymap::Focus;
use crate::theme;
use crate::ui::sanitize_single_line;

/// Cached rendered HTML body keyed by `(MessageId, wrap_width)`.
///
/// Inside a Tokio runtime, `html2text` runs on a blocking worker thread so large
/// HTML emails never stall the TUI event loop. Outside a runtime (e.g. sync unit
/// tests), rendering runs inline.
#[derive(Debug, Default)]
pub struct RenderedBodyCache {
    key: Option<(imt_core::MessageId, usize)>,
    rendered: String,
    in_flight: Option<(imt_core::MessageId, usize)>,
    rx: Option<tokio::sync::oneshot::Receiver<((imt_core::MessageId, usize), String)>>,
    #[cfg(test)]
    pub(crate) html_renders: usize,
}

impl RenderedBodyCache {
    /// Drop any cached rendered HTML (called when `current_body` changes).
    pub fn invalidate(&mut self) {
        self.key = None;
        self.rendered.clear();
        self.in_flight = None;
        self.rx = None;
    }

    /// Poll a completed background `html2text` render, if any.
    pub fn poll(&mut self) -> bool {
        let Some(rx) = self.rx.as_mut() else {
            return false;
        };
        match rx.try_recv() {
            Ok((key, text)) => {
                self.rx = None;
                if self.in_flight == Some(key) {
                    self.in_flight = None;
                    self.rendered = text;
                    self.key = Some(key);
                    #[cfg(test)]
                    {
                        self.html_renders += 1;
                    }
                    return true;
                }
                false
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => false,
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                self.rx = None;
                self.in_flight = None;
                false
            }
        }
    }

    /// Await completion of an in-flight background HTML render, if any.
    /// Resolves only when a render is running; stays pending otherwise.
    pub async fn wait_ready(&mut self) {
        let Some(rx) = self.rx.as_mut() else {
            std::future::pending::<()>().await;
            return;
        };
        if let Ok((key, text)) = rx.await {
            self.rx = None;
            if self.in_flight == Some(key) {
                self.in_flight = None;
                self.rendered = text;
                self.key = Some(key);
                #[cfg(test)]
                {
                    self.html_renders += 1;
                }
            }
        } else {
            self.rx = None;
            self.in_flight = None;
        }
    }

    fn get_or_render_html(&mut self, msg_id: imt_core::MessageId, html: &str, width: usize) -> &str {
        self.poll();
        let w = width.max(20);
        let key = (msg_id, w);
        if self.key == Some(key) {
            return self.rendered.as_str();
        }
        if self.in_flight == Some(key) {
            return "(loading...)";
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let html_owned = html.to_string();
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.in_flight = Some(key);
            self.rx = Some(rx);
            handle.spawn_blocking(move || {
                let rendered = html2text::from_read(html_owned.as_bytes(), w)
                    .unwrap_or(html_owned);
                let _ = tx.send((key, rendered));
            });
            return "(loading...)";
        }
        self.rendered =
            html2text::from_read(html.as_bytes(), w).unwrap_or_else(|_| html.to_string());
        self.key = Some(key);
        #[cfg(test)]
        {
            self.html_renders += 1;
        }
        self.rendered.as_str()
    }
}

/// Render the reader pane.
pub fn render(f: &mut Frame, area: Rect, app: &mut App) {
    let focused = app.focus == Focus::Reader;
    // While list navigation preview is debounced, keep showing the previously
    // settled message so the reader pane does not flash "(loading...)" and
    // ratatui diffs 0 bytes for the right pane during rapid scrolling.
    let display_msg = if app.has_pending_preview() {
        app.current_body_id
            .and_then(|id| app.messages.iter().find(|m| m.id == id))
            .or_else(|| app.current_message())
    } else {
        app.current_message()
    };

    let title = display_msg
        .map(|m| format!(" {} ", sanitize_single_line(&m.headers.subject)))
        .unwrap_or_else(|| " (no message) ".to_string());

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if focused { theme::border_focused() } else { theme::border() })
        .title(Span::styled(title, theme::accent()));

    let inner = block.inner(area);
    f.render_widget(block, area);

    let (msg_id, from_str, to_str, cc_str, subject, date_str) = match display_msg {
        Some(msg) => (
            msg.id,
            msg.headers.from.iter().map(|a| a.format()).collect::<Vec<_>>().join(", "),
            msg.headers.to.iter().map(|a| a.format()).collect::<Vec<_>>().join(", "),
            msg.headers.cc.iter().map(|a| a.format()).collect::<Vec<_>>().join(", "),
            msg.headers.subject.clone(),
            msg.headers.date.format("%Y-%m-%d %H:%M").to_string(),
        ),
        None => {
            let p = Paragraph::new("Select a message to read.").style(theme::muted());
            f.render_widget(p, inner);
            return;
        }
    };

    let body_matches = app.current_body_id == Some(msg_id);
    // Determine attachment count for layout (only when body matches current selection)
    let attach_count = if body_matches {
        app.current_body.as_ref().map(|b| b.attachments.len()).unwrap_or(0)
    } else {
        0
    };
    let attach_height = if attach_count > 0 { (attach_count as u16 + 2).min(6) } else { 0 };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(7),
            Constraint::Min(1),
            Constraint::Length(attach_height),
        ])
        .split(inner);

    let mut header_lines: Vec<Line> = vec![
        header_line("From:", &from_str),
        header_line("To:", &to_str),
    ];
    if !cc_str.is_empty() {
        header_lines.push(header_line("Cc:", &cc_str));
    }
    header_lines.push(header_line("Subject:", &subject));
    header_lines.push(header_line("Date:", &date_str));
    if body_matches && app.current_thread_count > 1 {
        header_lines.push(Line::from(vec![
            Span::styled(format!("{:<9}", "Thread:"), theme::muted()),
            Span::styled(
                format!("{} messages - press [t] to view", app.current_thread_count),
                theme::accent(),
            ),
        ]));
    }

    let headers = Paragraph::new(header_lines).wrap(Wrap { trim: false });
    f.render_widget(headers, chunks[0]);

    let body_text = render_body_text(
        body_matches,
        msg_id,
        app.current_body.as_ref(),
        &mut app.rendered_body_cache,
        chunks[1].width as usize,
    );
    let body = Paragraph::new(body_text)
        .wrap(Wrap { trim: false })
        .scroll((app.reader_scroll, 0))
        .style(theme::normal());
    f.render_widget(body, chunks[1]);

    if attach_count > 0 {
        if let Some(body) = app.current_body.as_ref() {
            let attach_block = Block::default()
                .borders(Borders::TOP)
                .border_style(theme::border())
                .title(Span::styled(
                    format!(" {} Attachment{} ", attach_count, if attach_count == 1 { "" } else { "s" }),
                    theme::muted().add_modifier(Modifier::BOLD),
                ));
            let attach_inner = attach_block.inner(chunks[2]);
            f.render_widget(attach_block, chunks[2]);

            let lines: Vec<Line> = body.attachments.iter().map(|a| {
                let size_str = format_size(a.size);
                let filename = sanitize_single_line(&a.filename);
                let mime_type = sanitize_single_line(&a.mime_type);
                Line::from(vec![
                    Span::styled("  ", theme::normal()),
                    Span::styled("", theme::accent()),
                    Span::styled(
                        if filename.is_empty() { format!("  {} ({})", mime_type, size_str) }
                        else { format!("  {} ", filename) },
                        theme::normal(),
                    ),
                    Span::styled(
                        if filename.is_empty() { String::new() }
                        else { format!(" {}  {}", size_str, mime_type) },
                        theme::muted(),
                    ),
                ])
            }).collect();
            let p = Paragraph::new(lines);
            f.render_widget(p, attach_inner);
        }
    }
}

fn header_line<'a>(label: &'a str, value: &str) -> Line<'a> {
    Line::from(vec![
        Span::styled(format!("{label:<9}"), theme::header_label()),
        Span::styled(sanitize_single_line(value), theme::normal()),
    ])
}

fn render_body_text<'a>(
    body_matches: bool,
    msg_id: imt_core::MessageId,
    current_body: Option<&'a imt_core::MessageBody>,
    cache: &'a mut RenderedBodyCache,
    width: usize,
) -> &'a str {
    if !body_matches {
        return "(loading...)";
    }
    let body = match current_body {
        Some(b) => b,
        None => return "(loading...)",
    };
    if let Some(plain) = &body.text_plain {
        return plain.as_str();
    }
    if let Some(html) = &body.text_html {
        return cache.get_or_render_html(msg_id, html, width);
    }
    "(empty)"
}

fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{}B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.0}K", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}M", bytes as f64 / 1024.0 / 1024.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::InMemoryDataSource;
    use crate::keymap::KeyAction;
    use imt_core::MessageBody;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::sync::Arc;

    fn given_app_on_html_message() -> (App, usize) {
        let ds = InMemoryDataSource::sample();
        let mut app = App::new(Arc::new(ds));
        let html_idx = app
            .messages
            .iter()
            .position(|m| m.body.as_ref().is_some_and(|b| b.text_plain.is_none() && b.text_html.is_some()))
            .expect("sample data includes an HTML-only message");
        app.message_idx = html_idx;
        app.dispatch(KeyAction::OpenMessage);
        (app, html_idx)
    }

    fn when_reader_renders(app: &mut App, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                let area = f.area();
                render(f, area, app);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn then_html_render_count_is(app: &App, expected: usize) {
        assert_eq!(app.rendered_body_cache.html_renders, expected);
    }

    #[test]
    fn html_body_render_reuses_cache_across_idle_ticks_and_reader_scroll() {
        // Verifies that html2text is executed once for an HTML message at a given width
        // and reused across idle ticks and reader scrolling without re-parsing.
        let (mut app, _) = given_app_on_html_message();

        let first = when_reader_renders(&mut app, 80, 24);
        assert!(first.contains("New brand"));
        then_html_render_count_is(&app, 1);

        // When: idle tick fires and user scrolls reader pane at the same width
        app.tick();
        app.dispatch(KeyAction::Down);
        let _ = when_reader_renders(&mut app, 80, 24);

        // Then: html2text was not re-executed
        then_html_render_count_is(&app, 1);
    }

    #[test]
    fn html_body_cache_invalidates_on_width_and_message_change() {
        // Verifies that changing reader pane width or switching to another HTML message
        // invalidates the html2text cache and re-renders with the new parameters.
        let (mut app, html_idx) = given_app_on_html_message();
        let _ = when_reader_renders(&mut app, 80, 24);
        then_html_render_count_is(&app, 1);

        // When: reader pane width changes to 60
        let _ = when_reader_renders(&mut app, 60, 24);
        then_html_render_count_is(&app, 2);

        // When: another HTML message is selected and opened
        let other_idx = if html_idx == 0 { 1 } else { 0 };
        app.messages[other_idx].body = Some(MessageBody {
            text_plain: None,
            text_html: Some("<html><body><p>Second HTML body</p></body></html>".to_string()),
            attachments: Vec::new(),
        });
        app.message_idx = other_idx;
        app.current_body_id = Some(app.messages[other_idx].id);
        app.current_body = app.messages[other_idx].body.clone();
        app.rendered_body_cache.invalidate();

        let rendered = when_reader_renders(&mut app, 60, 24);
        assert!(rendered.contains("Second HTML body"));
        then_html_render_count_is(&app, 3);
    }

    #[test]
    fn pending_preview_keeps_previous_message_and_does_not_parse_html_while_scrolling() {
        // Verifies that while a debounced list-scroll preview is pending, reader::render
        // keeps showing the previously settled message without flashing "(loading...)"
        // or executing html2text for intermediate messages.
        let ds = InMemoryDataSource::sample();
        let mut app = App::new(Arc::new(ds));
        app.focus = Focus::MessageList;
        let initial_subject = app.messages[0].headers.subject.clone();
        let html_idx = app
            .messages
            .iter()
            .position(|m| m.body.as_ref().is_some_and(|b| b.text_plain.is_none() && b.text_html.is_some()))
            .expect("sample data includes an HTML-only message");
        assert!(html_idx > 0, "expected HTML message after initial row");

        // When: user scrolls rapidly onto the HTML message without waiting for debounce
        for _ in 0..html_idx {
            app.dispatch(KeyAction::Down);
        }
        let frame = when_reader_renders(&mut app, 80, 24);

        // Then: html2text was not run and reader keeps the previous preview without flashing loading
        then_html_render_count_is(&app, 0);
        assert!(frame.contains(&initial_subject));
        assert!(!frame.contains("(loading...)"));
    }

    #[tokio::test]
    async fn html_body_renders_on_background_thread_inside_tokio_runtime() {
        // Verifies that inside a Tokio runtime, html2text runs asynchronously on a
        // blocking worker thread and updates the cache once ready.
        let (mut app, _) = given_app_on_html_message();

        // When: rendering once inside Tokio runtime
        let first = when_reader_renders(&mut app, 80, 24);
        assert!(first.contains("(loading...)"));
        then_html_render_count_is(&app, 0);

        // When: awaiting the background render and drawing again
        app.rendered_body_cache.wait_ready().await;
        let second = when_reader_renders(&mut app, 80, 24);

        // Then: rendered HTML appears and cache records one render
        assert!(second.contains("New brand"));
        then_html_render_count_is(&app, 1);
    }
}
