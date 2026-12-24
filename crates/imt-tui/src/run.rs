//! Terminal lifecycle and main event loop.

use std::io::{stdout, Stdout};
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyEventKind,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement, EnterAlternateScreen,
    LeaveAlternateScreen,
};
use futures::{FutureExt, Stream, StreamExt};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use crate::app::App;
use crate::data::DataSource;
use crate::ui;

struct TerminalGuard {
    /// Whether the enhanced keyboard protocol was pushed (so we can pop it).
    kbd_enhanced: bool,
}

impl TerminalGuard {
    fn new() -> anyhow::Result<Self> {
        enable_raw_mode()?;
        // Mouse capture enables dragging the compose window and resizing panes.
        // Most terminals still allow native text selection via Shift+drag.
        execute!(stdout(), EnterAlternateScreen, EnableMouseCapture)?;
        // Enhanced keyboard reporting lets us distinguish e.g. Ctrl-Shift-G from
        // Ctrl-G. Only enable where the terminal supports it, so terminals that
        // don't are unaffected (Ctrl-Shift-G simply behaves like Ctrl-G there).
        let kbd_enhanced = supports_keyboard_enhancement().unwrap_or(false);
        if kbd_enhanced {
            let _ = execute!(
                stdout(),
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            );
        }
        Ok(Self { kbd_enhanced })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if self.kbd_enhanced {
            let _ = execute!(stdout(), PopKeyboardEnhancementFlags);
        }
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), DisableMouseCapture, LeaveAlternateScreen);
    }
}

/// Run the TUI application against `data`. Restores terminal on exit or panic.
pub async fn run<D: DataSource + 'static>(data: D) -> anyhow::Result<()> {
    run_with(data, crate::settings::Settings::default(), std::sync::Arc::new(|_| {})).await
}

/// Maximum immediately queued terminal events coalesced before redrawing.
const MAX_COALESCED_EVENTS: usize = 64;

fn handle_terminal_event(app: &mut App, event: Event) {
    match event {
        Event::Key(key) => {
            if key.kind != KeyEventKind::Release {
                app.handle_key(key);
            }
        }
        Event::Mouse(me) => {
            app.handle_mouse(me);
        }
        _ => {}
    }
}

/// Apply `first` and drain any immediately ready events from `events` before the next draw.
/// Returns `Ok(false)` when the event stream ends.
fn handle_event_batch<S>(app: &mut App, first: Event, events: &mut S) -> anyhow::Result<bool>
where
    S: Stream<Item = std::io::Result<Event>> + Unpin,
{
    handle_terminal_event(app, first);
    for _ in 0..MAX_COALESCED_EVENTS {
        if app.should_quit {
            return Ok(true);
        }
        match events.next().now_or_never() {
            Some(Some(Ok(ev))) => handle_terminal_event(app, ev),
            Some(Some(Err(e))) => return Err(e.into()),
            Some(None) => return Ok(false),
            None => break,
        }
    }
    Ok(true)
}

/// Run the TUI with initial settings and a persistence callback.
pub async fn run_with<D: DataSource + 'static>(
    data: D,
    settings: crate::settings::Settings,
    on_settings_changed: std::sync::Arc<dyn Fn(&crate::settings::Settings) + Send + Sync>,
) -> anyhow::Result<()> {
    let _guard = TerminalGuard::new()?;
    let backend = CrosstermBackend::new(stdout());
    let mut terminal: Terminal<CrosstermBackend<Stdout>> = Terminal::new(backend)?;

    let data_arc: Arc<dyn DataSource> = Arc::new(data);
    let mut app = App::new(data_arc);
    app.apply_settings(settings);
    app.on_settings_changed = Some(on_settings_changed);

    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(250));

    while !app.should_quit {
        terminal.draw(|f| ui::draw(f, &mut app))?;

        let next_deadline = app.next_deadline().map(tokio::time::Instant::from_std);

        tokio::select! {
            maybe_event = events.next() => {
                match maybe_event {
                    Some(Ok(ev)) => {
                        if !handle_event_batch(&mut app, ev, &mut events)? {
                            break;
                        }
                    }
                    Some(Err(e)) => return Err(e.into()),
                    None => break,
                }
            }
            _ = tick.tick() => {
                app.tick();
            }
            _ = async {
                if let Some(deadline) = next_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                app.poll_deadlines();
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::InMemoryDataSource;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use futures::stream;

    fn key_down_event() -> std::io::Result<Event> {
        Ok(Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)))
    }

    fn key_quit_event() -> std::io::Result<Event> {
        Ok(Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)))
    }

    fn given_app_on_message_list() -> App {
        let mut app = App::new(Arc::new(InMemoryDataSource::sample()));
        app.focus = crate::keymap::Focus::MessageList;
        app
    }

    #[test]
    fn coalescing_drains_queued_events_before_drawing() {
        // Verifies that immediately queued key events are drained and applied in a single
        // batch before returning to draw, and stops immediately if quit is requested.
        let mut app = given_app_on_message_list();
        let mut queued = stream::iter(vec![
            key_down_event(),
            key_down_event(),
            key_down_event(),
            key_down_event(),
        ])
        .chain(stream::pending());

        // When: handling a first Down event followed by 4 queued Down events
        let cont = handle_event_batch(&mut app, key_down_event().unwrap(), &mut queued).unwrap();

        // Then: all 5 Down events were coalesced in one batch
        assert!(cont);
        assert_eq!(app.message_idx, 5);

        // When: a Quit event is followed by another Down event in the queue
        let mut quit_batch = stream::iter(vec![key_down_event()]).chain(stream::pending());
        let _ = handle_event_batch(&mut app, key_quit_event().unwrap(), &mut quit_batch).unwrap();

        // Then: draining stops on quit without applying the trailing Down
        assert!(app.should_quit);
        assert_eq!(app.message_idx, 5);
    }
}
