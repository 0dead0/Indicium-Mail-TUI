//! Inline search bar at the bottom of the screen.

use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::app::App;
use crate::theme;
use crate::ui::sanitize_single_line;

/// Render the search bar over the status row.
pub fn render(f: &mut Frame, area: Rect, app: &App) {
    let line = Line::from(vec![
        Span::styled(" / ", theme::accent()),
        Span::styled(sanitize_single_line(app.search_input.value()), theme::normal()),
        Span::styled(format!("  ({}{} matches)", app.messages.len(), if app.more_search_hits { "+" } else { "" }), theme::muted()),
        Span::styled("  Enter: keep filter  Esc: clear", theme::muted()),
    ]);
    let p = Paragraph::new(line).style(theme::status());
    f.render_widget(p, area);
}
