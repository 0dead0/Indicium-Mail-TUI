//! Sidebar: accounts and their folders.

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, List, ListItem, ListState};
use ratatui::Frame;

use crate::app::App;
use crate::keymap::Focus;
use crate::theme;

/// Flat visible-row index for the current sidebar cursor (account header or folder).
fn selected_row(app: &App) -> Option<usize> {
    let mut row = 0usize;
    for (ai, av) in app.accounts.iter().enumerate() {
        if ai == app.sidebar_account_idx && app.sidebar_on_account {
            return Some(row);
        }
        row += 1;
        if av.expanded {
            for fi in 0..av.folders.len() {
                if ai == app.sidebar_account_idx && !app.sidebar_on_account && fi == app.sidebar_folder_idx
                {
                    return Some(row);
                }
                row += 1;
            }
        }
    }
    None
}

/// Render the sidebar pane.
pub fn render(f: &mut Frame, area: Rect, app: &mut App) {
    let focused = app.focus == Focus::Sidebar;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if focused { theme::border_focused() } else { theme::border() })
        .title(Span::styled(" Accounts ", theme::accent()));

    let mut items: Vec<ListItem> = Vec::new();
    for av in app.accounts.iter() {
        let arrow = if av.expanded { "v" } else { ">" };
        let acc_line = Line::from(vec![
            Span::styled(format!(" {} ", arrow), theme::muted()),
            Span::styled(av.account.display_name.clone(), theme::accent()),
            Span::styled(format!("  {}", av.account.address.email), theme::muted()),
        ]);
        items.push(ListItem::new(acc_line));

        if av.expanded {
            for folder in av.folders.iter() {
                let loaded = app.data.messages(folder.id);
                // Use live count when messages have been loaded into the snapshot.
                // Only fall back to the server-reported count when the snapshot
                // has no data for this folder yet (first startup before sync).
                let unread = if !loaded.is_empty() || folder.message_count == 0 {
                    loaded.iter().filter(|m| m.is_unread()).count() as u32
                } else {
                    folder.unread_count
                };
                let mut spans: Vec<Span> = Vec::new();
                spans.push(Span::raw("    "));
                let label_style = if unread > 0 {
                    theme::unread()
                } else {
                    theme::normal()
                };
                spans.push(Span::styled(folder.name.clone(), label_style));
                if unread > 0 {
                    spans.push(Span::raw(" "));
                    spans.push(Span::styled(format!("({})", unread), theme::accent()));
                }
                items.push(ListItem::new(Line::from(spans)));
            }
        }
    }

    if items.is_empty() {
        app.sidebar_offset = 0;
        f.render_widget(List::new(items).block(block).style(Style::default()), area);
        return;
    }

    let list = List::new(items)
        .block(block)
        .style(Style::default())
        .highlight_style(theme::selected())
        .highlight_symbol("");

    let mut state = ListState::default();
    *state.offset_mut() = app.sidebar_offset;
    state.select(selected_row(app));
    f.render_stateful_widget(list, area, &mut state);
    app.sidebar_offset = state.offset();
}
