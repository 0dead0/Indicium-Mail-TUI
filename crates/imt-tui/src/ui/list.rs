//! Message list pane.

use chrono::{DateTime, Datelike, Local, Utc};
use ratatui::layout::{Alignment, Constraint, Rect};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Cell, Paragraph, Row, Table, TableState};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::keymap::Focus;
use crate::theme;
use crate::ui::sanitize_single_line;

/// Format a date relative to now: today => HH:MM, this week => weekday, else Mon DD.
pub fn format_date(date: DateTime<Utc>) -> String {
    let local: DateTime<Local> = date.into();
    let now = Local::now();
    if local.date_naive() == now.date_naive() {
        local.format("%H:%M").to_string()
    } else if (now - local).num_days() < 7 {
        local.format("%a").to_string()
    } else if local.year() == now.year() {
        local.format("%b %d").to_string()
    } else {
        local.format("%Y-%m").to_string()
    }
}

fn truncate_to(s: &str, width: usize) -> String {
    if s.width() <= width {
        return format!("{:width$}", s, width = width);
    }
    let mut out = String::new();
    let mut w = 0;
    for ch in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw + 1 > width {
            break;
        }
        out.push(ch);
        w += cw;
    }
    while w < width {
        out.push(' ');
        w += 1;
    }
    out
}

/// Format the message list pane title, including loaded/total count when
/// truncated and a spinner while another page is loading.
pub(crate) fn format_list_title(
    folder_name: &str,
    unread: usize,
    loaded: usize,
    total: usize,
    loading_more: bool,
    spinner: char,
) -> String {
    if loaded < total {
        if loading_more {
            format!(
                " {} ({} unread · {}/{} {} loading...) ",
                folder_name, unread, loaded, total, spinner
            )
        } else {
            format!(" {} ({} unread · {}/{}) ", folder_name, unread, loaded, total)
        }
    } else if loading_more {
        format!(
            " {} ({} unread · {} loading...) ",
            folder_name, unread, spinner
        )
    } else {
        format!(" {} ({} unread) ", folder_name, unread)
    }
}

/// Render the message list pane.
pub fn render(f: &mut Frame, area: Rect, app: &mut App) {
    let focused = app.focus == Focus::MessageList;
    let title = sanitize_single_line(&app.list_pane_title());
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if focused { theme::border_focused() } else { theme::border() })
        .title(Span::styled(title, theme::accent()));

    if app.messages.is_empty() {
        let text = if app.is_busy() {
            format!("{}  Loading messages...", app.spinner_frame())
        } else if app.message_filter_active() {
            "(no matches)".to_string()
        } else {
            "(no messages)".to_string()
        };
        let style = if app.is_busy() { theme::accent() } else { theme::muted() };
        let p = Paragraph::new(Line::from(Span::styled(text, style)))
            .alignment(Alignment::Center)
            .block(block);
        f.render_widget(p, area);
        app.list_offset = 0;
        return;
    }

    let show_snippet = app.settings.show_snippet;
    let rows: Vec<Row> = app
        .messages
        .iter()
        .map(|m| {
            let unread = m.is_unread();
            let flagged = m.is_flagged();
            let answered = m.is_answered();
            let indicator = if flagged {
                "★"
            } else if unread {
                "\u{2022}"
            } else if answered {
                "↩"
            } else {
                " "
            };
            let from = m
                .headers
                .from
                .first()
                .map(|a| a.name.clone().unwrap_or_else(|| a.email.clone()))
                .unwrap_or_default();
            let from = truncate_to(&sanitize_single_line(&from), 18);
            let has_attach = app.message_has_attachments(m);
            let subject_raw = sanitize_single_line(&m.headers.subject);
            let subject_raw = match app.list_folder_label(m.folder_id) {
                Some(folder) => format!("[{}] {subject_raw}", sanitize_single_line(&folder)),
                None => subject_raw,
            };
            let subject = if has_attach {
                format!("📎 {}", subject_raw)
            } else {
                subject_raw
            };
            // Same clock as after:/before: and MCP search: IMAP INTERNALDATE.
            let date = format_date(m.internal_date);

            let row_style = if unread { theme::unread() } else { theme::normal() };
            let ind_style = if flagged {
                theme::important()
            } else if unread {
                theme::accent()
            } else {
                theme::muted()
            };

            let snippet = sanitize_single_line(&m.snippet);
            let subject_cell = if show_snippet && !snippet.is_empty() {
                Cell::from(Text::from(vec![
                    Line::from(Span::styled(subject, row_style)),
                    Line::from(Span::styled(snippet, theme::muted())),
                ]))
            } else {
                Cell::from(Line::from(vec![Span::styled(subject, row_style)]))
            };

            let height = if show_snippet && !m.snippet.is_empty() { 2 } else { 1 };

            Row::new(vec![
                Cell::from(Span::styled(indicator.to_string(), ind_style)),
                Cell::from(Span::styled(from, row_style)),
                subject_cell,
                Cell::from(Span::styled(date, theme::muted())),
            ])
            .height(height)
        })
        .collect();

    let widths = [
        Constraint::Length(1),
        Constraint::Length(18),
        Constraint::Min(10),
        Constraint::Length(7),
    ];

    let table = Table::new(rows, widths)
        .block(block)
        .column_spacing(1)
        .highlight_style(theme::selected())
        .highlight_symbol("");

    let mut state = TableState::default();
    *state.offset_mut() = app.list_offset;
    state.select(Some(app.message_idx));
    f.render_stateful_widget(table, area, &mut state);
    app.list_offset = state.offset();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::InMemoryDataSource;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::sync::Arc;

    #[test]
    fn render_sanitizes_control_chars_in_message_fields() {
        // Given: a message list containing CRLF and control chars in subject, sender, and snippet
        let mut app = App::new(Arc::new(InMemoryDataSource::sample()));
        app.settings.show_snippet = true;
        let msg = &mut app.messages[0];
        msg.headers.subject = "Przypomnienie:\r\nWkrótce wygaśnie".to_string();
        msg.headers.from[0].name = Some("Nadawca\t\x1bTest".to_string());
        msg.snippet = "Linia 1\r\nLinia 2".to_string();
        let backend = TestBackend::new(90, 12);
        let mut terminal = Terminal::new(backend).unwrap();

        // When: rendering the message list pane
        terminal.draw(|f| render(f, f.area(), &mut app)).unwrap();

        // Then: no buffer cell contains control characters and folded subject stays on one line
        let buf = terminal.backend().buffer();
        let all_text: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(!all_text.chars().any(char::is_control), "buffer contained control chars");
        assert!(all_text.contains("Przypomnienie: Wkrótce"), "expected flattened subject");
    }
}
